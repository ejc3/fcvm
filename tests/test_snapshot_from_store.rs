//! A VM of a snapshot that is not on this host (`snapshot pack`, `snapshot run --from`), with
//! this test as the store.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{ensure, Context, Result};

/// Answers range requests for the files in `dir`.
struct Store {
    dir: PathBuf,
    /// Where the data has a chunk that no VM reads before it is told to ([`unread_chunk`]).
    unread: u64,
    /// Whether every answer about the data has wrong bytes, or only the one about `unread`.
    wrong: AtomicBool,
    unread_wrong: AtomicBool,
    /// Whether the answer about `unread` waits.
    hold_unread: AtomicBool,
}

/// Where the data of the pack in `dir` has a chunk with nothing but bytes of the test's own
/// file, `/var/big`, which are digits and ends of lines. A VM needs any other chunk of its disk
/// at a moment of its own: the last one has the bitmaps of ext4's last block groups, and a
/// guest that looked there for a free block during its restore waited for the bytes that this
/// test held until the VM was healthy.
fn unread_chunk(dir: &Path) -> Result<u64> {
    let manifest = std::fs::read(dir.join("manifest"))?;
    let len = manifest.get(8..16).context("no length")?.try_into()?;
    let header = manifest.get(16..16 + u64::from_le_bytes(len) as usize);
    let header: serde_json::Value = serde_json::from_slice(header.context("cut short")?)?;
    let data = std::fs::File::open(dir.join("data"))?;
    for chunk in header["chunks"].as_array().context("no chunks")? {
        if chunk["disk"].is_null() {
            continue;
        }
        let at = chunk["at"].as_u64().context("no offset")?;
        let mut bytes = vec![0; chunk["len"].as_u64().context("no length")? as usize];
        data.read_exact_at(&mut bytes, at)?;
        let of_the_file = |byte: &u8| byte.is_ascii_digit() || *byte == b'\n';
        if bytes.len() >= 4 << 20 && bytes.iter().all(of_the_file) {
            return Ok(at);
        }
    }
    anyhow::bail!("no chunk of a disk has bytes of /var/big alone")
}

impl Store {
    /// The port. It serves until the test's process ends.
    fn start(self: &Arc<Self>) -> Result<u16> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let store = self.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let store = store.clone();
                std::thread::spawn(move || store.serve(stream));
            }
        });
        Ok(port)
    }

    fn serve(&self, mut stream: TcpStream) -> Result<()> {
        let mut requests = BufReader::new(stream.try_clone()?);
        loop {
            let (mut target, mut range) = (String::new(), None);
            loop {
                let mut line = String::new();
                if requests.read_line(&mut line)? == 0 {
                    return Ok(());
                }
                if let Some(rest) = line.strip_prefix("GET /") {
                    target = rest
                        .split(['?', ' '])
                        .next()
                        .context("no path")?
                        .to_string();
                } else if let Some(rest) = line.strip_prefix("Range: bytes=") {
                    let (first, last) = rest.trim().split_once('-').context("no range")?;
                    range = Some((first.parse::<u64>()?, last.parse::<u64>()?));
                } else if line == "\r\n" {
                    break;
                }
            }
            let file = std::fs::File::open(self.dir.join(&target))?;
            let status = if range.is_some() { "206" } else { "200" };
            let (first, last) = range.unwrap_or((0, file.metadata()?.len() - 1));
            let is_unread = target == "data" && first == self.unread;
            while is_unread && self.hold_unread.load(SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            let mut body = vec![0; (last + 1 - first) as usize];
            file.read_exact_at(&mut body, first)?;
            let wrong = self.wrong.load(SeqCst) || is_unread && self.unread_wrong.load(SeqCst);
            if target == "data" && wrong {
                body[0] ^= 1;
            }
            let length = body.len();
            write!(
                stream,
                "HTTP/1.1 {status} x\r\nContent-Length: {length}\r\n\r\n"
            )?;
            stream.write_all(&body)?;
        }
    }
}

