//! `snapshot create --consume-parent`: the parent's memory file goes back to the store while the
//! new one is written.

// As root: fcvm takes over the lock another fcvm process holds on the parent's memory file with
// pidfd_getfd, which needs CAP_SYS_PTRACE where kernel.yama.ptrace_scope is not 0 (Ubuntu's default).
#![cfg(feature = "privileged-tests")]

mod common;

use anyhow::{Context, Result};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::Output;

fn snapshots() -> PathBuf {
    fcvm::paths::snapshot_dir()
}

/// Remove the snapshots of a test when it ends, whether it passes or not.
struct Snapshots(Vec<String>);

impl Drop for Snapshots {
    fn drop(&mut self) {
        for tag in &self.0 {
            let _ = std::process::Command::new(common::find_fcvm_binary().unwrap())
                .args(["snapshots", "delete", "--force", tag])
                .output();
        }
    }
}

/// `fcvm snapshot create` of the VM at `pid`, with a failpoint when there is one.
fn create(
    pid: u32,
    tag: &str,
    options: &[&str],
    failpoint: Option<&str>,
) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(common::find_fcvm_binary().unwrap());
    command
        .args(["snapshot", "create", "--no-probe", "--pid"])
        .args([&pid.to_string(), "--tag", tag])
        .args(options)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if let Some(failpoint) = failpoint {
        command.env("FCVM_FAILPOINT", failpoint);
    }
    common::set_test_pdeathsig(&mut command);
    command
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

const FILL: &str = "dd if=/dev/urandom of=/dev/shm/fill bs=1M count=200 2>/dev/null; \
                    sha256sum /dev/shm/fill | cut -d' ' -f1";
const SUM: &str = "sha256sum /dev/shm/fill | cut -d' ' -f1";

/// A parent snapshot with 200 MiB of random bytes in its guest's memory, and their sum.
async fn parent(name: &str, tag: &str) -> Result<String> {
    let (mut vm, pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            name,
            "--network",
            "rootless",
            "--no-snapshot",
            common::TEST_IMAGE,
        ],
        name,
    )
    .await?;
    common::poll_health_by_pid(pid, 120).await?;
    let sum = common::exec_in_container(pid, &[FILL])
        .await?
        .trim()
        .to_string();
    assert_eq!(sum.len(), 64, "not a sum: {sum:?}");
    let output = create(pid, tag, &["--stop"], None).output().await?;
    anyhow::ensure!(output.status.success(), "{}", stderr(&output));
    let _ = vm.wait().await;
    Ok(sum)
}

/// A clone of `tag` served by its own fcvm in copy mode, which never reads the fill.
async fn clone_of(tag: &str, name: &str) -> Result<(tokio::process::Child, u32)> {
    let (child, pid) = common::spawn_fcvm_with_env(
        &[
            "snapshot",
            "run",
            "--snapshot",
            tag,
            "--name",
            name,
            "--no-dirty-tracking",
        ],
        &[("FCVM_FORCE_UFFD", "1"), ("FCVM_UFFD_MODE", "copy")],
    )
    .await?;
    common::poll_health_by_pid(pid, 120).await?;
    Ok((child, pid))
}

const CONSUME: &[&str] = &[
    "--full",
    "--stop",
    "--consume-parent",
    "--inherit-working-set",
];

/// The new snapshot holds the pages its VM never read, no byte of memory is left in the parent,
/// and the parent is refused by the commands that would restore it.
#[tokio::test]
async fn test_a_consumed_parents_memory_is_in_the_new_snapshot() -> Result<()> {
    let (vm, clone, tag, _) = common::unique_names("consume");
    let child_tag = format!("{tag}-child");
    let _guard = Snapshots(vec![tag.clone(), child_tag.clone()]);
    let sum = parent(&vm, &tag).await?;
    let (mut child, pid) = clone_of(&tag, &clone).await?;
    let output = create(pid, &child_tag, CONSUME, None).output().await?;
    let log = stderr(&output);
    anyhow::ensure!(output.status.success(), "{log}");
    let _ = child.wait().await;
    assert!(log.contains("consumed=true"), "{log}");
    let consumed = snapshots().join(&tag).join("memory.consumed");
    assert_eq!(std::fs::metadata(&consumed)?.blocks(), 0);
    refused(&tag).await?;

    let (mut restored, pid) = clone_of(&child_tag, &format!("{clone}-child")).await?;
    let read = common::exec_in_container(pid, &[SUM]).await?;
    common::kill_process(pid).await;
    let _ = restored.wait().await;
    assert_eq!(
        read.trim(),
        sum,
        "the new snapshot lost memory its VM never read"
    );
    Ok(())
}

