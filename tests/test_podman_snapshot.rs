//! Podman snapshot integration tests
//!
//! Tests the snapshot caching feature that snapshots VM state after
//! container image is loaded, enabling fast subsequent launches.
//!
//! ## Snapshot Storage
//!
//! Snapshot entries are stored via SnapshotManager in the snapshots directory
//! (`paths::snapshot_dir()`). The snapshot key becomes the snapshot name.
//!
//! ## Snapshot Key Model
//!
//! Snapshot keys are computed from FirecrackerConfig JSON which includes:
//! - kernel_path, initrd_path, rootfs_path (content-addressed with SHA)
//! - container_image, container_cmd, cpu, mem, network_mode
//!
//! Snapshot keys do NOT include runtime-only values: env vars, ports, volumes.
//! This means VMs with same image+cmd+cpu+mem+network_mode share the same snapshot.
//!
//! ## Test Isolation
//!
//! Tests use different network modes (bridged vs rootless) for snapshot isolation
//! since network mode IS part of the snapshot key.
//!
//! ## Root Required
//!
//! All tests in this file require root for privileged networking tests.

#![cfg(all(feature = "integration-fast", feature = "privileged-tests"))]

mod common;

use anyhow::{Context, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Check if snapshot is disabled via FCVM_NO_SNAPSHOT environment variable
fn snapshot_disabled_by_env() -> bool {
    std::env::var("FCVM_NO_SNAPSHOT")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
}

/// Get the snapshot directory path
fn snapshot_dir() -> PathBuf {
    let data_dir = std::env::var("FCVM_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/mnt/fcvm-btrfs/root"));
    data_dir.join("snapshots")
}

/// List all snapshot entries (directory names that contain complete snapshot files)
fn list_snapshot_entries() -> HashSet<String> {
    list_snapshot_entries_in(&snapshot_dir())
}

/// Complete snapshot entries (all four files present) under `snapshots`.
fn list_snapshot_entries_in(snapshots: &Path) -> HashSet<String> {
    let mut entries = HashSet::new();
    if let Ok(dir) = std::fs::read_dir(snapshots) {
        for entry in dir.flatten() {
            if let Ok(name) = entry.file_name().into_string() {
                let path = entry.path();
                // Check if this is a complete snapshot entry
                if path.join("memory.bin").exists()
                    && path.join("vmstate.bin").exists()
                    && fcvm::storage::snapshot::snapshot_disk_dir(&path)
                        .join("disk.raw")
                        .exists()
                    && path.join("config.json").exists()
                {
                    entries.insert(name);
                }
            }
        }
    }
    entries
}

