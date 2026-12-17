//! A VM that runs while its memory arrives over a socket (`snapshot import --memory-arrives`,
//! `snapshot run --memory-from`), from this test as the sender.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::FileExt;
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
    command.args(args);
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

/// Import the archive that is unpacked in `unpacked` without its memory image.
async fn import(unpacked: &Path, work: &Path, runs: &[(u64, u64)], image_len: u64) -> Result<()> {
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
    let words = [image_len].into_iter();
    let words = words.chain(runs.iter().flat_map(|(at, len)| [*at, *len]));
    let list: Vec<u8> = b"FCVMRUN1"
        .iter()
        .copied()
        .chain(words.flat_map(u64::to_le_bytes))
        .collect();
    std::fs::write(dir.join("snapshot/memory.runs"), list)?;
    fcvm(&[
        "snapshot",
        "import",
        "--memory-arrives",
        "--input-dir",
        dir.to_str().context("a path in UTF-8")?,
    ])
    .await?;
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
    let archive = work.join("archive");
    let unpacked = work.join("unpacked");
    std::fs::create_dir(&unpacked)?;

    let (_child, pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline,
            "--no-snapshot",
            common::TEST_IMAGE,
        ],
        &baseline,
    )
    .await?;
    common::poll_health_by_pid(pid, 180).await?;
    // Half of the files go again, so data and free pages alternate.
    let fill = "mkdir -p /dev/shm/sums && cd /dev/shm/sums && head -c 100000000 /dev/urandom > big && \
                split -b 9000 big part. && find . -name 'part.*a' -delete && \
                sha256sum * | sha256sum";
    let sums = "cd /dev/shm/sums && sha256sum * | sha256sum";
    let before = common::exec_in_vm(pid, &[fill]).await?;
    common::create_snapshot_by_pid(pid, &snapshot).await?;
    common::kill_process(pid).await;
    let archive_name = archive.to_str().context("a path in UTF-8")?;
    fcvm(&["snapshot", "export", &snapshot, "--output", archive_name]).await?;
    common::delete_snapshot(&snapshot).await?;
    let untar = tokio::process::Command::new("tar")
        .arg("-xSf")
        .arg(&archive)
        .arg("-C")
        .arg(&unpacked)
        .status()
        .await?;
    ensure!(untar.success(), "unpacking the archive");
    let image: PathBuf = work.join("memory");
    std::fs::rename(unpacked.join("snapshot/memory.bin"), &image)?;
    let file = std::fs::File::open(&image)?;
    let image_len = file.metadata()?.len();
    let mut runs = Vec::new();
    fcvm::uffd::for_each_data_run(&file, image_len, |start, end| {
        runs.push((start, end - start))
    })?;

    let socket = work.join("sender.sock");
    let run = [
        "snapshot",
        "run",
        "--snapshot",
        &snapshot,
        "--name",
        &clone,
        "--memory-from",
        socket.to_str().context("a path in UTF-8")?,
    ];
    let sender = |end| {
        let (socket, image, runs) = (socket.clone(), image.clone(), runs.clone());
        tokio::task::spawn_blocking(move || send(&socket, &image, &runs, end))
    };

    for (end, why) in [
        (End::Start, "MiB missing"),
        (End::Middle, "a data connection closed inside a frame"),
        (End::Last, "a data connection closed inside a frame"),
        (End::WrongChecksum, "a part has another SHA-256"),
    ] {
        import(&unpacked, work, &runs, image_len).await?;
        let sent = sender(end);
        let mut command = tokio::process::Command::new(common::find_fcvm_binary()?);
        command.args(run);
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

    import(&unpacked, work, &runs, image_len).await?;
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
    common::kill_process(pid).await;
    assert_eq!(after, before, "the guest's memory is not what it was");
    fcvm(&["snapshots", "delete", &snapshot, "--force"]).await?;
    Ok(())
}

/// Bytes of the disk that one word of its table stands for.
const PIECE: u64 = 4 << 20;

/// How the pieces that a VM waits for are answered.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Pieces {
    Come,
    /// They never come, and nothing says so.
    Stay,
    /// The table says that they failed.
    Fail,
}

/// Fill `disk` from `image` in a scattered order, those the VM waits for first, until all is
/// there or `over`. How many the VM waited for.
fn fill(
    image: &std::fs::File,
    disk: &std::fs::File,
    table: &std::fs::File,
    answer: &std::sync::Mutex<Pieces>,
    over: &std::sync::atomic::AtomicBool,
) -> Result<usize> {
    let count = image.metadata()?.len().div_ceil(PIECE);
    let state = |piece: u64| -> Result<u32> {
        let mut word = [0; 4];
        table.read_exact_at(&mut word, 4 + piece * 4)?;
        Ok(u32::from_ne_bytes(word))
    };
    // 7,919 is a prime, so the steps reach every piece.
    let mut rest: Vec<u64> = (0..count).map(|at| at * 7919 % count).collect();
    rest.retain(|piece| state(*piece).is_ok_and(|state| state != 1));
    let mut waited = 0;
    let mut round = 0;
    while !rest.is_empty() && !over.load(std::sync::atomic::Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(2));
        round += 1;
        let mut wanted = None;
        for (at, piece) in rest.iter().enumerate() {
            if state(*piece)? == 3 {
                wanted = Some(at);
                break;
            }
        }
        let answer = *answer.lock().unwrap();
        waited += usize::from(wanted.is_some());
        let at = match (wanted, answer) {
            (Some(at), Pieces::Come | Pieces::Fail) => at,
            // Slowly, so that the guest reads ahead of them.
            (None, Pieces::Come) if round % 25 == 0 => 0,
            _ => continue,
        };
        let piece = rest.swap_remove(at);
        if answer == Pieces::Fail {
            table.write_all_at(&2u32.to_ne_bytes(), 4 + piece * 4)?;
            continue;
        }
        let mut bytes = vec![0; PIECE.min(image.metadata()?.len() - piece * PIECE) as usize];
        image.read_exact_at(&mut bytes, piece * PIECE)?;
        disk.write_all_at(&bytes, piece * PIECE)?;
        table.write_all_at(&1u32.to_ne_bytes(), 4 + piece * 4)?;
    }
    Ok(waited)
}