/// A create killed after it gave a part of the parent's memory back leaves a parent that no
/// command restores: its guest would read zeros there.
#[tokio::test]
async fn test_a_create_killed_half_way_leaves_a_parent_that_is_refused() -> Result<()> {
    let (vm, clone, tag, _) = common::unique_names("consumekill");
    let child_tag = format!("{tag}-child");
    let _guard = Snapshots(vec![tag.clone(), child_tag.clone()]);
    parent(&vm, &tag).await?;
    let before = memory_blocks(&tag)?;
    let (mut child, pid) = clone_of(&tag, &clone).await?;
    let mut killed = create(
        pid,
        &child_tag,
        CONSUME,
        Some("snapshot.parent_window_given_back:sleep:120000"),
    )
    .spawn()?;
    let log = killed.stderr.take().context("stderr")?;
    let mut lines = tokio::io::AsyncBufReadExt::lines(tokio::io::BufReader::new(log));
    let mut said = String::new();
    let reached = tokio::time::timeout(std::time::Duration::from_secs(120), async {
        while let Some(line) = lines.next_line().await? {
            if line.contains("FAILPOINT snapshot.parent_window_given_back reached") {
                return Ok(true);
            }
            said += &line;
            said.push('\n');
        }
        anyhow::Ok(false)
    })
    .await;
    anyhow::ensure!(
        matches!(reached, Ok(Ok(true))),
        "the create gave nothing back: {said}"
    );
    killed.kill().await?;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    let after = memory_blocks(&tag)?;
    assert!(
        after < before,
        "nothing was given back: {before} blocks, then {after}"
    );
    refused(&tag).await
}

/// With another clone of the parent running, the create gives nothing back and the parent is still
/// whole.
#[tokio::test]
async fn test_a_parent_another_vm_reads_is_kept() -> Result<()> {
    let (vm, clone, tag, _) = common::unique_names("consumeuse");
    let child_tag = format!("{tag}-child");
    let _guard = Snapshots(vec![tag.clone(), child_tag.clone()]);
    let sum = parent(&vm, &tag).await?;
    let before = memory_blocks(&tag)?;
    let (mut child, pid) = clone_of(&tag, &clone).await?;
    let (mut other, other_pid) = clone_of(&tag, &format!("{clone}-other")).await?;
    let output = create(pid, &child_tag, CONSUME, None).output().await?;
    let log = stderr(&output);
    assert!(
        !output.status.success(),
        "the create took a parent in use: {log}"
    );
    assert!(
        log.contains("another VM, memory server or export reads"),
        "{log}"
    );
    assert_eq!(memory_blocks(&tag)?, before);
    // Refused before anything touched the VM, so it runs on although the create asked for --stop.
    common::exec_in_container(pid, &["true"]).await?;
    let read = common::exec_in_container(other_pid, &[SUM]).await?;
    common::kill_process(other_pid).await;
    common::kill_process(pid).await;
    let _ = tokio::join!(child.wait(), other.wait());
    assert_eq!(read.trim(), sum, "the other clone lost memory");
    Ok(())
}

/// The blocks of the memory file of `tag`, under either of its names.
fn memory_blocks(tag: &str) -> Result<u64> {
    let dir = snapshots().join(tag);
    let meta = std::fs::metadata(dir.join("memory.bin"))
        .or_else(|_| std::fs::metadata(dir.join("memory.consumed")))?;
    Ok(meta.blocks())
}

/// `snapshot run` and `snapshot serve` refuse `tag` and say why.
async fn refused(tag: &str) -> Result<()> {
    for args in [
        vec!["snapshot", "run", "--snapshot", tag, "--name", "refused"],
        vec!["snapshot", "serve", tag],
    ] {
        let mut command = tokio::process::Command::new(common::find_fcvm_binary()?);
        command.args(&args).kill_on_drop(true);
        common::set_test_pdeathsig(&mut command);
        let output = tokio::time::timeout(std::time::Duration::from_secs(60), command.output())
            .await
            .with_context(|| format!("{args:?} of a consumed parent went on"))??;
        let log = stderr(&output);
        assert!(
            !output.status.success(),
            "{args:?} restored a consumed parent: {log}"
        );
        assert!(log.contains("cannot be restored"), "{args:?}: {log}");
    }
    Ok(())
}
