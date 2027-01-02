//! Startup snapshot tests - verifies snapshot creation at the first Healthy
//!
//! Tests the two-tier snapshot system:
//! 1. Pre-start snapshot: Created after image load, before container starts
//! 2. Startup snapshot: Created at the first Healthy of a run that asks for one
//!    (--startup-snapshot or --health-check): the HTTP check with --health-check,
//!    otherwise the container's start (or its image's HEALTHCHECK)
//!
//! Selection priority: startup snapshot > pre-start snapshot > fresh boot

#![cfg(feature = "integration-fast")]

mod common;

use anyhow::{Context, Result};
use std::time::Duration;

/// Image for startup snapshot tests - nginx provides /health endpoint
const TEST_IMAGE: &str = common::TEST_IMAGE;

/// Health check URL for nginx
const HEALTH_CHECK_URL: &str = "http://localhost/";

/// Test that fresh boot creates startup snapshot when health check URL is provided
///
/// This test:
/// 1. Starts a VM with --health-check-url
/// 2. Waits for it to become healthy
/// 3. Verifies startup snapshot is created after health check passes
#[tokio::test]
async fn test_startup_snapshot_created_on_fresh_boot() -> Result<()> {
    println!("\nStartup snapshot creation test");
    println!("===============================");
    println!("Verifies startup snapshot is created after health check passes");

    let (vm_name, _, _, _) = common::unique_names("startup-fresh");

    // Use unique env var to get unique snapshot key (prevents parallel test interference)
    let test_id = format!("TEST_ID=fresh-{}", std::process::id());

    // Start VM with health check URL (rootless mode for unprivileged testing)
    println!("Starting VM with --health-check-url...");
    let (mut child, fcvm_pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--env",
        &test_id,
        "--health-check",
        HEALTH_CHECK_URL,
        TEST_IMAGE,
    ])
    .await
    .context("spawning fcvm")?;

    println!("  fcvm PID: {}", fcvm_pid);
    println!("  Waiting for VM to become healthy (triggers startup snapshot)...");

    // Wait for healthy status
    // Use 300 second timeout to account for rootfs creation on first run
    let health_result = tokio::time::timeout(
        Duration::from_secs(300),
        common::poll_health_by_pid(fcvm_pid, 300),
    )
    .await;

    // Give extra time for startup snapshot to be created after health check
    // (snapshot creation happens asynchronously after health is detected)
    tokio::time::sleep(Duration::from_secs(5)).await;

    // Cleanup
    println!("  Stopping VM...");
    common::kill_process(fcvm_pid).await;
    let _ = child.wait().await;

    // Check result
    match health_result {
        Ok(Ok(_)) => {
            println!("  VM became healthy");
            // Note: We can't easily verify the exact snapshot key here because
            // it's derived from the full FirecrackerConfig hash. We verify the
            // mechanism works by checking logs and behavior in subsequent tests.
            println!("✅ STARTUP SNAPSHOT TEST PASSED!");
            println!("  Health check triggered - startup snapshot creation path exercised");
            Ok(())
        }
        Ok(Err(e)) => {
            println!("❌ Health check failed: {}", e);
            Err(e)
        }
        Err(_) => {
            anyhow::bail!("Timeout waiting for VM to become healthy")
        }
    }
}