/// Ends [`fill`] when the test ends, also when it fails: the runtime waits for that thread.
struct Over(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for Over {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// The guest reads its disk before the disk is there: it gets the bytes that were on it, or an
/// I/O error when they do not come. It never gets the zeros that the file still holds.
#[tokio::test]
async fn test_a_vm_waits_for_the_pieces_of_its_disk() -> Result<()> {
    let (baseline, clone, snapshot, _) = common::unique_names("disk-arrives");
    let work = tempfile::Builder::new()
        .prefix("disk-arrives-test-")
        .tempdir_in(fcvm::paths::data_dir())?;
    let work = work.path();
    let (archive, unpacked) = (work.join("archive"), work.join("unpacked"));
    std::fs::create_dir(&unpacked)?;
    let (_child, pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline,
            "--no-snapshot",
            common::TEST_IMAGE,
        ],
        &baseline,
    )
    .await?;
    common::poll_health_by_pid(pid, 180).await?;
    let fill_disk = "mkdir -p /root/sums && cd /root/sums && head -c 300000000 /dev/urandom > big \
                     && split -b 90000 big part. && sync && sha256sum < big && \
                     echo 3 > /proc/sys/vm/drop_caches";
    let before = common::exec_in_vm(pid, &[fill_disk]).await?;
    common::create_snapshot_by_pid(pid, &snapshot).await?;
    common::kill_process(pid).await;
    let archive_name = archive.to_str().context("a path in UTF-8")?;
    fcvm(&["snapshot", "export", &snapshot, "--output", archive_name]).await?;
    common::delete_snapshot(&snapshot).await?;
    let untar = tokio::process::Command::new("tar")
        .args(["-xSf", archive_name, "-C"])
        .arg(&unpacked)
        .status()
        .await?;
    ensure!(untar.success(), "unpacking the archive");

    for pieces in [Pieces::Come, Pieces::Fail, Pieces::Stay] {
        let dir = work.join("import");
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        let copied = tokio::process::Command::new("cp")
            .args(["-a", "--reflink=auto"])
            .args([&unpacked, &dir])
            .status()
            .await?;
        ensure!(copied.success(), "copying the unpacked archive");
        let image = std::fs::File::open(unpacked.join("snapshot/disk/disk.raw"))?;
        let len = image.metadata()?.len();
        let path = dir.join("snapshot/disk/disk.raw");
        std::fs::remove_file(&path)?;
        let disk = std::fs::File::create_new(&path)?;
        disk.set_len(len)?;
        // A piece without data is there from the start.
        let mut words = vec![1u32; 1 + len.div_ceil(PIECE) as usize];
        words[0] = PIECE as u32;
        fcvm::uffd::for_each_data_run(&image, len, |start, end| {
            words[1 + (start / PIECE) as usize..=1 + ((end - 1) / PIECE) as usize].fill(0);
        })?;
        let table = dir.join("snapshot/disk/disk.raw.arriving");
        let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_ne_bytes()).collect();
        std::fs::write(&table, bytes)?;
        let table = std::fs::File::options()
            .read(true)
            .write(true)
            .open(&table)?;
        let dir = dir.to_str().context("a path in UTF-8")?;
        fcvm(&["snapshot", "import", "--input-dir", dir]).await?;

        let answer = std::sync::Arc::new(std::sync::Mutex::new(Pieces::Come));
        let over = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ends = Over(over.clone());
        let filler = {
            let (answer, over) = (answer.clone(), over.clone());
            tokio::task::spawn_blocking(move || fill(&image, &disk, &table, &answer, &over))
        };
        let (_child, pid) = common::spawn_fcvm_with_logs(
            &["snapshot", "run", "--snapshot", &snapshot, "--name", &clone],
            &clone,
        )
        .await?;
        common::poll_health_by_pid(pid, 180).await?;
        // What the read below runs is in the guest's memory from here on.
        let warm = "sha256sum /etc/hostname 2>&1 | grep -c . && ls /root/sums | wc -l; true";
        common::exec_in_vm(pid, &[warm]).await?;
        *answer.lock().unwrap() = pieces;
        let read = "cat /root/sums/big 2> /dev/shm/err | sha256sum; \
                    grep -c 'Input/output error' /dev/shm/err; true";
        let read = tokio::time::timeout(
            Duration::from_secs(115),
            common::exec_in_vm(pid, &[read]),
        )
        .await
        .with_context(|| format!("{pieces:?}: the guest's read did not end"))??;
        drop(ends);
        println!("{pieces:?}: {read:?}");
        let waited = filler.await??;
        common::kill_process(pid).await;
        let mut lines = read.split_whitespace();
        let sum = lines.next().context("no checksum")?;
        let errors: u32 = lines.last().context("no count")?.parse()?;
        assert!(
            waited > 0,
            "{pieces:?}: the guest never waited for its disk"
        );
        let whole = before.split_whitespace().next() == Some(sum);
        assert_eq!(whole, pieces == Pieces::Come, "{pieces:?}: {read}");
        assert_eq!(errors == 0, pieces == Pieces::Come, "{pieces:?}: {read}");
        fcvm(&["snapshots", "delete", &snapshot, "--force"]).await?;
    }
    Ok(())
}
