//! A VM on a disk that is still arriving: a piece that has not come holds up only the queue
//! whose request needs it.

#![cfg(feature = "integration-slow")]

mod common;

use anyhow::{ensure, Context, Result};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::time::{Duration, Instant};

use fcvm::storage::arrival::{table_of, PRESENT};

/// Bytes of the disk that one word of its table stands for.
const PIECE: usize = 4 << 20;
/// The state that Firecracker gives a piece that a request waits for.
const WANTED: u32 = 3;
/// The one byte that /root/missing consists of. No other piece of the disk is full of it.
const MISSING_BYTE: u8 = 0xa5;

/// A disk that arrived but for the pieces inside /root/missing, so that nothing in the guest but
/// a read of that file waits for one.
struct Arriving {
    disk: File,
    table: File,
    held: Vec<u64>,
}

impl Arriving {
    /// Take the pieces out of the disk at `path` and write its table.
    fn new(path: &Path) -> Result<Self> {
        let disk = File::options().read(true).write(true).open(path)?;
        let len = disk.metadata()?.len();
        let mut words = vec![PRESENT; 1 + len.div_ceil(PIECE as u64) as usize];
        words[0] = PIECE as u32;
        let mut held = Vec::new();
        let mut bytes = vec![0; PIECE];
        for piece in 0..len / PIECE as u64 {
            disk.read_exact_at(&mut bytes, piece * PIECE as u64)?;
            if bytes.iter().all(|byte| *byte == MISSING_BYTE) {
                disk.write_all_at(&vec![0; PIECE], piece * PIECE as u64)?;
                words[1 + piece as usize] = 0;
                held.push(piece);
            }
        }
        ensure!(!held.is_empty(), "no piece of the disk is inside the file");
        let table = table_of(path);
        let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_ne_bytes()).collect();
        std::fs::write(&table, bytes)?;
        let table = File::options().read(true).write(true).open(&table)?;
        Ok(Self { disk, table, held })
    }

    /// Whether a request waits for one of the pieces.
    fn is_wanted(&self) -> Result<bool> {
        for piece in &self.held {
            let mut word = [0; 4];
            self.table.read_exact_at(&mut word, 4 + piece * 4)?;
            if u32::from_ne_bytes(word) == WANTED {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The pieces come.
    fn arrive(&self) -> Result<()> {
        for piece in &self.held {
            self.disk
                .write_all_at(&vec![MISSING_BYTE; PIECE], piece * PIECE as u64)?;
            self.table
                .write_all_at(&PRESENT.to_ne_bytes(), 4 + piece * 4)?;
        }
        Ok(())
    }
}

/// Run fcvm to its end.
async fn fcvm(args: &[&str]) -> Result<()> {
    let ended = tokio::process::Command::new(common::find_fcvm_binary()?)
        .args(args)
        .status()
        .await?;
    ensure!(ended.success(), "fcvm {args:?} ended with {ended}");
    Ok(())
}

/// The command that reads the start of `file` from the disk on `cpu`, and so through its queue.
fn read_on(cpu: u32, file: &str) -> String {
    format!("taskset -c {cpu} dd if={file} of=/dev/null bs=1M count=20 iflag=direct status=none")
}

#[test]
fn a_failed_read_fails_its_command() -> Result<()> {
    let read = |file: &str| {
        std::process::Command::new("sh")
            .args(["-c", &read_on(0, file)])
            .status()
    };
    let dir = tempfile::tempdir()?;
    assert!(!read(dir.path().to_str().context("a path in UTF-8")?)?.success());
    Ok(())
}

/// A piece that has not come stops the queue that asked for it. With one queue that is the whole
/// drive. The VM still answers, because the queue has a thread of its own (`DriveQueue::Workers`)
/// and vsock is on Firecracker's main thread.
#[tokio::test]
async fn test_a_missing_piece_stops_only_its_own_queue() -> Result<()> {
    let mut found = Vec::new();
    for queues in ["1", "4"] {
        let (baseline, clone, snapshot, _) = common::unique_names("queue-stall");
        let work = tempfile::Builder::new()
            .prefix("queue-stall-test-")
            .tempdir_in(fcvm::paths::data_dir())?;
        let work = work.path();
        let (archive, dir) = (work.join("archive"), work.join("import"));
        std::fs::create_dir(&dir)?;
        let (_child, pid) = common::spawn_fcvm_with_logs(
            &[
                "podman",
                "run",
                "--name",
                &baseline,
                "--no-snapshot",
                "--cpu",
                "4",
                "--drive-queues",
                queues,
                common::TEST_IMAGE,
            ],
            &baseline,
        )
        .await?;
        common::poll_health_by_pid(pid, 180).await?;
        let make = "head -c 100000000 /dev/urandom > /root/there; head -c 100000000 /dev/zero \
                    | tr '\\0' '\\245' > /root/missing; sync; ls /sys/block/vda/mq | wc -l; \
                    echo 3 > /proc/sys/vm/drop_caches";
        let count = common::exec_in_vm(pid, &[make]).await?;
        assert_eq!(count.trim(), queues, "queues of the root disk");
        common::create_snapshot_by_pid(pid, &snapshot).await?;
        common::kill_process(pid).await;
        let archive_name = archive.to_str().context("a path in UTF-8")?;
        fcvm(&["snapshot", "export", &snapshot, "--output", archive_name]).await?;
        common::delete_snapshot(&snapshot).await?;
        let untar = tokio::process::Command::new("tar")
            .args(["-xSf", archive_name, "-C"])
            .arg(&dir)
            .status()
            .await?;
        ensure!(untar.success(), "unpacking the archive");
        let arriving = Arriving::new(&dir.join("snapshot/disk/disk.raw"))?;
        let dir = dir.to_str().context("a path in UTF-8")?;
        fcvm(&["snapshot", "import", "--input-dir", dir]).await?;

        let (_child, pid) = common::spawn_fcvm_with_logs(
            &["snapshot", "run", "--snapshot", &snapshot, "--name", &clone],
            &clone,
        )
        .await?;
        common::poll_health_by_pid(pid, 180).await?;
        let (there, missing) = (read_on(2, "/root/there"), read_on(0, "/root/missing"));
        // The programs of these commands are in the guest's memory from here on.
        common::exec_in_vm(pid, &[&there]).await?;
        let waits = tokio::spawn(async move { common::exec_in_vm(pid, &[&missing]).await });
        let from = Instant::now();
        while !arriving.is_wanted()? {
            ensure!(!waits.is_finished(), "the read did not wait");
            ensure!(from.elapsed() < Duration::from_secs(30), "no piece wanted");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut took = Vec::new();
        for command in ["echo hello", there.as_str()] {
            let from = Instant::now();
            let limit = Duration::from_secs(6);
            let done = tokio::time::timeout(limit, common::exec_in_vm(pid, &[command])).await;
            took.push((done.is_ok(), from.elapsed().as_millis()));
            // An answer that says the command failed is no answer from the disk.
            done.unwrap_or_else(|_| Ok(String::new()))?;
        }
        assert!(!waits.is_finished(), "the read of a missing piece ended");
        arriving.arrive()?;
        waits.await??;
        println!(
            "{queues} queue(s): exec answered {:?}, another file read {:?}",
            took[0], took[1]
        );
        found.push([took[0].0, took[1].0]);
        common::kill_process(pid).await;
        fcvm(&["snapshots", "delete", &snapshot, "--force"]).await?;
    }
    assert_eq!(
        found,
        [[true, false], [true, true]],
        "[exec answered, another file was read], with one queue and with four"
    );
    Ok(())
}