async fn fcvm(args: &[&str]) -> Result<std::process::Output> {
    let mut command = tokio::process::Command::new(common::find_fcvm_binary()?);
    command.args(args);
    common::set_test_pdeathsig(&mut command);
    Ok(command.output().await?)
}

fn text(path: &Path) -> &str {
    path.to_str().expect("a path in UTF-8")
}

/// The VM has the bytes it had when the snapshot was taken, no matter that nothing of the
/// snapshot was on this host. When the store sends other bytes than the manifest says, the VM
/// is ended and the reason given, also when only a part of a disk is missing. None of them
/// leaves the snapshot behind, and what a killed one leaves is in nobody's way.
#[tokio::test]
async fn test_a_vm_starts_from_a_store() -> Result<()> {
    let (baseline, clone, snapshot, _) = common::unique_names("from-store");
    let work = tempfile::Builder::new()
        .prefix("from-store-test-")
        .tempdir_in(fcvm::paths::data_dir())?;
    let args = ["podman", "run", "--name", &baseline, "--no-snapshot"];
    let args = [&args[..], &[common::TEST_IMAGE]].concat();
    let (_child, pid) = common::spawn_fcvm_with_logs(&args, &baseline).await?;
    common::poll_health_by_pid(pid, 180).await?;
    // On the disk too: `sync` puts it there, and dropping the cache makes the VM read it again.
    let fill = "seq 20000000 | head -c 100000000 > /dev/shm/big && cp /dev/shm/big /var/big && \
                sync && echo 1 > /proc/sys/vm/drop_caches && sha256sum < /dev/shm/big";
    let sums = "sha256sum < /dev/shm/big && sha256sum < /var/big";
    let before = common::exec_in_vm(pid, &[fill]).await?;
    common::create_snapshot_by_pid(pid, &snapshot).await?;
    common::kill_process(pid).await;

    let packed = work.path().join("packed");
    let out = fcvm(&["snapshot", "pack", &snapshot, "--out", text(&packed)]).await?;
    let said = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success(), "snapshot pack: {said}");
    common::delete_snapshot(&snapshot).await?;

    let store = Arc::new(Store {
        unread: unread_chunk(&packed)?,
        dir: packed,
        wrong: AtomicBool::new(true),
        unread_wrong: AtomicBool::new(false),
        hold_unread: AtomicBool::new(false),
    });
    let port = store.start()?;
    let urls = work.path().join("urls.json");
    let url = |name| format!("http://127.0.0.1:{port}/{name}?signature=secret");
    let list = serde_json::json!({ "manifest": url("manifest"), "data": url("data") });
    std::fs::write(&urls, list.to_string())?;
    let run = ["snapshot", "run", "--from", text(&urls), "--name", &clone];

    let out = tokio::time::timeout(Duration::from_secs(120), fcvm(&run))
        .await
        .context("snapshot run went on with wrong bytes")??;
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{said}");
    assert!(said.contains("another SHA-256"), "{said}");
    assert!(!said.contains("signature="), "the URL was shown: {said}");

    // Only one chunk of the disk, once the VM runs.
    store.wrong.store(false, SeqCst);
    store.unread_wrong.store(true, SeqCst);
    store.hold_unread.store(true, SeqCst);
    let log = work.path().join("late.log");
    let mut command = tokio::process::Command::new(common::find_fcvm_binary()?);
    command.args(run).stderr(std::fs::File::create(&log)?);
    common::set_test_pdeathsig(&mut command);
    let mut late = command.spawn()?;
    let pid = late.id().context("it ended")?;
    if let Err(error) = common::poll_health_by_pid(pid, 180).await {
        anyhow::bail!("{error:#}: {}", std::fs::read_to_string(&log)?);
    }
    // A VM may read all of ext4's own blocks whenever it likes, and not wait for what is held.
    let metadata = ["echo 1 > /proc/sys/vm/drop_caches && /usr/sbin/dumpe2fs /dev/vda > /dev/null"];
    let read = common::exec_in_vm(pid, &metadata);
    let read = tokio::time::timeout(Duration::from_secs(30), read).await;
    read.context("the VM waits for the chunk that is held")??;
    store.hold_unread.store(false, SeqCst);
    let status = tokio::time::timeout(Duration::from_secs(120), late.wait())
        .await
        .context("the VM went on without a part of its disk")??;
    let said = std::fs::read_to_string(&log)?;
    assert!(!status.success(), "{said}");
    assert!(said.contains("another SHA-256"), "{said}");
    store.unread_wrong.store(false, SeqCst);

    // Killed while it fetches: the next one has the same snapshot to install.
    store.hold_unread.store(true, SeqCst);
    let (mut child, pid) = common::spawn_fcvm_with_logs(&run, &clone).await?;
    common::poll_health_by_pid(pid, 180).await?;
    child.kill().await?;
    store.hold_unread.store(false, SeqCst);

    // A hold is for several VMs, so it says where the memory is once each can have the disk.
    store.hold_unread.store(true, SeqCst);
    let mut command = tokio::process::Command::new(common::find_fcvm_binary()?);
    command.args(["snapshot", "hold", "--from", text(&urls)]);
    command.stdout(std::process::Stdio::piped());
    common::set_test_pdeathsig(&mut command);
    let mut hold = command.spawn()?;
    let said = hold.stdout.take().context("no stdout")?;
    let mut said = tokio::io::AsyncBufReadExt::lines(tokio::io::BufReader::new(said));
    let early = tokio::time::timeout(Duration::from_secs(3), said.next_line()).await;
    assert!(early.is_err(), "a hold without its disk said {early:?}");
    store.hold_unread.store(false, SeqCst);
    let line = tokio::time::timeout(Duration::from_secs(120), said.next_line())
        .await
        .context("the hold did not say where the memory is")??
        .context("the hold ended")?;
    let line: serde_json::Value = serde_json::from_str(&line)?;
    let memory = line["memory_base"].as_str().context("no memory_base")?;
    for nth in ["a", "b"] {
        let name = format!("{clone}-{nth}");
        let run = [
            "snapshot",
            "run",
            "--snapshot",
            &snapshot,
            "--memory-base",
            memory,
        ];
        let run = [&run[..], &["--name", &name]].concat();
        let (_child, pid) = common::spawn_fcvm_with_logs(&run, &name).await?;
        common::poll_health_by_pid(pid, 180).await?;
        let after = common::exec_in_vm(pid, &[sums]).await?;
        assert_eq!(after.lines().collect::<Vec<_>>(), [before.trim(); 2]);
        common::kill_process(pid).await;
    }
    common::kill_process(hold.id().context("the hold ended")?).await;
    hold.wait().await?;

    let (_child, pid) = common::spawn_fcvm_with_logs(&run, &clone).await?;
    common::poll_health_by_pid(pid, 180).await?;
    let after = common::exec_in_vm(pid, &[sums]).await?;
    let sum = before.trim();
    assert_eq!(after.lines().collect::<Vec<_>>(), [sum, sum]);
    common::kill_process(pid).await;
    let left = fcvm(&["snapshots", "ls"]).await?;
    let left = String::from_utf8_lossy(&left.stdout).into_owned();
    assert!(!left.contains(&snapshot), "the snapshot was left: {left}");
    let fetches = std::fs::read_dir(fcvm::paths::data_dir())?
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("fetch-"))
        .filter_map(|entry| {
            std::fs::read_to_string(entry.path().join("archive/manifest.json")).ok()
        })
        .filter(|manifest| manifest.contains(&snapshot))
        .count();
    assert_eq!(fetches, 0, "a fetch's directory was left");
    Ok(())
}
