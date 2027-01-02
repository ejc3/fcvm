//! A VM that runs while its memory arrives over a socket (`snapshot import --memory-arrives`,
//! `snapshot run --memory-from`), from this test as the sender, and VMs on memory that is on the
//! host before them (`snapshot hold`, `snapshot run --memory-base`).

mod common;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};

/// The bytes of one part, as a sender would fetch them. They begin inside a page.
const PART: u64 = (1 << 20) + 100;

/// Where the sender stops.
#[derive(Clone, Copy, Debug)]
enum End {
    /// All of the memory is sent.
    Whole,
    /// The connections close before the first byte.
    Start,
    /// They close inside the frame of the middle part.
    Middle,
    /// They close one byte before the end of the last part.
    Last,
    /// The middle part has another SHA-256 than the manifest says, so it is not sent.
    WrongChecksum,
}

/// Run fcvm to its end.
async fn fcvm(args: &[&str]) -> Result<std::process::Output> {
    let mut command = tokio::process::Command::new(common::find_fcvm_binary()?);
    // Some tests read what a command says it does, whatever the caller's RUST_LOG.
    command.args(args).env("RUST_LOG", "fcvm=info");
    common::set_test_pdeathsig(&mut command);
    let out = command.output().await?;
    ensure!(
        out.status.success(),
        "fcvm {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out)
}

/// The parts of the image's data, the last first, and one in seven of the others early, so that
/// the guest runs into many that are not there.
fn parts(runs: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let mut parts: Vec<_> = runs
        .iter()
        .flat_map(|(start, len)| {
            let end = start + len;
            (*start..end)
                .step_by(PART as usize)
                .map(move |at| (at, PART.min(end - at)))
        })
        .collect();
    parts.reverse();
    let (early, late): (Vec<_>, Vec<_>) = parts
        .into_iter()
        .enumerate()
        .partition(|(at, _)| at % 7 == 0);
    early
        .into_iter()
        .chain(late)
        .map(|(_, part)| part)
        .collect()
}

fn connect(socket: &Path, kind: &[u8]) -> Result<UnixStream> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match UnixStream::connect(socket) {
            Ok(mut stream) => {
                stream.write_all(kind)?;
                return Ok(stream);
            }
            Err(error) if Instant::now() > deadline => {
                return Err(error).with_context(|| format!("connecting to {}", socket.display()))
            }
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

/// Send `image`'s runs to `socket` until `end`. How many pages the VM asked for.
fn send(socket: &Path, image: &Path, runs: &[(u64, u64)], end: End) -> Result<usize> {
    let image = std::fs::File::open(image)?;
    let mut control = connect(socket, b"C")?;
    control.write_all(b"{\"hello\":1}\n")?;
    let mut data = connect(socket, b"D")?;
    let parts = parts(runs);
    let ends_at = match end {
        End::Whole => usize::MAX,
        End::Start => 0,
        End::Middle | End::WrongChecksum => parts.len() / 2,
        End::Last => parts.len() - 1,
    };
    for (at, (offset, len)) in parts.iter().enumerate() {
        let mut bytes = vec![0; *len as usize];
        image.read_exact_at(&mut bytes, *offset)?;
        let mut frame = [1u32.to_le_bytes(), (*len as u32).to_le_bytes()].concat();
        frame.extend(offset.to_le_bytes());
        frame.extend(len.to_le_bytes());
        frame.extend(bytes);
        if at == ends_at {
            match end {
                End::Start => {}
                End::WrongChecksum => {
                    let line = b"{\"failed\":\"a part has another SHA-256\"}\n";
                    control.write_all(line)?;
                    // Until fcvm closes, which is after it killed the VM.
                    std::io::copy(&mut control, &mut std::io::sink())?;
                }
                _ => data.write_all(&frame[..frame.len() - 1])?,
            }
            return Ok(0);
        }
        data.write_all(&frame)?;
        if at < 200 {
            // The guest gets ahead of its memory.
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    let mut wanted = 0;
    for line in BufReader::new(control).lines() {
        let line: serde_json::Value = serde_json::from_str(&line?)?;
        if line == serde_json::json!({ "done": true }) {
            return Ok(wanted);
        }
        wanted += line["want"]
            .as_array()
            .context("neither want nor done")?
            .len();
    }
    anyhow::bail!("fcvm closed the connection before it said done")
}

/// The command `step` of the list that the sender's service keeps to.
fn listed(step: &str, words: &[(&str, &str)]) -> Result<Vec<String>> {
    let list = common::image_bake::List::read()?;
    let own = [
        "import_before_memory",
        "restore_before_memory",
        "prefault_list_by_pid",
    ]
    .map(String::from);
    assert_eq!(list.run_by(Some("test_memory_from")), own.into());
    let args = list.command(step)?.args.iter();
    args.map(|arg| common::image_bake::fill(arg, words.iter().copied()))
        .collect()
}

/// A snapshot's archive, unpacked, with its memory image beside it.
struct Archived {
    unpacked: PathBuf,
    image: PathBuf,
    image_len: u64,
    /// Where the image has data.
    runs: Vec<(u64, u64)>,
}

/// Move the snapshot out of the store.
async fn archived(snapshot: &str, work: &Path) -> Result<Archived> {
    let archive = work.join(format!("{snapshot}.archive"));
    let unpacked = work.join(format!("{snapshot}.unpacked"));
    let image = work.join(format!("{snapshot}.memory"));
    std::fs::create_dir(&unpacked)?;
    let archive_name = archive.to_str().context("a path in UTF-8")?;
    fcvm(&["snapshot", "export", snapshot, "--output", archive_name]).await?;
    common::delete_snapshot(snapshot).await?;
    let untar = tokio::process::Command::new("tar")
        .arg("-xSf")
        .arg(&archive)
        .arg("-C")
        .arg(&unpacked)
        .status()
        .await?;
    ensure!(untar.success(), "unpacking the archive");
    std::fs::rename(unpacked.join("snapshot/memory.bin"), &image)?;
    let file = std::fs::File::open(&image)?;
    let image_len = file.metadata()?.len();
    let mut runs = Vec::new();
    fcvm::uffd::for_each_data_run(&file, image_len, |start, end| {
        runs.push((start, end - start))
    })?;
    Ok(Archived {
        unpacked,
        image,
        image_len,
        runs,
    })
}

/// The bytes of a list of runs.
fn list(magic: &[u8; 8], image_len: u64, runs: &[(u64, u64)]) -> Vec<u8> {
    let words = [image_len].into_iter();
    let words = words.chain(runs.iter().flat_map(|(at, len)| [*at, *len]));
    magic
        .iter()
        .copied()
        .chain(words.flat_map(u64::to_le_bytes))
        .collect()
}

/// Import the archive that is unpacked in `unpacked` without its memory image.
async fn import(unpacked: &Path, work: &Path, memory_runs: Vec<u8>) -> Result<()> {
    let dir = work.join("import");
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }
    let copied = tokio::process::Command::new("cp")
        .args(["-a", "--reflink=auto"])
        .args([unpacked, &dir])
        .status()
        .await?;
    ensure!(copied.success(), "copying the unpacked archive");
    std::fs::write(dir.join("snapshot/memory.runs"), memory_runs)?;
    let words = [("DIR", dir.to_str().context("a path in UTF-8")?)];
    let import = listed("import_before_memory", &words)?;
    fcvm(&import.iter().map(String::as_str).collect::<Vec<_>>()).await?;
    Ok(())
}

/// The guest runs before its memory is there, and reads the bytes it had when the snapshot was
/// taken. When the memory stops arriving, wherever that is, `snapshot run` fails with the
/// reason, and the snapshot can be deleted and imported again.
#[tokio::test]
async fn test_a_vm_runs_while_its_memory_arrives() -> Result<()> {
    let (baseline, clone, snapshot, _) = common::unique_names("memory-from");
    // On the store: an import moves the files.
    let work = tempfile::Builder::new()
        .prefix("memory-from-test-")
        .tempdir_in(fcvm::paths::data_dir())?;
    let work = work.path();

    let (_child, pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline,
            "--no-snapshot",
            "--publish",
            "10080:8080",
            common::TEST_IMAGE,
        ],
        &baseline,
    )
    .await?;
    common::poll_health_by_pid(pid, 180).await?;
    // Half of the files go again, so data and free pages alternate.
    let fill =
        "mkdir -p /dev/shm/sums && cd /dev/shm/sums && head -c 100000000 /dev/urandom > big && \
                split -b 9000 big part. && find . -name 'part.*a' -delete && \
                sha256sum * | sha256sum";
    let sums = "cd /dev/shm/sums && sha256sum * | sha256sum";
    let before = common::exec_in_vm(pid, &[fill]).await?;
    common::create_snapshot_by_pid(pid, &snapshot).await?;
    common::kill_process(pid).await;
    let Archived {
        unpacked,
        image,
        image_len,
        runs,
    } = archived(&snapshot, work).await?;

    let socket = work.join("sender.sock");
    let words = [
        ("TAG", snapshot.as_str()),
        ("NAME", &clone),
        ("SOCKET", socket.to_str().context("a path in UTF-8")?),
        ("PORT", "10080"),
        ("HOST_IPV6", "2001:db8::2"),
        ("HOOK", "touch /tmp/restored"),
    ];
    let run = listed("restore_before_memory", &words)?;
    let run: Vec<&str> = run.iter().map(String::as_str).collect();
    let sender = |end| {
        let (socket, image, runs) = (socket.clone(), image.clone(), runs.clone());
        tokio::task::spawn_blocking(move || send(&socket, &image, &runs, end))
    };

    // A killed run leaves its socket to the next one, which takes the same path.
    import(&unpacked, work, list(b"FCVMRUN1", image_len, &runs)).await?;
    let mut command = tokio::process::Command::new(common::find_fcvm_binary()?);
    command.args(&run);
    common::set_test_pdeathsig(&mut command);
    let mut killed = command.spawn()?;
    let deadline = Instant::now() + Duration::from_secs(60);
    while !socket.exists() {
        ensure!(
            Instant::now() < deadline,
            "the sender's socket did not appear"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    killed.kill().await?;
    assert!(socket.exists(), "the killed run removed its socket");
    fcvm(&["snapshots", "delete", &snapshot, "--force"]).await?;

    for (end, why) in [
        (End::Start, "MiB missing"),
        (End::Middle, "a data connection closed inside a frame"),
        (End::Last, "a data connection closed inside a frame"),
        (End::WrongChecksum, "a part has another SHA-256"),
    ] {
        import(&unpacked, work, list(b"FCVMRUN1", image_len, &runs)).await?;
        let sent = sender(end);
        let mut command = tokio::process::Command::new(common::find_fcvm_binary()?);
        command.args(&run).env(fcvm::sweep::EVERY_ENV, "reclaim=0");
        common::set_test_pdeathsig(&mut command);
        let out = tokio::time::timeout(Duration::from_secs(90), command.output())
            .await
            .with_context(|| format!("{end:?}: snapshot run went on"))??;
        sent.await??;
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{end:?}: {said}");
        let reason = said
            .lines()
            .find(|line| line.contains("the VM's memory did not arrive: "))
            .with_context(|| format!("{end:?}: no reason in {said}"))?;
        // Either connection can be the first that fcvm sees closed.
        let closed = !matches!(end, End::WrongChecksum) && reason.contains("MiB missing");
        assert!(reason.contains(why) || closed, "{end:?}: {reason}");
        assert!(!socket.exists(), "{end:?}: the socket was left behind");
        fcvm(&["snapshots", "delete", &snapshot, "--force"]).await?;
    }

    import(&unpacked, work, list(b"FCVMRUN1", image_len, &runs)).await?;
    let refused = fcvm(&["snapshot", "run", "--snapshot", &snapshot, "--name", &clone]).await;
    let refused = format!("{:#}", refused.unwrap_err());
    assert!(refused.contains("--memory-from"), "{refused}");
    let sent = sender(End::Whole);
    let (_child, pid) = common::spawn_fcvm_with_logs(&run, &clone).await?;
    let wanted = sent.await??;
    common::poll_health_by_pid(pid, 180).await?;
    assert!(wanted > 0, "the guest never waited for its memory");
    println!("the guest asked for {wanted} pages before they were there");
    let after = common::exec_in_vm(pid, &[sums]).await?;
    common::exec_in_container(pid, &["test", "-e", "/tmp/restored"]).await?;
    common::kill_process(pid).await;
    assert_eq!(after, before, "the guest's memory is not what it was");
    fcvm(&["snapshots", "delete", &snapshot, "--force"]).await?;
    Ok(())
}

/// How much memory this VM has beside the held memory: its private copies, in KiB.
fn own_kib(vmm: u32) -> Result<u64> {
    let rollup = std::fs::read_to_string(format!("/proc/{vmm}/smaps_rollup"))?;
    let line = rollup
        .lines()
        .find_map(|line| line.strip_prefix("Anonymous:"));
    let kib = line.and_then(|rest| rest.split_whitespace().next());
    Ok(kib.context("no Anonymous line")?.parse()?)
}

/// The Firecracker of the VM that the fcvm process `pid` runs.
fn vmm_of(pid: u32) -> Result<u32> {
    common::descendants_of(pid)
        .into_iter()
        .find(|pid| {
            std::fs::read_to_string(format!("/proc/{pid}/comm"))
                .is_ok_and(|name| name.starts_with("firecracker"))
        })
        .with_context(|| format!("fcvm {pid} runs no Firecracker"))
}

/// Deletes the snapshots of these names when the test ends, however it ends.
struct Delete<'a, const N: usize>([&'a str; N]);

impl<const N: usize> Drop for Delete<'_, N> {
    fn drop(&mut self) {
        let Ok(fcvm) = common::find_fcvm_binary() else {
            return;
        };
        for name in self.0 {
            // One that this test did not get to has no snapshot to delete.
            let _ = std::process::Command::new(&fcvm)
                .args(["snapshots", "delete", name, "--force"])
                .status();
        }
    }
}

/// Two VMs run on memory that was on the host before them, and neither sees what the other
/// writes. What a clone of the same snapshot changed is saved without a memory file, and brought
/// to that memory.
#[tokio::test]
async fn test_vms_share_held_memory_and_one_brings_an_overlay() -> Result<()> {
    let (baseline, clone, snapshot, changed) = common::unique_names("memory-base");
    let later = format!("{changed}-later");
    let _delete = Delete([&snapshot, &changed, &later]);
    let work = tempfile::Builder::new()
        .prefix("memory-base-test-")
        .tempdir_in(fcvm::paths::data_dir())?;
    let work = work.path();
    let start = async |args: Vec<String>, name: &str| -> Result<(tokio::process::Child, u32)> {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let started = common::spawn_fcvm_with_logs(&args, name).await?;
        common::poll_health_by_pid(started.1, 180).await?;
        Ok(started)
    };
    let run_of = |snapshot: &str, name: &str| {
        ["snapshot", "run", "--snapshot", snapshot, "--name", name]
            .map(String::from)
            .to_vec()
    };
    let run = ["podman", "run", "--name", &baseline, "--no-snapshot"];
    let run = [&run[..], &[common::TEST_IMAGE]].concat();
    let (_child, pid) = start(run.iter().map(|arg| arg.to_string()).collect(), &baseline).await?;
    let fill = "head -c 100000000 /dev/urandom > /dev/shm/big && sha256sum < /dev/shm/big";
    let sum = "sha256sum < /dev/shm/big";
    let before = common::exec_in_vm(pid, &[fill]).await?;
    common::create_snapshot_by_pid(pid, &snapshot).await?;
    common::kill_process(pid).await;

    // Some pages of data are other data now, and some are zeros.
    let write = "head -c 5000000 /dev/urandom | dd of=/dev/shm/big conv=notrunc bs=1M 2> /dev/null && \
                 dd if=/dev/zero of=/dev/shm/big conv=notrunc bs=1M seek=50 count=5 2> /dev/null && \
                 sha256sum < /dev/shm/big";
    // The root disk has a file that it had not when the first snapshot was made.
    let file = "head -c 3000000 /dev/urandom > /root/new && sync && sha256sum < /root/new";
    let (_source, pid) = start(run_of(&snapshot, &clone), &clone).await?;
    let after = common::exec_in_vm(pid, &[write]).await?;
    assert_ne!(after, before);
    let on_disk = common::exec_in_vm(pid, &[file]).await?;
    let by_pid = pid.to_string();
    let save = ["snapshot", "create", "--pid", &by_pid, "--tag", &changed];
    // --stop stops a VM whose save failed, but not one that the save never touched.
    let over_its_base = [&save[..4], &["--tag", &snapshot, "--overlay", "--stop"]].concat();
    let refused = format!("{:#}", fcvm(&over_its_base).await.unwrap_err());
    assert!(refused.contains("would replace it"), "{refused}");
    common::exec_in_vm(pid, &["true"]).await?;
    let pages = fcvm(&["snapshot", "prefault-list", "--pid", &by_pid]).await;
    let refused = format!("{:#}", pages.unwrap_err());
    assert!(refused.contains("does not run on held memory"), "{refused}");
    fcvm(&[&save[..], &["--overlay"]].concat()).await?;
    // The save leaves the VM's record of what it changed, for the next snapshot of it.
    let more = "head -c 2000000 /dev/urandom | dd of=/dev/shm/big conv=notrunc bs=1M seek=70 2> /dev/null && \
                sha256sum < /dev/shm/big";
    let last = common::exec_in_vm(pid, &[more]).await?;
    common::create_snapshot_by_pid(pid, &later).await?;
    common::kill_process(pid).await;
    let (_later, pid) = start(run_of(&later, &clone), &clone).await?;
    assert_eq!(common::exec_in_vm(pid, &[sum]).await?, last);
    common::kill_process(pid).await;

    // The overlay goes to another host as the files of its directory.
    let saved = fcvm::paths::snapshot_dir().join(&changed);
    let brought = work.join("overlay");
    std::fs::create_dir(&brought)?;
    let mut size = 0;
    for entry in std::fs::read_dir(&saved)? {
        let entry = entry?;
        assert!(entry.file_type()?.is_file(), "{:?}", entry.path());
        assert_ne!(entry.file_name(), "memory.bin");
        size += std::fs::copy(entry.path(), brought.join(entry.file_name()))?;
    }
    println!("the overlay has {size} bytes");
    assert!((8_000_000..500_000_000).contains(&size), "{size}");
    fcvm(&["snapshots", "delete", &changed, "--force"]).await?;

    // An archive of the snapshot carries its list of pages. This one is damaged.
    let list_of_pages = fcvm::paths::snapshot_dir()
        .join(&snapshot)
        .join(fcvm::storage::prefault_list::FILE);
    std::fs::write(&list_of_pages, "no list")?;
    let base = archived(&snapshot, work).await?;
    let whole = list(b"FCVMRUN1", base.image_len, &base.runs);
    import(&base.unpacked, work, whole).await?;

    let socket = work.join("sender.sock");
    let from = socket.to_str().context("a path in UTF-8")?;
    let mut hold = tokio::process::Command::new(common::find_fcvm_binary()?);
    hold.args(["snapshot", "hold", &snapshot, "--memory-from", from])
        .stdout(std::process::Stdio::piped());
    common::set_test_pdeathsig(&mut hold);
    let mut hold = hold.spawn()?;
    let sender = {
        let (socket, image, runs) = (socket.clone(), base.image.clone(), base.runs.clone());
        tokio::task::spawn_blocking(move || send(&socket, &image, &runs, End::Whole))
    };
    let mut said = String::new();
    let mut stdout = tokio::io::BufReader::new(hold.stdout.take().context("its stdout")?);
    tokio::time::timeout(
        Duration::from_secs(90),
        tokio::io::AsyncBufReadExt::read_line(&mut stdout, &mut said),
    )
    .await
    .context("the memory is not held")??;
    assert_eq!(sender.await??, 0, "nobody waits for the memory yet");
    let said: serde_json::Value = serde_json::from_str(&said)?;
    let held = said["memory_base"].as_str().context("no memory_base")?;

    let on_base = |snapshot: &str, name: &str| {
        let mut args = run_of(snapshot, name);
        args.extend(["--memory-base", held].map(String::from));
        args
    };
    let second = format!("{clone}-2");
    // The held memory outlives the VMs on it, and the memory of every one of them counts it.
    let pages_held = || -> Result<u64> { Ok(std::fs::metadata(held)?.blocks() / 8) };
    let pages_of_the_base = pages_held()?;
    // A VM starts with a damaged list as without one. It writes most of the file's pages with the
    // bytes that they have. The VMs after it have those pages for themselves before they write them.
    assert_eq!(std::fs::read(&list_of_pages)?, b"no list");
    let (_first, first_pid) = start(on_base(&snapshot, &clone), &clone).await?;
    let without = own_kib(vmm_of(first_pid)?)? << 10;
    let same = "dd if=/dev/shm/big of=/dev/shm/big conv=notrunc bs=1M count=90 2> /dev/null";
    common::exec_in_vm(first_pid, &[same]).await?;
    let first = first_pid.to_string();
    let said = fcvm(&["snapshot", "prefault-list", "--pid", &first]).await?;
    let said: serde_json::Value = serde_json::from_slice(&said.stdout)?;
    println!("a VM used of the snapshot {said}");
    let written = said["prefault_list"]["written"].as_u64();
    assert!(written.is_some_and(|bytes| bytes >= 90 << 20), "{said}");
    let (_second, second_pid) = start(on_base(&snapshot, &second), &second).await?;
    let private = own_kib(vmm_of(second_pid)?)? << 10;
    println!("a VM has {private} bytes of its own with the list, and {without} without");
    assert!(
        private >= without + 70_000_000,
        "the pages of the list are not the VM's own: {private} bytes with it, {without} without"
    );
    // Both write and read memory that was free when the snapshot was made, so zeros in the base.
    let fresh = "head -c 60000000 /dev/zero > /dev/shm/fresh && sha256sum < /dev/shm/fresh";
    let zeros = common::exec_in_vm(first_pid, &[fresh]).await?;
    assert_eq!(common::exec_in_vm(second_pid, &[fresh]).await?, zeros);
    assert_eq!(common::exec_in_vm(second_pid, &[sum]).await?, before);
    let grew = "the VMs added pages to the held memory";
    assert_eq!(pages_held()?, pages_of_the_base, "{grew}");
    let data: u64 = base.runs.iter().map(|(_, len)| len).sum();
    println!("the image has {data} bytes of data, and a VM without a list {without} of its own");
    assert!(
        without < data / 2,
        "{without} of {data} bytes are the VM's own"
    );
    common::kill_process(first_pid).await;
    // The VM ends with the process that answers its faults, also while it waits for an answer.
    let vmm = vmm_of(second_pid)?;
    let touch =
        "(while :; do head -c 200000000 /dev/zero > /dev/shm/more; rm /dev/shm/more; done) \
                 > /dev/null 2>&1 &";
    common::exec_in_vm(second_pid, &[touch]).await?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let second_process = nix::unistd::Pid::from_raw(second_pid as i32);
    nix::sys::signal::kill(second_process, nix::sys::signal::Signal::SIGKILL)?;
    let killed = Instant::now();
    let runs = || {
        std::fs::read_to_string(format!("/proc/{vmm}/stat"))
            .is_ok_and(|stat| !stat.contains(") Z "))
    };
    while runs() {
        assert!(
            killed.elapsed() < Duration::from_secs(20),
            "Firecracker outlives the fcvm that answered its faults"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The host's KVM finished the fault that waited, without an answer from fcvm.
    let after_the_kill = pages_held()?;
    println!(
        "the kill added {} pages",
        after_the_kill - pages_of_the_base
    );

    let brought = brought.to_str().context("a path in UTF-8")?;
    let install = |on| {
        [
            "snapshot",
            "import",
            "--overlay",
            brought,
            "--on",
            on,
            "--tag",
        ]
    };
    let other = fcvm(&[&install(&later)[..], &[&changed]].concat()).await;
    let other = format!("{:#}", other.unwrap_err());
    assert!(other.contains("was made on a snapshot whose"), "{other}");
    // The base keeps its disks: the import after this one takes them.
    fcvm(&[&install(&snapshot)[..], &[&changed, "--link"]].concat()).await?;
    let refused = |args: Vec<String>| async move {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        format!("{:#}", fcvm(&args).await.unwrap_err())
    };
    let alone = refused(run_of(&changed, &clone)).await;
    assert!(alone.contains("--memory-base"), "{alone}");
    // The base's list names pages that the overlay brings: the VM has the overlay's bytes.
    let mapped = [
        on_base(&changed, &clone),
        vec!["--prefault-map".to_string()],
    ]
    .concat();
    let (_third, third_pid) = start(mapped, &clone).await?;
    let own = own_kib(vmm_of(third_pid)?)? << 10;
    println!("a VM of the overlay has {own} bytes of its own");
    assert!(
        own >= without + 70_000_000,
        "{own}, {without} without a list"
    );
    assert_eq!(common::exec_in_vm(third_pid, &[sum]).await?, after);
    let read = "echo 3 > /proc/sys/vm/drop_caches && sha256sum < /root/new";
    assert_eq!(common::exec_in_vm(third_pid, &[read]).await?, on_disk);
    // Its overlay has pages where the base has zeros.
    assert_eq!(pages_held()?, after_the_kill, "{grew}");
    common::kill_process(third_pid).await;

    // On a machine that is thrown away the base gives its disks to the overlay.
    fcvm(&["snapshots", "delete", &changed, "--force"]).await?;
    fcvm(&[&install(&snapshot)[..], &[&changed, "--throwaway"]].concat()).await?;
    let (_fourth, fourth_pid) = start(on_base(&changed, &clone), &clone).await?;
    // The base's list is still in the base's directory, and the VM starts with it.
    let own = own_kib(vmm_of(fourth_pid)?)? << 10;
    println!("a VM of the overlay on the base's disks has {own} bytes of its own");
    assert!(
        own >= without + 70_000_000,
        "{own}, {without} without a list"
    );
    assert_eq!(common::exec_in_vm(fourth_pid, &[sum]).await?, after);
    assert_eq!(common::exec_in_vm(fourth_pid, &[read]).await?, on_disk);
    common::kill_process(fourth_pid).await;
    let taken = refused(on_base(&snapshot, &clone)).await;
    assert!(taken.contains("has no disk for another clone"), "{taken}");

    // The overlay is no snapshot by itself.
    fcvm(&["snapshots", "delete", &snapshot, "--force"]).await?;
    let without = refused(on_base(&changed, &clone)).await;
    assert!(without.contains("was deleted or made again"), "{without}");

    // Memory that nobody holds any more is no memory to run on.
    let whole = list(b"FCVMRUN1", base.image_len, &base.runs);
    import(&base.unpacked, work, whole).await?;
    common::kill_process(hold.id().context("the holder")?).await;
    hold.wait().await?;
    let gone = refused(on_base(&snapshot, &clone)).await;
    assert!(gone.contains(held), "{gone}");
    Ok(())
}

/// The generation of a snapshot, as the names of its ready disks begin.
fn generation_of(snapshot: &str) -> Result<String> {
    let config = fcvm::paths::snapshot_dir()
        .join(snapshot)
        .join("config.json");
    let config: serde_json::Value = serde_json::from_slice(&std::fs::read(config)?)?;
    let of = config["generation_id"].as_str().context("a generation")?;
    Ok(of.replace('-', ""))
}

/// The inode of the root disk of the VM that the fcvm process `pid` runs.
fn disk_inode_of(pid: u32) -> Result<u64> {
    for open in std::fs::read_dir(format!("/proc/{}/fd", vmm_of(pid)?))? {
        let open = open?.path();
        if std::fs::read_link(&open).is_ok_and(|disk| disk.ends_with("rootfs.raw")) {
            return Ok(std::fs::metadata(open)?.ino());
        }
    }
    anyhow::bail!("the VMM of {pid} has no root disk open")
}

/// Holds the memory of `snapshot`, whose image is on this host. Returns the command that holds it and
/// the path that it printed.
async fn hold_image(snapshot: &str) -> Result<(tokio::process::Child, String)> {
    let mut hold = tokio::process::Command::new(common::find_fcvm_binary()?);
    hold.args(["snapshot", "hold", snapshot])
        .stdout(std::process::Stdio::piped());
    common::set_test_pdeathsig(&mut hold);
    let mut hold = hold.spawn()?;
    let mut said = String::new();
    let mut stdout = tokio::io::BufReader::new(hold.stdout.take().context("its stdout")?);
    tokio::time::timeout(
        Duration::from_secs(90),
        tokio::io::AsyncBufReadExt::read_line(&mut stdout, &mut said),
    )
    .await
    .context("the memory is not held")??;
    let said: serde_json::Value = serde_json::from_str(&said)?;
    let held = said["memory_base"].as_str().context("no memory_base")?;
    Ok((hold, held.to_string()))
}

/// The host that saved an overlay starts a VM from it on the memory of the base's own image, with no
/// archive and no sender. A VM of the base runs on that memory too.
#[tokio::test]
async fn test_an_overlay_runs_on_a_base_whose_memory_is_on_this_host() -> Result<()> {
    let (baseline, clone, snapshot, changed) = common::unique_names("memory-here");
    let again = format!("{changed}-again");
    let round = format!("{changed}-round");
    let _delete = Delete([&snapshot, &changed, &again, &round]);
    let start = async |args: &[&str], name: &str| -> Result<(tokio::process::Child, u32)> {
        let started = common::spawn_fcvm_with_logs(args, name).await?;
        common::poll_health_by_pid(started.1, 180).await?;
        Ok(started)
    };
    let sum = "sha256sum < /dev/shm/big";
    let run = ["podman", "run", "--name", &baseline, "--no-snapshot"];
    let (_child, pid) = start(&[&run[..], &[common::TEST_IMAGE]].concat(), &baseline).await?;
    let fill = format!("head -c 100000000 /dev/urandom > /dev/shm/big && {sum}");
    let before = common::exec_in_vm(pid, &[&fill]).await?;
    common::create_snapshot_by_pid(pid, &snapshot).await?;
    common::kill_process(pid).await;

    let run = ["snapshot", "run", "--snapshot", &snapshot, "--name", &clone];
    let (_source, pid) = start(&run, &clone).await?;
    let write = format!(
        "head -c 5000000 /dev/urandom | dd of=/dev/shm/big conv=notrunc bs=1M 2> /dev/null && {sum}"
    );
    let after = common::exec_in_vm(pid, &[&write]).await?;
    assert_ne!(after, before);
    let file = "head -c 3000000 /dev/urandom > /root/new && sync && sha256sum < /root/new";
    let on_disk = common::exec_in_vm(pid, &[file]).await?;
    let by_pid = pid.to_string();
    let save = ["snapshot", "create", "--pid", &by_pid, "--tag", &changed];
    fcvm(&[&save[..], &["--overlay", "--stop"]].concat()).await?;

    // As on a store that makes no subvolume snapshots, where a VM's disk is copied.
    let disks = fcvm::paths::snapshot_dir().join(&snapshot).join("disk");
    let plain = disks.with_file_name("plain");
    std::fs::create_dir(&plain)?;
    for disk in std::fs::read_dir(&disks)? {
        let disk = disk?;
        fcvm::storage::disk::reflink_file(&disk.path(), &plain.join(disk.file_name()))?;
    }
    fcvm::storage::disk::remove_snapshot_dir(&disks).await?;
    std::fs::rename(&plain, &disks)?;

    let refused = format!(
        "{:#}",
        fcvm(&["snapshot", "hold", &changed]).await.unwrap_err()
    );
    assert!(refused.contains("is not on this host"), "{refused}");
    let (mut hold, held) = hold_image(&snapshot).await?;
    let held = held.as_str();
    let pool = fcvm::paths::vm_disks_dir().join(".pool");
    let of = generation_of(&snapshot)?;
    let ready = || -> Result<Option<PathBuf>> {
        let euid = nix::unistd::geteuid().as_raw();
        for user in std::fs::read_dir(&pool)? {
            let user = user?.path();
            // Another user's directory (root's, 0700, once root has held on this store) is not ours to read.
            if std::fs::symlink_metadata(&user)?.uid() != euid {
                continue;
            }
            for disk in std::fs::read_dir(user)? {
                let disk = disk?.path();
                let name = disk.file_name().and_then(|name| name.to_str());
                if name.is_some_and(|name| name.starts_with(&of) && name.ends_with(".raw")) {
                    return Ok(Some(disk));
                }
            }
        }
        Ok(None)
    };
    let copy_made = async || {
        let made = async {
            loop {
                match ready()? {
                    Some(copy) => return anyhow::Ok(std::fs::metadata(copy)?.ino()),
                    None => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(30), made)
            .await
            .context("the hold made no copy of the disk")?
    };
    for (tag, expected) in [(&changed, &after), (&snapshot, &before)] {
        let name = format!("{tag}-vm");
        let copy = copy_made().await?;
        let run = ["snapshot", "run", "--snapshot", tag, "--name", &name];
        let (_vm, pid) = start(&[&run[..], &["--memory-base", held]].concat(), &name).await?;
        assert_eq!(&common::exec_in_vm(pid, &[sum]).await?, expected, "{tag}");
        assert_eq!(
            disk_inode_of(pid)?,
            copy,
            "{tag} runs on a disk of its own making"
        );
        if tag == &changed {
            common::kill_process(pid).await;
        } else {
            // An overlay and a snapshot of a VM on held memory: what it wrote over the base's pages
            // and over the base's zeros.
            let write = "head -c 30000000 /dev/zero > /dev/shm/zeros \
                && head -c 30000000 /dev/urandom > /dev/shm/fresh \
                && head -c 5000000 /dev/urandom | dd of=/dev/shm/big conv=notrunc bs=1M 2> /dev/null";
            let sums = "sha256sum /dev/shm/big /dev/shm/fresh /dev/shm/zeros";
            let wrote = common::exec_in_vm(pid, &[&format!("{write} && {sums}")]).await?;
            let by_pid = pid.to_string();
            let save = ["snapshot", "create", "--pid", &by_pid, "--tag", &again];
            fcvm(&[&save[..], &["--overlay"]].concat()).await?;
            common::create_snapshot_by_pid(pid, &round).await?;
            common::kill_process(pid).await;
            let name = format!("{again}-vm");
            let run = ["snapshot", "run", "--snapshot", &again, "--name", &name];
            let (_vm, pid) = start(&[&run[..], &["--memory-base", held]].concat(), &name).await?;
            assert_eq!(common::exec_in_vm(pid, &[sums]).await?, wrote);
            common::kill_process(pid).await;
            let run = ["snapshot", "run", "--snapshot", &round, "--name", &clone];
            let (_vm, pid) = start(&run, &clone).await?;
            assert_eq!(common::exec_in_vm(pid, &[sums]).await?, wrote);
            common::kill_process(pid).await;
        }
    }
    // An import with --throwaway puts the overlay on the base's own disk. The copy that the hold has
    // ready lacks the overlay, so the VM does not get it.
    let brought = tempfile::Builder::new()
        .prefix("memory-here-test-")
        .tempdir_in(fcvm::paths::data_dir())?;
    for file in std::fs::read_dir(fcvm::paths::snapshot_dir().join(&changed))? {
        let file = file?;
        std::fs::copy(file.path(), brought.path().join(file.file_name()))?;
    }
    fcvm(&["snapshots", "delete", &changed, "--force"]).await?;
    let copy = copy_made().await?;
    let from = brought.path().to_str().context("a path in UTF-8")?;
    let import = ["snapshot", "import", "--throwaway", "--overlay", from];
    fcvm(&[&import[..], &["--on", &snapshot, "--tag", &changed]].concat()).await?;
    assert!(ready()?.is_some(), "the copy is gone before the VM starts");
    let name = format!("{changed}-thrown");
    let run = ["snapshot", "run", "--snapshot", &changed, "--name", &name];
    let (_vm, pid) = start(&[&run[..], &["--memory-base", held]].concat(), &name).await?;
    assert_ne!(disk_inode_of(pid)?, copy, "a disk without the overlay");
    assert_eq!(common::exec_in_vm(pid, &[sum]).await?, after);
    let read = "echo 3 > /proc/sys/vm/drop_caches && sha256sum < /root/new";
    assert_eq!(common::exec_in_vm(pid, &[read]).await?, on_disk);
    common::kill_process(pid).await;

    let holder = nix::unistd::Pid::from_raw(hold.id().context("the holder")? as i32);
    nix::sys::signal::kill(holder, nix::sys::signal::Signal::SIGTERM)?;
    hold.wait().await?;
    assert_eq!(ready()?, None, "the hold left its copy");
    Ok(())
}

/// A VM of an overlay is saved as an overlay on the same base, without that first overlay, and its list
/// of pages is the base's. The new one has what the first one changed and what the VM changed since, in
/// memory and on the root disk. A snapshot has no other disk that a VM can write, and the one here that
/// a VM can read stays as it is.
#[tokio::test]
async fn test_an_overlay_of_a_vm_of_an_overlay_is_on_the_same_base() -> Result<()> {
    let (baseline, clone, base, first) = common::unique_names("overlay-twice");
    let [second, thrown, late] = ["second", "thrown", "late"].map(|end| format!("{first}-{end}"));
    let _delete = Delete([&base, &first, &second, &thrown, &late]);
    let work = tempfile::Builder::new()
        .prefix("overlay-twice-test-")
        .tempdir_in(fcvm::paths::data_dir())?;
    let (files, brought) = (work.path().join("files"), work.path().join("brought"));
    std::fs::create_dir(&files)?;
    std::fs::write(files.join("note"), "on the extra disk")?;
    let start = async |args: &[&str], name: &str| -> Result<(tokio::process::Child, u32)> {
        let started = common::spawn_fcvm_with_logs(args, name).await?;
        common::poll_health_by_pid(started.1, 180).await?;
        Ok(started)
    };
    // The same in the guest's memory and on its root disk, and then what the extra disk has.
    let everywhere = async |pid: u32, script: &str| -> Result<String> {
        let mut said = String::new();
        for dir in ["/dev/shm", "/root"] {
            said += &common::exec_in_vm(pid, &[&format!("cd {dir} && {script}")]).await?;
        }
        let note = common::exec_in_container(pid, &["cat /data/note"]).await?;
        assert!(note.contains("on the extra disk"), "{note}");
        Ok(said)
    };
    let random = "dd if=/dev/urandom of=big conv=notrunc bs=1M 2> /dev/null";

    let disk = format!("{}:/data:ro", files.display());
    let run = ["podman", "run", "--name", &baseline, "--no-snapshot"];
    let run = [&run[..], &["--disk-dir", &disk, common::TEST_IMAGE]].concat();
    let (_child, pid) = start(&run, &baseline).await?;
    let fill = "head -c 20000000 /dev/urandom > big && cp big was && sync";
    everywhere(pid, fill).await?;
    common::create_snapshot_by_pid(pid, &base).await?;
    common::kill_process(pid).await;

    let run = ["snapshot", "run", "--snapshot", &base, "--name", &clone];
    let (_source, pid) = start(&run, &clone).await?;
    let change = format!(
        "{random} count=4 && dd if=/dev/zero of=big conv=notrunc bs=1M seek=6 count=2 2> /dev/null \
         && head -c 3000000 /dev/urandom > first && sync && sha256sum big first"
    );
    let of_first = everywhere(pid, &change).await?;
    let save = async |pid: u32, tag: &str, more: &[&str]| {
        let pid = pid.to_string();
        let save = [
            "snapshot",
            "create",
            "--pid",
            &pid,
            "--tag",
            tag,
            "--overlay",
        ];
        fcvm(&[&save[..], more].concat()).await
    };
    // A VM that runs on changes its disks during the save, and one that is stopped does not: the
    // save reads them where they are. What it leaves unflushed is whole all the same, as the sums
    // of the VM of `first` say below.
    let copies = |saved: std::process::Output| {
        String::from_utf8_lossy(&saved.stderr).contains("copying disk (VM paused)")
    };
    let saved = save(pid, &first, &["--stop", "--no-sync"]).await?;
    assert!(!copies(saved), "a copy of disks that nobody writes to");

    let (mut hold, held) = hold_image(&base).await?;
    let on_base = async |tag: &str| {
        let name = format!("{tag}-vm");
        let run = ["snapshot", "run", "--snapshot", tag, "--name", &name];
        let on = ["--memory-base", &held, "--prefault-map"];
        start(&[&run[..], &on].concat(), &name).await
    };
    let (_first, pid) = on_base(&first).await?;
    let drop_caches = "sync; echo 3 > /proc/sys/vm/drop_caches";
    common::exec_in_vm(pid, &[drop_caches]).await?;
    assert_eq!(everywhere(pid, "sha256sum big first").await?, of_first);
    // Some of it goes over what the first overlay changed, and some is as it was in the base again.
    let change = format!(
        "{random} seek=3 count=4 && dd if=was of=big conv=notrunc bs=1M count=1 2> /dev/null \
         && head -c 3000000 /dev/urandom > second && sync && sha256sum big first second"
    );
    let of_second = everywhere(pid, &change).await?;
    assert!(copies(save(pid, &second, &[]).await?));
    // Nothing that is made of the VM needs the first overlay.
    fcvm(&["snapshots", "delete", &first, "--force"]).await?;
    let record = listed("prefault_list_by_pid", &[("PID", &pid.to_string())])?;
    let record: Vec<&str> = record.iter().map(String::as_str).collect();
    let said = fcvm(&record).await?;
    let said: serde_json::Value = serde_json::from_slice(&said.stdout)?;
    assert_eq!(said["snapshot"], *base, "{said}");
    let list = fcvm::storage::prefault_list::FILE;
    assert!(fcvm::paths::snapshot_dir().join(&base).join(list).exists());
    save(pid, &late, &["--stop"]).await?;
    fcvm(&["snapshots", "delete", &late, "--force"]).await?;

    let (_second, pid) = on_base(&second).await?;
    common::exec_in_vm(pid, &[drop_caches]).await?;
    let sums = "sha256sum big first second";
    assert_eq!(everywhere(pid, sums).await?, of_second);

    // What cannot be saved is refused before the VM is touched, so --stop leaves it running.
    let refused = async |says: &str| -> Result<()> {
        let refused = format!("{:#}", save(pid, &late, &["--stop"]).await.unwrap_err());
        assert!(refused.contains(says), "{says}: {refused}");
        assert_eq!(everywhere(pid, sums).await?, of_second);
        Ok(())
    };
    let no_list = async |says: &str| {
        let list = fcvm(&["snapshot", "prefault-list", "--pid", &pid.to_string()]).await;
        let refused = format!("{:#}", list.unwrap_err());
        assert!(refused.contains(says), "{says}: {refused}");
    };
    // The base's disks are another overlay's now.
    std::fs::create_dir(&brought)?;
    for file in std::fs::read_dir(fcvm::paths::snapshot_dir().join(&second))? {
        let file = file?;
        std::fs::copy(file.path(), brought.join(file.file_name()))?;
    }
    let from = brought.to_str().context("a path in UTF-8")?;
    let import = ["snapshot", "import", "--throwaway", "--overlay", from];
    fcvm(&[&import[..], &["--on", &base, "--tag", &thrown]].concat()).await?;
    refused("does not have its disk disk any more").await?;
    // Another process than the one that was given the held memory, as after a reboot.
    let states = fcvm::state::StateManager::new(fcvm::paths::state_dir());
    let runtime = states.load_state_by_pid(pid).await?.vm_runtime_dir();
    let map = runtime.join(fcvm::storage::prefault_list::map_file(vmm_of(pid)?));
    let aside = map.with_extension("aside");
    std::fs::rename(&map, &aside)?;
    refused("does not run on held memory").await?;
    no_list("does not run on held memory").await;
    std::fs::rename(&aside, &map)?;
    // The base as another import of it leaves it, and then none.
    let config = fcvm::paths::snapshot_dir().join(&base).join("config.json");
    let mut again: serde_json::Value = serde_json::from_slice(&std::fs::read(&config)?)?;
    again["generation_id"] = uuid::Uuid::new_v4().to_string().into();
    std::fs::write(&config, serde_json::to_vec(&again)?)?;
    refused("was deleted or made again").await?;
    no_list("was deleted or made again").await;
    fcvm(&["snapshots", "delete", &base, "--force"]).await?;
    refused("was deleted or made again").await?;
    no_list("was deleted or made again").await;

    common::kill_process(pid).await;
    common::kill_process(hold.id().context("the holder")?).await;
    hold.wait().await?;
    Ok(())
}

/// An overlay whose memory is written in two parts, the first while the VM runs, is the whole VM: one
/// that Firecracker restored from a file, and then one that runs on held memory. What the VM has is the
/// second part's where both have a page. A first part that cannot be used is refused before the VM is
/// touched, so `--stop` leaves it running.
#[tokio::test]
async fn test_an_overlay_begun_while_the_vm_runs_is_the_whole_vm() -> Result<()> {
    let (baseline, clone, base, first) = common::unique_names("overlay-ahead");
    let [second, refused] = ["second", "refused"].map(|end| format!("{first}-{end}"));
    let _delete = Delete([&base, &first, &second, &refused]);
    let work = tempfile::Builder::new()
        .prefix("overlay-ahead-test-")
        .tempdir_in(fcvm::paths::data_dir())?;
    let start = async |args: &[&str], name: &str| -> Result<(tokio::process::Child, u32)> {
        let started = common::spawn_fcvm_with_logs(args, name).await?;
        common::poll_health_by_pid(started.1, 180).await?;
        Ok(started)
    };
    let in_memory = async |pid: u32, script: &str| {
        common::exec_in_vm(pid, &[&format!("cd /dev/shm && {script}")]).await
    };
    let ahead = async |pid: u32, dir: &Path| {
        let (pid, dir) = (pid.to_string(), dir.to_str().context("a path in UTF-8")?);
        fcvm(&["snapshot", "overlay-ahead", "--pid", &pid, "--dir", dir]).await
    };
    let save = async |pid: u32, tag: &str, dir: &Path| {
        let (pid, dir) = (pid.to_string(), dir.to_str().context("a path in UTF-8")?);
        let save = ["snapshot", "create", "--pid", &pid, "--tag", tag];
        let overlay = ["--overlay", "--ahead", dir, "--stop", "--no-sync"];
        fcvm(&[&save[..], &overlay].concat()).await
    };
    // The bytes of the pages in a part of the saved memory.
    let part = |tag: &str, name: &str| -> Result<u64> {
        let dir = fcvm::paths::snapshot_dir().join(tag);
        let part = fcvm::storage::overlay::Overlay::open(&dir, name)?;
        Ok(part.changed().data)
    };

    let run = ["podman", "run", "--name", &baseline, "--no-snapshot"];
    let run = [&run[..], &[common::TEST_IMAGE]].concat();
    let (_child, pid) = start(&run, &baseline).await?;
    in_memory(pid, "head -c 40000000 /dev/urandom > big && cp big was").await?;
    common::create_snapshot_by_pid(pid, &base).await?;
    common::kill_process(pid).await;

    let run = ["snapshot", "run", "--snapshot", &base, "--name", &clone];
    let (_source, pid) = start(&run, &clone).await?;
    let random = "dd if=/dev/urandom of=big conv=notrunc bs=1M 2> /dev/null";
    in_memory(pid, &format!("{random} count=24")).await?;
    let dir = work.path().join("first");
    ahead(pid, &dir).await?;
    // Over the first part, back to what the base has, to zeros, and where the base's were.
    let change = format!(
        "{random} count=2 && dd if=was of=big conv=notrunc bs=1M skip=4 seek=4 count=2 2> /dev/null \
         && dd if=/dev/zero of=big conv=notrunc bs=1M seek=8 count=2 2> /dev/null \
         && {random} seek=30 count=2 && sha256sum big was"
    );
    let sums = in_memory(pid, &change).await?;

    let damaged = work.path().join("damaged");
    std::fs::create_dir(&damaged)?;
    for file in std::fs::read_dir(&dir)? {
        let file = file?;
        std::fs::copy(file.path(), damaged.join(file.file_name()))?;
    }
    let pack = damaged.join("memory-ahead.runs");
    let mut bytes = std::fs::read(&pack)?;
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    std::fs::write(&pack, bytes)?;
    for bad in [&damaged, &work.path().join("none")] {
        let error = save(pid, &refused, bad).await.unwrap_err();
        assert!(format!("{error:#}").contains("--ahead"), "{error:#}");
        assert_eq!(in_memory(pid, "sha256sum big was").await?, sums);
    }

    save(pid, &first, &dir).await?;
    // The snapshot has the first part itself.
    std::fs::remove_dir_all(&dir)?;
    let (ahead_has, since) = (part(&first, "memory-ahead")?, part(&first, "memory-since")?);
    println!("the first part has {ahead_has} bytes and the second {since}");
    assert!(ahead_has >= 24 << 20, "{ahead_has}");
    assert!(
        since < ahead_has,
        "the second part has {since} of {ahead_has}"
    );

    let (mut hold, held) = hold_image(&base).await?;
    let on_base = async |tag: &str| {
        let name = format!("{tag}-vm");
        let run = ["snapshot", "run", "--snapshot", tag, "--name", &name];
        let on = ["--memory-base", &held, "--prefault-map"];
        start(&[&run[..], &on].concat(), &name).await
    };
    let (_first, pid) = on_base(&first).await?;
    assert_eq!(in_memory(pid, "sha256sum big was").await?, sums);

    let dir = work.path().join("second");
    ahead(pid, &dir).await?;
    let change = format!("{random} seek=1 count=4 && sha256sum big was");
    let sums = in_memory(pid, &change).await?;
    save(pid, &second, &dir).await?;
    // Nothing that is made of the VM needs the overlay that it ran from.
    fcvm(&["snapshots", "delete", &first, "--force"]).await?;
    let (_second, pid) = on_base(&second).await?;
    assert_eq!(in_memory(pid, "sha256sum big was").await?, sums);

    common::kill_process(pid).await;
    common::kill_process(hold.id().context("the holder")?).await;
    hold.wait().await?;
    Ok(())
}

/// A VM on held memory gives memory back to the host, pages of the held memory and pages of its own. The
/// guest keeps its data, and what it gets for new memory is its own.
#[tokio::test]
async fn test_a_vm_on_held_memory_gives_memory_back() -> Result<()> {
    let (baseline, clone, snapshot, _) = common::unique_names("memory-balloon");
    let _delete = Delete([&snapshot]);
    let run = ["podman", "run", "--name", &baseline, "--no-snapshot"];
    let run = [
        &run[..],
        &["--mem", "2048", "--balloon", "0", common::TEST_IMAGE],
    ]
    .concat();
    let (_child, pid) = common::spawn_fcvm_with_logs(&run, &baseline).await?;
    common::poll_health_by_pid(pid, 180).await?;
    // The freed file leaves pages with data that the guest does not use: the balloon gets those.
    let fill = "head -c 100000000 /dev/urandom > /dev/shm/big && \
                head -c 400000000 /dev/urandom > /dev/shm/freed && rm /dev/shm/freed && \
                sha256sum < /dev/shm/big";
    let sum = common::exec_in_vm(pid, &[fill]).await?;
    common::create_snapshot_by_pid(pid, &snapshot).await?;
    common::kill_process(pid).await;

    let (mut hold, held) = hold_image(&snapshot).await?;
    let blocks = || -> Result<u64> { Ok(std::fs::metadata(&held)?.blocks()) };
    let before = blocks()?;
    let on_base = ["snapshot", "run", "--snapshot", &snapshot, "--name", &clone];
    let on_base = [&on_base[..], &["--memory-base", &held]].concat();
    let (_vm, pid) = common::spawn_fcvm_with_logs(&on_base, &clone).await?;
    common::poll_health_by_pid(pid, 180).await?;
    // The balloon is empty here. This VM's list is for the next one.
    let use_more = "head -c 200000000 /dev/zero > /dev/shm/fresh && sha256sum < /dev/shm/fresh";
    let zeros = common::exec_in_vm(pid, &[use_more]).await?;
    let free = "awk '/^MemFree/ {print $2}' /proc/meminfo";
    let free_kib =
        async |pid| -> Result<u64> { Ok(common::exec_in_vm(pid, &[free]).await?.trim().parse()?) };
    let without = free_kib(pid).await?;
    fcvm(&["snapshot", "prefault-list", "--pid", &pid.to_string()]).await?;
    common::kill_process(pid).await;

    let (_vm, pid) = common::spawn_fcvm_with_logs(&on_base, &clone).await?;
    common::poll_health_by_pid(pid, 180).await?;
    let balloon = fcvm::firecracker::api::BalloonUpdate { amount_mib: 1024 };
    let firecracker = common::firecracker_client_by_pid(pid).await?;
    firecracker.patch_balloon(balloon).await?;
    let asked = Instant::now();
    loop {
        // It has not written the 200 MB that the first one had when it was asked.
        let now = free_kib(pid).await?;
        if now + (600 << 10) < without {
            break;
        }
        assert!(
            asked.elapsed() < Duration::from_secs(60),
            "the balloon took nothing: {now} KiB are free, and {without} without it"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let big = "sha256sum < /dev/shm/big";
    assert_eq!(common::exec_in_vm(pid, &[big]).await?, sum);
    assert_eq!(common::exec_in_vm(pid, &[use_more]).await?, zeros);
    let grew = "the VMs added pages to the held memory";
    assert_eq!(blocks()?, before, "{grew}");
    common::kill_process(pid).await;
    common::kill_process(hold.id().context("the holder")?).await;
    hold.wait().await?;
    Ok(())
}
