//! `--drive-queues`: a VM's drives have as many queues as the run asked for, or one per vCPU,
//! each on a host thread of its own, and keep them through every kind of snapshot. What the
//! guest flushed is on the disk after its VMM is killed.

mod common;

use anyhow::{Context, Result};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

const QUEUES: usize = 8;

fn vmm_of(fcvm_pid: u32) -> Result<u32> {
    match common::firecracker_children(fcvm_pid)[..] {
        [vmm] => Ok(vmm),
        ref other => anyhow::bail!("firecracker children of {fcvm_pid}: {other:?}"),
    }
}

/// The queues the guest's root drive has, and the host threads that serve them.
async fn queues_of(fcvm_pid: u32) -> Result<(usize, BTreeSet<String>)> {
    let listed = common::exec_in_vm(fcvm_pid, &["ls /sys/block/vda/mq | wc -l"]).await?;
    let in_guest = listed
        .trim()
        .parse()
        .with_context(|| format!("the guest's queue count: {listed:?}"))?;
    let vmm = vmm_of(fcvm_pid)?;
    let mut threads = BTreeSet::new();
    for task in std::fs::read_dir(format!("/proc/{vmm}/task"))? {
        let name = std::fs::read_to_string(task?.path().join("comm"))?;
        if name.starts_with("fc_q") && name.trim().ends_with("_rootfs") {
            threads.insert(name.trim().to_string());
        }
    }
    Ok((in_guest, threads))
}

async fn has_queues(what: &str, fcvm_pid: u32, count: usize) -> Result<()> {
    let expected: BTreeSet<_> = (0..count).map(|n| format!("fc_q{n}_rootfs")).collect();
    let (in_guest, threads) = queues_of(fcvm_pid).await?;
    anyhow::ensure!(
        in_guest == count && threads == expected,
        "{what} should have {count} queues on its root drive: the guest has {in_guest}, the \
         host serves {threads:?}"
    );
    Ok(())
}

/// Writes 8 files of random bytes at once, flushes them, and leaves their checksums beside them.
fn write_files(dir: &str) -> String {
    format!(
        "set -e; mkdir -p {dir}; cd {dir}; pids=; \
         for i in 1 2 3 4 5 6 7 8; do \
           dd if=/dev/urandom of=f$i bs=1M count=16 conv=fsync 2>/dev/null & pids=\"$pids $!\"; \
         done; for p in $pids; do wait $p; done; \
         sha256sum f? > sums; sync; echo written"
    )
}

/// Reads the files back from the drive, not from the guest's page cache, all at once.
fn read_files(dir: &str) -> String {
    format!(
        "set -e; cd {dir}; sync; echo 3 > /proc/sys/vm/drop_caches; pids=; \
         for i in 1 2 3 4 5 6 7 8; do \
           grep \" f$i\\$\" sums | sha256sum -c --quiet & pids=\"$pids $!\"; \
         done; for p in $pids; do wait $p; done; echo all-equal"
    )
}

async fn in_vm(pid: u32, script: &str, done: &str) -> Result<()> {
    let out = common::exec_in_vm(pid, &[script]).await?;
    anyhow::ensure!(out.trim().ends_with(done), "{script}: {out}");
    Ok(())
}

async fn restored(snapshot: &str, name: &str) -> Result<(tokio::process::Child, u32)> {
    let (mut child, pid) = common::spawn_fcvm_with_logs(
        &["snapshot", "run", "--snapshot", snapshot, "--name", name],
        name,
    )
    .await?;
    if let Err(error) = common::poll_health_by_pid(pid, 180).await {
        stop(&mut child, pid).await;
        return Err(error.context(format!("the clone of {snapshot}")));
    }
    Ok((child, pid))
}

async fn stop(child: &mut tokio::process::Child, pid: u32) {
    common::kill_process(pid).await;
    let _ = child.wait().await;
}