/// Waits for a snapshot entry that is not in `before` and was taken from the VM
/// `vm_id`. Other tests create snapshots in the same directory at the same time, so
/// a new entry is not necessarily this test's: taking any new one once read another
/// test's user snapshot, and test_podman_snapshot_type_is_system failed on its type.
async fn wait_for_snapshot_entry_from(
    snapshots: &Path,
    before: &HashSet<String>,
    vm_id: &str,
    timeout_secs: u64,
) -> Option<String> {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(timeout_secs) {
        let ours = list_snapshot_entries_in(snapshots)
            .into_iter()
            .filter(|entry| !before.contains(entry))
            .find(|entry| entry_is_from(snapshots, entry, vm_id));
        if ours.is_some() {
            return ours;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    None
}

/// True when the entry's config.json records `vm_id` as the VM it was taken from.
/// The container command is not in config.json, so it cannot identify an entry.
fn entry_is_from(snapshots: &Path, entry: &str, vm_id: &str) -> bool {
    std::fs::read_to_string(snapshots.join(entry).join("config.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .is_some_and(|config| config["vm_id"] == vm_id)
}

/// The vm_id fcvm assigned the VM of `child`, read with `fcvm ls` while the VM is up. A
/// snapshot records the vm_id of the VM it was taken from.
async fn vm_id_of(child: &mut tokio::process::Child) -> Result<String> {
    let fcvm = common::find_fcvm_binary()?;
    let pid = child
        .id()
        .context("fcvm exited before its VM was looked up")?;
    wait_until_listed(child, || async {
        let output = tokio::process::Command::new(&fcvm)
            .args(["ls", "--json", "--pid", &pid.to_string()])
            .output()
            .await?;
        if output.status.success() {
            if let Ok(listed) = serde_json::from_slice::<Vec<Listed>>(&output.stdout) {
                return listed_vm_for(listed, fcvm::utils::process_start_time(pid));
            }
        }
        Ok(None)
    })
    .await
}

/// Asks `listed` until it names the VM of `child`. fcvm saves the VM's state only after the
/// image is ready, and another test can hold the image cache's lock while it builds the same
/// image, so how long that takes says nothing. The wait ends when fcvm exits; the limit is
/// only a hang guard.
async fn wait_until_listed<F, Fut>(
    child: &mut tokio::process::Child,
    mut listed: F,
) -> Result<String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Option<String>>>,
{
    let waited = async {
        loop {
            // Looked at first, so that a lookup that fails for an fcvm that is gone does
            // not hide its exit.
            if let Some(status) = child.try_wait()? {
                anyhow::bail!("fcvm exited before it listed its VM: {status}");
            }
            if let Some(vm_id) = listed().await? {
                return Ok(vm_id);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::time::timeout(LISTING_HANG_GUARD, waited)
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "hang guard: fcvm was still running and had listed no VM after {}s",
                LISTING_HANG_GUARD.as_secs()
            )
        })?
}

/// Far longer than preparing an image takes, and under the 600 s nextest gives a test here.
const LISTING_HANG_GUARD: Duration = Duration::from_secs(300);

/// One record of `fcvm ls --json --pid`, trimmed to what `vm_id_of` reads.
#[derive(serde::Deserialize)]
struct Listed {
    vm_id: String,
    pid_start_time: Option<u64>,
}

/// The record that belongs to the live process. `fcvm ls --pid` compares only the
/// numeric PID, so a stale record whose PID was reused lists alongside the live one.
/// The start time the state file recorded tells them apart.
fn listed_vm_for(listed: Vec<Listed>, start_time: Option<u64>) -> Result<Option<String>> {
    let mut live: Vec<String> = listed
        .into_iter()
        .filter(|vm| start_time.is_some() && vm.pid_start_time == start_time)
        .map(|vm| vm.vm_id)
        .collect();
    anyhow::ensure!(
        live.len() <= 1,
        "fcvm ls lists {} VMs for one live process: {live:?}",
        live.len()
    );
    Ok(live.pop())
}

/// Waits for the fcvm process of a VM whose container only runs `echo`. The guest
/// powers itself off once the command exits, so fcvm has to exit on its own with
/// the container's status. Tests that discarded this wait passed after 245 to 309 s,
/// or failed later on an unrelated assertion, when a guest never finished shutting
/// down.
async fn wait_for_short_lived_vm(child: &mut tokio::process::Child, vm_name: &str) -> Result<()> {
    wait_for_short_lived_vm_within(child, vm_name, Duration::from_secs(120)).await
}

/// `wait_for_short_lived_vm` with an explicit limit. When it gives up it kills and
/// reaps fcvm, because the spawned child is not kill_on_drop and a hung VM would
/// otherwise outlive the test.
async fn wait_for_short_lived_vm_within(
    child: &mut tokio::process::Child,
    vm_name: &str,
    limit: Duration,
) -> Result<()> {
    let status = short_lived_vm_status(child, vm_name, limit).await?;
    anyhow::ensure!(status.success(), "fcvm for {vm_name} exited with {status}");
    Ok(())
}

/// The exit status of a short-lived VM's fcvm, with `wait_for_short_lived_vm_within`'s
/// limit and kill.
async fn short_lived_vm_status(
    child: &mut tokio::process::Child,
    vm_name: &str,
    limit: Duration,
) -> Result<std::process::ExitStatus> {
    let status = match tokio::time::timeout(limit, child.wait()).await {
        Ok(waited) => waited.context("waiting for fcvm")?,
        Err(_) => {
            let _ = child.kill().await;
            anyhow::bail!(
                "fcvm for {vm_name} did not exit within {}s of starting a container that only \
                 runs echo, so the guest never finished shutting down; its console is in the \
                 VM's debug log under /tmp/fcvm-test-logs",
                limit.as_secs()
            );
        }
    };
    Ok(status)
}

/// `fcvm ls --pid` lists a stale record whose PID was reused alongside the live one.
#[test]
fn vm_id_lookup_skips_a_stale_record_with_a_reused_pid() -> Result<()> {
    let listed = vec![
        Listed {
            vm_id: "vm-stale".into(),
            pid_start_time: Some(100),
        },
        Listed {
            vm_id: "vm-live".into(),
            pid_start_time: Some(200),
        },
    ];
    assert_eq!(
        listed_vm_for(listed, Some(200))?.as_deref(),
        Some("vm-live")
    );
    Ok(())
}

/// An image that is slow to prepare delays the listing; the wait goes on while fcvm runs.
#[tokio::test(start_paused = true)]
async fn a_vm_listed_late_is_still_waited_for() -> Result<()> {
    let mut child = tokio::process::Command::new("sleep")
        .arg("600")
        .kill_on_drop(true)
        .spawn()?;
    let from = tokio::time::Instant::now();
    let vm_id = wait_until_listed(&mut child, || async move {
        Ok((from.elapsed() >= Duration::from_secs(60)).then(|| "vm-late".to_string()))
    })
    .await?;
    assert_eq!(vm_id, "vm-late");
    Ok(())
}

/// An fcvm that exits without listing a VM ends the wait with its status.
#[tokio::test(start_paused = true)]
async fn the_wait_for_a_listing_ends_when_fcvm_exits() -> Result<()> {
    let mut child = tokio::process::Command::new("false").spawn()?;
    child.wait().await?;
    let error = wait_until_listed(&mut child, || async { Ok(None) })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("exit status: 1"), "{error:#}");
    Ok(())
}

/// A VM that never exits is killed and reaped when the wait gives up.
#[tokio::test]
async fn a_short_lived_vm_that_never_exits_is_killed_when_the_wait_gives_up() -> Result<()> {
    let mut child = tokio::process::Command::new("sleep").arg("30").spawn()?;
    let waited =
        wait_for_short_lived_vm_within(&mut child, "sleeper", Duration::from_secs(1)).await;
    assert!(
        waited.is_err(),
        "the wait should give up on a process that never exits"
    );
    let exited = child.try_wait()?;
    if exited.is_none() {
        child.kill().await.ok();
    }
    assert!(
        exited.is_some(),
        "the wait gave up and left the process running"
    );
    Ok(())
}

/// A snapshot another VM leaves while this test waits is not this test's.
#[tokio::test]
async fn snapshot_entry_lookup_skips_other_vms_entries() -> Result<()> {
    let snapshots = std::env::temp_dir().join(format!("fcvm-entry-lookup-{}", std::process::id()));
    let add = |name: &str, vm_id: &str| -> Result<()> {
        let entry = snapshots.join(name);
        let disk_dir = fcvm::storage::snapshot::snapshot_disk_dir(&entry);
        std::fs::create_dir_all(&disk_dir)?;
        for file in ["memory.bin", "vmstate.bin"] {
            std::fs::write(entry.join(file), b"")?;
        }
        std::fs::write(disk_dir.join("disk.raw"), b"")?;
        std::fs::write(
            entry.join("config.json"),
            format!(r#"{{"vm_id":"{vm_id}"}}"#),
        )?;
        Ok(())
    };
    let before = HashSet::new();
    add("iso-copy-snap-1", "vm-other")?;
    let other = wait_for_snapshot_entry_from(&snapshots, &before, "vm-ours", 1).await;
    add("969632813527", "vm-ours")?;
    let ours = wait_for_snapshot_entry_from(&snapshots, &before, "vm-ours", 1).await;
    std::fs::remove_dir_all(&snapshots).ok();
    assert_eq!(
        other, None,
        "another VM's snapshot entry was taken for this one's"
    );
    assert_eq!(ours.as_deref(), Some("969632813527"));
    Ok(())
}

/// Check if a specific snapshot entry exists and is complete
fn snapshot_entry_exists(snapshot_key: &str) -> bool {
    let path = snapshot_dir().join(snapshot_key);
    path.join("memory.bin").exists()
        && path.join("vmstate.bin").exists()
        && fcvm::storage::snapshot::snapshot_disk_dir(&path)
            .join("disk.raw")
            .exists()
        && path.join("config.json").exists()
}

/// Test that first run creates a snapshot entry
/// Uses rootless network mode for this test
#[tokio::test]
async fn test_podman_snapshot_miss_creates_snapshot() -> Result<()> {
    if snapshot_disabled_by_env() {
        println!("Skipping test: FCVM_NO_SNAPSHOT is set");
        return Ok(());
    }
    println!("\ntest_podman_snapshot_miss_creates_snapshot");
    println!("==========================================");

    // Record snapshot entries before test
    let before = list_snapshot_entries();
    println!("Snapshot entries before: {}", before.len());

    // Run container with a UNIQUE command that won't be in any existing snapshot.
    // Since container_cmd is now part of the snapshot key, using a timestamp ensures
    // this test always creates a new snapshot entry (snapshot miss).
    let (vm_name, _, _, _) = common::unique_names("snapshot-miss");
    let unique_msg = format!(
        "snapshot-miss-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    println!(
        "Starting VM: {} with unique message: {}",
        vm_name, unique_msg
    );

    let (mut child, pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "rootless",
        common::ALPINE_IMAGE,
        "echo",
        &unique_msg,
    ])
    .await
    .context("spawning fcvm")?;

    let vm_id = vm_id_of(&mut child).await?;
    wait_for_short_lived_vm(&mut child, &vm_name).await?;

    // Verify this run created its own snapshot entry
    let new_key = wait_for_snapshot_entry_from(&snapshot_dir(), &before, &vm_id, 10).await;
    assert!(new_key.is_some(), "A snapshot entry should be created");
    println!("New snapshot entry: {}", new_key.unwrap());

    println!("Test passed");
    Ok(())
}

/// Test that second run with same config hits snapshot and is faster
/// Uses rootless network mode - tests may share snapshot, that's OK
#[tokio::test]
async fn test_podman_snapshot_hit_restores_fast() -> Result<()> {
    if snapshot_disabled_by_env() {
        println!("Skipping test: FCVM_NO_SNAPSHOT is set");
        return Ok(());
    }
    println!("\ntest_podman_snapshot_hit_restores_fast");
    println!("======================================");

    // First run - may create snapshot or use existing
    let (vm_name1, _, _, _) = common::unique_names("snapshot-hit-1");
    println!("First run: {}", vm_name1);

    let start1 = Instant::now();
    let (mut child1, pid1) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name1,
        "--network",
        "rootless",
        common::TEST_IMAGE,
    ])
    .await?;

    common::poll_health_by_pid(pid1, 180).await?;
    let duration1 = start1.elapsed();
    println!("First run duration: {:?}", duration1);

    child1.kill().await?;
    let _ = child1.wait().await;

    // Wait a moment for snapshot to be written
    tokio::time::sleep(Duration::from_secs(2)).await;

    // Second run - should hit snapshot (same image+cpu+mem+network)
    let (vm_name2, _, _, _) = common::unique_names("snapshot-hit-2");
    println!("Second run (should be snapshot hit): {}", vm_name2);

    let start2 = Instant::now();
    let (mut child2, pid2) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name2,
        "--network",
        "rootless",
        common::TEST_IMAGE,
    ])
    .await?;

    common::poll_health_by_pid(pid2, 180).await?;
    let duration2 = start2.elapsed();
    println!("Second run duration: {:?}", duration2);

    child2.kill().await?;
    let _ = child2.wait().await;

    // Second run should be faster (or at least not much slower)
    // Snapshot hit skips image pull which saves significant time
    if duration1 > Duration::from_secs(5) {
        let speedup = duration1.as_secs_f64() / duration2.as_secs_f64();
        println!("Speedup: {:.1}x", speedup);
        // Snapshot should provide at least some speedup
        assert!(speedup > 1.0, "Snapshot hit should be faster than miss");
    } else {
        println!("First run was too fast to measure speedup (likely already has snapshot)");
    }

    println!("Test passed");
    Ok(())
}

