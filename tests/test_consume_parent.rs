//! `snapshot create --consume-parent`: the parent's memory file goes back to the store while the
//! new one is written, or, with `--memory-dir`, becomes the new one.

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

/// `fcvm snapshot create` of the VM at `pid` without a probe of the new snapshot, with a
/// failpoint when there is one.
fn create(
    pid: u32,
    tag: &str,
    options: &[&str],
    failpoint: Option<&str>,
) -> tokio::process::Command {
    command(pid, tag, &[&["--no-probe"], options].concat(), failpoint)
}

fn command(
    pid: u32,
    tag: &str,
    options: &[&str],
    failpoint: Option<&str>,
) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(common::find_fcvm_binary().unwrap());
    command
        .args(["snapshot", "create", "--pid"])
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

const FILL: &str = "set -e; dd if=/dev/urandom of=/dev/shm/fill bs=1M count=40 2>/dev/null; \
                    sha256sum /dev/shm/fill | cut -d' ' -f1";
const SUM: &str = "sha256sum /dev/shm/fill | cut -d' ' -f1";

/// A parent snapshot with 40 MiB of random bytes in its guest's memory, and their sum.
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

/// A directory for `--memory-dir`, in /tmp because a container's /dev/shm is 64 MiB.
fn memory_dir() -> Result<tempfile::TempDir> {
    let dir = tempfile::Builder::new()
        .prefix("fcvm-inplace-test-")
        .tempdir_in("/tmp")?;
    std::fs::set_permissions(
        dir.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )?;
    Ok(dir)
}

fn files_in(dir: &std::path::Path) -> Result<Vec<PathBuf>> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<_>>()?;
    files.sort();
    Ok(files)
}

/// A clone of `tag` that maps the snapshot's memory file itself.
async fn wake(tag: &str, name: &str) -> Result<(tokio::process::Child, u32)> {
    let (child, pid) =
        common::spawn_fcvm(&["snapshot", "run", "--snapshot", tag, "--name", name]).await?;
    common::poll_health_by_pid(pid, 120).await?;
    Ok((child, pid))
}

/// Put the VM at `pid` to sleep as a Potato player: into `tag`, over its parent when it can.
async fn sleep(pid: u32, tag: &str, dir: &std::path::Path) -> Result<String> {
    let dir = dir.display().to_string();
    let options = [
        "--stop",
        "--memory-dir",
        &dir,
        "--consume-parent",
        "--inherit-working-set",
    ];
    let output = finished(create(pid, tag, &options, None)).await?;
    let log = stderr(&output);
    anyhow::ensure!(output.status.success(), "{log}");
    Ok(log)
}

/// The output of a create. The guard, past the 300 s a probe may take, only ends a hang.
async fn finished(mut create: tokio::process::Command) -> Result<Output> {
    tokio::time::timeout(
        std::time::Duration::from_secs(420),
        create.kill_on_drop(true).output(),
    )
    .await
    .context("the create did not finish")?
    .context("running the create")
}

/// `--inherit-working-set` was carried out: it logs one of these when it has read the parent's set.
fn read_the_parents_working_set(log: &str) -> bool {
    log.contains("inherited the parent's restore working set")
        || log.contains("the parent has no recorded working set")
}

const IN_PLACE: &str = "memory file written over the parent's";
const WHOLE: &str = "not saving over the parent's memory file; writing a whole new one";

/// Change 10 MiB of the fill, fill 8 MiB of it with zeros, and give the memory of another file
/// back to the guest. The rest is untouched. Prints the sum that a wake has to find. It all fits
/// in the container's 64 MiB /dev/shm, and a write that fails is the command's failure.
const CHANGE: &str = "set -e; f=/dev/shm/fill; \
                      dd if=/dev/urandom of=$f bs=1M count=10 seek=4 conv=notrunc 2>/dev/null; \
                      dd if=/dev/zero of=$f bs=1M count=8 seek=24 conv=notrunc 2>/dev/null; \
                      dd if=/dev/urandom of=/dev/shm/gone bs=1M count=20 2>/dev/null; \
                      rm /dev/shm/gone; sha256sum $f | cut -d' ' -f1";

