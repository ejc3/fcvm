//! In-place VM reboot resilience (RFC #625 follow-on).
//!
//! A guest `reboot` must behave exactly like a disk-only clone cold boot: the VM
//! relaunches in place from the same provisioned disk and comes back healthy, with
//! the container's writable layer ("the work") preserved and its identity
//! regenerated. The fcvm process (and therefore its PID) stays stable across the
//! reboot, only the VMM child restarts.
//!
//! Both VM lifecycle paths are covered:
//!   * fresh `podman run` boot (`--no-snapshot` pins the run_vm_loop path)
//!   * snapshot-restored clone (`snapshot run --snapshot`, the snapshot.rs path)

#![cfg(feature = "integration-slow")]

mod common;

use anyhow::{Context, Result};
use std::time::{Duration, Instant};

/// True if the process is alive and not a zombie.
fn process_alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .map(|s| !s.contains(") Z "))
        .unwrap_or(false)
}

/// True when `after` is a machine-id that differs from the one read before the reboot.
fn machine_id_regenerated(before: &str, after: &str) -> bool {
    let (before, after) = (before.trim(), after.trim());
    !before.is_empty() && !after.is_empty() && after != before
}

/// The regeneration witness must compare against a real pre-reboot machine-id. An empty baseline,
/// which a failed read produced through `unwrap_or_default()`, made any machine-id read after the
/// reboot count as regenerated, including one from a VM that never rebooted (CodeRabbit on #921).
#[test]
fn a_regenerated_machine_id_needs_a_real_baseline() {
    let before = "0123456789abcdef0123456789abcdef";
    let after = "fedcba9876543210fedcba9876543210\n";
    assert!(machine_id_regenerated(before, after));
    assert!(!machine_id_regenerated(before, before));
    assert!(!machine_id_regenerated(before, ""));
    assert!(
        !machine_id_regenerated("", after),
        "an empty pre-reboot machine-id witnesses nothing"
    );
    assert!(
        !machine_id_regenerated("\n", after),
        "a blank pre-reboot machine-id witnesses nothing"
    );
}