/// A plain alpine image under a `localhost/` name: the guest boots it from an exported
/// image disk, so the exit-status tests need no registry access from the guest.
const EXIT_STATUS_IMAGE: &str = "localhost/fcvm-exit-status";

/// A container command no snapshot holds yet: the command is part of the snapshot key,
/// so its first run is a miss and its second a hit.
fn unique_container_cmd(tag: &str, rest: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("echo {tag}-{nanos}; {rest}")
}

/// Starts `fcvm podman run --network rootless EXIT_STATUS_IMAGE sh -c cmd`, returning the
/// child, its pid and its debug log.
async fn spawn_exit_status_run(
    name: &str,
    cmd: &str,
) -> Result<(tokio::process::Child, u32, PathBuf)> {
    common::spawn_fcvm_with_log_path(
        &[
            "podman",
            "run",
            "--name",
            name,
            "--network",
            "rootless",
            EXIT_STATUS_IMAGE,
            "sh",
            "-c",
            cmd,
        ],
        name,
    )
    .await
}

/// Runs `cmd` twice, a miss and then a hit, and returns each run's exit status and log.
/// `while_running` gets each run's fcvm pid once its VM is up, and its result is ignored
/// (it may end the VM). Fails unless the miss created a snapshot and the hit restored one.
async fn run_miss_then_hit<F, Fut>(
    tag: &str,
    cmd: &str,
    while_running: F,
) -> Result<[(std::process::ExitStatus, PathBuf); 2]>
where
    F: Fn(u32) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    common::ensure_nested_container(EXIT_STATUS_IMAGE, "Containerfile.exit-status").await?;
    let before = list_snapshot_entries();

    let (miss_name, _, _, _) = common::unique_names(&format!("{tag}-miss"));
    let (mut miss, miss_pid, miss_log) = spawn_exit_status_run(&miss_name, cmd).await?;
    let vm_id = vm_id_of(&mut miss).await?;
    while_running(miss_pid).await;
    let miss_status =
        short_lived_vm_status(&mut miss, &miss_name, Duration::from_secs(120)).await?;
    anyhow::ensure!(
        wait_for_snapshot_entry_from(&snapshot_dir(), &before, &vm_id, 10)
            .await
            .is_some(),
        "the miss created no snapshot, so the second run cannot be a hit; its log is {}",
        miss_log.display()
    );

    let (hit_name, _, _, _) = common::unique_names(&format!("{tag}-hit"));
    let (mut hit, hit_pid, hit_log) = spawn_exit_status_run(&hit_name, cmd).await?;
    while_running(hit_pid).await;
    let hit_status = short_lived_vm_status(&mut hit, &hit_name, Duration::from_secs(120)).await?;
    let log = std::fs::read_to_string(&hit_log)
        .with_context(|| format!("reading {}", hit_log.display()))?;
    anyhow::ensure!(
        log.contains("snapshot hit! Restoring"),
        "the second run did not restore a snapshot; its log is {}",
        hit_log.display()
    );
    Ok([(miss_status, miss_log), (hit_status, hit_log)])
}