/// A player that sleeps and wakes over and over has the memory it had each time, in one file, and
/// the snapshot it was made from is not written to.
#[tokio::test]
async fn test_sleeps_over_the_parents_memory_keep_the_guests_memory() -> Result<()> {
    let (vm, clone, gold, _) = common::unique_names("inplace");
    let player = format!("{gold}-player");
    let moved = format!("{gold}-moved");
    let _guard = Snapshots(vec![gold.clone(), player.clone(), moved.clone()]);
    let dir = memory_dir()?;
    let mut sum = parent(&vm, &gold).await?;
    let gold_file = snapshots().join(&gold).join("memory.bin");
    let gold_was = (std::fs::metadata(&gold_file)?.ino(), digest(&gold_file)?);

    // The first sleep: its parent is the gold.
    let (mut child, pid) = wake(&gold, &clone).await?;
    let log = sleep(pid, &player, dir.path()).await?;
    assert!(log.contains(WHOLE) && !log.contains(IN_PLACE), "{log}");
    let _ = child.wait().await;

    let mut file = files_in(dir.path())?;
    for generation in 1..=4 {
        let (mut child, pid) = wake(&player, &format!("{clone}-{generation}")).await?;
        let read = common::exec_in_container(pid, &[SUM]).await?;
        assert_eq!(read.trim(), sum, "generation {generation} lost memory");
        // One generation changes nothing of the fill, and must keep what those before it did.
        if generation != 3 {
            sum = common::exec_in_container(pid, &[CHANGE])
                .await?
                .trim()
                .to_string();
        }
        let log = sleep(pid, &player, dir.path()).await?;
        assert!(log.contains(IN_PLACE), "generation {generation}: {log}");
        let _ = child.wait().await;
        let now = files_in(dir.path())?;
        assert_eq!(now.len(), 1, "generation {generation}: {now:?}");
        assert_ne!(now, file, "the file has a name of its own per generation");
        assert_eq!(
            std::fs::read_link(snapshots().join(&player).join("memory.bin"))?,
            now[0]
        );
        file = now;
    }
    // A save that probes its write set maps the file it has just taken over, so nothing of the
    // save may still hold it. It probes because its parent has no set to give it. It goes to a
    // tag of its own, so it also reads the working set of the parent whose lock it holds.
    no_write_set(&snapshots().join(&player))?;
    let (mut child, pid) = wake(&player, &format!("{clone}-probed")).await?;
    let to = dir.path().display().to_string();
    let options = [
        "--stop",
        "--memory-dir",
        &to,
        "--consume-parent",
        "--inherit-working-set",
    ];
    let output = finished(command(pid, &moved, &options, None)).await?;
    let log = stderr(&output);
    assert!(output.status.success() && log.contains(IN_PLACE), "{log}");
    assert!(read_the_parents_working_set(&log), "{log}");
    assert!(
        log.contains("recorded a provisional write set"),
        "the probe did not finish: {log}"
    );
    let _ = child.wait().await;
    let (mut child, pid) = wake(&moved, &format!("{clone}-last")).await?;
    let read = common::exec_in_container(pid, &[SUM]).await?;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    assert_eq!(read.trim(), sum, "the last sleep lost memory");
    assert!(
        (std::fs::metadata(&gold_file)?.ino(), digest(&gold_file)?) == gold_was,
        "a sleep wrote to the gold"
    );
    Ok(())
}

/// Mark the snapshot in `dir` as one that no clone records a write set for, and check that it has
/// none.
fn no_write_set(dir: &std::path::Path) -> Result<()> {
    let config = dir.join("config.json");
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&config)?)?;
    let memory = saved["memory_path"].as_str().context("no memory_path")?;
    let set = fcvm::storage::write_set::Target::at_restore(dir, memory.as_ref(), &config)?;
    std::fs::write(
        format!("{}.unrecordable", set.sidecar().display()),
        "a test\n",
    )?;
    anyhow::ensure!(
        set.marked_unrecordable() && set.for_restore().is_none(),
        "the parent has a write set"
    );
    Ok(())
}

fn digest(path: &std::path::Path) -> Result<String> {
    let output = std::process::Command::new("sha256sum").arg(path).output()?;
    anyhow::ensure!(output.status.success(), "{}", stderr(&output));
    Ok(String::from_utf8(output.stdout)?[..64].to_string())
}

/// A snapshot `player` whose memory file is in `dir`, made from a new parent, and its fill's sum.
async fn slept(vm: &str, gold: &str, player: &str, dir: &std::path::Path) -> Result<String> {
    let sum = parent(vm, gold).await?;
    let (mut child, pid) = wake(gold, &format!("{vm}-first")).await?;
    sleep(pid, player, dir).await?;
    let _ = child.wait().await;
    Ok(sum)
}

/// A save killed when a part of the VM's pages is in the parent's file.
#[tokio::test]
async fn test_a_save_over_the_parent_killed_half_way_leaves_a_parent_that_is_refused() -> Result<()>
{
    killed_save_leaves_a_refused_parent("inplacekill", "snapshot.in_place.half_written").await
}

/// A save killed when the parent is marked and its file is still as it was.
#[tokio::test]
async fn test_a_save_killed_after_the_mark_leaves_a_parent_that_is_refused() -> Result<()> {
    killed_save_leaves_a_refused_parent("inplacemark", "snapshot.in_place.marked").await
}

