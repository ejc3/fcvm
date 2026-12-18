//! A drive takes many pieces of guest memory in one request (virtio's `seg_max`), and a VM keeps
//! that through a snapshot.

#![cfg(feature = "integration-slow")]

mod common;

use anyhow::{Context, Result};

/// What the pinned Firecracker offers: a queue of 256 descriptors, without the two that a
/// request's header and status take.
const PIECES: &str = "254";

async fn takes_pieces(what: &str, pid: u32) -> Result<()> {
    let out = common::exec_in_vm(pid, &["cat /sys/block/vd*/queue/max_segments"]).await?;
    let drives: Vec<_> = out.split_whitespace().collect();
    anyhow::ensure!(
        !drives.is_empty() && drives.iter().all(|pieces| *pieces == PIECES),
        "every drive of {what} should take {PIECES} pieces per request: {out:?}"
    );
    Ok(())
}

async fn in_vm(pid: u32, script: &str, done: &str) -> Result<()> {
    let out = common::exec_in_vm(pid, &[script]).await?;
    anyhow::ensure!(out.trim().ends_with(done), "{script}: {out}");
    Ok(())
}

/// Checks a file against its checksum with reads of 1 MiB from the drive, past the page cache.
const READ: &str = "set -e; cd /var/tmp/pieces; \
     dd if=file bs=1M iflag=direct 2>/dev/null | sha256sum | cmp - sum; echo equal";

/// The guest writes and reads requests of many pieces, and so does a clone of it, which reads
/// what its source wrote.
#[tokio::test]
async fn test_a_drive_takes_254_pieces_per_request_through_a_snapshot() -> Result<()> {
    let (name, clone, tag, _) = common::unique_names("drive-pieces");
    let (mut child, pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &name,
            "--no-snapshot",
            common::TEST_IMAGE,
        ],
        &name,
    )
    .await?;
    let source = async {
        common::poll_health_by_pid(pid, 300).await?;
        takes_pieces("the booted VM", pid).await?;
        let write = "set -e; mkdir -p /var/tmp/pieces; cd /var/tmp/pieces; \
             head -c 67108864 /dev/urandom > /dev/shm/file; sha256sum < /dev/shm/file > sum; \
             dd if=/dev/shm/file of=file bs=1M oflag=direct 2>/dev/null; rm /dev/shm/file; \
             sync; echo written";
        in_vm(pid, write, "written").await?;
        in_vm(pid, READ, "equal").await?;
        common::create_snapshot_by_pid(pid, &tag).await
    }
    .await;
    common::kill_process(pid).await;
    let _ = child.wait().await;

    let result = async {
        source?;
        let args = ["snapshot", "run", "--snapshot", &tag, "--name", &clone];
        let (mut child, pid) = common::spawn_fcvm_with_logs(&args, &clone).await?;
        let checked = async {
            common::poll_health_by_pid(pid, 180)
                .await
                .context("the clone")?;
            takes_pieces("the clone", pid).await?;
            in_vm(pid, READ, "equal").await
        }
        .await;
        common::kill_process(pid).await;
        let _ = child.wait().await;
        checked
    }
    .await;
    let _ = common::delete_snapshot(&tag).await;
    result
}