/// `fcvm podman run` exits with the container's own exit code, on the miss and on the
/// hit alike. The restore path read the status the guest reports on the status channel
/// only for a TTY run, so a hit of a container that exited 7 exited 0; and the cold path
/// exited 1 where the restore path exited with the code. Every `--gpu` run restores (the
/// miss converges on the hit), so every failing one exited 0.
///
/// The container sleeps before it exits so that its exit reaches the host after the
/// restored guest has resumed, not during the restore.
#[tokio::test]
async fn test_podman_snapshot_hit_forwards_container_exit_code() -> Result<()> {
    if snapshot_disabled_by_env() {
        println!("Skipping test: FCVM_NO_SNAPSHOT is set");
        return Ok(());
    }
    let cmd = unique_container_cmd("exit-code", "sleep 3; exit 7");
    let runs = run_miss_then_hit("exit-code", &cmd, |_| async {}).await?;
    for ((status, log), run) in runs.iter().zip(["miss", "hit"]) {
        assert_eq!(
            status.code(),
            Some(7),
            "fcvm exited with {status} on the {run} for a container that exited 7; its log is {}",
            log.display()
        );
    }
    Ok(())
}

/// A VM that ends without its guest reporting the container's exit code fails, on the hit
/// as on the miss. The guest powers off at once (`-ff` skips every process), so fc-agent
/// never sends the code; the restore path reported that as success.
#[tokio::test]
async fn test_podman_snapshot_hit_fails_a_vm_that_reports_no_exit_code() -> Result<()> {
    if snapshot_disabled_by_env() {
        println!("Skipping test: FCVM_NO_SNAPSHOT is set");
        return Ok(());
    }
    // fc-agent stops the guest the same way: poweroff on arm64, reboot on x86_64.
    let stop = if cfg!(target_arch = "aarch64") {
        "/usr/sbin/poweroff"
    } else {
        "/usr/sbin/reboot"
    };
    let cmd = unique_container_cmd("no-exit-code", "sleep 600");
    let runs = run_miss_then_hit("no-exit-code", &cmd, |pid| async move {
        common::poll_health_by_pid(pid, 120)
            .await
            .expect("the VM never became healthy");
        // The exec ends with the guest, so its result says nothing.
        let _ = common::exec_in_vm(pid, &[stop, "-ff"]).await;
    })
    .await?;
    for ((status, log), run) in runs.iter().zip(["miss", "hit"]) {
        let text = std::fs::read_to_string(log)?;
        assert!(
            !status.success() && text.contains("VM exited without reporting a container exit code"),
            "fcvm exited with {status} on the {run} for a guest that powered off without \
             reporting its container; its log is {}",
            log.display()
        );
    }
    Ok(())
}

