//! `snapshot create --copy-ahead`: the memory is written while the guest runs, and the snapshot
//! is still the guest at one moment, that of the pause.

#![cfg(feature = "integration-fast")]

mod common;

use anyhow::{Context, Result};
use fcvm::firecracker::api::SnapshotCreate;
use std::collections::BTreeSet;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const WRITER_SOURCE: &str = include_str!("data/page_writer.c");
const PAGE: usize = 4096;
/// Against a hang only. No assertion is about time.
const HANG: Duration = Duration::from_secs(180);

/// VMs, scratch and snapshots of the test, gone when it ends, whether it passes or not.
struct Cleanup {
    vms: Vec<(tokio::process::Child, u32)>,
    tags: Vec<String>,
}

impl Cleanup {
    async fn stop_all(&mut self) {
        for (mut child, pid) in self.vms.drain(..) {
            common::kill_process(pid).await;
            let _ = child.wait().await;
        }
        for tag in self.tags.drain(..) {
            let _ = common::delete_snapshot(&tag).await;
        }
    }
}

fn build_writer(dir: &Path) -> Result<()> {
    let source = dir.join("page_writer.c");
    std::fs::write(&source, WRITER_SOURCE)?;
    let compiled = std::process::Command::new("cc")
        .args(["-O2", "-static", "-o"])
        .arg(dir.join("page_writer"))
        .arg(&source)
        .output()
        .context("running cc for the page writer")?;
    anyhow::ensure!(
        compiled.status.success(),
        "compiling the page writer: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    Ok(())
}

async fn wait_for(what: &str, mut done: impl AsyncFnMut() -> Result<bool>) -> Result<()> {
    let started = Instant::now();
    while !done().await? {
        anyhow::ensure!(started.elapsed() < HANG, "gave up waiting for {what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

/// Has the writer in the guest check every page, and waits for its answer.
async fn verify_writer(pid: u32, who: &str) -> Result<()> {
    const OUTPUT: &str = "cat /tmp/writer.out";
    let answers = |output: &str| output.matches("verified").count();
    let before = answers(&common::exec_in_vm(pid, &[OUTPUT]).await?);
    // A writer that has ended has said why in its output.
    let _ = common::exec_in_vm(pid, &["pkill -USR1 -x page_writer"]).await;
    let mut output = String::new();
    wait_for("the writer's answer", async || {
        output = common::exec_in_vm(pid, &[OUTPUT]).await?;
        anyhow::ensure!(!output.contains("WRONG"), "{who}: {output}");
        Ok(answers(&output) > before)
    })
    .await?;
    println!("{who}: {}", output.lines().last().unwrap_or_default());
    Ok(())
}

/// Routes, IPv4 neighbours and addresses, as `snapshot_leaves_the_source_network_untouched`
/// samples them.
async fn network(pid: u32) -> Result<BTreeSet<String>> {
    let sample = "PATH=/usr/sbin:/sbin:/usr/bin:/bin; ip route show; \
                  ip -4 neigh show | awk '{print $1, $3, $5, ($NF==\"PERMANENT\") ? \"PERMANENT\" : \"dynamic\"}'; \
                  ip -br addr show";
    let output = common::exec_in_vm(pid, &[sample]).await?;
    Ok(output.lines().map(|line| line.trim().to_string()).collect())
}

fn create(pid: u32, tag: &str, options: &[&str]) -> Result<tokio::process::Command> {
    let mut command = tokio::process::Command::new(common::find_fcvm_binary()?);
    command
        .args(["snapshot", "create", "--no-probe", "--pid"])
        .args([&pid.to_string(), "--tag", tag])
        .args(options)
        .env("RUST_LOG", "fcvm=info")
        .env("NO_COLOR", "1")
        .kill_on_drop(true);
    common::set_test_pdeathsig(&mut command);
    Ok(command)
}

/// The lines of a create's log with its times. For information: this host is shared.
fn print_times(what: &str, log: &str) {
    for line in log.lines() {
        if line.contains("snapshot boundary timings") || line.contains("copied ahead of the pause")
        {
            println!("{what}: {}", line.trim());
        }
    }
}

/// Bytes of `a` and `b` that differ, by page.
fn different(a: &Path, b: &Path) -> Result<Vec<(u64, usize)>> {
    let (a, b) = (std::fs::File::open(a)?, std::fs::File::open(b)?);
    let len = a.metadata()?.len();
    anyhow::ensure!(len == b.metadata()?.len(), "the files differ in length");
    let (mut left, mut right) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
    let mut pages = Vec::new();
    for start in (0..len).step_by(1 << 20) {
        a.read_exact_at(&mut left, start)?;
        b.read_exact_at(&mut right, start)?;
        if left == right {
            continue;
        }
        for (i, (l, r)) in left.chunks(PAGE).zip(right.chunks(PAGE)).enumerate() {
            let bytes = l.iter().zip(r).filter(|(l, r)| l != r).count();
            if bytes > 0 {
                pages.push((start + (i * PAGE) as u64, bytes));
            }
        }
    }
    Ok(pages)
}

/// `snapshot create --copy-ahead`, held while the VM is still paused for it, when Firecracker
/// saves the VM once more, as a Full. The two hold the same memory.
///
/// Every save puts one event in the vsock device's event queue for the guest, so the second one
/// also has the used element (8 bytes) and the index (2 bytes) that itself wrote.
async fn create_and_compare(pid: u32, tag: &str, kind: &str, scratch: &Path) -> Result<()> {
    let release = scratch.join(format!("{tag}.release"));
    let log_path = scratch.join(format!("{tag}.log"));
    let log = std::fs::File::create(&log_path)?;
    let hold = format!(
        "snapshot.post_save_pre_resume:block_until_file:{}",
        release.display()
    );
    let mut held = create(pid, tag, &["--copy-ahead"])?
        .env("FCVM_FAILPOINT", hold)
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()?;
    let read_log = || std::fs::read_to_string(&log_path).map_err(anyhow::Error::from);
    wait_for("the pause", async || {
        if let Some(status) = held.try_wait()? {
            anyhow::bail!(
                "the create ended before the pause ({status}): {}",
                read_log()?
            );
        }
        Ok(read_log()?.contains("FAILPOINT snapshot.post_save_pre_resume reached"))
    })
    .await?;

    let full = scratch.join(format!("{tag}.full"));
    let state = scratch.join(format!("{tag}.vmstate"));
    let saved = common::firecracker_client_by_pid(pid)
        .await?
        .create_snapshot(SnapshotCreate {
            snapshot_path: state.display().to_string(),
            mem_file_path: Some(full.display().to_string()),
            mem_map_path: None,
            snapshot_type: Some("Full".to_string()),
            base_mem_file_path: None,
            sync_snapshot_files: Some(false),
        })
        .await;
    std::fs::write(&release, "")?;
    let status = tokio::time::timeout(HANG, held.wait()).await??;
    let log = read_log()?;
    anyhow::ensure!(status.success(), "{log}");
    saved.context("the Full snapshot at the same pause")?;
    let said = format!("snapshot_type=\"{kind}\"");
    anyhow::ensure!(log.contains(&said), "no {said} in {log}");
    print_times(&format!("{kind} --copy-ahead"), &log);

    let memory = fcvm::paths::snapshot_dir().join(tag).join("memory.bin");
    let pages = different(&memory, &full)?;
    println!("{kind}: pages that differ from a Full at the same pause, with bytes: {pages:?}");
    anyhow::ensure!(
        pages.iter().map(|(_, bytes)| bytes).sum::<usize>() <= 10,
        "{tag} is not the memory at the pause: {} pages differ from a Full",
        pages.len()
    );
    std::fs::remove_file(&full)?;
    Ok(())
}

async fn clone_of(tag: &str, name: &str, options: &[&str]) -> Result<(tokio::process::Child, u32)> {
    let args = [
        &["snapshot", "run", "--snapshot", tag, "--name", name],
        options,
    ]
    .concat();
    let env = [("FCVM_FORCE_UFFD", "1"), ("FCVM_UFFD_MODE", "copy")];
    let (child, pid) = common::spawn_fcvm_with_env(&args, &env).await?;
    common::poll_health_by_pid(pid, 120).await?;
    Ok((child, pid))
}

/// A process in the guest writes pages all the time, and its disk is read past the page cache,
/// so that the block device writes guest memory too. Snapshots of a VM (a Full, then a Diff) and of a clone whose memory a memory server backs (a Diff) hold what a Full at the same
/// pause holds, the writer in a clone of each finds one moment, and the source goes on.
#[tokio::test]
async fn test_a_copy_ahead_snapshot_is_the_guest_at_the_pause() -> Result<()> {
    let (vm, clone, tag, _) = common::unique_names("copyahead");
    let tags: Vec<String> = ["full", "plain", "diff", "clone", "refused"]
        .iter()
        .map(|what| format!("{tag}-{what}"))
        .collect();
    let mut cleanup = Cleanup {
        vms: Vec::new(),
        tags: tags.clone(),
    };
    // On the filesystem of the snapshots: it holds two more memory files.
    let scratch = tempfile::tempdir_in(fcvm::paths::data_dir())?;
    let result = one_moment(&vm, &clone, &tags, scratch.path(), &mut cleanup).await;
    cleanup.stop_all().await;
    result
}

async fn one_moment(
    vm: &str,
    clone: &str,
    tags: &[String],
    scratch: &Path,
    cleanup: &mut Cleanup,
) -> Result<()> {
    let [full, plain, diff, of_clone, refused] = tags else {
        unreachable!("five tags")
    };
    let program: PathBuf = scratch.join("program");
    std::fs::create_dir(&program)?;
    build_writer(&program)?;
    let map = format!("{}:/program:ro", program.display());
    // Its own pre-start snapshot, so that the test can delete it.
    let own = format!("TEST_ID={vm}");
    let args = [
        "podman",
        "run",
        "--name",
        vm,
        "--network",
        "rootless",
        "--env",
        &own,
        "--cpu",
        "2",
        "--mem",
        "1024",
        "--map",
        &map,
        common::TEST_IMAGE,
    ];
    let (child, pid, _) =
        common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(&args, &[]).await?;
    cleanup.vms.push((child, pid));
    common::poll_health_by_pid(pid, 300).await?;
    // Without a parent the first snapshot is a Full.
    let state = fcvm::state::StateManager::new(fcvm::paths::state_dir())
        .load_state_by_pid(pid)
        .await?;
    let parent = state
        .config
        .snapshot_name
        .context("no pre-start snapshot")?;
    common::delete_snapshot(&parent).await?;
    anyhow::ensure!(!common::snapshot_exists(&parent), "{parent} is still there");
    common::exec_in_vm(
        pid,
        &["cp /program/page_writer /tmp/page_writer && \
           (nohup /tmp/page_writer 256 16 > /tmp/writer.out 2>&1 &) && \
           (nohup sh -c 'while :; do dd if=/usr/bin/podman of=/dev/null bs=1M iflag=direct; \
            sleep 0.05; done' > /dev/null 2>&1 &)"],
    )
    .await?;
    wait_for("the writer's first pass", async || {
        Ok(common::exec_in_vm(pid, &["cat /tmp/writer.out"])
            .await?
            .contains("filled"))
    })
    .await?;

    // A Full.
    let before = network(pid).await?;
    create_and_compare(pid, full, "Full", scratch).await?;
    verify_writer(pid, "the source after its first snapshot").await?;
    let after = network(pid).await?;
    let lost: Vec<_> = before.difference(&after).collect();
    anyhow::ensure!(
        lost.is_empty(),
        "the source's network lost {lost:?}, and has {after:?}"
    );

    // The same without --copy-ahead, for its times.
    let output = create(pid, plain, &["--full"])?.output().await?;
    let log = String::from_utf8_lossy(&output.stderr).to_string();
    anyhow::ensure!(output.status.success(), "{log}");
    print_times("Full", &log);

    // A Diff over the parent that the ordinary create left.
    create_and_compare(pid, diff, "Diff", scratch).await?;
    verify_writer(pid, "the source after its last snapshot").await?;

    // Of a clone whose pages are absent until something touches them.
    let (child, clone_pid) = clone_of(full, &format!("{clone}-a"), &[]).await?;
    cleanup.vms.push((child, clone_pid));
    verify_writer(clone_pid, "a clone of the Full").await?;
    create_and_compare(clone_pid, of_clone, "Diff", scratch).await?;
    verify_writer(clone_pid, "that clone after its snapshot").await?;

    let (child, pid) = clone_of(of_clone, &format!("{clone}-b"), &[]).await?;
    cleanup.vms.push((child, pid));
    verify_writer(pid, "a clone of the clone's Diff").await?;

    // Without dirty tracking there is no way to know what changed during the copy.
    let (child, pid) = clone_of(diff, &format!("{clone}-c"), &["--no-dirty-tracking"]).await?;
    cleanup.vms.push((child, pid));
    verify_writer(pid, "a clone of the source's Diff").await?;
    // --stop must not end a VM that was not saved.
    for options in [&["--copy-ahead"][..], &["--copy-ahead", "--stop"]] {
        let output = create(pid, refused, options)?.output().await?;
        let log = String::from_utf8_lossy(&output.stderr).to_string();
        anyhow::ensure!(!output.status.success(), "it was not refused: {log}");
        assert!(log.contains("does not track dirty pages"), "{log}");
        assert!(!common::snapshot_exists(refused));
        verify_writer(pid, "the VM whose snapshot was refused").await?;
    }
    Ok(())
}