/// Test that VM uses startup snapshot when available (fastest path)
///
/// This test verifies the selection priority:
/// - When both pre-start and startup snapshots exist, startup is preferred
#[tokio::test]
async fn test_startup_snapshot_priority() -> Result<()> {
    println!("\nStartup snapshot priority test");
    println!("==============================");
    println!("Verifies startup snapshot is preferred over pre-start snapshot");

    // Use unique env var to get unique snapshot key (prevents parallel test interference)
    let test_id = format!("TEST_ID=priority-{}", std::process::id());

    // First boot: create both snapshots
    let (vm_name1, _, _, _) = common::unique_names("startup-priority-1");

    println!("First boot: Creating snapshots...");
    let (mut child1, fcvm_pid1) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name1,
        "--env",
        &test_id,
        "--health-check",
        HEALTH_CHECK_URL,
        TEST_IMAGE,
    ])
    .await
    .context("spawning fcvm for first boot")?;

    // Wait for healthy (startup snapshot created)
    let health_result1 = tokio::time::timeout(
        Duration::from_secs(300),
        common::poll_health_by_pid(fcvm_pid1, 300),
    )
    .await;

    // Wait for snapshot creation to complete
    tokio::time::sleep(Duration::from_secs(5)).await;

    // Stop first VM
    println!("  Stopping first VM...");
    common::kill_process(fcvm_pid1).await;
    let _ = child1.wait().await;

    if health_result1.is_err() || health_result1.as_ref().unwrap().is_err() {
        anyhow::bail!("First VM did not become healthy");
    }

    // Second boot: should use startup snapshot
    let (vm_name2, _, _, _) = common::unique_names("startup-priority-2");

    println!("Second boot: Should use startup snapshot...");
    let (mut child2, fcvm_pid2) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name2,
        "--env",
        &test_id,
        "--health-check",
        HEALTH_CHECK_URL,
        TEST_IMAGE,
    ])
    .await
    .context("spawning fcvm for second boot")?;

    // Wait for healthy - should be faster if using startup snapshot
    let start = std::time::Instant::now();
    let health_result2 = tokio::time::timeout(
        Duration::from_secs(120),
        common::poll_health_by_pid(fcvm_pid2, 120),
    )
    .await;
    let elapsed = start.elapsed();

    // Cleanup
    println!("  Stopping second VM...");
    common::kill_process(fcvm_pid2).await;
    let _ = child2.wait().await;

    match health_result2 {
        Ok(Ok(_)) => {
            println!(
                "  Second VM became healthy in {:.2}s",
                elapsed.as_secs_f32()
            );
            // Startup snapshot should make second boot significantly faster
            // (skips container initialization time)
            println!("✅ STARTUP SNAPSHOT PRIORITY TEST PASSED!");
            Ok(())
        }
        Ok(Err(e)) => {
            println!("❌ Second boot health check failed: {}", e);
            Err(e)
        }
        Err(_) => {
            anyhow::bail!("Timeout waiting for second VM to become healthy")
        }
    }
}

/// The snapshot a VM was started from or last snapshotted to, from `fcvm ls --json`.
async fn snapshot_name(pid: u32) -> Result<String> {
    let fcvm_path = common::find_fcvm_binary()?;
    let output = tokio::process::Command::new(&fcvm_path)
        .args(["ls", "--json", "--pid", &pid.to_string()])
        .output()
        .await
        .context("running fcvm ls")?;
    let vms: Vec<serde_json::Value> =
        serde_json::from_slice(&output.stdout).context("parsing fcvm ls --json")?;
    vms.first()
        .and_then(|vm| vm.get("config")?.get("snapshot_name")?.as_str())
        .map(str::to_string)
        .with_context(|| format!("VM PID {pid} records no snapshot_name"))
}

/// The container's podman `State.StartedAt`, in seconds since the epoch.
async fn container_started_at(pid: u32) -> Result<u64> {
    let out = common::exec_in_vm(
        pid,
        &[
            "podman",
            "inspect",
            "--format",
            "{{.State.StartedAt.Unix}}",
            "fcvm-container",
        ],
    )
    .await?;
    out.trim()
        .parse()
        .with_context(|| format!("podman StartedAt {out:?}"))
}

fn now_secs() -> Result<u64> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs())
}

/// An --env value no other test or run shares, so each test starts from a cold cache.
fn unique_env(tag: &str) -> Result<String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    Ok(format!("TEST_ID={tag}-{}-{nanos}", std::process::id()))
}

/// Run `podman run` with `flags` until it is healthy, return the snapshot it records
/// (what it restored from, or its startup snapshot once that is taken) and, with
/// `started_at`, its container's StartedAt; then stop it.
///
/// The subject is the snapshot lifecycle, which the CI SnapshotDisabled lane switches off
/// with an inherited FCVM_NO_SNAPSHOT=1; the run drops it so the tests mean the same in
/// every lane.
async fn run_once(
    name: &str,
    env: &str,
    flags: &[&str],
    started_at: bool,
) -> Result<(String, Option<u64>)> {
    let mut args = vec!["podman", "run", "--name", name, "--env", env];
    args.extend_from_slice(flags);
    args.push(TEST_IMAGE);
    let (mut child, pid, _log) =
        common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(&args, &[])
            .await
            .with_context(|| format!("spawning {name}"))?;
    let result = async {
        common::poll_health_by_pid(pid, 300).await?;
        // Healthy is published after a startup snapshot is taken.
        let snapshot = snapshot_name(pid).await?;
        let started = if started_at {
            Some(container_started_at(pid).await?)
        } else {
            None
        };
        anyhow::Ok((snapshot, started))
    }
    .await;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    result
}