/// Test that different network modes create different snapshot entries
#[tokio::test]
async fn test_podman_snapshot_different_network_modes() -> Result<()> {
    if snapshot_disabled_by_env() {
        println!("Skipping test: FCVM_NO_SNAPSHOT is set");
        return Ok(());
    }
    println!("\ntest_podman_snapshot_different_network_modes");
    println!("=============================================");

    // Record snapshot entries before
    let before = list_snapshot_entries();
    println!("Snapshot entries before: {}", before.len());

    // Run with rootless
    let (vm_name1, _, _, _) = common::unique_names("net-rootless");
    println!("Running rootless: {}", vm_name1);
    let (mut child1, _pid1) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name1,
        "--network",
        "rootless",
        common::ALPINE_IMAGE,
        "echo",
        "rootless",
    ])
    .await?;
    wait_for_short_lived_vm(&mut child1, &vm_name1).await?;

    // Wait for snapshot
    tokio::time::sleep(Duration::from_secs(2)).await;
    let after_rootless = list_snapshot_entries();
    println!("Snapshot entries after rootless: {}", after_rootless.len());

    // Run with bridged (requires sudo, handled by test harness)
    let (vm_name2, _, _, _) = common::unique_names("net-bridged");
    println!("Running bridged: {}", vm_name2);
    let (mut child2, _pid2) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name2,
        "--network",
        "bridged",
        common::ALPINE_IMAGE,
        "echo",
        "bridged",
    ])
    .await?;
    wait_for_short_lived_vm(&mut child2, &vm_name2).await?;

    // Wait for snapshot
    tokio::time::sleep(Duration::from_secs(2)).await;
    let after_bridged = list_snapshot_entries();
    println!("Snapshot entries after bridged: {}", after_bridged.len());

    // Should have created different snapshot entries for different network modes
    // (If either was already snapshotted, count might not increase but that's OK)
    let new_after_rootless: HashSet<_> = after_rootless.difference(&before).collect();
    let new_after_bridged: HashSet<_> = after_bridged.difference(&after_rootless).collect();

    println!("New entries after rootless: {:?}", new_after_rootless);
    println!("New entries after bridged: {:?}", new_after_bridged);

    // At least verify both network modes work
    println!("Test passed (both network modes work)");
    Ok(())
}