/// A save over the parent's memory file killed at `point` leaves a parent that no command
/// restores, serves or exports, and no memory file once the next create swept.
async fn killed_save_leaves_a_refused_parent(name: &str, point: &str) -> Result<()> {
    let (vm, clone, gold, _) = common::unique_names(name);
    let (player, next) = (format!("{gold}-player"), format!("{gold}-next"));
    let _guard = Snapshots(vec![gold.clone(), player.clone(), next.clone()]);
    let dir = memory_dir()?;
    slept(&vm, &gold, &player, dir.path()).await?;
    let (mut child, pid) = wake(&player, &clone).await?;
    common::exec_in_container(pid, &[CHANGE]).await?;
    let to = dir.path().display().to_string();
    let mut killed = create(
        pid,
        &next,
        &["--stop", "--memory-dir", &to, "--consume-parent"],
        Some(&format!("{point}:sleep:120000")),
    )
    .spawn()?;
    let log = killed.stderr.take().context("stderr")?;
    let mut lines = tokio::io::AsyncBufReadExt::lines(tokio::io::BufReader::new(log));
    let mut said = String::new();
    let reached = tokio::time::timeout(std::time::Duration::from_secs(120), async {
        while let Some(line) = lines.next_line().await? {
            if line.contains(&format!("FAILPOINT {point} reached")) {
                return Ok(true);
            }
            said += &line;
            said.push('\n');
        }
        anyhow::Ok(false)
    })
    .await;
    anyhow::ensure!(matches!(reached, Ok(Ok(true))), "nothing written: {said}");
    killed.kill().await?;
    common::kill_process(pid).await;
    let _ = child.wait().await;

    refused(&player).await?;
    let to = dir.path().join("export");
    let output = tokio::process::Command::new(common::find_fcvm_binary()?)
        .args(["snapshot", "export", &player, "--output"])
        .arg(&to)
        .output()
        .await?;
    assert!(!output.status.success(), "a mix was exported");
    assert!(
        stderr(&output).contains("cannot be restored"),
        "{}",
        stderr(&output)
    );
    assert!(!snapshots().join(&next).exists(), "a mix was published");

    // The player boots fresh from the gold and sleeps into the tag of the lost snapshot.
    let (mut child, pid) = wake(&gold, &format!("{clone}-fresh")).await?;
    let sum = common::exec_in_container(pid, &[SUM]).await?;
    sleep(pid, &player, dir.path()).await?;
    let _ = child.wait().await;
    let files = files_in(dir.path())?;
    assert_eq!(files.len(), 1, "the killed save left its file: {files:?}");
    let (mut child, pid) = wake(&player, &format!("{clone}-again")).await?;
    let read = common::exec_in_container(pid, &[SUM]).await?;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    assert_eq!(read, sum);
    Ok(())
}

/// A sleep whose disk copy fails costs the player what it did since it woke, and no more: its
/// last snapshot has its memory, is not marked, and wakes again.
#[tokio::test]
async fn test_a_failed_disk_copy_leaves_the_parent_whole() -> Result<()> {
    let (vm, clone, gold, _) = common::unique_names("inplacedisk");
    let player = format!("{gold}-player");
    let _guard = Snapshots(vec![gold.clone(), player.clone()]);
    let dir = memory_dir()?;
    let sum = slept(&vm, &gold, &player, dir.path()).await?;
    let file = std::fs::read_link(snapshots().join(&player).join("memory.bin"))?;
    let was = digest(&file)?;

    let (mut child, pid) = wake(&player, &clone).await?;
    common::exec_in_container(pid, &[CHANGE]).await?;
    let to = dir.path().display().to_string();
    let output = create(
        pid,
        &player,
        &["--stop", "--memory-dir", &to, "--consume-parent"],
        Some("snapshot.disk_copy:fail:no room for the disk"),
    )
    .output()
    .await?;
    let log = stderr(&output);
    let _ = child.wait().await;
    assert!(!output.status.success(), "the disk was not copied: {log}");
    assert!(log.contains("no room for the disk"), "{log}");
    assert!(!log.contains(IN_PLACE), "{log}");
    assert!(!snapshots().join(&player).join("memory.consumed").exists());
    assert_eq!(files_in(dir.path())?, [file.clone()]);
    assert_eq!(digest(&file)?, was, "the parent was written");

    let (mut child, pid) = wake(&player, &format!("{clone}-again")).await?;
    let read = common::exec_in_container(pid, &[SUM]).await?;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    assert_eq!(read.trim(), sum);
    Ok(())
}