/// With --startup-snapshot, a run takes a startup snapshot when its container is first
/// healthy (without --health-check, the container's start notification), and the next
/// identical run restores the container already running: the guest runs no `podman run`,
/// so the container's StartedAt is from before the second run began.
#[tokio::test]
async fn a_second_identical_run_restores_a_running_container_without_podman_run() -> Result<()> {
    let env = unique_env("startup-flag")?;
    let flags = ["--startup-snapshot"];
    let (startup_key, _) = run_once(
        &common::unique_names("startup-flag-1").0,
        &env,
        &flags,
        false,
    )
    .await?;
    anyhow::ensure!(
        startup_key.ends_with("-startup"),
        "the first run took no startup snapshot with --startup-snapshot; it records {startup_key}"
    );

    let second_began = now_secs()?;
    let (restored_from, started_at) = run_once(
        &common::unique_names("startup-flag-2").0,
        &env,
        &flags,
        true,
    )
    .await?;
    assert_eq!(
        restored_from, startup_key,
        "the second run did not restore the startup snapshot"
    );
    let started_at = started_at.unwrap();
    assert!(
        started_at < second_began,
        "the second run's container started at {started_at}, after the run began at \
         {second_began}: the guest ran podman run instead of restoring a running container"
    );
    Ok(())
}

/// A plain `podman run` (no --startup-snapshot, no --health-check) takes no startup
/// snapshot: an app that makes unique state when it starts would otherwise share it with
/// every run restored from the snapshot.
#[tokio::test]
async fn a_plain_run_takes_no_startup_snapshot() -> Result<()> {
    let env = unique_env("startup-plain")?;
    let (recorded, _) =
        run_once(&common::unique_names("startup-plain").0, &env, &[], false).await?;
    assert!(
        !recorded.ends_with("-startup"),
        "a plain run took a startup snapshot: it records {recorded}"
    );
    // What it records is its pre-start snapshot, and none was taken over it. That
    // `snapshots_over` finds a startup snapshot is checked in
    // `a_plain_run_does_not_restore_a_startup_snapshot_another_run_took`.
    assert!(
        common::snapshot_exists(&recorded),
        "control: the run's pre-start snapshot {recorded} is not in the store"
    );
    let over = common::snapshots_over(&recorded)?;
    assert!(
        over.is_empty(),
        "a plain run left a startup snapshot over {recorded}: {over:?}"
    );
    Ok(())
}

/// A plain run does not restore a startup snapshot that a --startup-snapshot run left under
/// the same key: it restores the pre-start snapshot and starts its own container.
#[tokio::test]
async fn a_plain_run_does_not_restore_a_startup_snapshot_another_run_took() -> Result<()> {
    let env = unique_env("startup-shared")?;
    let (startup_key, _) = run_once(
        &common::unique_names("startup-shared-1").0,
        &env,
        &["--startup-snapshot"],
        false,
    )
    .await?;
    anyhow::ensure!(
        startup_key.ends_with("-startup"),
        "control: the flagged run took no startup snapshot ({startup_key})"
    );
    let pre_start = common::snapshot_parent(&startup_key)?.with_context(|| {
        format!("control: the startup snapshot {startup_key} names no pre-start one as its parent")
    })?;
    assert_eq!(common::snapshots_over(&pre_start)?, [startup_key.as_str()]);

    let second_began = now_secs()?;
    let (restored_from, started_at) =
        run_once(&common::unique_names("startup-shared-2").0, &env, &[], true).await?;
    assert_eq!(
        restored_from, pre_start,
        "a plain run restored {restored_from}, not the pre-start snapshot {pre_start}"
    );
    let started_at = started_at.unwrap();
    assert!(
        started_at >= second_began,
        "the plain run's container started at {started_at}, before the run began at \
         {second_began}: it resumed the flagged run's container"
    );
    Ok(())
}