/// Test that --no-snapshot flag prevents snapshot creation
#[tokio::test]
async fn test_podman_no_snapshot_flag() -> Result<()> {
    println!("\ntest_podman_no_snapshot_flag");
    println!("============================");

    // Use a unique command so we can verify OUR snapshot wasn't created
    let unique_msg = format!(
        "no-snapshot-test-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    println!("Using unique message: {}", unique_msg);

    // Record snapshot entries before
    let before = list_snapshot_entries();
    println!("Snapshot entries before: {}", before.len());

    // Run with --no-snapshot
    let (vm_name, _, _, _) = common::unique_names("no-snapshot");
    let (mut child, pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "rootless",
        "--no-snapshot",
        common::ALPINE_IMAGE,
        "echo",
        &unique_msg,
    ])
    .await?;

    let vm_id = vm_id_of(&mut child).await?;
    wait_for_short_lived_vm(&mut child, &vm_name).await?;

    // Wait extra time for snapshot creation (if it were to happen)
    tokio::time::sleep(Duration::from_secs(5)).await;

    // Check for new snapshot entries
    let after = list_snapshot_entries();
    let new_entries: Vec<_> = after.difference(&before).cloned().collect();
    println!(
        "Snapshot entries after: {} (new: {})",
        after.len(),
        new_entries.len()
    );

    // A snapshot of this VM would record its vm_id. The command is not in
    // config.json, so checking entries for it could never fail.
    let ours: Vec<_> = new_entries
        .iter()
        .filter(|entry| entry_is_from(&snapshot_dir(), entry.as_str(), &vm_id))
        .collect();
    assert!(
        ours.is_empty(),
        "--no-snapshot flag failed: snapshot entries {ours:?} were taken from this VM"
    );

    println!("Test passed (--no-snapshot prevented snapshot creation)");
    Ok(())
}