async fn snapshot_of(pid: u32, tag: &str, disk_only: bool) -> Result<()> {
    if !disk_only {
        return common::create_snapshot_by_pid(pid, tag).await;
    }
    let output = tokio::process::Command::new(common::find_fcvm_binary()?)
        .args(["snapshot", "create", "--disk-only", "--tag", tag, "--pid"])
        .arg(pid.to_string())
        .output()
        .await?;
    anyhow::ensure!(
        output.status.success(),
        "snapshot create --disk-only: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// A VM booted with 8 queues has 8, and so has every VM made from it: a clone of its memory
/// snapshot, a clone of a snapshot of that clone (which holds only what changed), and a clone
/// that boots from its disk. Each reads, from the drive and on all queues at once, the bytes
/// the VMs before it wrote.
#[tokio::test]
async fn test_drive_queues_follow_the_vm_through_its_snapshots() -> Result<()> {
    let (name, clone, tag, _) = common::unique_names("drive-queues");
    let (tag_disk, tag_clone) = (format!("{tag}-disk"), format!("{tag}-clone"));
    let count = QUEUES.to_string();
    let (mut child, pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &name,
            "--no-snapshot",
            "--cpu",
            &count,
            "--drive-queues",
            &count,
            common::TEST_IMAGE,
        ],
        &name,
    )
    .await?;
    let source = async {
        common::poll_health_by_pid(pid, 300).await?;
        has_queues("the booted VM", pid, QUEUES).await?;
        in_vm(pid, &write_files("/var/tmp/by-source"), "written").await?;
        snapshot_of(pid, &tag, false).await?;
        in_vm(pid, &read_files("/var/tmp/by-source"), "all-equal").await?;
        snapshot_of(pid, &tag_disk, true).await
    }
    .await;
    stop(&mut child, pid).await;

    let result = async {
        source?;
        let first = format!("{clone}-1");
        let (mut child, pid) = restored(&tag, &first).await?;
        let checked = async {
            has_queues("the clone", pid, QUEUES).await?;
            in_vm(pid, &read_files("/var/tmp/by-source"), "all-equal").await?;
            in_vm(pid, &write_files("/var/tmp/by-clone"), "written").await?;
            snapshot_of(pid, &tag_clone, false).await
        }
        .await;
        stop(&mut child, pid).await;
        checked?;

        let second = format!("{clone}-2");
        let (mut child, pid) = restored(&tag_clone, &second).await?;
        let checked = async {
            has_queues("the clone of the clone", pid, QUEUES).await?;
            in_vm(pid, &read_files("/var/tmp/by-source"), "all-equal").await?;
            in_vm(pid, &read_files("/var/tmp/by-clone"), "all-equal").await
        }
        .await;
        stop(&mut child, pid).await;
        checked?;

        let third = format!("{clone}-3");
        let (mut child, pid) = restored(&tag_disk, &third).await?;
        let checked = async {
            has_queues("the clone booted from the disk", pid, QUEUES).await?;
            in_vm(pid, &read_files("/var/tmp/by-source"), "all-equal").await
        }
        .await;
        stop(&mut child, pid).await;
        checked
    }
    .await;
    for tag in [&tag, &tag_disk, &tag_clone] {
        let _ = common::delete_snapshot(tag).await;
    }
    result
}

/// A run that names no number has a queue for each vCPU on every drive, not only the root
/// drive, and so has a clone of it.
#[tokio::test]
async fn test_every_drive_has_a_queue_per_vcpu_by_default() -> Result<()> {
    const VCPUS: usize = 4;
    let (name, clone, tag, _) = common::unique_names("drive-queues-default");
    let dir = tempfile::tempdir()?;
    let disk = dir.path().join("extra.raw");
    std::fs::File::create(&disk)?.set_len(64 << 20)?;
    run("mkfs.ext4", &["-q", path_str(&disk)?], &[0]).await?;
    let (mut child, pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &name,
            "--no-snapshot",
            "--cpu",
            &VCPUS.to_string(),
            "--disk",
            &format!("{}:/data:ro", path_str(&disk)?),
            common::TEST_IMAGE,
        ],
        &name,
    )
    .await?;
    let every_drive = |fcvm_pid| async move {
        let listed = common::exec_in_vm(
            fcvm_pid,
            &["for d in /sys/block/vd*; do echo $(ls $d/mq | wc -l); done"],
        )
        .await?;
        let counts: Vec<usize> = listed
            .split_whitespace()
            .map(str::parse)
            .collect::<std::result::Result<_, _>>()
            .with_context(|| format!("the guest's queue counts: {listed:?}"))?;
        anyhow::ensure!(
            counts.len() >= 2 && counts.iter().all(|count| *count == VCPUS),
            "each drive should have {VCPUS} queues: the guest's drives have {counts:?}"
        );
        has_queues("the root drive", fcvm_pid, VCPUS).await
    };
    let source = async {
        common::poll_health_by_pid(pid, 300).await?;
        every_drive(pid).await?;
        snapshot_of(pid, &tag, false).await
    }
    .await;
    stop(&mut child, pid).await;

    let result = async {
        source?;
        let (mut child, pid) = restored(&tag, &clone).await?;
        let checked = every_drive(pid).await;
        stop(&mut child, pid).await;
        checked.context("the clone")
    }
    .await;
    let _ = common::delete_snapshot(&tag).await;
    result
}

/// The file the VMM has open as the root drive.
fn root_drive_of(vmm: u32) -> Result<PathBuf> {
    for fd in std::fs::read_dir(format!("/proc/{vmm}/fd"))? {
        if let Ok(path) = std::fs::read_link(fd?.path()) {
            if path.ends_with("disks/rootfs.raw") {
                return Ok(path);
            }
        }
    }
    anyhow::bail!("firecracker {vmm} has no rootfs.raw open")
}

fn signal(pid: u32, signal: nix::sys::signal::Signal) -> Result<()> {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), signal)
        .with_context(|| format!("{signal} to {pid}"))
}