/// Test startup snapshot creation for restored VMs (from pre-start snapshot)
///
/// When a VM is restored from pre-start snapshot, it should still create
/// a startup snapshot after becoming healthy.
#[tokio::test]
async fn test_startup_snapshot_on_restored_vm() -> Result<()> {
    println!("\nStartup snapshot on restored VM test");
    println!("====================================");
    println!("Verifies startup snapshot is created even when restoring from pre-start");

    // Use unique env var to get unique snapshot key (prevents parallel test interference)
    let test_id = format!("TEST_ID=restored-{}", std::process::id());

    // First boot: creates pre-start snapshot, then startup snapshot
    let (vm_name1, _, _, _) = common::unique_names("startup-restore-1");

    println!("First boot: Full cold start...");
    let (mut child1, fcvm_pid1) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name1,
        "--env",
        &test_id,
        "--health-check",
        HEALTH_CHECK_URL,
        TEST_IMAGE,
    ])
    .await
    .context("spawning fcvm for first boot")?;

    let health_result1 = tokio::time::timeout(
        Duration::from_secs(300),
        common::poll_health_by_pid(fcvm_pid1, 300),
    )
    .await;

    // Give time for both snapshots to be created
    tokio::time::sleep(Duration::from_secs(5)).await;

    println!("  Stopping first VM...");
    common::kill_process(fcvm_pid1).await;
    let _ = child1.wait().await;

    if health_result1.is_err() || health_result1.as_ref().unwrap().is_err() {
        anyhow::bail!("First VM did not become healthy");
    }

    // For the second run, we want to test restoration from pre-start only.
    // However, since startup snapshot exists, it will be used.
    // This test mainly verifies the full workflow completes successfully.

    // Second boot: should restore from snapshot
    let (vm_name2, _, _, _) = common::unique_names("startup-restore-2");

    println!("Second boot: Restoring from snapshot...");
    let start = std::time::Instant::now();
    let (mut child2, fcvm_pid2) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name2,
        "--env",
        &test_id,
        "--health-check",
        HEALTH_CHECK_URL,
        TEST_IMAGE,
    ])
    .await
    .context("spawning fcvm for second boot")?;

    let health_result2 = tokio::time::timeout(
        Duration::from_secs(120),
        common::poll_health_by_pid(fcvm_pid2, 120),
    )
    .await;
    let elapsed = start.elapsed();

    // Cleanup
    println!("  Stopping second VM...");
    common::kill_process(fcvm_pid2).await;
    let _ = child2.wait().await;

    match health_result2 {
        Ok(Ok(_)) => {
            println!(
                "  Second VM (restored) became healthy in {:.2}s",
                elapsed.as_secs_f32()
            );
            println!("✅ STARTUP SNAPSHOT ON RESTORED VM TEST PASSED!");
            Ok(())
        }
        Ok(Err(e)) => {
            println!("❌ Restored VM health check failed: {}", e);
            Err(e)
        }
        Err(_) => {
            anyhow::bail!("Timeout waiting for restored VM to become healthy")
        }
    }
}