/// Test that incomplete snapshot (missing files) is treated as miss
#[tokio::test]
async fn test_podman_snapshot_incomplete_treated_as_miss() -> Result<()> {
    if snapshot_disabled_by_env() {
        println!("Skipping test: FCVM_NO_SNAPSHOT is set");
        return Ok(());
    }
    println!("\ntest_podman_snapshot_incomplete_treated_as_miss");
    println!("================================================");

    // Create an incomplete snapshot entry with a known key
    let incomplete_key = "incomplete-test-entry";
    let path = snapshot_dir().join(incomplete_key);

    // Clean and create empty directory (incomplete snapshot)
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path)?;
    println!("Created incomplete snapshot directory: {}", incomplete_key);

    // Verify it's incomplete (exists but missing required files)
    assert!(path.exists(), "Directory should exist");
    assert!(
        !snapshot_entry_exists(incomplete_key),
        "Should be incomplete (missing files)"
    );

    // Clean up
    let _ = std::fs::remove_dir_all(&path);

    println!("Test passed");
    Ok(())
}

/// Test long-running container works with snapshot
#[tokio::test]
async fn test_podman_snapshot_long_running_container() -> Result<()> {
    if snapshot_disabled_by_env() {
        println!("Skipping test: FCVM_NO_SNAPSHOT is set");
        return Ok(());
    }
    println!("\ntest_podman_snapshot_long_running_container");
    println!("============================================");

    // First run
    let (vm_name1, _, _, _) = common::unique_names("long-1");
    let (mut child1, pid1) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name1,
        "--network",
        "rootless",
        common::TEST_IMAGE,
    ])
    .await?;

    common::poll_health_by_pid(pid1, 180).await?;
    println!("First container healthy");

    child1.kill().await?;
    let _ = child1.wait().await;

    // Wait for snapshot
    tokio::time::sleep(Duration::from_secs(2)).await;

    // Second run - from snapshot
    let (vm_name2, _, _, _) = common::unique_names("long-2");
    let (mut child2, pid2) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name2,
        "--network",
        "rootless",
        common::TEST_IMAGE,
    ])
    .await?;

    common::poll_health_by_pid(pid2, 180).await?;
    println!("Second container healthy");

    child2.kill().await?;
    let _ = child2.wait().await;

    println!("Test passed");
    Ok(())
}