async fn run(program: &str, args: &[&str], ok: &[i32]) -> Result<Vec<u8>> {
    let output = tokio::process::Command::new(program)
        .args(args)
        .output()
        .await
        .with_context(|| format!("running {program}"))?;
    anyhow::ensure!(
        output.status.code().is_some_and(|code| ok.contains(&code)),
        "{program} {args:?} ({}): {}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

/// Eight writers append records and flush each one, on eight queues at once, and firecracker
/// is killed in the middle of it. Every record whose flush the guest was told had finished is
/// on the disk, whole and in its place, and the filesystem is consistent once its journal is
/// replayed: a flush does not finish on one queue before the writes it covers on the others.
#[tokio::test]
async fn test_what_the_guest_flushed_on_eight_queues_survives_a_killed_vmm() -> Result<()> {
    const RECORD: usize = 64 * 1024;
    let (name, _, _, _) = common::unique_names("drive-queues-kill");
    let count = QUEUES.to_string();
    let (mut child, pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &name,
            "--no-snapshot",
            "--rootfs-type",
            "ext4",
            "--cpu",
            &count,
            "--drive-queues",
            &count,
            common::TEST_IMAGE,
        ],
        &name,
    )
    .await?;
    let dir = tempfile::tempdir()?;
    let acks_path = dir.path().join("acks");
    // Record N of writer W is the line "W N" repeated to 64 KiB.
    let script = "mkdir -p /var/tmp/records && cd /var/tmp/records && sync && \
        for w in 1 2 3 4 5 6 7 8; do ( n=0; while :; do \
          yes \"$w $n\" | head -c 65536 | \
            dd of=w$w bs=64k oflag=append conv=notrunc,fsync iflag=fullblock 2>/dev/null && \
            echo \"ack $w $n\"; n=$((n+1)); done ) & done; wait";
    let mut stopped = false;
    let result = async {
        common::poll_health_by_pid(pid, 300).await?;
        has_queues("the VM", pid, QUEUES).await?;
        let vmm = vmm_of(pid)?;
        let drive = root_drive_of(vmm)?;
        let mut writers = tokio::process::Command::new(common::find_fcvm_binary()?)
            .args(["exec", "--vm", "--pid", &pid.to_string(), "--"])
            .args(["sh", "-c", script])
            .stdout(std::fs::File::create(&acks_path)?)
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?;
        // Every writer has had records acknowledged, so all of them are in the middle of one.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        while acknowledged(&acks_path)?
            .iter()
            .any(|records| *records < 20)
        {
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "the writers were acknowledged only {:?} records",
                acknowledged(&acks_path)?
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // fcvm is stopped first: it would remove the disk once its VMM is gone.
        signal(pid, nix::sys::signal::Signal::SIGSTOP)?;
        stopped = true;
        signal(vmm, nix::sys::signal::Signal::SIGKILL)?;
        while !is_dead(vmm) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let _ = writers.kill().await;
        let acks = acknowledged(&acks_path)?;

        // Beside the drive, so that the copy is a reflink. It goes with the VM's directory.
        let copy = drive.with_file_name("after-the-kill.raw");
        let (from, to) = (path_str(&drive)?, path_str(&copy)?);
        run("cp", &["--reflink=auto", from, to], &[0]).await?;
        // Replays the journal and repairs nothing else: 0 is clean, 1 is the replay.
        run("e2fsck", &["-p", to], &[0, 1]).await?;
        run("e2fsck", &["-f", "-n", to], &[0]).await?;
        for (writer, records) in (1..).zip(&acks) {
            let command = format!("cat /var/tmp/records/w{writer}");
            let written = run("debugfs", &["-R", &command, to], &[0]).await?;
            anyhow::ensure!(
                written.len() >= records * RECORD,
                "writer {writer} was told {records} records are on the disk, which has {} bytes",
                written.len()
            );
            for (n, record) in written.chunks(RECORD).take(*records).enumerate() {
                let line = format!("{writer} {n}\n");
                anyhow::ensure!(
                    record
                        .iter()
                        .eq(line.as_bytes().iter().cycle().take(RECORD)),
                    "record {n} of writer {writer} was flushed and is not what was written"
                );
            }
        }
        println!("records flushed before the kill and read back, per writer: {acks:?}");
        Ok(())
    }
    .await;
    if stopped {
        signal(pid, nix::sys::signal::Signal::SIGCONT)?;
    }
    stop(&mut child, pid).await;
    result
}

/// How many records of each writer were acknowledged: they are in order, so the last whole
/// line of a writer names them all.
fn acknowledged(path: &Path) -> Result<Vec<usize>> {
    let text = std::fs::read_to_string(path)?;
    let whole = text.rfind('\n').map_or("", |end| &text[..end]);
    let mut records = vec![0; 8];
    for line in whole.lines() {
        let words: Vec<_> = line.split_whitespace().collect();
        let ["ack", writer, n] = words[..] else {
            anyhow::bail!("the writers printed {line:?}");
        };
        records[writer.parse::<usize>()? - 1] = n.parse::<usize>()? + 1;
    }
    Ok(records)
}

fn path_str(path: &Path) -> Result<&str> {
    path.to_str().context("a path that is not UTF-8")
}

/// Gone, or a zombie that its stopped parent has not collected: either way its files are closed.
fn is_dead(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat
            .rsplit(')')
            .next()
            .is_some_and(|rest| rest.trim_start().starts_with('Z')),
        Err(_) => true,
    }
}