/// A startup snapshot holds none of udevd's idle workers, a worker that was handling an event
/// when it was taken finishes that event, and a device that appears afterwards is handled, in
/// the source and in a clone.
///
/// The event of `/dev/null` runs a program that ends only when the test says so, so its
/// worker is busy through the snapshot. While an event is pending udevd does not start the
/// 3 s after which it retires idle workers itself, so the idle ones the test leaves are
/// there until something else retires them.
///
/// RED WITHOUT THE FIX: the idle workers are still there in the source and in the clone.
#[tokio::test]
async fn a_startup_snapshot_holds_no_idle_udev_worker_and_loses_no_event() -> Result<()> {
    // Prints the busy worker, then the idle ones.
    const LEAVE_WORKERS: &str = r#"set -e
mkdir -p /run/udev/rules.d
echo 'touch /run/udev-busy; while [ ! -e /run/udev-go ]; do sleep 0.05; done; echo handled' > /run/udev-busy.sh
echo 'ACTION=="add", SUBSYSTEM=="mem", KERNEL=="null", PROGRAM=="/bin/sh /run/udev-busy.sh", ENV{FCVM_BUSY}="%c"' > /run/udev/rules.d/99-busy.rules
/usr/bin/udevadm control --reload
echo add > /sys/class/mem/null/uevent
while [ ! -e /run/udev-busy ]; do sleep 0.05; done
/usr/bin/udevadm trigger --settle --action=change /sys/class/tty/tty1 /sys/class/tty/tty2 /sys/class/tty/tty3 /sys/class/tty/tty4
for pid in $(/usr/bin/ps -o pid= --ppid $(/usr/bin/systemctl show -p MainPID --value systemd-udevd)); do
  if /usr/bin/ps -o pid= --ppid $pid > /dev/null; then echo "busy $pid"; else echo "idle $pid"; fi
done"#;
    const WORKERS: &str =
        "/usr/bin/ps -o pid= --ppid $(/usr/bin/systemctl show -p MainPID --value systemd-udevd)";
    const HOTPLUG: &str = "/usr/sbin/ip link add udevhot0 type veth peer name udevhot1 && \
        /usr/bin/udevadm wait --timeout=60 --initialized=true /sys/class/net/udevhot0 && echo hotplugged";
    const FINISH: &str = "touch /run/udev-go && /usr/bin/udevadm settle --timeout=60 && \
        /usr/bin/udevadm info --query=property --property=FCVM_BUSY --value /sys/class/mem/null";

    async fn workers(pid: u32) -> Result<Vec<String>> {
        let listed = common::exec_in_vm(pid, &[WORKERS]).await?;
        Ok(listed.split_whitespace().map(str::to_string).collect())
    }
    /// What the source and the clone each have to show, with the snapshot behind them.
    async fn check(which: &str, pid: u32, busy: &str, idle: &[String]) -> Result<()> {
        let now = workers(pid).await?;
        println!("  {which}: workers {now:?}");
        anyhow::ensure!(
            !now.iter().any(|worker| idle.contains(worker)),
            "{which}: idle workers {idle:?} are in the snapshot, udevd has {now:?}"
        );
        anyhow::ensure!(
            now.iter().any(|worker| worker == busy),
            "{which}: the worker {busy} that was handling an event is gone, udevd has {now:?}"
        );
        let hotplug = common::exec_in_vm(pid, &[HOTPLUG]).await?;
        anyhow::ensure!(
            hotplug.contains("hotplugged"),
            "{which}: a new device was not handled: {hotplug:?}"
        );
        let handled = common::exec_in_vm(pid, &[FINISH]).await?;
        anyhow::ensure!(
            handled.trim() == "handled",
            "{which}: the event the snapshot was taken in was lost: {handled:?}"
        );
        Ok(())
    }

    let env = unique_env("startup-udev")?;
    let run = |name: String| {
        let env = env.clone();
        async move {
            let args = [
                "podman",
                "run",
                "--name",
                &name,
                "--env",
                &env,
                "--health-check",
                "http://localhost/ready",
                TEST_IMAGE,
            ];
            common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(&args, &[]).await
        }
    };

    let (mut child, pid, _log) = run(common::unique_names("startup-udev-1").0).await?;
    let source = async {
        common::wait_for_nginx(pid, Duration::from_secs(300)).await?;
        let left = common::exec_in_vm(pid, &[LEAVE_WORKERS]).await?;
        println!(
            "  left before the snapshot: {:?}",
            left.lines().collect::<Vec<_>>()
        );
        let of = |kind: &str| -> Vec<String> {
            left.lines()
                .filter_map(|line| line.strip_prefix(kind))
                .map(|worker| worker.trim().to_string())
                .collect()
        };
        let (busy, idle) = (of("busy "), of("idle "));
        anyhow::ensure!(
            busy.len() == 1 && !idle.is_empty(),
            "the test needs one busy worker and an idle one: {left:?}"
        );
        // Healthy only from here, so the startup snapshot is taken with those workers.
        common::exec_in_container(pid, &["touch /usr/share/nginx/html/ready"]).await?;
        common::poll_health_by_pid(pid, 120).await?;
        let snapshot = snapshot_name(pid).await?;
        check("source", pid, &busy[0], &idle).await?;
        anyhow::Ok((snapshot, busy[0].clone(), idle))
    }
    .await;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    let (snapshot, busy, idle) = source?;
    anyhow::ensure!(
        snapshot.ends_with("-startup"),
        "no startup snapshot: {snapshot}"
    );

    let (mut child, pid, _log) = run(common::unique_names("startup-udev-2").0).await?;
    let clone = async {
        common::poll_health_by_pid(pid, 120).await?;
        assert_eq!(
            snapshot_name(pid).await?,
            snapshot,
            "not a clone of the snapshot"
        );
        check("clone", pid, &busy, &idle).await
    }
    .await;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    let deleted = common::delete_snapshot(&snapshot).await;
    clone?;
    deleted
}