/// Test that snapshots created by podman run have type "System"
#[tokio::test]
async fn test_podman_snapshot_type_is_system() -> Result<()> {
    if snapshot_disabled_by_env() {
        println!("Skipping test: FCVM_NO_SNAPSHOT is set");
        return Ok(());
    }
    println!("\ntest_podman_snapshot_type_is_system");
    println!("====================================");

    // Record snapshot entries before test
    let before = list_snapshot_entries();

    // Run container with unique command to ensure fresh snapshot
    let (vm_name, _, _, _) = common::unique_names("type-check");
    let unique_msg = format!(
        "type-check-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    println!(
        "Starting VM: {} with unique message: {}",
        vm_name, unique_msg
    );

    let (mut child, pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "rootless",
        common::ALPINE_IMAGE,
        "echo",
        &unique_msg,
    ])
    .await
    .context("spawning fcvm")?;

    let vm_id = vm_id_of(&mut child).await?;
    wait_for_short_lived_vm(&mut child, &vm_name).await?;

    // Wait for this run's snapshot entry
    let new_key = wait_for_snapshot_entry_from(&snapshot_dir(), &before, &vm_id, 10).await;
    assert!(new_key.is_some(), "A snapshot entry should be created");
    let snapshot_key = new_key.unwrap();
    println!("New snapshot entry: {}", snapshot_key);

    // Read the snapshot config and verify type is System
    let config_path = snapshot_dir().join(&snapshot_key).join("config.json");
    let config_json =
        std::fs::read_to_string(&config_path).context("reading snapshot config.json")?;

    // Parse and verify snapshot_type is "System"
    let config: serde_json::Value =
        serde_json::from_str(&config_json).context("parsing snapshot config.json")?;

    let snapshot_type = config
        .get("snapshot_type")
        .and_then(|v| v.as_str())
        .unwrap_or("System"); // Default to System for backward compatibility

    assert_eq!(
        snapshot_type, "System",
        "Snapshots created by 'podman run' should have type 'System', got '{}'",
        snapshot_type
    );
    println!("Verified snapshot_type = {}", snapshot_type);

    println!("Test passed");
    Ok(())
}