/// A VM or a server that cannot mark the memory file it is about to read does not start: a save
/// over that file would take it for one that nothing else reads.
#[tokio::test]
async fn test_a_reader_that_cannot_mark_the_memory_file_does_not_start() -> Result<()> {
    let (vm, _, gold, _) = common::unique_names("inplacenomark");
    let player = format!("{gold}-player");
    let _guard = Snapshots(vec![gold.clone(), player.clone()]);
    let dir = memory_dir()?;
    slept(&vm, &gold, &player, dir.path()).await?;
    does_not_start(
        &player,
        Some("memory_file.mark_in_use:fail:no locks here"),
        "no locks here",
    )
    .await
}

/// A parent whose memory something else reads is left alone, and the sleep writes a file of its
/// own: with another VM on it, with a `snapshot serve` of it, and for a VM whose memory comes from
/// a memory server, which does not map the file.
#[tokio::test]
async fn test_a_parent_with_another_reader_is_not_written_over() -> Result<()> {
    let (vm, clone, gold, _) = common::unique_names("inplaceuse");
    let player = format!("{gold}-player");
    let next: Vec<String> = (0..3).map(|n| format!("{gold}-next{n}")).collect();
    let _guard = Snapshots([vec![gold.clone(), player.clone()], next.clone()].concat());
    let dir = memory_dir()?;
    let sum = slept(&vm, &gold, &player, dir.path()).await?;
    let file = std::fs::read_link(snapshots().join(&player).join("memory.bin"))?;
    let was = digest(&file)?;
    let whole = |log: &str, why: &str| {
        assert!(log.contains(WHOLE) && log.contains(why), "{why}: {log}");
        assert!(!log.contains(IN_PLACE), "{log}");
        assert!(read_the_parents_working_set(log), "{why}: {log}");
        assert_eq!(digest(&file).unwrap(), was, "{why}: the parent was written");
    };

    let (mut other, other_pid) = wake(&player, &format!("{clone}-other")).await?;
    let (mut child, pid) = wake(&player, &format!("{clone}-0")).await?;
    let log = sleep(pid, &next[0], dir.path()).await?;
    let _ = child.wait().await;
    whole(&log, "another VM, memory server or export reads");
    let read = common::exec_in_container(other_pid, &[SUM]).await?;
    common::kill_process(other_pid).await;
    let _ = other.wait().await;
    assert_eq!(read.trim(), sum, "the other VM lost memory");

    let (mut child, pid) = wake(&player, &format!("{clone}-1")).await?;
    let (mut serve, serve_pid) = common::spawn_fcvm(&["snapshot", "serve", &player]).await?;
    common::poll_serve_ready(&player, serve_pid, 120).await?;
    let log = sleep(pid, &next[1], dir.path()).await?;
    let _ = child.wait().await;
    common::kill_process(serve_pid).await;
    let _ = serve.wait().await;
    whole(&log, "another");

    let (mut child, pid) = clone_of(&player, &format!("{clone}-2")).await?;
    let log = sleep(pid, &next[2], dir.path()).await?;
    let _ = child.wait().await;
    whole(&log, "does not map all of");

    // What each wrote is whole.
    for tag in &next {
        let (mut child, pid) = wake(tag, &format!("{tag}-vm")).await?;
        let read = common::exec_in_container(pid, &[SUM]).await?;
        common::kill_process(pid).await;
        let _ = child.wait().await;
        assert_eq!(read.trim(), sum, "{tag}");
    }
    Ok(())
}

/// The blocks of the memory file of `tag`, under either of its names.
fn memory_blocks(tag: &str) -> Result<u64> {
    let dir = snapshots().join(tag);
    let meta = std::fs::metadata(dir.join("memory.bin"))
        .or_else(|_| std::fs::metadata(dir.join("memory.consumed")))?;
    Ok(meta.blocks())
}

/// `snapshot run` and `snapshot serve` refuse the consumed `tag` and say why.
async fn refused(tag: &str) -> Result<()> {
    does_not_start(tag, None, "cannot be restored").await
}

/// `snapshot run` and `snapshot serve` of `tag`, with a failpoint when there is one, end with an
/// error that says `why`.
async fn does_not_start(tag: &str, failpoint: Option<&str>, why: &str) -> Result<()> {
    for args in [
        vec!["snapshot", "run", "--snapshot", tag, "--name", "refused"],
        vec!["snapshot", "serve", tag],
    ] {
        let mut command = tokio::process::Command::new(common::find_fcvm_binary()?);
        command.args(&args).kill_on_drop(true);
        if let Some(failpoint) = failpoint {
            command.env("FCVM_FAILPOINT", failpoint);
        }
        common::set_test_pdeathsig(&mut command);
        let output = tokio::time::timeout(std::time::Duration::from_secs(60), command.output())
            .await
            .with_context(|| format!("{args:?} went on, without {why:?}"))??;
        let log = stderr(&output);
        assert!(!output.status.success(), "{args:?} went on: {log}");
        assert!(log.contains(why), "{args:?}: {log}");
    }
    Ok(())
}