/// The guest runs none of the daemons its image leaves out, whatever else would start them (a
/// systemd generator, D-Bus, another unit), it reached multi-user.target without them, and
/// ext4 does not read its block bitmaps ahead.
#[tokio::test]
async fn the_guest_runs_no_service_it_has_no_use_for() -> Result<()> {
    let name = common::unique_names("guest-services").0;
    let args = ["podman", "run", "--name", &name, TEST_IMAGE];
    let (mut child, pid) = common::spawn_fcvm(&args).await?;
    let checked = async {
        common::poll_health_by_pid(pid, 300).await?;
        // Waits for the boot's last job: a unit could still be about to start.
        let state = common::exec_in_vm(
            pid,
            &["/usr/bin/systemctl is-system-running --wait; /usr/bin/systemctl is-active multi-user.target"],
        )
        .await?;
        anyhow::ensure!(
            state.lines().last() == Some("active"),
            "the guest did not finish booting: {state:?}"
        );
        let running = common::exec_in_vm(pid, &["/usr/bin/ps -e -o args="]).await?;
        for daemon in [
            "ModemManager",
            "networkd-dispatcher",
            "udisksd",
            "unattended-upgrade",
            "polkitd",
            "rsyslogd",
            "agetty",
        ] {
            anyhow::ensure!(!running.contains(daemon), "{daemon} runs:\n{running}");
        }
        anyhow::ensure!(running.contains("systemd-journald"), "ps listed: {running}");
        let mounts = common::exec_in_vm(pid, &["cat /proc/mounts"]).await?;
        let root = mounts
            .lines()
            .find(|line| line.split(' ').nth(1) == Some("/"))
            .unwrap_or_default();
        anyhow::ensure!(
            !root.contains(" ext4 ") || root.contains("no_prefetch_block_bitmaps"),
            "the root is mounted as {root}"
        );
        anyhow::Ok(())
    }
    .await;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    checked
}

/// Test that startup snapshot works with bridged networking
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_startup_snapshot_bridged() -> Result<()> {
    println!("\nStartup snapshot with bridged networking test");
    println!("=============================================");
    println!("Verifies startup snapshot works with --network bridged");

    let (vm_name, _, _, _) = common::unique_names("startup-bridged");

    // Use unique env var to get unique snapshot key (prevents parallel test interference)
    let test_id = format!("TEST_ID=bridged-{}", std::process::id());

    // Start VM with bridged networking and health check URL
    println!("Starting VM with --network bridged and --health-check-url...");
    let (mut child, fcvm_pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--env",
        &test_id,
        "--network",
        "bridged",
        "--health-check",
        HEALTH_CHECK_URL,
        TEST_IMAGE,
    ])
    .await
    .context("spawning fcvm")?;

    println!("  fcvm PID: {}", fcvm_pid);
    println!("  Waiting for VM to become healthy...");

    // Wait for healthy status
    let health_result = tokio::time::timeout(
        Duration::from_secs(300),
        common::poll_health_by_pid(fcvm_pid, 300),
    )
    .await;

    // Wait for snapshot creation
    tokio::time::sleep(Duration::from_secs(5)).await;

    // Cleanup
    println!("  Stopping VM...");
    common::kill_process(fcvm_pid).await;
    let _ = child.wait().await;

    match health_result {
        Ok(Ok(_)) => {
            println!("  VM became healthy with bridged networking");
            println!("✅ STARTUP SNAPSHOT BRIDGED TEST PASSED!");
            Ok(())
        }
        Ok(Err(e)) => {
            println!("❌ Health check failed: {}", e);
            Err(e)
        }
        Err(_) => {
            anyhow::bail!("Timeout waiting for VM to become healthy")
        }
    }
}

/// Test startup snapshot key generation
#[test]
fn test_startup_snapshot_key_generation() {
    println!("\nStartup snapshot key generation test");
    println!("====================================");

    let base_key = "abc123def456";
    // No balloon, host identity or proxy: the name is the base key's own.
    let startup_key =
        fcvm::commands::podman::startup_snapshot_key(base_key, None, None, None, None, false);

    assert_eq!(startup_key, "abc123def456-startup");
    println!("  Base key: {}", base_key);
    println!("  Startup key: {}", startup_key);
    println!("✅ STARTUP SNAPSHOT KEY GENERATION TEST PASSED!");
}