/// Reboot the guest and assert the SAME fcvm process relaunches it in place:
/// machine-id regenerates (positive witness of the re-boot), health recovers,
/// and the container's writable layer survives.
async fn reboot_and_assert_relaunch(pid: u32, token: &str) -> Result<()> {
    let mid_before = common::exec_in_vm(pid, &["cat", "/etc/machine-id"])
        .await
        .context("reading the machine-id before the reboot")?;
    anyhow::ensure!(
        !mid_before.trim().is_empty(),
        "the machine-id read before the reboot is empty, so a regenerated one cannot be told apart"
    );

    // `reboot` goes through systemd, which starts fcvm-reboot-notify.service
    // (WantedBy=reboot.target) -> fc-agent --notify-reboot -> host relaunches
    // the VMM in place. The exec dies mid-command as the VM resets.
    let _ = common::exec_in_vm(pid, &["reboot"]).await;

    let deadline = Instant::now() + Duration::from_secs(150);
    let mut recovered = false;
    while Instant::now() < deadline {
        assert!(
            process_alive(pid),
            "fcvm process (pid {pid}) must stay alive across an in-place reboot"
        );
        if let Ok(mid) = common::exec_in_vm(pid, &["cat", "/etc/machine-id"]).await {
            if machine_id_regenerated(&mid_before, &mid) {
                recovered = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    assert!(
        recovered,
        "VM did not relaunch with a regenerated machine-id after reboot \
         (in-place reboot relaunch failed)"
    );

    // Health recovers through the normal monitor path.
    common::poll_health_by_pid(pid, 60).await?;

    // The container restarts shortly AFTER the VM relaunches (fc-agent regenerates
    // identity before `podman start`), so poll until the captured container is
    // running again and carries the preserved writable layer.
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let last = match common::exec_in_container(pid, &["cat", "/work.txt"]).await {
            Ok(out) if out.contains(token) => break,
            Ok(out) => out,
            Err(e) => e.to_string(),
        };
        assert!(
            Instant::now() < deadline,
            "container did not come back with preserved work after reboot; last: {last}"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    Ok(())
}

/// Whether a reader holds a snapshot's memory file in use (`uffd::release`).
fn memory_file_in_use(snapshot: &str) -> Result<bool> {
    marked_in_use(
        &fcvm::paths::snapshot_dir()
            .join(snapshot)
            .join("memory.bin"),
    )
}

/// Whether some process holds a shared `flock` on `path`: the mark a memory server or a
/// File-backed restore's VM manager takes (`uffd::mark_in_use`).
///
/// Not by asking for the lock: a refused exclusive lock cannot tell a reader's shared mark
/// from a release pass, which holds an idle file exclusively, and any test that starts a
/// memory server runs a pass over the shared snapshot directory. Not from /proc/locks
/// either: it names a lock by superblock and inode number, and the btrfs subvolumes of one
/// store share a superblock while a subvolume snapshot keeps its parent's inode numbers, so
/// a reader of a parent or sibling snapshot's memory file would read as a mark on this one
/// (`a_mark_is_found_on_its_own_file_only`). Each process's descriptors are matched to this
/// file by path and inode, and `/proc/<pid>/fdinfo/<fd>` lists the locks held through that
/// descriptor itself. Only readlink and reads of /proc are used, so a wedged mount
/// elsewhere cannot stall the scan.
fn marked_in_use(path: &std::path::Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;

    let want =
        std::fs::canonicalize(path).with_context(|| format!("resolving {}", path.display()))?;
    let ino = std::fs::metadata(&want)?.ino();
    let mut scanned_self = false;
    for process in std::fs::read_dir("/proc")?.flatten() {
        let name = process.file_name();
        let Some(pid) = name
            .to_str()
            .filter(|n| n.bytes().all(|b| b.is_ascii_digit()))
        else {
            continue;
        };
        // A process can exit, or deny us its descriptors, between the listing and the read.
        let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
            continue;
        };
        if pid == std::process::id().to_string() {
            scanned_self = true;
        }
        for fd in fds.flatten() {
            if std::fs::read_link(fd.path()).ok().as_deref() != Some(want.as_path()) {
                continue;
            }
            let fd_name = fd.file_name();
            let Ok(info) = std::fs::read_to_string(format!(
                "/proc/{pid}/fdinfo/{}",
                fd_name.to_string_lossy()
            )) else {
                continue;
            };
            if fd_holds_shared_flock(&info, ino) {
                return Ok(true);
            }
        }
    }
    // A scan that could not read even its own descriptors has looked at nothing.
    anyhow::ensure!(
        scanned_self,
        "could not read /proc/self/fd; the scan saw nothing"
    );
    Ok(false)
}

/// Whether an fdinfo listing is for inode `ino` and holds a shared `flock` through that
/// descriptor. Its lock lines read `lock:\t1: FLOCK  ADVISORY  READ <pid> <maj>:<min>:<ino> 0 EOF`.
fn fd_holds_shared_flock(info: &str, ino: u64) -> bool {
    let same_inode = info
        .lines()
        .find_map(|line| line.strip_prefix("ino:"))
        .is_none_or(|value| value.trim().parse::<u64>().ok() == Some(ino));
    same_inode
        && info.lines().any(|line| {
            let Some(lock) = line.strip_prefix("lock:") else {
                return false;
            };
            let fields: Vec<&str> = lock.split_whitespace().collect();
            matches!(fields.as_slice(), [_, "FLOCK", _, "READ", ..])
        })
}

/// A release pass (`uffd::release`) holds every idle memory file exclusively around one
/// `posix_fadvise` call, and any test that starts a memory server runs one over the shared
/// snapshot directory. That lock is not a reader's mark. In CI run 43447084079 a pass of
/// another test's server held this suite's files from 15:36:35.897 to 15:36:36.392, and
/// `test_restored_clone_reboot_comes_back_healthy` checked just after 15:36:36.05 that its clone's
/// mark had gone, read the pass's lock as the mark, and failed.
#[test]
fn a_release_pass_holding_a_memory_file_is_not_a_mark() -> Result<()> {
    let root = fcvm::paths::data_dir();
    std::fs::create_dir_all(&root).with_context(|| format!("creating {}", root.display()))?;
    let dir = tempfile::tempdir_in(&root)?;
    let path = dir.path().join("memory.bin");
    std::fs::write(&path, b"memory")?;
    assert!(!marked_in_use(&path)?, "an unlocked file is not marked");

    let pass = std::fs::File::open(&path)?;
    pass.lock()?;
    assert!(
        !marked_in_use(&path)?,
        "a release pass holding the file exclusively was read as a reader's mark"
    );
    drop(pass);

    let reader = std::fs::File::open(&path)?;
    reader.lock_shared()?;
    assert!(marked_in_use(&path)?, "a reader's shared mark was not seen");
    drop(reader);
    assert!(!marked_in_use(&path)?, "a dropped mark was still seen");
    Ok(())
}

/// A diff snapshot is staged as a btrfs subvolume snapshot of its parent
/// (`stage_from_parent_subvolume`), so the two memory files share a superblock and an inode
/// number. A reader's mark on one must not read as a mark on the other.
#[test]
fn a_mark_is_found_on_its_own_file_only() -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let root = fcvm::paths::data_dir();
    std::fs::create_dir_all(&root).with_context(|| format!("creating {}", root.display()))?;
    let dir = tempfile::tempdir_in(&root)?;
    let btrfs = |args: &[&std::ffi::OsStr]| -> Result<()> {
        let out = std::process::Command::new("btrfs").args(args).output()?;
        anyhow::ensure!(
            out.status.success(),
            "btrfs {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(())
    };
    let parent = dir.path().join("parent");
    let child = dir.path().join("child");
    btrfs(&["subvolume".as_ref(), "create".as_ref(), parent.as_os_str()])
        .context("the snapshot store must be btrfs, which is where this collision happens")?;
    std::fs::write(parent.join("memory.bin"), b"memory")?;
    let made = btrfs(&[
        "subvolume".as_ref(),
        "snapshot".as_ref(),
        parent.as_os_str(),
        child.as_os_str(),
    ]);
    let result = made.and_then(|()| {
        let (a, b) = (parent.join("memory.bin"), child.join("memory.bin"));
        anyhow::ensure!(
            std::fs::metadata(&a)?.ino() == std::fs::metadata(&b)?.ino(),
            "the subvolume snapshot gave its memory file a new inode number, so this test \
             no longer exercises the collision"
        );
        let reader = std::fs::File::open(&b)?;
        reader.lock_shared()?;
        anyhow::ensure!(
            !marked_in_use(&a)?,
            "a mark on the child snapshot's memory file read as a mark on the parent's"
        );
        anyhow::ensure!(marked_in_use(&b)?, "the child's own mark was not seen");
        Ok(())
    });
    for subvolume in [&child, &parent] {
        if subvolume.exists() {
            let _ = btrfs(&[
                "subvolume".as_ref(),
                "delete".as_ref(),
                subvolume.as_os_str(),
            ]);
        }
    }
    result
}

/// Write a marker into the container's writable layer and verify it.
/// The exec helper already wraps argv in `sh -c "<joined>"`, so pass the redirect
/// as plain tokens (a nested `sh -c` would double-wrap).
async fn write_work_marker(pid: u32, token: &str) -> Result<()> {
    common::exec_in_container(pid, &["echo", token, ">", "/work.txt"]).await?;
    let got = common::exec_in_container(pid, &["cat", "/work.txt"]).await?;
    anyhow::ensure!(
        got.contains(token),
        "container should hold the marker file, got: {got}"
    );
    Ok(())
}

/// Fresh-boot path: `podman run --no-snapshot` pins the run_vm_loop lifecycle
/// (no snapshot-cache divert), so this exercises the podman reboot branch.
#[tokio::test]
async fn test_vm_reboot_comes_back_healthy_and_preserves_work() -> Result<()> {
    let (name, _clone, _snap, _serve) = common::unique_names("reboot");

    let (mut child, pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &name,
            "--no-snapshot",
            "nginx:alpine",
        ],
        "reboot-base",
    )
    .await?;
    common::poll_health_by_pid(pid, 120).await?;

    let token = format!("reboot-token-{}", std::process::id());
    write_work_marker(pid, &token).await?;

    reboot_and_assert_relaunch(pid, &token).await?;

    common::kill_process(pid).await;
    let _ = child.kill().await;
    Ok(())
}

/// A normal Cloud Hypervisor VM must consume reboot intent before its final exit.
// Host-Root CI provisions Cloud Hypervisor; container-test-all does not.
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_cloud_hypervisor_reboot_recovers_and_then_exits() -> Result<()> {
    fcvm::commands::common::find_cloud_hypervisor()
        .context("CH reboot test requires the backend")?;
    let (name, _, _, _) = common::unique_names("ch-reboot");
    let (mut child, pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &name,
            "--hypervisor",
            "cloud-hypervisor",
            "--no-snapshot",
            "nginx:alpine",
            "sh",
            "-c",
            "while [ ! -e /stop ]; do sleep 1; done",
        ],
        "ch-reboot-base",
    )
    .await?;
    let result = async {
        common::poll_health_by_pid(pid, 120).await?;
        let token = format!("ch-reboot-token-{pid}");
        write_work_marker(pid, &token).await?;
        reboot_and_assert_relaunch(pid, &token).await?;

        // The exec response may disappear when its container exits; the process
        // exit below proves the stop marker was consumed and the final boot ended.
        let _ = common::exec_in_container(pid, &["touch", "/stop"]).await;
        let status = tokio::time::timeout(Duration::from_secs(60), child.wait())
            .await
            .context("CH VM did not terminate after its container exited")??;
        anyhow::ensure!(status.success(), "CH VM final exit must be zero: {status}");
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if child.try_wait()?.is_none() {
        common::kill_process(pid).await;
        let _ = child.kill().await;
    }
    result
}

/// A cached Cloud Hypervisor `podman run` reboots in place like a cold one. The second run
/// restores the first one's pre-start snapshot, so it is supervised by the restore path,
/// which relaunched only Firecracker clones: a guest reboot there ended the run.
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_cloud_hypervisor_cached_run_reboots_in_place() -> Result<()> {
    fcvm::commands::common::find_cloud_hypervisor()
        .context("CH reboot test requires the backend")?;
    let (first, second, token, _) = common::unique_names("ch-reboot-cached");
    let script = format!("echo {token}; while [ ! -e /stop ]; do sleep 1; done");
    let args = |name: &str| -> Vec<String> {
        [
            "podman",
            "run",
            "--name",
            name,
            "--hypervisor",
            "cloud-hypervisor",
            "nginx:alpine",
            "sh",
            "-c",
            &script,
        ]
        .iter()
        .map(|arg| arg.to_string())
        .collect()
    };

    let first_args = args(&first);
    let first_args: Vec<&str> = first_args.iter().map(String::as_str).collect();
    let (mut child, pid, log) =
        common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(&first_args, &[]).await?;
    let created = async {
        common::poll_health_by_pid(pid, 180).await?;
        let deadline = Instant::now() + Duration::from_secs(120);
        while !std::fs::read_to_string(&log)
            .unwrap_or_default()
            .contains("Pre-start snapshot created successfully")
        {
            anyhow::ensure!(
                Instant::now() < deadline,
                "the first run took no pre-start snapshot ({})",
                log.display()
            );
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    common::kill_process(pid).await;
    let _ = child.kill().await;
    created?;

    let second_args = args(&second);
    let second_args: Vec<&str> = second_args.iter().map(String::as_str).collect();
    let (mut child, pid, log) =
        common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(&second_args, &[]).await?;
    let result = async {
        common::poll_health_by_pid(pid, 120).await?;
        anyhow::ensure!(
            std::fs::read_to_string(&log)?.contains("Pre-start snapshot hit"),
            "the second run did not restore the first one's snapshot ({})",
            log.display()
        );
        let marker = format!("ch-reboot-cached-token-{pid}");
        write_work_marker(pid, &marker).await?;
        reboot_and_assert_relaunch(pid, &marker).await?;
        let _ = common::exec_in_container(pid, &["touch", "/stop"]).await;
        let status = tokio::time::timeout(Duration::from_secs(60), child.wait())
            .await
            .context("the cached CH VM did not terminate after its container exited")??;
        anyhow::ensure!(
            status.success(),
            "the cached CH VM's final exit must be zero: {status}"
        );
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if child.try_wait()?.is_none() {
        common::kill_process(pid).await;
        let _ = child.kill().await;
    }
    result
}

/// Data-disk preservation: an in-place reboot must NOT rebuild --disk-dir
/// images from the host directory — guest writes to the data disk live only in
/// the per-VM image and would be silently destroyed (confirmed review finding).
#[tokio::test]
async fn test_vm_reboot_preserves_disk_dir_writes() -> Result<()> {
    let (name, _clone, _snap, _serve) = common::unique_names("reboot-disk");

    // Host directory seeding the data disk.
    let host_dir =
        std::path::PathBuf::from(format!("/tmp/fcvm-reboot-disk-{}", std::process::id()));
    std::fs::create_dir_all(&host_dir)?;
    std::fs::write(host_dir.join("seed.txt"), "seed\n")?;

    let disk_spec = format!("{}:/data", host_dir.display());
    let (mut child, pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &name,
            "--no-snapshot",
            "--disk-dir",
            &disk_spec,
            "nginx:alpine",
        ],
        "reboot-disk-base",
    )
    .await?;
    common::poll_health_by_pid(pid, 120).await?;

    // Write onto the data disk from inside the VM (lives ONLY in disk-dir-0.raw),
    // and fsync via remount-cycle-free sync so it reaches the image.
    let token = format!("disk-token-{}", std::process::id());
    common::exec_in_vm(pid, &["echo", &token, ">", "/data/guest-write.txt"]).await?;
    common::exec_in_vm(pid, &["sync"]).await?;
    let before = common::exec_in_vm(pid, &["cat", "/data/guest-write.txt"]).await?;
    assert!(
        before.contains(&token),
        "guest write missing before reboot: {before}"
    );

    // Reboot; wait for the relaunch (machine-id change is the positive witness).
    let mid_before = common::exec_in_vm(pid, &["cat", "/etc/machine-id"])
        .await
        .context("reading the machine-id before the reboot")?;
    anyhow::ensure!(
        !mid_before.trim().is_empty(),
        "the machine-id read before the reboot is empty, so a regenerated one cannot be told apart"
    );
    let _ = common::exec_in_vm(pid, &["reboot"]).await;
    let deadline = Instant::now() + Duration::from_secs(150);
    loop {
        assert!(
            process_alive(pid),
            "fcvm process must stay alive across the reboot"
        );
        if let Ok(mid) = common::exec_in_vm(pid, &["cat", "/etc/machine-id"]).await {
            if machine_id_regenerated(&mid_before, &mid) {
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "VM did not relaunch after reboot"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    common::poll_health_by_pid(pid, 60).await?;

    // THE assertion: the guest's data-disk write survived the relaunch (the disk
    // image was re-attached, not rebuilt from the host directory).
    let after = common::exec_in_vm(pid, &["cat", "/data/guest-write.txt"]).await?;
    assert!(
        after.contains(&token),
        "guest write to --disk-dir was destroyed by the reboot relaunch: {after}"
    );
    // The seeded file is still there too.
    let seed = common::exec_in_vm(pid, &["cat", "/data/seed.txt"]).await?;
    assert!(
        seed.contains("seed"),
        "seed file missing after reboot: {seed}"
    );

    common::kill_process(pid).await;
    let _ = child.kill().await;
    let _ = std::fs::remove_dir_all(&host_dir);
    Ok(())
}

/// Snapshot-restore path: a clone restored via `snapshot run --snapshot` must
/// also relaunch in place on guest reboot (the snapshot.rs run loop).
#[tokio::test]
async fn test_restored_clone_reboot_comes_back_healthy() -> Result<()> {
    let (name, clone_name, snap, _serve) = common::unique_names("reboot-clone");

    // Baseline VM; write the marker BEFORE the snapshot so the captured disk
    // carries it into the clone.
    let (mut child, pid) = common::spawn_fcvm_with_logs(
        &["podman", "run", "--name", &name, "nginx:alpine"],
        "reboot-clone-base",
    )
    .await?;
    common::poll_health_by_pid(pid, 120).await?;

    let token = format!("reboot-clone-token-{}", std::process::id());
    write_work_marker(pid, &token).await?;

    common::create_snapshot_by_pid(pid, &snap)
        .await
        .context("creating full snapshot")?;

    // Source no longer needed; the clone restores from the snapshot files.
    common::kill_process(pid).await;
    let _ = child.kill().await;

    // Direct-file restore (no serve process needed).
    let (mut clone_child, clone_pid) = common::spawn_fcvm_with_logs(
        &[
            "snapshot",
            "run",
            "--snapshot",
            &snap,
            "--name",
            &clone_name,
        ],
        "reboot-clone-c1",
    )
    .await?;
    common::poll_health_by_pid(clone_pid, 120).await?;

    // The restored clone carries the marker (memory+disk restore).
    let restored = common::exec_in_container(clone_pid, &["cat", "/work.txt"]).await?;
    assert!(
        restored.contains(&token),
        "restored clone missing the marker file: {restored}"
    );

    // The File-backed VMM maps the snapshot's memory file and no memory server runs, so
    // its VM manager holds the mark a release pass looks for (#1068).
    assert!(
        memory_file_in_use(&snap)?,
        "a File-backed clone's snapshot memory file is not marked in use"
    );

    reboot_and_assert_relaunch(clone_pid, &token).await?;

    // The relaunch is a cold boot from the clone's disk and maps no snapshot: the mark
    // went with the restored VMM, though the same fcvm process runs on.
    assert!(
        !memory_file_in_use(&snap)?,
        "the restored VMM's memory mark outlived it across a reboot relaunch"
    );

    common::kill_process(clone_pid).await;
    let _ = clone_child.kill().await;
    let _ = std::fs::remove_dir_all(fcvm::paths::snapshot_dir().join(&snap));
    Ok(())
}

/// The guest's default route, empty when it has none.
#[cfg(feature = "privileged-tests")]
async fn default_route(pid: u32) -> Result<String> {
    common::exec_in_vm(pid, &["/usr/sbin/ip", "-4", "route", "show", "default"])
        .await
        .map(|route| route.trim().to_string())
}

/// A bridged clone that reboots keeps the default route its snapshot's guest had. The
/// relaunch once named the clone's own veth address as the gateway, which is outside the
/// guest's subnet, and the guest came back with no route out (#3269).
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_bridged_clone_reboot_keeps_its_default_route() -> Result<()> {
    let (name, clone_name, snap, _serve) = common::unique_names("reboot-bridged");
    let (mut child, pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &name,
            "--network",
            "bridged",
            common::TEST_IMAGE,
        ],
        "reboot-bridged-base",
    )
    .await?;
    common::poll_health_by_pid(pid, 120).await?;
    let token = format!("reboot-bridged-token-{}", std::process::id());
    write_work_marker(pid, &token).await?;
    common::create_snapshot_by_pid(pid, &snap)
        .await
        .context("creating the snapshot")?;
    common::kill_process(pid).await;
    let _ = child.wait().await;

    let (mut clone, clone_pid) = common::spawn_fcvm_with_logs(
        &[
            "snapshot",
            "run",
            "--snapshot",
            &snap,
            "--name",
            &clone_name,
        ],
        "reboot-bridged-clone",
    )
    .await?;
    common::poll_health_by_pid(clone_pid, 120).await?;
    let before = default_route(clone_pid).await?;
    assert!(
        before.starts_with("default via 172.30."),
        "the restored clone's default route: {before:?}"
    );

    reboot_and_assert_relaunch(clone_pid, &token).await?;
    let after = default_route(clone_pid).await?;
    // The boot sets the route from the kernel command line, so only the next hop compares.
    let next_hop = |route: &str| route.split_whitespace().nth(2).map(str::to_string);
    assert_eq!(
        next_hop(&after),
        next_hop(&before),
        "the rebooted clone's default route: {after:?}, before: {before:?}"
    );

    common::kill_process(clone_pid).await;
    let _ = clone.wait().await;
    let _ = std::fs::remove_dir_all(fcvm::paths::snapshot_dir().join(&snap));
    Ok(())
}

/// A clone restored from a snapshot of a `--balloon` VM keeps its balloon device
/// across a guest reboot. The relaunch is a cold boot from the clone's disk, and it
/// used to attach no balloon device whatever the source VM had (#1052). The source
/// here also has `--free-page-reporting`, and the relaunch has to attach the device
/// with that switch too: Firecracker takes it only when the device is attached.
#[tokio::test]
async fn test_restored_clone_reboot_keeps_its_balloon() -> Result<()> {
    const BALLOON_MIB: u32 = 64;
    let balloon = BALLOON_MIB.to_string();
    let (name, clone_name, snap, _serve) = common::unique_names("reboot-balloon");

    // --no-snapshot makes the source a cold boot, so what its state records comes
    // from its own --balloon. A cache hit would copy the cached snapshot's record,
    // and a snapshot written by an older build has none.
    let (mut child, pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &name,
            "--no-snapshot",
            "--balloon",
            &balloon,
            "--free-page-reporting",
            "nginx:alpine",
        ],
        "reboot-balloon-base",
    )
    .await?;
    let token = format!("reboot-balloon-token-{}", std::process::id());
    let snapshotted = async {
        common::poll_health_by_pid(pid, 120).await?;
        // Control for the instrument: the source reports the target it booted with.
        let source = common::balloon_stats_by_pid(pid)
            .await
            .context("reading the source VM's balloon")?;
        anyhow::ensure!(
            source.target_mib == BALLOON_MIB,
            "the source VM's balloon target is {} MiB, not the {BALLOON_MIB} it was started with",
            source.target_mib
        );
        // reboot_and_assert_relaunch looks for the marker in the clone.
        write_work_marker(pid, &token).await?;
        common::create_snapshot_by_pid(pid, &snap)
            .await
            .context("creating full snapshot")
    }
    .await;
    // The clone restores from the snapshot files, with the source gone.
    common::kill_process(pid).await;
    let _ = child.kill().await;

    let result = async {
        snapshotted?;
        let (mut clone_child, clone_pid) = common::spawn_fcvm_with_logs(
            &[
                "snapshot",
                "run",
                "--snapshot",
                &snap,
                "--name",
                &clone_name,
            ],
            "reboot-balloon-c1",
        )
        .await?;
        let checked = async {
            common::poll_health_by_pid(clone_pid, 120).await?;
            // Second control: the memory restore brings the device back from the
            // VMM state, so the clone has it before the reboot.
            let restored = common::balloon_stats_by_pid(clone_pid)
                .await
                .context("reading the restored clone's balloon before the reboot")?;
            anyhow::ensure!(
                restored.target_mib == BALLOON_MIB,
                "the restored clone's balloon target is {} MiB before the reboot, not {BALLOON_MIB}",
                restored.target_mib
            );
            // Third control: the restored device offers free page reporting, as the
            // source's did, so what the relaunch attaches is the only thing in doubt.
            let restored_device = common::firecracker_client_by_pid(clone_pid)
                .await?
                .balloon_device()
                .await
                .context("reading the restored clone's balloon device before the reboot")?;
            anyhow::ensure!(
                restored_device.is_some_and(|device| device.free_page_reporting),
                "control: the restored clone's balloon device is {restored_device:?} before \
                 the reboot, without the free page reporting its source was booted with"
            );

            // reboot_and_assert_relaunch reports a failed relaunch by panicking. It runs
            // as its own task, so the panic comes back here as an error and the clone
            // and the snapshot are still cleaned up below.
            let relaunch_token = token.clone();
            tokio::spawn(async move {
                reboot_and_assert_relaunch(clone_pid, &relaunch_token).await
            })
            .await
            .context("the relaunch check panicked")??;

            let rebooted = common::balloon_stats_by_pid(clone_pid)
                .await
                .context("reading the clone's balloon after the reboot")?;
            anyhow::ensure!(
                rebooted.target_mib == BALLOON_MIB,
                "the rebooted clone's balloon target is {} MiB, not the source's {BALLOON_MIB}",
                rebooted.target_mib
            );
            // Firecracker reports what the device it was asked to attach offers.
            let relaunched = common::firecracker_client_by_pid(clone_pid)
                .await?
                .balloon_device()
                .await
                .context("reading the rebooted clone's balloon device")?;
            anyhow::ensure!(
                relaunched.is_some_and(|device| device.free_page_reporting),
                "the rebooted clone's balloon device is {relaunched:?}: the relaunch dropped \
                 the free page reporting its source was booted with"
            );
            let state = fcvm::state::StateManager::new(fcvm::paths::state_dir())
                .load_state_by_pid(clone_pid)
                .await
                .context("loading the clone's state")?;
            anyhow::ensure!(
                state.config.balloon_mib == Some(BALLOON_MIB),
                "the clone's state records balloon target {:?}, not Some({BALLOON_MIB})",
                state.config.balloon_mib
            );
            Ok(())
        }
        .await;
        common::kill_process(clone_pid).await;
        let _ = clone_child.kill().await;
        checked
    }
    .await;
    let _ = std::fs::remove_dir_all(fcvm::paths::snapshot_dir().join(&snap));
    result
}

/// The status register of the guest's balloon device, as the guest's virtio bus
/// shows it. The balloon is the virtio device whose ID is 5. A device its driver
/// brought up reads 0x0f: ACKNOWLEDGE, DRIVER, DRIVER_OK and FEATURES_OK.
/// Firecracker adds 0x40, DEVICE_NEEDS_RESET, to one it could not activate.
async fn guest_balloon_status(pid: u32) -> Result<u32> {
    let printed = common::exec_in_vm(
        pid,
        &[r#"for d in /sys/bus/virtio/devices/virtio*; do if [ "$(/usr/bin/cat $d/device)" = 0x0005 ]; then /usr/bin/cat $d/status; fi; done"#],
    )
    .await
    .context("reading the status of the guest's balloon device")?;
    let status = printed.trim();
    u32::from_str_radix(status.trim_start_matches("0x"), 16).with_context(|| {
        format!("the guest's balloon device status reads {status:?}, not one hex number")
    })
}

/// A memory snapshot is refused for a VM whose guest left its reporting balloon
/// inactive, whoever asks for it. Nothing fails such a VM early when it is a
/// restored clone that relaunched after a guest reboot: the relaunch is a cold
/// boot with the clone's free page reporting switch and with extra kernel
/// arguments from the clone process's `FCVM_BOOT_ARGS`, and no balloon check
/// follows it. Here that environment has `init_on_free=1`, which makes the guest
/// refuse the feature, and Firecracker then leaves the device inactive.
/// `fcvm snapshot create` on the relaunched clone has to fail with the error that
/// names the flag and the cause, leave no snapshot directory, and leave the VM
/// running. A snapshot of it would hand the inactive device to every run restored
/// from it.
#[tokio::test]
async fn test_snapshot_of_a_vm_with_an_inactive_reporting_balloon_is_refused() -> Result<()> {
    let (name, clone_name, snap, _serve) = common::unique_names("fpr-save-check");
    let refused_snap = format!("{snap}-refused");
    let snapshots = fcvm::paths::snapshot_dir();

    // --no-snapshot makes the source a cold boot with the switch. Its kernel
    // command line is the default one, so its guest brings the balloon up and its
    // snapshot is taken.
    let (mut child, pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &name,
            "--no-snapshot",
            "--balloon",
            "0",
            "--free-page-reporting",
            "nginx:alpine",
        ],
        "fpr-save-check-base",
    )
    .await?;
    let token = format!("fpr-save-check-token-{}", std::process::id());
    let snapshotted = async {
        common::poll_health_by_pid(pid, 120).await?;
        // reboot_and_assert_relaunch looks for the marker in the clone.
        write_work_marker(pid, &token).await?;
        common::create_snapshot_by_pid(pid, &snap)
            .await
            .context("creating the source VM's snapshot")
    }
    .await;
    // The clone restores from the snapshot files, with the source gone.
    common::kill_process(pid).await;
    let _ = child.kill().await;

    let result = async {
        snapshotted?;
        // The clone process's environment is where its relaunch takes extra kernel
        // arguments from. The restore itself boots no kernel.
        let (mut clone_child, clone_pid, _log) = common::spawn_fcvm_with_env_and_log_path(
            &[
                "snapshot",
                "run",
                "--snapshot",
                &snap,
                "--name",
                &clone_name,
            ],
            &[("FCVM_BOOT_ARGS", "init_on_free=1")],
        )
        .await?;
        let checked = async {
            common::poll_health_by_pid(clone_pid, 120).await?;
            // reboot_and_assert_relaunch reports a failed relaunch by panicking. It runs
            // as its own task, so the panic comes back here as an error and the clone
            // and the snapshots are still cleaned up below.
            let relaunch_token = token.clone();
            tokio::spawn(
                async move { reboot_and_assert_relaunch(clone_pid, &relaunch_token).await },
            )
            .await
            .context("the relaunch check panicked")??;

            // Controls: the relaunched guest booted with the argument, and its
            // balloon device is not one its driver brought up.
            let cmdline = common::exec_in_vm(clone_pid, &["/usr/bin/cat /proc/cmdline"])
                .await
                .context("reading the relaunched guest's command line")?;
            anyhow::ensure!(
                cmdline.contains("init_on_free=1"),
                "control: the relaunched guest's command line has no init_on_free=1: {}",
                cmdline.trim()
            );
            let status = guest_balloon_status(clone_pid).await?;
            anyhow::ensure!(
                status != 0x0f,
                "control: the relaunched guest's balloon device status is {status:#04x}: the \
                 guest brought the device up, so this VM has no inactive balloon to refuse"
            );

            let mut wrong = Vec::new();
            match common::create_snapshot_by_pid(clone_pid, &refused_snap).await {
                Ok(()) => wrong.push(format!(
                    "`fcvm snapshot create` saved a snapshot of a VM whose guest left its \
                     balloon device inactive (device status {status:#04x})"
                )),
                Err(error) => {
                    let message = format!("{error:#}");
                    let named = message.lines().any(|line| {
                        ["--free-page-reporting", "init_on_free"]
                            .iter()
                            .all(|part| line.contains(part))
                    });
                    if !named {
                        wrong.push(format!(
                            "the refused snapshot's error does not name --free-page-reporting \
                             and init_on_free on one line: {message}"
                        ));
                    }
                    let left: Vec<String> = std::fs::read_dir(&snapshots)
                        .with_context(|| format!("listing {}", snapshots.display()))?
                        .filter_map(|entry| entry.ok())
                        .filter(|entry| entry.path().is_dir())
                        .map(|entry| entry.file_name().to_string_lossy().into_owned())
                        .filter(|entry| entry.starts_with(&refused_snap))
                        .collect();
                    if !left.is_empty() {
                        wrong.push(format!(
                            "the refused snapshot left {left:?} in {}",
                            snapshots.display()
                        ));
                    }
                }
            }
            // The refusal comes with the VM paused, and the VM is resumed after it.
            let deadline = Instant::now() + Duration::from_secs(30);
            while let Err(error) = common::exec_in_vm(clone_pid, &["/usr/bin/true"]).await {
                if Instant::now() >= deadline {
                    wrong.push(format!(
                        "the VM does not answer 30s after `fcvm snapshot create` returned: \
                         {error:#}"
                    ));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            anyhow::ensure!(wrong.is_empty(), "{}", wrong.join("\n"));
            Ok(())
        }
        .await;
        common::kill_process(clone_pid).await;
        let _ = clone_child.kill().await;
        checked
    }
    .await;
    for dir in [
        snap.clone(),
        refused_snap.clone(),
        format!("{refused_snap}.creating"),
    ] {
        let _ = std::fs::remove_dir_all(snapshots.join(dir));
    }
    result
}

/// The document the host serves on a VM's boot-plan vsock port, or None when nothing
/// listens there. A guest that connects to that port reads the same document, with
/// the host time of its own connection.
async fn served_boot_plan(pid: u32) -> Result<Option<serde_json::Value>> {
    use tokio::io::AsyncReadExt;

    let state = fcvm::state::StateManager::new(fcvm::paths::state_dir())
        .load_state_by_pid(pid)
        .await
        .with_context(|| format!("loading the state of fcvm process {pid}"))?;
    let base = state
        .config
        .vsock_socket_path
        .context("the VM's state records no vsock socket path")?;
    let socket = format!(
        "{}_{}",
        base.display(),
        fcvm::commands::common::VSOCK_BOOTPLAN_PORT
    );
    let mut stream = match tokio::net::UnixStream::connect(&socket).await {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(None)
        }
        Err(error) => return Err(error).with_context(|| format!("connecting to {socket}")),
    };
    let mut bytes = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut bytes))
        .await
        .with_context(|| format!("{socket} accepted and sent no complete document in 5s"))?
        .with_context(|| format!("reading {socket}"))?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .with_context(|| format!("{socket} served something that is not JSON"))
}

/// A restored clone that rebooted keeps running after a snapshot of it, and that
/// snapshot restores.
///
/// A restore serves its epoch to the guest on the boot-plan vsock port. The agent
/// of a guest that then reboots has handled no epoch, and it reads that port
/// whenever its snapshot boundary is armed, which a snapshot does. If the
/// restore's listener were still up after the relaunch, a snapshot would hand the
/// relaunched guest the old epoch: it would run the restore sequence on a VM that
/// was not restored, fail, and shut down.
#[tokio::test]
async fn test_snapshot_of_a_relaunched_clone_leaves_it_running() -> Result<()> {
    let (name, clone_name, snap, _serve) = common::unique_names("relaunch-snap");
    let second_snap = format!("{snap}-b");
    let second_clone_name = format!("{clone_name}-b");
    let snapshots = fcvm::paths::snapshot_dir();
    let token = format!("relaunch-snap-token-{}", std::process::id());

    let (mut child, pid) = common::spawn_fcvm_with_logs(
        &["podman", "run", "--name", &name, "nginx:alpine"],
        "relaunch-snap-base",
    )
    .await?;
    let snapshotted = async {
        common::poll_health_by_pid(pid, 120).await?;
        // reboot_and_assert_relaunch looks for the marker in the clone.
        write_work_marker(pid, &token).await?;
        common::create_snapshot_by_pid(pid, &snap)
            .await
            .context("creating the source VM's snapshot")
    }
    .await;
    // The clones restore from the snapshot files, with the source gone.
    common::kill_process(pid).await;
    let _ = child.kill().await;

    let result = async {
        snapshotted?;
        let (mut clone_child, clone_pid) = common::spawn_fcvm_with_logs(
            &[
                "snapshot",
                "run",
                "--snapshot",
                &snap,
                "--name",
                &clone_name,
            ],
            "relaunch-snap-clone",
        )
        .await?;
        let checked = async {
            common::poll_health_by_pid(clone_pid, 120).await?;
            // Control: the restored clone's port serves the restore's epoch, so a
            // document without one after the relaunch is not a blind probe.
            let served = served_boot_plan(clone_pid).await?;
            anyhow::ensure!(
                served
                    .as_ref()
                    .and_then(|document| document.get("restore-epoch"))
                    .is_some_and(|epoch| epoch.is_string()),
                "control: the restored clone's boot-plan port serves no restore-epoch: {served:?}"
            );

            // reboot_and_assert_relaunch reports a failed relaunch by panicking. It runs
            // as its own task, so the panic comes back here as an error and the clone
            // and the snapshots are still cleaned up below.
            let relaunch_token = token.clone();
            tokio::spawn(
                async move { reboot_and_assert_relaunch(clone_pid, &relaunch_token).await },
            )
            .await
            .context("the relaunch check panicked")??;

            let mut wrong = Vec::new();
            // The relaunch serves the new guest's boot plan on the port (the guest steps
            // its clock from it), and that document must not carry the restore's epoch.
            match served_boot_plan(clone_pid).await? {
                None => wrong.push(
                    "after the relaunch the host serves no boot plan on the boot-plan port, \
                     which the relaunched guest steps its clock from"
                        .to_string(),
                ),
                Some(document) if document.get("restore-epoch").is_some() => wrong.push(format!(
                    "after the relaunch the host still serves the restore's epoch on the \
                         boot-plan port: {document}"
                )),
                Some(_) => {}
            }
            if let Err(error) = common::create_snapshot_by_pid(clone_pid, &second_snap).await {
                wrong.push(format!(
                    "creating a snapshot of the relaunched clone: {error:#}"
                ));
                return Ok((wrong, false));
            }
            let until = Instant::now() + Duration::from_secs(5);
            while Instant::now() < until {
                if !process_alive(clone_pid) {
                    wrong.push(
                        "the clone's fcvm process exited within 5s of the snapshot of it"
                            .to_string(),
                    );
                    break;
                }
                if let Err(error) = common::exec_in_vm(clone_pid, &["/usr/bin/true"]).await {
                    wrong.push(format!(
                        "the relaunched clone stopped answering exec within 5s of the snapshot \
                         of it: {error:#}"
                    ));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            Ok((wrong, true))
        }
        .await;
        common::kill_process(clone_pid).await;
        let _ = clone_child.kill().await;
        let (mut wrong, snapshotted): (Vec<String>, bool) = checked?;

        // Without a snapshot of the relaunched clone there is nothing to restore.
        if snapshotted {
            let (mut second_child, second_pid) = common::spawn_fcvm_with_logs(
                &[
                    "snapshot",
                    "run",
                    "--snapshot",
                    &second_snap,
                    "--name",
                    &second_clone_name,
                ],
                "relaunch-snap-clone-b",
            )
            .await?;
            let restored = async {
                common::poll_health_by_pid(second_pid, 120).await?;
                let work = common::exec_in_container(second_pid, &["cat", "/work.txt"]).await?;
                anyhow::ensure!(
                    work.contains(&token),
                    "it does not hold the marker file: {work}"
                );
                Ok(())
            }
            .await;
            common::kill_process(second_pid).await;
            let _ = second_child.kill().await;
            if let Err(error) = restored {
                wrong.push(format!(
                    "a clone restored from the relaunched clone's snapshot: {error:#}"
                ));
            }
        }
        anyhow::ensure!(wrong.is_empty(), "{}", wrong.join("\n"));
        Ok(())
    }
    .await;
    for dir in [
        snap.clone(),
        second_snap.clone(),
        format!("{second_snap}.creating"),
    ] {
        let _ = std::fs::remove_dir_all(snapshots.join(dir));
    }
    result
}

/// A clone restored through a memory server stops depending on that server once
/// its guest has rebooted: the relaunch is a cold boot from the clone's disk. The
/// server's exit must leave it running.
///
/// The clone's process watches its server, so that a clone with unserved pages is
/// failed and not left frozen. If that watch outlived the relaunch, the server's
/// exit would fail a VM that has no page left for the server to serve.
#[tokio::test]
async fn test_memory_server_clone_outlives_its_server_after_a_reboot() -> Result<()> {
    let (name, clone_name, snap, _serve) = common::unique_names("reboot-served");
    let snapshots = fcvm::paths::snapshot_dir();
    let token = format!("reboot-served-token-{}", std::process::id());

    let (mut child, pid) = common::spawn_fcvm_with_logs(
        &["podman", "run", "--name", &name, "nginx:alpine"],
        "reboot-served-base",
    )
    .await?;
    let snapshotted = async {
        common::poll_health_by_pid(pid, 120).await?;
        // reboot_and_assert_relaunch looks for the marker in the clone.
        write_work_marker(pid, &token).await?;
        common::create_snapshot_by_pid(pid, &snap)
            .await
            .context("creating the source VM's snapshot")
    }
    .await;
    // The clone restores from the snapshot files, with the source gone.
    common::kill_process(pid).await;
    let _ = child.kill().await;

    let result = async {
        snapshotted?;
        let (mut serve_child, serve_pid) = common::start_memory_server(&snap).await?;
        let served = async {
            let (mut clone_child, clone_pid) = common::spawn_clone(serve_pid, &clone_name).await?;
            let checked = async {
                common::poll_health_by_pid(clone_pid, 120).await?;
                // Control: before the reboot the clone belongs to the server.
                let state = fcvm::state::StateManager::new(fcvm::paths::state_dir())
                    .load_state_by_pid(clone_pid)
                    .await
                    .context("loading the clone's state")?;
                anyhow::ensure!(
                    state.config.serve_pid == Some(serve_pid),
                    "control: the clone's state names memory server {:?}, not {serve_pid}",
                    state.config.serve_pid
                );

                // reboot_and_assert_relaunch reports a failed relaunch by panicking. It
                // runs as its own task, so the panic comes back here as an error and
                // the clone, the server and the snapshot are still cleaned up below.
                let relaunch_token = token.clone();
                tokio::spawn(async move {
                    reboot_and_assert_relaunch(clone_pid, &relaunch_token).await
                })
                .await
                .context("the relaunch check panicked")??;

                // The server stops. Its shutdown leaves this clone alone: the relaunch
                // took the clone out of the server's list.
                common::kill_process(serve_pid).await;
                let deadline = Instant::now() + Duration::from_secs(20);
                while process_alive(serve_pid) {
                    anyhow::ensure!(
                        Instant::now() < deadline,
                        "the memory server (pid {serve_pid}) is still running 20s after it was \
                         told to stop"
                    );
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }

                let until = Instant::now() + Duration::from_secs(5);
                while Instant::now() < until {
                    anyhow::ensure!(
                        process_alive(clone_pid),
                        "the clone's fcvm process exited within 5s of its memory server's exit"
                    );
                    common::exec_in_vm(clone_pid, &["/usr/bin/true"])
                        .await
                        .context(
                            "the relaunched clone stopped answering exec within 5s of its \
                             memory server's exit",
                        )?;
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                Ok(())
            }
            .await;
            common::kill_process(clone_pid).await;
            let _ = clone_child.kill().await;
            checked
        }
        .await;
        common::kill_process(serve_pid).await;
        let _ = serve_child.kill().await;
        served
    }
    .await;
    let _ = std::fs::remove_dir_all(snapshots.join(&snap));
    result
}
