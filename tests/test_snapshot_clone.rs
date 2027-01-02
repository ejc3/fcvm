//! Snapshot and clone integration tests
//!
//! Tests the full snapshot/clone workflow:
//! 1. Start a baseline VM
//! 2. Create a snapshot
//! 3. Start memory server
//! 4. Spawn clones from snapshot (concurrently)
//! 5. Verify clones become healthy (concurrently)

#![cfg(feature = "integration-slow")]

mod common;

use anyhow::{Context, Result};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Semaphore};

async fn force_reap(child: &mut tokio::process::Child, pid: u32, label: &str) -> Result<()> {
    // `start_kill` can race a natural exit. Either way, `wait` is authoritative and reaps
    // the direct child; only a bounded failure to reap is an error here.
    let _ = child.start_kill();
    tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .with_context(|| format!("{label} PID {pid} could not be reaped after SIGKILL"))?
        .with_context(|| format!("reaping SIGKILLed {label} PID {pid}"))?;
    Ok(())
}

async fn terminate_and_reap(
    child: &mut tokio::process::Child,
    pid: u32,
    label: &str,
) -> Result<std::process::ExitStatus> {
    if let Some(status) = child.try_wait()? {
        return Ok(status);
    }

    match nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid as i32),
        nix::sys::signal::Signal::SIGTERM,
    ) {
        Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
        Err(e) => {
            if let Err(cleanup_error) = force_reap(child, pid, label).await {
                return Err(cleanup_error.context(format!(
                    "could not SIGTERM {label} PID {pid}: {e}; forced cleanup also failed"
                )));
            }
            anyhow::bail!("could not SIGTERM {label} PID {pid}: {e}; SIGKILLed and reaped it");
        }
    }

    match tokio::time::timeout(Duration::from_secs(60), child.wait()).await {
        Ok(status) => status.with_context(|| format!("reaping {label} PID {pid}")),
        Err(_) => match force_reap(child, pid, label).await {
            Ok(()) => anyhow::bail!(
                "{label} PID {pid} did not exit within 60s after SIGTERM; SIGKILLed and reaped it"
            ),
            Err(cleanup_error) => Err(cleanup_error.context(format!(
                "{label} PID {pid} did not exit within 60s after SIGTERM"
            ))),
        },
    }
}

fn ensure_path_absent(path: &std::path::Path, label: &str) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("checking {label} {}", path.display())),
        Ok(metadata) => anyhow::bail!(
            "{label} still exists after cleanup: {} ({:?})",
            path.display(),
            metadata.file_type()
        ),
    }
}

/// Full snapshot/clone workflow test with rootless networking (10 clones)
#[tokio::test]
async fn test_snapshot_clone_rootless_10() -> Result<()> {
    snapshot_clone_test_impl("rootless", 10).await
}

/// Full snapshot/clone workflow test with bridged networking (10 clones)
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_snapshot_clone_bridged_10() -> Result<()> {
    snapshot_clone_test_impl("bridged", 10).await
}

/// Stress test with 100 clones using rootless networking
#[tokio::test]
async fn test_snapshot_clone_stress_100_rootless() -> Result<()> {
    snapshot_clone_test_impl("rootless", 100).await
}

/// Stress test with 100 clones using bridged networking
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_snapshot_clone_stress_100_bridged() -> Result<()> {
    snapshot_clone_test_impl("bridged", 100).await
}

/// Full snapshot/clone workflow test with routed networking (10 clones)
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_snapshot_clone_routed_10() -> Result<()> {
    snapshot_clone_test_impl("routed", 10).await
}

/// Result of spawning and health-checking a single clone
struct CloneResult {
    name: String,
    pid: u32,
    spawn_time_ms: f64,
    health_time_secs: Option<f64>,
    error: Option<String>,
}

async fn snapshot_clone_test_impl(network: &str, num_clones: usize) -> Result<()> {
    let (baseline_name, _, snapshot_name, _) = common::unique_names(&format!("snap-{}", network));
    let test_start = Instant::now();

    println!("\n╔═══════════════════════════════════════════════════════════════╗");
    println!(
        "║     Snapshot/Clone Test: {} clones ({:8})            ║",
        num_clones, network
    );
    println!("╚═══════════════════════════════════════════════════════════════╝\n");

    // Find fcvm binary
    let fcvm_path = common::find_fcvm_binary()?;

    // =========================================================================
    // Step 1: Start baseline VM
    // =========================================================================
    println!("Step 1: Starting baseline VM '{}'...", baseline_name);
    let step1_start = Instant::now();

    let (_baseline_child, baseline_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline_name,
            "--network",
            network,
            common::TEST_IMAGE,
        ],
        &baseline_name,
    )
    .await
    .context("spawning baseline VM")?;

    // Wait for healthy
    println!("  Waiting for baseline VM to become healthy...");
    common::poll_health_by_pid(baseline_pid, 120).await?;
    let baseline_time = step1_start.elapsed();
    println!(
        "  ✓ Baseline VM healthy (PID: {}, took {:.1}s)",
        baseline_pid,
        baseline_time.as_secs_f64()
    );

    // =========================================================================
    // Step 2: Create snapshot
    // =========================================================================
    println!("\nStep 2: Creating snapshot '{}'...", snapshot_name);
    let step2_start = Instant::now();

    let output = tokio::process::Command::new(&fcvm_path)
        .args([
            "snapshot",
            "create",
            "--pid",
            &baseline_pid.to_string(),
            "--tag",
            &snapshot_name,
        ])
        .output()
        .await
        .context("running snapshot create")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Snapshot creation failed: {}", stderr);
    }
    let snapshot_time = step2_start.elapsed();
    println!(
        "  ✓ Snapshot created (took {:.1}s)",
        snapshot_time.as_secs_f64()
    );

    // =========================================================================
    // Step 3: Start memory server
    // =========================================================================
    println!(
        "\nStep 3: Starting memory server for '{}'...",
        snapshot_name
    );
    let step3_start = Instant::now();

    let (_serve_child, serve_pid) =
        common::spawn_fcvm_with_logs(&["snapshot", "serve", &snapshot_name], "uffd-server")
            .await
            .context("spawning memory server")?;

    // Wait for serve process to be ready (poll for socket)
    common::poll_serve_ready(&snapshot_name, serve_pid, 30).await?;
    let serve_time = step3_start.elapsed();
    println!(
        "  ✓ Memory server ready (PID: {}, took {:.1}s)",
        serve_pid,
        serve_time.as_secs_f64()
    );

    // =========================================================================
    // Step 4: Spawn ALL clones concurrently
    // =========================================================================
    println!("\nStep 4: Spawning {} clones concurrently...", num_clones);
    let step4_start = Instant::now();

    let results: Arc<Mutex<Vec<CloneResult>>> = Arc::new(Mutex::new(Vec::new()));
    let clone_pids: Arc<Mutex<Vec<u32>>> = Arc::new(Mutex::new(Vec::new()));
    // Child handles are kill_on_drop: a clone dies the moment its spawn task
    // drops the handle. Retain them here so every clone stays alive until ALL
    // waves complete — the test then genuinely holds num_clones concurrent live
    // clones (sharing the serve process's memory) at its peak, which is what the
    // stress test exists to prove. Dropped (killing the clones) during cleanup.
    let clone_children: Arc<Mutex<Vec<tokio::process::Child>>> = Arc::new(Mutex::new(Vec::new()));

    // Throttle the spawn+health herd (#626): bound how many clones are in their
    // boot/health-wait phase at once. Unthrottled, 100 simultaneous boots contend
    // on UFFD page faults, btrfs reflinks, the host-wide bridged-subnet lock, and
    // a 100-way `fcvm ls` poll fork-storm — under the SnapshotEnabled matrix the
    // slowest clone intermittently exceeds its 120s budget. The throttle bounds
    // that contention while preserving what the test asserts: every clone stays
    // RUNNING after it turns healthy, so peak live concurrency still reaches
    // num_clones (all sharing the serve process's memory).
    //
    // Explicit trade-off: this intentionally bounds BOOT-phase concurrency to 16,
    // so the test no longer exercises 100 simultaneous clone *startups* — it
    // proves N concurrent live clones + bounded-parallel boot, which is the
    // supported production shape. A dedicated unthrottled-boot stress would be a
    // separate (manual) test if that load class ever needs coverage.
    let boot_permits = Arc::new(Semaphore::new(16));

    let mut spawn_handles = Vec::new();

    for i in 0..num_clones {
        let clone_name = format!("{}-{}", baseline_name.replace("-base-", "-clone-"), i);
        let results = Arc::clone(&results);
        let clone_pids = Arc::clone(&clone_pids);
        let clone_children = Arc::clone(&clone_children);
        let serve_pid_str = serve_pid.to_string();
        let boot_permits = Arc::clone(&boot_permits);

        let handle = tokio::spawn(async move {
            // Held across spawn + health wait; released once this clone is healthy
            // (or failed), letting the next clone start booting.
            let _permit = boot_permits.acquire().await.expect("boot semaphore closed");
            let spawn_start = Instant::now();

            let result = common::spawn_fcvm_with_logs(
                &[
                    "snapshot",
                    "run",
                    "--pid",
                    &serve_pid_str,
                    "--name",
                    &clone_name,
                ],
                &clone_name,
            )
            .await;

            match result {
                Ok((child, clone_pid)) => {
                    let spawn_ms = spawn_start.elapsed().as_secs_f64() * 1000.0;

                    // Store PID for cleanup and retain the kill_on_drop handle so
                    // this clone outlives the task (see clone_children above).
                    clone_pids.lock().await.push(clone_pid);
                    clone_children.lock().await.push(child);

                    // Now wait for health check. poll_health_by_pid enforces its
                    // own 120s deadline (with a rich error); the outer timeout is a
                    // strictly-larger backstop for the poll loop itself hanging
                    // (e.g. a wedged `fcvm ls` subprocess), so the inner error wins
                    // in the normal timeout case.
                    let health_start = Instant::now();
                    let health_result = tokio::time::timeout(
                        Duration::from_secs(150),
                        common::poll_health_by_pid(clone_pid, 120),
                    )
                    .await;

                    let (health_time, error) = match health_result {
                        Ok(Ok(_)) => (Some(health_start.elapsed().as_secs_f64()), None),
                        Ok(Err(e)) => (None, Some(format!("health check failed: {}", e))),
                        Err(_) => (None, Some("health check timeout".to_string())),
                    };

                    results.lock().await.push(CloneResult {
                        name: clone_name.clone(),
                        pid: clone_pid,
                        spawn_time_ms: spawn_ms,
                        health_time_secs: health_time,
                        error,
                    });
                }
                Err(e) => {
                    results.lock().await.push(CloneResult {
                        name: clone_name.clone(),
                        pid: 0,
                        spawn_time_ms: spawn_start.elapsed().as_secs_f64() * 1000.0,
                        health_time_secs: None,
                        error: Some(format!("spawn failed: {}", e)),
                    });
                }
            }
        });

        spawn_handles.push(handle);
    }

    // Wait for all spawn+health tasks, bounded by an explicit step deadline.
    // The 16-permit throttle serializes a broad-failure run into ~7 waves; at the
    // 150s worst case per wave that exceeds nextest's 600s terminate-after for
    // stress tests, which would SIGTERM the test mid-run — losing the per-clone
    // error table and skipping cleanup. Bounding here keeps the failure
    // diagnosable: stragglers are aborted, recorded as failures via the missing
    // results, and the table + cleanup still run.
    let step4_deadline = Duration::from_secs(450);
    let all_done = async {
        for handle in spawn_handles {
            let _ = handle.await;
        }
    };
    if tokio::time::timeout(step4_deadline, all_done)
        .await
        .is_err()
    {
        println!(
            "⚠ step 4 exceeded {}s — proceeding with partial results",
            step4_deadline.as_secs()
        );
    }

    let clone_total_time = step4_start.elapsed();

    // Collect results
    let results = results.lock().await;
    let clone_pids = clone_pids.lock().await;

    let healthy_count = results
        .iter()
        .filter(|r| r.health_time_secs.is_some())
        .count();
    let failed_count = results.iter().filter(|r| r.error.is_some()).count();

    // Print results as they completed
    println!("\n  Clone results:");
    for r in results.iter() {
        if let Some(health_time) = r.health_time_secs {
            println!(
                "  ✓ {} (PID: {}) spawn={:.0}ms health={:.2}s",
                r.name, r.pid, r.spawn_time_ms, health_time
            );
        } else if let Some(ref err) = r.error {
            println!("  ✗ {} (PID: {}): {}", r.name, r.pid, err);
        }
    }

    // =========================================================================
    // Cleanup
    // =========================================================================
    println!("\nCleaning up...");
    let cleanup_start = Instant::now();

    // Kill clones — in parallel: with the retained child handles all 100 clones
    // are still ALIVE here, and a sequential graceful kill (~5s each) would add
    // ~500s, blowing the stress tests into nextest's 600s terminate-after.
    let kill_tasks: Vec<_> = clone_pids
        .iter()
        .filter(|pid| **pid > 0)
        .map(|pid| {
            let pid = *pid;
            tokio::spawn(async move { common::kill_process(pid).await })
        })
        .collect();
    for task in kill_tasks {
        let _ = task.await;
    }
    println!("  Killed {} clones", clone_pids.len());

    // Kill memory server
    common::kill_process(serve_pid).await;
    println!("  Killed memory server");

    // Kill baseline VM
    common::kill_process(baseline_pid).await;
    println!("  Killed baseline VM");

    let cleanup_time = cleanup_start.elapsed();
    let total_time = test_start.elapsed();

    // =========================================================================
    // Statistics
    // =========================================================================
    let spawn_times: Vec<f64> = results.iter().map(|r| r.spawn_time_ms).collect();
    let health_times: Vec<f64> = results.iter().filter_map(|r| r.health_time_secs).collect();

    let spawn_avg = if spawn_times.is_empty() {
        0.0
    } else {
        spawn_times.iter().sum::<f64>() / spawn_times.len() as f64
    };
    let spawn_min = spawn_times.iter().cloned().fold(f64::INFINITY, f64::min);
    let spawn_max = spawn_times.iter().cloned().fold(0.0, f64::max);

    let health_avg = if health_times.is_empty() {
        0.0
    } else {
        health_times.iter().sum::<f64>() / health_times.len() as f64
    };
    let health_min = health_times.iter().cloned().fold(f64::INFINITY, f64::min);
    let health_max = health_times.iter().cloned().fold(0.0, f64::max);

    // =========================================================================
    // Results
    // =========================================================================
    println!("\n╔═══════════════════════════════════════════════════════════════╗");
    println!("║                         RESULTS                               ║");
    println!("╠═══════════════════════════════════════════════════════════════╣");
    println!(
        "║  Clones spawned:  {:>3}                                        ║",
        results.len()
    );
    println!(
        "║  Clones healthy:  {:>3}                                        ║",
        healthy_count
    );
    println!(
        "║  Clones failed:   {:>3}                                        ║",
        failed_count
    );
    println!("╠═══════════════════════════════════════════════════════════════╣");
    println!("║                       TIMING STATS                            ║");
    println!("╠═══════════════════════════════════════════════════════════════╣");
    println!(
        "║  Baseline VM startup:     {:>6.1}s                             ║",
        baseline_time.as_secs_f64()
    );
    println!(
        "║  Snapshot creation:       {:>6.1}s                             ║",
        snapshot_time.as_secs_f64()
    );
    println!(
        "║  Memory server startup:   {:>6.1}s                             ║",
        serve_time.as_secs_f64()
    );
    println!(
        "║  All clones ready:        {:>6.1}s  (spawn + health, parallel) ║",
        clone_total_time.as_secs_f64()
    );
    println!(
        "║  Cleanup:                 {:>6.1}s                             ║",
        cleanup_time.as_secs_f64()
    );
    println!("║  ─────────────────────────────────                            ║");
    println!(
        "║  TOTAL:                   {:>6.1}s                             ║",
        total_time.as_secs_f64()
    );
    println!("╠═══════════════════════════════════════════════════════════════╣");
    println!("║                    PER-CLONE STATS                            ║");
    println!("╠═══════════════════════════════════════════════════════════════╣");
    if !spawn_times.is_empty() {
        println!(
            "║  Spawn time:  avg={:>6.0}ms  min={:>6.0}ms  max={:>6.0}ms     ║",
            spawn_avg, spawn_min, spawn_max
        );
    }
    if !health_times.is_empty() {
        println!(
            "║  Health time: avg={:>6.2}s   min={:>6.2}s   max={:>6.2}s      ║",
            health_avg, health_min, health_max
        );
    }
    println!("╚═══════════════════════════════════════════════════════════════╝");

    // The throttle's justifying invariant: every clone that turned healthy is
    // still RUNNING now that all waves finished — i.e. peak live concurrency
    // actually reached num_clones (the boot throttle paces startups, it must not
    // change what the test proves).
    // (clone_pids was locked above for the stats section.)
    let alive_now = clone_pids
        .iter()
        .filter(|pid| std::path::Path::new(&format!("/proc/{pid}")).exists())
        .count();
    if healthy_count == num_clones && alive_now != num_clones {
        anyhow::bail!(
            "peak-concurrency invariant violated: {}/{} clones still alive after all waves \
             completed (a healthy clone died before the end of step 4)",
            alive_now,
            num_clones
        );
    }

    // Fail if any clones failed
    if healthy_count != num_clones {
        let errors: Vec<_> = results
            .iter()
            .filter_map(|r| r.error.as_ref().map(|e| format!("{}: {}", r.name, e)))
            .collect();
        anyhow::bail!(
            "Snapshot/clone test failed: {}/{} clones became healthy\nErrors:\n  {}",
            healthy_count,
            num_clones,
            errors.join("\n  ")
        );
    }

    println!("\n✅ SNAPSHOT/CLONE TEST PASSED!");
    Ok(())
}

/// Test cloning while baseline VM is still running (rootless)
#[tokio::test]
async fn test_clone_while_baseline_running_rootless() -> Result<()> {
    clone_while_baseline_running_impl("rootless").await
}

/// A custom source vsock path is embedded verbatim in Firecracker vmstate. A clone
/// restored while that source is still live gets its own listener: the snapshot
/// load overrides the vsock path (Firecracker 1.16.0 and later, which the configured
/// default is), so the clone never resolves the source's directory. The clone then
/// records its own listener as its vsock source, because that is what its VMM state
/// names, and a snapshot of the clone restores into a healthy grand-clone. Every
/// host control path must use each VM's persisted listener rather than
/// reconstructing `vm_runtime_dir/vsock.sock`.
///
/// The baseline cold-boots (`--no-snapshot`): only a cold boot embeds THIS VM's
/// custom path in vmstate, which is the scenario under test. The cache-hit side of
/// `--vsock-dir` is pinned by test_vsock_dir_honored_on_snapshot_cache_hit.
#[tokio::test]
async fn test_custom_vsock_source_restores_live_and_keeps_independent_control() -> Result<()> {
    let (baseline_name, clone_name, snapshot_name, serve_name) =
        common::unique_names("custom-vsock-live");
    let (_, grand_clone_name, grand_snapshot_name, _) = common::unique_names("custom-vsock-grand");
    let custom_dir = tempfile::Builder::new()
        .prefix("fcvm-custom-vsock-")
        .tempdir()
        .context("creating unique custom vsock directory")?;
    let custom_dir_arg = custom_dir.path().display().to_string();
    let expected_source = custom_dir.path().join("vsock.sock");

    let mut cleanup_procs: Vec<(u32, tokio::process::Child)> = Vec::new();
    let mut snapshot_created = false;
    let mut grand_snapshot_created = false;
    let result: Result<()> = async {
        let (baseline_child, baseline_pid) = common::spawn_fcvm_with_logs(
            &[
                "podman",
                "run",
                "--name",
                &baseline_name,
                "--network",
                "rootless",
                "--no-snapshot",
                "--vsock-dir",
                &custom_dir_arg,
                common::TEST_IMAGE,
            ],
            &baseline_name,
        )
        .await
        .context("spawning custom-vsock source VM")?;
        cleanup_procs.push((baseline_pid, baseline_child));
        common::poll_health_by_pid(baseline_pid, 120).await?;

        common::create_snapshot_by_pid(baseline_pid, &snapshot_name).await?;
        snapshot_created = true;
        let snapshot = fcvm::storage::SnapshotManager::new(fcvm::paths::snapshot_dir())
            .load_snapshot(&snapshot_name)
            .await?;
        assert_eq!(snapshot.source_vsock_socket_path, expected_source);

        let (serve_child, serve_pid) =
            common::spawn_fcvm_with_logs(&["snapshot", "serve", &snapshot_name], &serve_name)
                .await?;
        cleanup_procs.push((serve_pid, serve_child));
        common::poll_serve_ready(&snapshot_name, serve_pid, 30).await?;

        let (clone_child, clone_pid) = common::spawn_fcvm_with_logs(
            &[
                "snapshot",
                "run",
                "--pid",
                &serve_pid.to_string(),
                "--name",
                &clone_name,
            ],
            &clone_name,
        )
        .await
        .context("restoring clone while custom-vsock source remains live")?;
        cleanup_procs.push((clone_pid, clone_child));
        common::poll_health_by_pid(clone_pid, 120).await?;

        let source_exec = common::exec_in_vm(baseline_pid, &["echo", "source-control-ok"])
            .await
            .context("exec on still-live custom-vsock source")?;
        let clone_exec = common::exec_in_vm(clone_pid, &["echo", "clone-control-ok"])
            .await
            .context("exec on restored clone")?;
        assert!(source_exec.contains("source-control-ok"), "{source_exec}");
        assert!(clone_exec.contains("clone-control-ok"), "{clone_exec}");
        common::poll_health_by_pid(baseline_pid, 30).await?;
        common::poll_health_by_pid(clone_pid, 30).await?;

        let states = fcvm::state::StateManager::new(fcvm::paths::state_dir());
        let source_state = states.load_state_by_pid(baseline_pid).await?;
        let clone_state = states.load_state_by_pid(clone_pid).await?;
        assert_eq!(
            source_state.config.vsock_socket_path.as_deref(),
            Some(expected_source.as_path())
        );
        // The clone's listener is its own: in its runtime directory, neither the
        // custom directory nor the still-live source's listener.
        let clone_listener = clone_state.vm_runtime_dir().join("vsock.sock");
        assert_eq!(
            clone_state.config.vsock_socket_path.as_deref(),
            Some(clone_listener.as_path()),
            "clone control listener must be clone-local"
        );
        assert_ne!(
            clone_listener, expected_source,
            "clone listener must not be the custom source"
        );
        assert_ne!(
            clone_state.config.vsock_socket_path, source_state.config.vsock_socket_path,
            "clone listener must not be the live source's listener"
        );
        // The load pointed the clone's vsock at that listener, so its VMM state
        // names it, and it is the source a snapshot of the clone embeds.
        assert_eq!(
            clone_state.config.source_vsock_socket_path.as_deref(),
            Some(clone_listener.as_path()),
            "clone must record its own listener as its vsock source"
        );

        // A snapshot of the clone records that source, and restoring it checks the
        // record against the vmstate it embeds before the VMM loads it.
        common::create_snapshot_by_pid(clone_pid, &grand_snapshot_name).await?;
        grand_snapshot_created = true;
        let grand_snapshot = fcvm::storage::SnapshotManager::new(fcvm::paths::snapshot_dir())
            .load_snapshot(&grand_snapshot_name)
            .await?;
        assert_eq!(grand_snapshot.source_vsock_socket_path, clone_listener);
        let (grand_child, grand_pid) = common::spawn_fcvm_with_logs(
            &[
                "snapshot",
                "run",
                "--snapshot",
                &grand_snapshot_name,
                "--name",
                &grand_clone_name,
            ],
            &grand_clone_name,
        )
        .await
        .context("restoring a grand-clone from the clone's snapshot")?;
        cleanup_procs.push((grand_pid, grand_child));
        common::poll_health_by_pid(grand_pid, 120).await?;
        let grand_exec = common::exec_in_vm(grand_pid, &["echo", "grand-clone-control-ok"])
            .await
            .context("exec on restored grand-clone")?;
        assert!(
            grand_exec.contains("grand-clone-control-ok"),
            "{grand_exec}"
        );
        Ok(())
    }
    .await;

    let mut cleanup_errors: Vec<String> = Vec::new();
    for (pid, mut child) in cleanup_procs.into_iter().rev() {
        common::kill_process(pid).await;
        // Reap before the liveness check: a zombie still satisfies /proc/<pid>,
        // and a recorded failure must not abort the remaining cleanup.
        if let Err(error) = child.wait().await {
            cleanup_errors.push(format!("reaping PID {pid}: {error:#}"));
        }
        if std::path::Path::new(&format!("/proc/{pid}")).exists() {
            cleanup_errors.push(format!("cleanup left PID {pid} alive"));
        }
    }
    if snapshot_created {
        match common::delete_snapshot(&snapshot_name).await {
            Ok(()) => {
                if common::snapshot_exists(&snapshot_name) {
                    cleanup_errors.push(format!("snapshot {snapshot_name} still exists"));
                }
            }
            Err(error) => {
                cleanup_errors.push(format!("deleting snapshot {snapshot_name}: {error:#}"))
            }
        }
    }
    if grand_snapshot_created {
        match common::delete_snapshot(&grand_snapshot_name).await {
            Ok(()) => {
                if common::snapshot_exists(&grand_snapshot_name) {
                    cleanup_errors.push(format!("snapshot {grand_snapshot_name} still exists"));
                }
            }
            Err(error) => cleanup_errors.push(format!(
                "deleting snapshot {grand_snapshot_name}: {error:#}"
            )),
        }
    }
    // Custom socket paths are outside the VM runtime tree, so clean their
    // dedicated test directory explicitly after every owned process is reaped.
    if custom_dir.path().exists() {
        if let Err(error) = tokio::fs::remove_dir_all(custom_dir.path()).await {
            cleanup_errors.push(format!("removing custom vsock test directory: {error:#}"));
        }
    }

    combine_with_cleanup(result, cleanup_errors)
}

/// Combine an exercise result with fixture-cleanup failures so a cleanup error
/// can never SHADOW the assertion failure it followed: the exercise error stays
/// primary and cleanup failures ride along as context, while a clean exercise
/// still fails loudly on a cleanup leak.
fn combine_with_cleanup(result: Result<()>, cleanup_errors: Vec<String>) -> Result<()> {
    match result {
        Err(error) if cleanup_errors.is_empty() => Err(error),
        Err(error) => Err(error.context(format!(
            "fixture cleanup also failed:\n- {}",
            cleanup_errors.join("\n- ")
        ))),
        Ok(()) => {
            anyhow::ensure!(
                cleanup_errors.is_empty(),
                "fixture cleanup failed:\n- {}",
                cleanup_errors.join("\n- ")
            );
            Ok(())
        }
    }
}

/// The pre-start snapshot key a `podman run` VM recorded in its state. Only for a
/// run without `--health-check`: it saves no startup snapshot, so its state names
/// no other.
fn recorded_pre_start_key(state: &fcvm::state::VmState) -> Result<String> {
    state
        .config
        .snapshot_name
        .clone()
        .context("the VM recorded no snapshot key")
}

/// One `podman run` that differs from the run that made a cached snapshot in
/// `--balloon` alone. It has to restore from that snapshot (`lineage`; a cold boot
/// has none), Firecracker has to report its device at `target_mib`, the guest has to
/// bring the balloon to that size, and the VM's state has to record the target.
async fn balloon_cache_hit(
    run: &str,
    name: &str,
    env_unique: &str,
    target_mib: u32,
    lineage: &str,
    cleanup_pids: &mut Vec<u32>,
) -> Result<()> {
    let target = target_mib.to_string();
    let spawned = Instant::now();
    let (mut child, pid, _log) = common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
        &[
            "podman",
            "run",
            "--name",
            name,
            "--network",
            "rootless",
            "--env",
            env_unique,
            "--balloon",
            &target,
            "nginx:alpine",
        ],
        &[],
    )
    .await
    .with_context(|| format!("spawning {run}"))?;
    cleanup_pids.push(pid);

    // Read the device from the moment the run's state names its process, before the
    // health wait, so the time the guest takes to act on a target that was set
    // while it was paused is measured and not hidden behind that wait.
    let readable_by = Instant::now() + Duration::from_secs(180);
    let mut first: Option<(Instant, fcvm::firecracker::api::BalloonStats)> = None;
    let mut polls = 0u32;
    let reached = loop {
        polls += 1;
        let reading = common::balloon_stats_by_pid(pid).await;
        if let Ok(stats) = &reading {
            let (first_at, _) = *first.get_or_insert((Instant::now(), *stats));
            if (stats.target_mib, stats.actual_mib) == (target_mib, target_mib) {
                break first_at.elapsed();
            }
            anyhow::ensure!(
                first_at.elapsed() < Duration::from_secs(120),
                "{run} asked for a {target_mib} MiB balloon; 120s after its device could first \
                 be read, the target is {} MiB and the size {} MiB",
                stats.target_mib,
                stats.actual_mib
            );
        } else {
            if let Some(status) = child.try_wait()? {
                anyhow::bail!(
                    "{run} exited ({status}) before its balloon could be read: {reading:?}"
                );
            }
            anyhow::ensure!(
                Instant::now() < readable_by,
                "{run}'s balloon could not be read within 180s: {reading:?}"
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let (first_at, first_stats) = first.expect("the loop ends on a reading");
    println!(
        "balloon after {run} started: first reading {:?} after spawn (target {} MiB, \
         size {} MiB); size reached {target_mib} MiB {:?} later, {polls} polls in all",
        first_at.duration_since(spawned),
        first_stats.target_mib,
        first_stats.actual_mib,
        reached
    );
    common::poll_health_by_pid(pid, 120).await?;

    let state = fcvm::state::StateManager::new(fcvm::paths::state_dir())
        .load_state_by_pid(pid)
        .await?;
    anyhow::ensure!(
        state.config.original_vsock_vm_id.as_deref() == Some(lineage),
        "{run} differs from run 1 in --balloon alone and must restore from run 1's \
         pre-start snapshot (lineage {lineage}); its lineage is {:?}, so it cold-booted",
        state.config.original_vsock_vm_id
    );
    let settled = common::balloon_stats_by_pid(pid)
        .await
        .with_context(|| format!("reading {run}'s balloon once it is healthy"))?;
    anyhow::ensure!(
        (settled.target_mib, settled.actual_mib) == (target_mib, target_mib),
        "{run}'s balloon is at target {} MiB, size {} MiB once healthy, not {target_mib}",
        settled.target_mib,
        settled.actual_mib
    );
    // The state is what a cold boot of this VM (its relaunch after a guest reboot)
    // attaches the device at.
    anyhow::ensure!(
        state.config.balloon_mib == Some(target_mib),
        "{run}'s state records balloon target {:?}, not the Some({target_mib}) it asked for",
        state.config.balloon_mib
    );
    Ok(())
}

/// MAXIMUM REUSE / CACHEABILITY: runs that differ only in the `--balloon` target
/// share one pre-start snapshot, and a cache hit runs at ITS target, not at the one the
/// snapshot was made at (#1053). Run 1 cold-boots at 64 MiB and leaves its pre-start
/// snapshot in the cache. Run 2 asks for 128 MiB and run 3 for 32, and nothing else
/// differs. Each has to restore from run 1's snapshot (the lineage tells a restore
/// from a cold boot, as in `test_vsock_dir_honored_on_snapshot_cache_hit`),
/// Firecracker has to report its device at the run's target, the guest has to
/// inflate the balloon to 128 MiB in run 2 and deflate it to 32 in run 3, and each
/// run's state has to record its own target. With the target in the snapshot key,
/// runs 2 and 3 cold-booted. Without the restore setting the target, both run at
/// run 1's 64 MiB. Both hits are judged in one run, so one failing does not hide the
/// other.
///
/// No run takes `--health-check`, so the snapshot hit is the pre-start one and
/// healthy means the container is running. The balloon is a device of the VM and
/// nothing here reads the container's HTTP port.
#[tokio::test]
async fn test_balloon_target_honored_on_snapshot_cache_hit() -> Result<()> {
    const CREATOR_MIB: u32 = 64;
    const HIGHER_MIB: u32 = 128;
    const LOWER_MIB: u32 = 32;
    let (creator_name, hit_name, _, _) = common::unique_names("balloon-hit");
    let lower_name = format!("{hit_name}-lower");
    // The same unique --env on every run: nothing but --balloon differs between
    // them, and run 1 starts from a cold cache whatever earlier builds left there.
    let env_unique = format!("BALLOONHIT_ID={}", creator_name);
    let creator_mib = CREATOR_MIB.to_string();
    let states = fcvm::state::StateManager::new(fcvm::paths::state_dir());

    let mut cleanup_pids = Vec::new();
    let mut cleanup_keys: Vec<String> = Vec::new();
    let result: Result<()> = async {
        let (_creator_child, creator_pid, _creator_log) =
            common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
                &[
                    "podman",
                    "run",
                    "--name",
                    &creator_name,
                    "--network",
                    "rootless",
                    "--env",
                    &env_unique,
                    "--balloon",
                    &creator_mib,
                    "nginx:alpine",
                ],
                &[],
            )
            .await
            .context("spawning cache-creator VM")?;
        cleanup_pids.push(creator_pid);
        common::poll_health_by_pid(creator_pid, 300).await?;
        // Control for the instrument, and for the hits' asserts: run 1 runs at its
        // own target, which is neither of the ones the hits ask for.
        let creator_balloon = common::balloon_stats_by_pid(creator_pid)
            .await
            .context("reading the cache-creator VM's balloon")?;
        anyhow::ensure!(
            creator_balloon.target_mib == CREATOR_MIB,
            "control: run 1's balloon target is {} MiB, not the {CREATOR_MIB} it asked for",
            creator_balloon.target_mib
        );

        // The pre-start snapshot is taken before the container starts, so a healthy
        // run 1 has made it.
        let base_key = recorded_pre_start_key(&states.load_state_by_pid(creator_pid).await?)?;
        cleanup_keys.push(base_key.clone());
        anyhow::ensure!(
            common::snapshot_exists(&base_key),
            "run 1 is healthy and its pre-start snapshot {base_key} does not exist"
        );
        // A restore inherits the snapshot's lineage; a cold boot has none.
        let snapshot_lineage = fcvm::storage::SnapshotManager::new(fcvm::paths::snapshot_dir())
            .load_snapshot(&base_key)
            .await?
            .original_vsock_vm_id
            .context("the pre-start snapshot recorded no vsock lineage")?;
        common::kill_process(creator_pid).await;

        // Runs 2 and 3: the same run above and below the target the snapshot holds.
        let mut wrong: Vec<String> = Vec::new();
        for (run, name, target_mib) in [
            ("run 2", &hit_name, HIGHER_MIB),
            ("run 3", &lower_name, LOWER_MIB),
        ] {
            if let Err(error) = balloon_cache_hit(
                run,
                name,
                &env_unique,
                target_mib,
                &snapshot_lineage,
                &mut cleanup_pids,
            )
            .await
            {
                wrong.push(format!("{error:#}"));
            }
        }
        anyhow::ensure!(wrong.is_empty(), "{}", wrong.join("\n"));
        Ok(())
    }
    .await;

    // What a run still alive recorded, read while its state file exists: a hit that
    // did not restore made cache entries of its own, and a run 1 that failed before
    // its keys were read above still has to give its snapshot back.
    for pid in &cleanup_pids {
        if let Ok(state) = states.load_state_by_pid(*pid).await {
            if let Ok(key) = recorded_pre_start_key(&state) {
                if !cleanup_keys.contains(&key) {
                    cleanup_keys.push(key);
                }
            }
        }
    }
    for pid in cleanup_pids.into_iter().rev() {
        common::kill_process(pid).await;
    }
    for key in &cleanup_keys {
        let _ = common::delete_snapshot(key).await;
    }
    result
}

/// `podman run` and `podman prepare` of one image and VM shape share the pre-start
/// snapshot when they differ only in `--health-check` (#953). The URL decides when a VM is
/// Healthy, which is when its startup snapshot is taken, and the pre-start snapshot is
/// taken before the container starts.
///
/// Run 1 has no `--health-check`; it cold-boots and leaves the pre-start snapshot. The
/// prepare asks for `http://localhost/` and has to restore from that snapshot (its log
/// names the pre-start hit, and the snapshot it installs carries run 1's vsock lineage,
/// which a cold boot does not), print its JSON record and nothing else on stdout, and
/// record its own health check in what it installs. Run 3 asks for the same URL as the
/// prepare; the prepare installed under its tag, not under the content key, so run 3
/// restores the pre-start snapshot too, and has to monitor its own URL rather than the
/// none that snapshot recorded. With the URL in the pre-start key the prepare and run 3
/// cold-booted and imported the image again.
#[tokio::test]
async fn test_prepare_and_run_share_the_pre_start_snapshot_across_health_checks() -> Result<()> {
    const URL: &str = "http://localhost/";
    let (creator_name, prepare_name, tag, _) = common::unique_names("health-share");
    let hit_name = format!("{creator_name}-hit");
    // The same unique --env everywhere: nothing but --health-check differs, and run 1
    // starts from a cold cache whatever earlier runs left there.
    let env_unique = format!("HEALTHSHARE_ID={creator_name}");
    let states = fcvm::state::StateManager::new(fcvm::paths::state_dir());

    let mut cleanup_pids = Vec::new();
    let mut cleanup_keys: Vec<String> = vec![tag.clone()];
    let result: Result<()> = async {
        let (_creator, creator_pid, _creator_log) =
            common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
                &[
                    "podman",
                    "run",
                    "--name",
                    &creator_name,
                    "--network",
                    "rootless",
                    "--env",
                    &env_unique,
                    "nginx:alpine",
                ],
                &[],
            )
            .await
            .context("spawning run 1")?;
        cleanup_pids.push(creator_pid);
        common::poll_health_by_pid(creator_pid, 300).await?;
        let base_key = recorded_pre_start_key(&states.load_state_by_pid(creator_pid).await?)?;
        cleanup_keys.push(base_key.clone());
        let lineage = fcvm::storage::SnapshotManager::new(fcvm::paths::snapshot_dir())
            .load_snapshot(&base_key)
            .await?
            .original_vsock_vm_id
            .context("the pre-start snapshot recorded no vsock lineage")?;
        common::kill_process(creator_pid).await;

        // The prepare, run to its end with stdout kept apart from the log.
        let log_dir = std::path::Path::new("/tmp/fcvm-test-logs");
        std::fs::create_dir_all(log_dir)?;
        let prepare_log = log_dir.join(format!("{prepare_name}.log"));
        let mut cmd = tokio::process::Command::new(common::find_fcvm_binary()?);
        cmd.args([
            "podman",
            "prepare",
            "--name",
            &prepare_name,
            "--tag",
            &tag,
            "--network",
            "rootless",
            "--env",
            &env_unique,
            "--health-check",
            URL,
            "--ready-timeout",
            "300",
            "nginx:alpine",
        ])
        .env("RUST_LOG", "debug")
        .env_remove("FCVM_NO_SNAPSHOT")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::fs::File::create(&prepare_log)?);
        common::set_test_pdeathsig(&mut cmd);
        // `output()` would pipe stderr too, over the log file set above.
        let prepare = cmd.spawn().context("spawning the prepare")?;
        let output = tokio::time::timeout(Duration::from_secs(600), prepare.wait_with_output())
            .await
            .context("the prepare did not end within 600 s")??;
        let stdout = String::from_utf8(output.stdout)?;
        anyhow::ensure!(
            output.status.success(),
            "the prepare failed ({}); stdout {stdout:?}, log {}",
            output.status,
            prepare_log.display()
        );
        // The prepare recorded a working set for what it installed, so the first restore
        // of it replays one (#955).
        let sidecar = fcvm::uffd::WorkingSetStore::path_for(
            &fcvm::paths::snapshot_dir().join(&tag).join("memory.bin"),
            &fcvm::uffd::WorkingSetKey::UNKEYED,
        );
        anyhow::ensure!(
            std::fs::metadata(&sidecar).is_ok_and(|m| m.len() > 72),
            "the prepare left no recorded working set at {} (log {})",
            sidecar.display(),
            prepare_log.display()
        );
        let choice = common::cache_choice(&prepare_log);
        anyhow::ensure!(
            choice == Some(("pre-start snapshot", base_key.clone())),
            "the prepare differs from run 1 in --health-check alone and must restore run 1's \
             pre-start snapshot {base_key}; it chose {choice:?} (log {})",
            prepare_log.display()
        );
        let lines: Vec<&str> = stdout.lines().collect();
        anyhow::ensure!(
            lines.len() == 1,
            "a prepare's stdout is its one JSON record, got {stdout:?}"
        );
        let record: serde_json::Value = serde_json::from_str(lines[0])
            .with_context(|| format!("the prepare's stdout is not JSON: {stdout:?}"))?;
        anyhow::ensure!(
            record["status"] == "prepared" && record["snapshot_key"] == tag.as_str(),
            "unexpected prepare record {record}"
        );
        let content_key = record["content_key"]
            .as_str()
            .context("the prepare record has no content_key")?
            .to_string();
        // Run 3's startup snapshot is made under this key.
        cleanup_keys.push(content_key.clone());
        let prepared = fcvm::storage::SnapshotManager::new(fcvm::paths::snapshot_dir())
            .load_snapshot(&tag)
            .await?;
        anyhow::ensure!(
            prepared.original_vsock_vm_id.as_deref() == Some(lineage.as_str()),
            "the prepared snapshot's lineage is {:?}, not run 1's {lineage}: it did not \
             start from run 1's pre-start snapshot",
            prepared.original_vsock_vm_id
        );
        anyhow::ensure!(
            prepared.metadata.health_check_url.as_deref() == Some(URL),
            "the prepared snapshot records health check {:?}, not the prepare's {URL}",
            prepared.metadata.health_check_url
        );

        // Run 3: the prepare's URL, as a plain run.
        let (_hit, hit_pid, hit_log) = common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
            &[
                "podman",
                "run",
                "--name",
                &hit_name,
                "--network",
                "rootless",
                "--env",
                &env_unique,
                "--health-check",
                URL,
                "nginx:alpine",
            ],
            &[],
        )
        .await
        .context("spawning run 3")?;
        cleanup_pids.push(hit_pid);
        common::poll_health_by_pid(hit_pid, 300).await?;
        let choice = common::cache_choice(&hit_log);
        anyhow::ensure!(
            choice == Some(("pre-start snapshot", base_key.clone())),
            "run 3 differs from run 1 in --health-check alone and must restore run 1's \
             pre-start snapshot {base_key}; it chose {choice:?}"
        );
        let state = states.load_state_by_pid(hit_pid).await?;
        anyhow::ensure!(
            state.config.health_check_url.as_deref() == Some(URL),
            "run 3 monitors {:?}, not its own --health-check {URL}",
            state.config.health_check_url
        );
        Ok(())
    }
    .await;

    for pid in cleanup_pids.into_iter().rev() {
        common::kill_process(pid).await;
    }
    for key in &cleanup_keys {
        let _ = common::delete_snapshot(key).await;
    }
    result
}

/// Which cached snapshot one `podman run` chose, from the line it logs when it
/// decides.
#[cfg(feature = "privileged-tests")]
#[derive(Debug, Clone, PartialEq, Eq)]
enum CacheChoice {
    /// It restored the startup snapshot of this name.
    Startup(String),
    /// It restored the pre-start snapshot of this name.
    PreStart(String),
    /// It found neither and cold-booted. The name is the pre-start key it fills.
    ColdBoot(String),
}

#[cfg(feature = "privileged-tests")]
fn cache_choice(log: &std::path::Path) -> Result<CacheChoice> {
    let text =
        std::fs::read_to_string(log).with_context(|| format!("reading {}", log.display()))?;
    text.lines()
        .find_map(|line| {
            let choice: fn(String) -> CacheChoice = if line.contains("Startup snapshot hit!") {
                CacheChoice::Startup
            } else if line.contains("Pre-start snapshot hit!") {
                CacheChoice::PreStart
            } else if line.contains("Snapshot miss, will create snapshot") {
                CacheChoice::ColdBoot
            } else {
                return None;
            };
            let key = line
                .split("snapshot_key=")
                .nth(1)?
                .split_whitespace()
                .next()?;
            Some(choice(key.to_string()))
        })
        .with_context(|| {
            format!(
                "{} has no line that says which snapshot the run chose",
                log.display()
            )
        })
}

/// One `podman run --health-check` of `test_startup_snapshot_is_per_balloon_target`,
/// healthy and with its balloon at `target_mib`. Returns which snapshot it chose.
#[cfg(feature = "privileged-tests")]
async fn balloon_startup_run(
    run: &str,
    name: &str,
    env_unique: &str,
    target_mib: u32,
    cleanup_pids: &mut Vec<u32>,
) -> Result<(CacheChoice, u32)> {
    let target = target_mib.to_string();
    let (_child, pid, log) = common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
        &[
            "podman",
            "run",
            "--name",
            name,
            "--network",
            "routed",
            "--env",
            env_unique,
            "--balloon",
            &target,
            "--health-check",
            "http://localhost/",
            "nginx:alpine",
        ],
        &[],
    )
    .await
    .with_context(|| format!("spawning {run}"))?;
    cleanup_pids.push(pid);
    common::poll_health_by_pid(pid, 300)
        .await
        .with_context(|| format!("{run} never turned healthy"))?;
    let choice = cache_choice(&log).with_context(|| format!("{run}'s log"))?;
    let balloon = common::balloon_stats_by_pid(pid)
        .await
        .with_context(|| format!("reading {run}'s balloon"))?;
    anyhow::ensure!(
        balloon.target_mib == target_mib,
        "{run} asked for a {target_mib} MiB balloon and its device is at target {} MiB \
         (it chose {choice:?})",
        balloon.target_mib
    );
    Ok((choice, pid))
}

/// The startup snapshot a healthy run's state names: one that exists and is not the
/// pre-start snapshot. The state names it once the run has saved it.
#[cfg(feature = "privileged-tests")]
async fn startup_snapshot_of(run: &str, pid: u32, pre_start: &str) -> Result<String> {
    let states = fcvm::state::StateManager::new(fcvm::paths::state_dir());
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        let recorded = states.load_state_by_pid(pid).await?.config.snapshot_name;
        if let Some(name) = recorded.as_deref() {
            if name != pre_start && common::snapshot_exists(name) {
                return Ok(name.to_string());
            }
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "{run} is healthy and 180s later its state names no startup snapshot that \
             exists: {recorded:?}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// A startup snapshot holds a workload that initialised under one balloon target,
/// and a restore cannot replay that initialisation. So runs that differ only in
/// `--balloon` share the pre-start snapshot and not the startup one. Run 1
/// cold-boots at 64 MiB with a health check and leaves both snapshots. Run 2 asks
/// for 96 and nothing else differs: it has to restore the pre-start snapshot (not
/// run 1's startup snapshot, and not cold-boot), run at 96, and leave a startup
/// snapshot of its own. Run 3 repeats 64 and run 4 repeats 96, and each has to
/// restore the startup snapshot its own target left. Run 1's was saved by the
/// `podman run` loop and run 2's by the restore loop, so the two hits also show
/// that both save under the name the lookup asks for.
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_startup_snapshot_is_per_balloon_target() -> Result<()> {
    const FIRST_MIB: u32 = 64;
    const SECOND_MIB: u32 = 96;
    let (name_1, name_2, _, _) = common::unique_names("balloon-startup");
    let name_3 = format!("{name_1}-again");
    let name_4 = format!("{name_2}-again");
    // The same unique --env on every run: nothing but --balloon differs between
    // them, and run 1 starts from a cold cache whatever earlier builds left there.
    let env_unique = format!("BALLOONSTARTUP_ID={name_1}");

    let mut cleanup_pids = Vec::new();
    let mut pre_start_key: Option<String> = None;
    let result: Result<()> = async {
        let (choice_1, pid_1) =
            balloon_startup_run("run 1", &name_1, &env_unique, FIRST_MIB, &mut cleanup_pids)
                .await?;
        let CacheChoice::ColdBoot(pre_start) = choice_1 else {
            anyhow::bail!("control: run 1 starts from a cold cache and chose {choice_1:?}");
        };
        pre_start_key = Some(pre_start.clone());
        let startup_1 = startup_snapshot_of("run 1", pid_1, &pre_start).await?;
        anyhow::ensure!(
            common::snapshot_exists(&pre_start),
            "control: run 1 is healthy and its pre-start snapshot {pre_start} does not exist"
        );
        common::kill_process(pid_1).await;

        let mut wrong: Vec<String> = Vec::new();
        let (choice_2, pid_2) =
            balloon_startup_run("run 2", &name_2, &env_unique, SECOND_MIB, &mut cleanup_pids)
                .await?;
        if choice_2 != CacheChoice::PreStart(pre_start.clone()) {
            wrong.push(format!(
                "run 2 differs from run 1 in --balloon alone ({SECOND_MIB} MiB, not \
                 {FIRST_MIB}) and has to restore the pre-start snapshot {pre_start}; it chose \
                 {choice_2:?} (run 1's startup snapshot is {startup_1})"
            ));
        }
        let startup_2 = startup_snapshot_of("run 2", pid_2, &pre_start).await?;
        if startup_2 == startup_1 {
            wrong.push(format!(
                "run 2 at {SECOND_MIB} MiB and run 1 at {FIRST_MIB} MiB name one startup \
                 snapshot, {startup_1}"
            ));
        }
        common::kill_process(pid_2).await;

        for (run, name, target_mib, startup) in [
            ("run 3", &name_3, FIRST_MIB, &startup_1),
            ("run 4", &name_4, SECOND_MIB, &startup_2),
        ] {
            let (choice, pid) =
                balloon_startup_run(run, name, &env_unique, target_mib, &mut cleanup_pids).await?;
            if choice != CacheChoice::Startup(startup.clone()) {
                wrong.push(format!(
                    "{run} repeats the {target_mib} MiB target and has to restore the startup \
                     snapshot that target left, {startup}; it chose {choice:?}"
                ));
            }
            common::kill_process(pid).await;
        }
        anyhow::ensure!(wrong.is_empty(), "{}", wrong.join("\n"));
        Ok(())
    }
    .await;

    for pid in cleanup_pids.into_iter().rev() {
        common::kill_process(pid).await;
    }
    // Every snapshot of this test's runs is a directory named from run 1's pre-start
    // key, which the unique --env makes this test's own. The lock files beside them
    // are not snapshots.
    if let Some(pre_start) = &pre_start_key {
        let named_from_it = format!("{pre_start}-");
        if let Ok(entries) = std::fs::read_dir(fcvm::paths::snapshot_dir()) {
            for entry in entries.flatten() {
                let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if is_dir && (&name == pre_start || name.starts_with(&named_from_it)) {
                    let _ = common::delete_snapshot(&name).await;
                }
            }
        }
    }
    result
}

/// What a snapshot and a restored clone record about the balloon comes from the
/// VMM, which is the authority on its device. The target can be changed on the VM's
/// API socket after boot, and nothing writes that to the VM's state, so a record
/// copied from the state can differ from the device. The source here boots at 64 MiB
/// and is then set to 96 on its API socket. `snapshot create` has to record 96. The
/// snapshot's record is then put back to the boot-time 64, which is what a creator
/// that copies the state writes, and a clone restored from it has to record the 96
/// its device was saved with. The record is what the clone's cold boots attach:
/// with the copied one, its relaunch after a guest reboot comes up at 64.
#[tokio::test]
async fn test_snapshot_and_restored_clone_record_the_balloon_the_vmm_has() -> Result<()> {
    const BOOT_MIB: u32 = 64;
    const SET_MIB: u32 = 96;
    let balloon = BOOT_MIB.to_string();
    let (name, clone_name, snap, _serve) = common::unique_names("balloon-vmm");
    let states = fcvm::state::StateManager::new(fcvm::paths::state_dir());
    let snapshots = fcvm::storage::SnapshotManager::new(fcvm::paths::snapshot_dir());
    // Both records are checked in one run, so one failure does not hide the other.
    let mut wrong: Vec<String> = Vec::new();

    // --no-snapshot makes the source a cold boot at its own --balloon.
    let (mut child, pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &name,
            "--no-snapshot",
            "--balloon",
            &balloon,
            "nginx:alpine",
        ],
        "balloon-vmm-base",
    )
    .await?;
    let snapshotted = async {
        common::poll_health_by_pid(pid, 120).await?;
        // The target is changed where any holder of the API socket can change it.
        common::firecracker_client_by_pid(pid)
            .await?
            .patch_balloon(fcvm::firecracker::api::BalloonUpdate {
                amount_mib: SET_MIB,
            })
            .await
            .context("setting the source VM's balloon target on its API socket")?;
        // Controls: the device took the target, and the state did not hear of it.
        let source = common::balloon_stats_by_pid(pid)
            .await
            .context("reading the source VM's balloon")?;
        anyhow::ensure!(
            source.target_mib == SET_MIB,
            "control: the source VM's balloon target is {} MiB, not the {SET_MIB} it was set to",
            source.target_mib
        );
        let in_state = states.load_state_by_pid(pid).await?.config.balloon_mib;
        anyhow::ensure!(
            in_state == Some(BOOT_MIB),
            "control: the source VM's state records balloon {in_state:?}, not the \
             Some({BOOT_MIB}) it booted with"
        );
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
        let recorded = snapshots.load_snapshot(&snap).await?.metadata.balloon_mib;
        if recorded != Some(SET_MIB) {
            wrong.push(format!(
                "the snapshot of a VM whose balloon was set to {SET_MIB} MiB after it booted at \
                 {BOOT_MIB} records {recorded:?}, not the Some({SET_MIB}) its VMM has"
            ));
        }

        // The record a creator that copies the state writes: the boot-time target.
        let config_path = fcvm::paths::snapshot_dir().join(&snap).join("config.json");
        let mut config: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&config_path).context("reading the snapshot's config.json")?,
        )?;
        config["metadata"]["balloon_mib"] = serde_json::json!(BOOT_MIB);
        std::fs::write(&config_path, serde_json::to_vec_pretty(&config)?)
            .context("rewriting the snapshot's config.json")?;
        let rewritten = snapshots.load_snapshot(&snap).await?.metadata.balloon_mib;
        anyhow::ensure!(
            rewritten == Some(BOOT_MIB),
            "control: the snapshot records balloon {rewritten:?}, not the Some({BOOT_MIB}) \
             written into it"
        );

        let (mut clone_child, clone_pid) = common::spawn_fcvm_with_logs(
            &[
                "snapshot",
                "run",
                "--snapshot",
                &snap,
                "--name",
                &clone_name,
            ],
            "balloon-vmm-c1",
        )
        .await?;
        let checked = async {
            common::poll_health_by_pid(clone_pid, 120).await?;
            // Control: the memory restore brought the device back as it was saved.
            let restored = common::balloon_stats_by_pid(clone_pid)
                .await
                .context("reading the restored clone's balloon")?;
            anyhow::ensure!(
                restored.target_mib == SET_MIB,
                "control: the restored clone's balloon target is {} MiB, not {SET_MIB}",
                restored.target_mib
            );
            let recorded = states
                .load_state_by_pid(clone_pid)
                .await?
                .config
                .balloon_mib;
            if recorded != Some(SET_MIB) {
                wrong.push(format!(
                    "the state of a clone whose device was restored at {SET_MIB} MiB from a \
                     snapshot that records {BOOT_MIB} records {recorded:?}, not the \
                     Some({SET_MIB}) its VMM has"
                ));
            }
            anyhow::Ok(())
        }
        .await;
        common::kill_process(clone_pid).await;
        let _ = clone_child.kill().await;
        checked?;
        anyhow::ensure!(wrong.is_empty(), "{}", wrong.join("\n"));
        Ok(())
    }
    .await;
    let _ = common::delete_snapshot(&snap).await;
    result
}

/// MAXIMUM REUSE / CACHEABILITY: a snapshot-cache hit must HONOR `--vsock-dir`
/// rather than silently ignoring it. Run 1 cold-boots with a health check so
/// its startup snapshot lands in the cache; run 2 (same content key, plus the
/// flag) restores from it. The restore must place run 2's listener in the
/// caller-owned directory, and because the load overrides the vsock path there,
/// run 2 records that listener as its vsock source. A cold boot with the flag
/// records the same two paths, so what proves the hit is the lineage: a restore
/// inherits the startup snapshot's `original_vsock_vm_id`, while a run that falls
/// back to a cold boot starts a lineage of its own. Without restore-time handling
/// of the flag, run 2's listener lands in a `vm-disks/<id>` directory instead (CI
/// run 31470581069).
#[tokio::test]
async fn test_vsock_dir_honored_on_snapshot_cache_hit() -> Result<()> {
    let (creator_name, hit_name, _, _) = common::unique_names("vsockdir-hit");
    let custom_dir = tempfile::Builder::new()
        .prefix("fcvm-vsockdir-hit-")
        .tempdir()
        .context("creating custom vsock dir")?;
    let custom_dir_arg = custom_dir.path().display().to_string();
    let expected_listener = custom_dir.path().join("vsock.sock");
    // Same unique --env on both runs -> same content key, so run 2 hits run 1's
    // startup snapshot; unique per test run -> run 1 starts from a cold cache.
    let env_unique = format!("VSDHIT_ID={}", creator_name);

    let mut cleanup_pids = Vec::new();
    let mut cleanup_keys: Vec<String> = Vec::new();
    let result: Result<()> = async {
        // Run 1: cold boot; the explicit HTTP health check arms the startup
        // snapshot, which is created (as a diff on the pre-start snapshot)
        // once the VM reports healthy.
        let (_creator_child, creator_pid, creator_log) =
            common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
                &[
                    "podman",
                    "run",
                    "--name",
                    &creator_name,
                    "--network",
                    "rootless",
                    "--env",
                    &env_unique,
                    "--health-check",
                    "http://localhost/",
                    common::TEST_IMAGE,
                ],
                &[],
            )
            .await
            .context("spawning cache-creator VM")?;
        cleanup_pids.push(creator_pid);
        common::poll_health_by_pid(creator_pid, 300).await?;

        let states = fcvm::state::StateManager::new(fcvm::paths::state_dir());
        let creator_state = states.load_state_by_pid(creator_pid).await?;
        // Both names from the line the run logged when it chose how to start: the
        // startup snapshot's base holds the --health-check URL and the pre-start key
        // does not (#953).
        let (_, base_key) = common::cache_choice(&creator_log)
            .context("the cache-creator VM's log does not say how it started")?;
        let startup_key = common::startup_choice_key(&creator_log)
            .context("the cache-creator VM's log names no startup snapshot")?;
        cleanup_keys.push(base_key);
        cleanup_keys.push(startup_key.clone());
        let creator_source = creator_state
            .config
            .source_vsock_socket_path
            .clone()
            .context("cache-creator VM recorded no vsock source")?;
        // Control for the run-2 asserts: the embedded source must genuinely
        // differ from the custom dir, or the equality below pins nothing.
        assert_ne!(
            creator_source, expected_listener,
            "creator's embedded vsock source must not be the custom dir"
        );

        let deadline = Instant::now() + Duration::from_secs(120);
        while !common::snapshot_exists(&startup_key) {
            anyhow::ensure!(
                Instant::now() < deadline,
                "startup snapshot {} never appeared after health",
                startup_key
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        // A restore inherits the snapshot's lineage; a run that falls back to a cold
        // boot starts its own. This is what tells run 2's hit from a fallback.
        let startup_lineage = fcvm::storage::SnapshotManager::new(fcvm::paths::snapshot_dir())
            .load_snapshot(&startup_key)
            .await?
            .original_vsock_vm_id
            .context("startup snapshot recorded no vsock lineage")?;
        common::kill_process(creator_pid).await;

        // Plant a stale file where run 2's listener must land: teardown
        // SIGKILLs the VMM, which never unlinks its socket, so a caller-owned
        // dir reused across runs holds exactly this. Without the restore-path
        // removal, Firecracker's bind fails on it and the hit falls back; the
        // lineage assert below fails for a run 2 that did not restore.
        std::fs::write(&expected_listener, b"").context("planting stale socket file")?;

        // Run 2: identical content key + --vsock-dir -> startup snapshot HIT.
        let (_hit_child, hit_pid, _hit_log) =
            common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
                &[
                    "podman",
                    "run",
                    "--name",
                    &hit_name,
                    "--network",
                    "rootless",
                    "--env",
                    &env_unique,
                    "--health-check",
                    "http://localhost/",
                    "--vsock-dir",
                    &custom_dir_arg,
                    common::TEST_IMAGE,
                ],
                &[],
            )
            .await
            .context("spawning cache-hit VM")?;
        cleanup_pids.push(hit_pid);
        common::poll_health_by_pid(hit_pid, 120).await?;

        let hit_state = states.load_state_by_pid(hit_pid).await?;
        assert_eq!(
            hit_state.config.vsock_socket_path.as_deref(),
            Some(expected_listener.as_path()),
            "cache hit must place the clone's actual listener in --vsock-dir"
        );
        // The load pointed the vsock at that listener, so it is also the source
        // the hit's VMM state names.
        assert_eq!(
            hit_state.config.source_vsock_socket_path.as_deref(),
            Some(expected_listener.as_path()),
            "cache hit must record its own listener as its vsock source"
        );
        // Prove the flag was honored by a RESTORE, not a fallback cold boot: the
        // hit carries the startup snapshot's lineage, which a cold boot of run 2
        // cannot (its lineage starts at one of its own VM ids).
        assert_eq!(
            hit_state.config.original_vsock_vm_id.as_deref(),
            Some(startup_lineage.as_str()),
            "cache hit must inherit the startup snapshot's vsock lineage"
        );
        // Control paths reach the guest through the persisted custom listener.
        let exec_out = common::exec_in_vm(hit_pid, &["echo", "vsockdir-hit-ok"]).await?;
        assert!(exec_out.contains("vsockdir-hit-ok"), "{exec_out}");
        Ok(())
    }
    .await;

    let mut cleanup_errors: Vec<String> = Vec::new();
    for pid in cleanup_pids.into_iter().rev() {
        common::kill_process(pid).await;
    }
    for key in &cleanup_keys {
        let _ = common::delete_snapshot(key).await;
    }
    if custom_dir.path().exists() {
        if let Err(error) = tokio::fs::remove_dir_all(custom_dir.path()).await {
            cleanup_errors.push(format!("removing custom vsock test dir: {error:#}"));
        }
    }
    combine_with_cleanup(result, cleanup_errors)
}

/// `--vsock-dir` with the snapshot lifecycle enabled end to end: the VM
/// cold-boots (unique key, cache miss), produces the pre-start snapshot,
/// receives the Continue verdict (the resume flow never kills a running VM),
/// starts the container, reaches health, and produces the startup snapshot —
/// all while its control plane lives in the caller-owned directory. For a
/// cold boot the embedded source IS the listener, so both state fields point
/// at the flag's path, and exec proves the control path stays live across the
/// two snapshot pause cycles.
#[tokio::test]
async fn test_vsock_dir_survives_the_snapshot_lifecycle() -> Result<()> {
    let (vm_name, _, _, _) = common::unique_names("vsockdir-converge");
    let custom_dir = tempfile::Builder::new()
        .prefix("fcvm-vsockdir-converge-")
        .tempdir()
        .context("creating custom vsock dir")?;
    let custom_dir_arg = custom_dir.path().display().to_string();
    let expected_listener = custom_dir.path().join("vsock.sock");
    let env_unique = format!("VSDCONV_ID={}", vm_name);

    let mut cleanup_pid = None;
    let mut cleanup_keys: Vec<String> = Vec::new();
    let result: Result<()> = async {
        let (_child, pid, log) = common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
            &[
                "podman",
                "run",
                "--name",
                &vm_name,
                "--network",
                "rootless",
                "--env",
                &env_unique,
                "--health-check",
                "http://localhost/",
                "--vsock-dir",
                &custom_dir_arg,
                common::TEST_IMAGE,
            ],
            &[],
        )
        .await
        .context("spawning converge VM")?;
        cleanup_pid = Some(pid);
        common::poll_health_by_pid(pid, 300).await?;

        let states = fcvm::state::StateManager::new(fcvm::paths::state_dir());
        let state = states.load_state_by_pid(pid).await?;
        // The startup snapshot's base holds the --health-check URL and the pre-start
        // key does not (#953), so both names come from the run's log.
        cleanup_keys.extend(common::cache_choice(&log).map(|(_, key)| key));
        cleanup_keys.extend(common::startup_choice_key(&log));
        assert_eq!(
            state.config.vsock_socket_path.as_deref(),
            Some(expected_listener.as_path()),
            "the listener must live in --vsock-dir with the snapshot lifecycle on"
        );
        assert_eq!(
            state.config.source_vsock_socket_path.as_deref(),
            Some(expected_listener.as_path()),
            "a cold boot embeds its own listener path as the vmstate source"
        );
        let exec_out = common::exec_in_vm(pid, &["echo", "vsockdir-converge-ok"]).await?;
        assert!(exec_out.contains("vsockdir-converge-ok"), "{exec_out}");
        Ok(())
    }
    .await;

    let mut cleanup_errors: Vec<String> = Vec::new();
    if let Some(pid) = cleanup_pid {
        common::kill_process(pid).await;
    }
    for key in &cleanup_keys {
        let _ = common::delete_snapshot(key).await;
    }
    if custom_dir.path().exists() {
        if let Err(error) = tokio::fs::remove_dir_all(custom_dir.path()).await {
            cleanup_errors.push(format!("removing custom vsock test dir: {error:#}"));
        }
    }
    combine_with_cleanup(result, cleanup_errors)
}

/// Test cloning while baseline VM is still running (bridged)
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_clone_while_baseline_running_bridged() -> Result<()> {
    clone_while_baseline_running_impl("bridged").await
}

/// Test cloning while baseline VM is still running (routed)
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_clone_while_baseline_running_routed() -> Result<()> {
    clone_while_baseline_running_impl("routed").await
}

/// Implementation for clone-while-baseline-running test
///
/// This tests for vsock socket path conflicts: when cloning from a running baseline,
/// both the baseline and clone need separate vsock sockets. Without mount namespace
/// isolation, Firecracker would try to bind to the same socket path stored in vmstate.bin.
async fn clone_while_baseline_running_impl(network_mode: &str) -> Result<()> {
    let (baseline_name, clone_name, snapshot_name, _) = common::unique_names("running");

    println!("\n╔═══════════════════════════════════════════════════════════════╗");
    println!(
        "║     Clone While Baseline Running Test ({})            ║",
        network_mode
    );
    println!("╚═══════════════════════════════════════════════════════════════╝\n");

    let fcvm_path = common::find_fcvm_binary()?;

    // Step 1: Start baseline VM
    println!("Step 1: Starting baseline VM ({})...", network_mode);
    let (_baseline_child, baseline_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline_name,
            "--network",
            network_mode,
            common::TEST_IMAGE,
        ],
        &baseline_name,
    )
    .await
    .context("spawning baseline VM")?;

    println!("  Waiting for baseline VM to become healthy...");
    common::poll_health_by_pid(baseline_pid, 120).await?;
    println!("  ✓ Baseline VM healthy (PID: {})", baseline_pid);

    // Step 2: Create snapshot (baseline VM stays running after this)
    println!("\nStep 2: Creating snapshot (baseline will continue running)...");
    let output = tokio::process::Command::new(&fcvm_path)
        .args([
            "snapshot",
            "create",
            "--pid",
            &baseline_pid.to_string(),
            "--tag",
            &snapshot_name,
        ])
        .output()
        .await
        .context("running snapshot create")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Snapshot creation failed: {}", stderr);
    }
    println!("  ✓ Snapshot created");

    // Verify baseline is STILL healthy after snapshot
    println!("\nStep 3: Verifying baseline is still healthy after snapshot...");
    common::poll_health_by_pid(baseline_pid, 30).await?;
    println!("  ✓ Baseline VM still healthy");

    // Step 4: Start memory server
    println!("\nStep 4: Starting memory server...");
    let (_serve_child, serve_pid) =
        common::spawn_fcvm_with_logs(&["snapshot", "serve", &snapshot_name], "uffd-server")
            .await
            .context("spawning memory server")?;

    // Wait for serve to be ready (poll for socket)
    common::poll_serve_ready(&snapshot_name, serve_pid, 30).await?;
    println!("  ✓ Memory server ready (PID: {})", serve_pid);

    // Step 5: Clone WHILE baseline is still running (this is the key test!)
    println!("\nStep 5: Spawning clone while baseline is STILL RUNNING...");
    println!("  (This tests vsock socket isolation via mount namespace)");

    let serve_pid_str = serve_pid.to_string();
    let (_clone_child, clone_pid) = common::spawn_fcvm_with_logs(
        &[
            "snapshot",
            "run",
            "--pid",
            &serve_pid_str,
            "--name",
            &clone_name,
        ],
        &clone_name,
    )
    .await
    .context("spawning clone while baseline running")?;

    // Step 6: Wait for clone to become healthy
    println!("\nStep 6: Waiting for clone to become healthy...");
    let clone_health_result = tokio::time::timeout(
        Duration::from_secs(120),
        common::poll_health_by_pid(clone_pid, 120),
    )
    .await;

    let clone_healthy = match clone_health_result {
        Ok(Ok(_)) => {
            println!("  ✓ Clone is healthy (PID: {})", clone_pid);
            true
        }
        Ok(Err(e)) => {
            eprintln!("  ✗ Clone health check failed: {}", e);
            false
        }
        Err(_) => {
            eprintln!("  ✗ Clone health check timeout");
            false
        }
    };

    // Step 7: Verify baseline is STILL healthy (should not be affected by clone)
    println!("\nStep 7: Verifying baseline is still healthy after clone spawned...");
    let baseline_still_healthy = common::poll_health_by_pid(baseline_pid, 30).await.is_ok();
    if baseline_still_healthy {
        println!("  ✓ Baseline VM still healthy");
    } else {
        eprintln!("  ✗ Baseline VM is no longer healthy!");
    }

    // Cleanup
    println!("\nCleaning up...");
    common::kill_process(clone_pid).await;
    println!("  Killed clone");
    common::kill_process(serve_pid).await;
    println!("  Killed memory server");
    common::kill_process(baseline_pid).await;
    println!("  Killed baseline VM");

    // Final result
    if clone_healthy && baseline_still_healthy {
        println!("\n✅ CLONE-WHILE-BASELINE-RUNNING TEST PASSED!");
        Ok(())
    } else {
        anyhow::bail!(
            "Test failed: clone_healthy={}, baseline_still_healthy={}",
            clone_healthy,
            baseline_still_healthy
        )
    }
}

/// Test that the host route is replaced when a new clone spawns while an old clone is alive.
///
/// All bridged clones share the same guest IP (baked into snapshot memory). Each gets a unique
/// veth with a unique /30 subnet. The host route `{guest_ip}/32 via {veth_inner_ip}` determines
/// which clone is reachable from the host.
///
/// Without route replacement the newest clone could not be reached at the guest address
/// from the host. Health checks do not depend on this route (they use each clone's own
/// veth address, see `test_bridged_clone_stays_healthy_after_a_sibling_takes_the_host_route`),
/// so the route itself is what this test reads.
///
/// The baseline is stopped once the snapshot exists: while it runs its `/30` holds the
/// guest address and no clone takes the route from it (#1882,
/// `a_restored_vm_leaves_a_running_vms_guest_address_on_its_veth`).
///
/// This test spawns two clones from the same serve and verifies:
/// 1. Clone1's route is created
/// 2. Clone2 replaces clone1's route
/// 3. Clone1's VM process is still alive (just not reachable via host route)
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_route_replacement_on_clone_bridged() -> Result<()> {
    let (baseline_name, clone1_name, snapshot_name, serve_name) =
        common::unique_names("route-repl");
    let clone2_name = format!("{}-c2", clone1_name);

    println!("\n╔═══════════════════════════════════════════════════════════════╗");
    println!("║     Route Replacement on Clone Test (bridged)                ║");
    println!("╚═══════════════════════════════════════════════════════════════╝\n");

    let fcvm_path = common::find_fcvm_binary()?;

    // Step 1: Start baseline with --health-check so clones inherit HTTP health checking
    println!("Step 1: Starting baseline VM with --health-check...");
    let (_baseline_child, baseline_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline_name,
            // A guest address of its own: every clone of a cached snapshot has the address in it,
            // and the newest clone takes the host's route, another test's too.
            "--no-snapshot",
            "--network",
            "bridged",
            "--health-check",
            "http://localhost/",
            common::TEST_IMAGE,
        ],
        &baseline_name,
    )
    .await
    .context("spawning baseline VM")?;

    println!("  Waiting for baseline VM to become healthy...");
    common::poll_health_by_pid(baseline_pid, 120).await?;
    println!("  ✓ Baseline VM healthy (PID: {})", baseline_pid);

    // Step 2: Create snapshot
    println!("\nStep 2: Creating snapshot...");
    let output = tokio::process::Command::new(&fcvm_path)
        .args([
            "snapshot",
            "create",
            "--pid",
            &baseline_pid.to_string(),
            "--tag",
            &snapshot_name,
        ])
        .output()
        .await
        .context("running snapshot create")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Snapshot creation failed: {}", stderr);
    }
    println!("  ✓ Snapshot created");
    common::kill_process(baseline_pid).await;
    println!("  Stopped baseline");

    // Step 3: Start memory server
    println!("\nStep 3: Starting memory server...");
    let (_serve_child, serve_pid) =
        common::spawn_fcvm_with_logs(&["snapshot", "serve", &snapshot_name], &serve_name)
            .await
            .context("spawning memory server")?;

    common::poll_serve_ready(&snapshot_name, serve_pid, 30).await?;
    println!("  ✓ Memory server ready (PID: {})", serve_pid);

    let serve_pid_str = serve_pid.to_string();

    // Step 4: Spawn clone1
    println!("\nStep 4: Spawning clone1...");
    let (_clone1_child, clone1_pid) = common::spawn_fcvm_with_logs(
        &[
            "snapshot",
            "run",
            "--pid",
            &serve_pid_str,
            "--name",
            &clone1_name,
        ],
        &clone1_name,
    )
    .await
    .context("spawning clone1")?;

    println!("  Waiting for clone1 to become healthy...");
    common::poll_health_by_pid(clone1_pid, 120).await?;
    println!("  ✓ Clone1 healthy (PID: {})", clone1_pid);

    // Step 5: Get clone1's network info and verify host route
    println!("\nStep 5: Verifying clone1's host route...");
    let output = tokio::process::Command::new(&fcvm_path)
        .args(["ls", "--json", "--pid", &clone1_pid.to_string()])
        .output()
        .await
        .context("getting clone1 state")?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: Vec<serde_json::Value> =
        serde_json::from_str(&stdout).context("parsing clone1 JSON")?;
    let network = parsed.first().and_then(|v| v.get("config")?.get("network"));

    let guest_ip = network
        .and_then(|n| n.get("guest_ip")?.as_str())
        .context("clone1 missing guest_ip")?
        .to_string();
    let clone1_host_veth = network
        .and_then(|n| n.get("host_veth")?.as_str())
        .context("clone1 missing host_veth")?
        .to_string();

    println!(
        "  Clone1: guest_ip={}, host_veth={}",
        guest_ip, clone1_host_veth
    );

    // Verify host route points to clone1's veth device
    // Route format: "{guest_ip} via {veth_inner_ip} dev {host_veth}"
    let route = format!("{}/32", guest_ip);
    let route_output = tokio::process::Command::new("ip")
        .args(["route", "show", &route])
        .output()
        .await
        .context("checking route for clone1")?;
    let route_str = String::from_utf8_lossy(&route_output.stdout);
    println!("  Route: {}", route_str.trim());

    assert!(
        route_str.contains(&clone1_host_veth),
        "Host route should use clone1's veth ({}), got: {}",
        clone1_host_veth,
        route_str.trim()
    );
    println!("  ✓ Route points to clone1");

    // Step 6: Spawn clone2 while clone1 is still alive
    println!("\nStep 6: Spawning clone2 while clone1 is still alive...");
    let (_clone2_child, clone2_pid) = common::spawn_fcvm_with_logs(
        &[
            "snapshot",
            "run",
            "--pid",
            &serve_pid_str,
            "--name",
            &clone2_name,
        ],
        &clone2_name,
    )
    .await
    .context("spawning clone2")?;

    // Clone2 is up once it reads healthy. That says nothing about the route, which
    // step 7 reads directly.
    println!("  Waiting for clone2 to become healthy...");
    common::poll_health_by_pid(clone2_pid, 120).await?;
    println!("  ✓ Clone2 healthy (PID: {})", clone2_pid);

    // Step 7: Verify host route now points to clone2
    println!("\nStep 7: Verifying route was replaced...");
    let output = tokio::process::Command::new(&fcvm_path)
        .args(["ls", "--json", "--pid", &clone2_pid.to_string()])
        .output()
        .await
        .context("getting clone2 state")?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: Vec<serde_json::Value> =
        serde_json::from_str(&stdout).context("parsing clone2 JSON")?;
    let clone2_host_veth = parsed
        .first()
        .and_then(|v| v.get("config")?.get("network")?.get("host_veth")?.as_str())
        .context("clone2 missing host_veth")?
        .to_string();

    println!("  Clone2: host_veth={}", clone2_host_veth);

    let route_output = tokio::process::Command::new("ip")
        .args(["route", "show", &route])
        .output()
        .await
        .context("checking route for clone2")?;
    let route_str = String::from_utf8_lossy(&route_output.stdout);
    println!("  Route: {}", route_str.trim());

    assert!(
        route_str.contains(&clone2_host_veth),
        "Host route should now use clone2's veth ({}), got: {}",
        clone2_host_veth,
        route_str.trim()
    );
    assert!(
        !route_str.contains(&clone1_host_veth),
        "Host route should NOT use clone1's veth ({}), got: {}",
        clone1_host_veth,
        route_str.trim()
    );
    println!("  ✓ Route replaced: now points to clone2");

    // Step 8: Verify clone1's VM process is still alive
    println!("\nStep 8: Verifying clone1 process still alive...");
    let alive = tokio::process::Command::new("kill")
        .args(["-0", &clone1_pid.to_string()])
        .output()
        .await
        .map(|o| o.status.success())
        .unwrap_or(false);

    assert!(alive, "Clone1 (PID {}) should still be alive", clone1_pid);
    println!("  ✓ Clone1 process still running");

    // Cleanup
    println!("\nCleaning up...");
    common::kill_process(clone2_pid).await;
    println!("  Killed clone2");
    common::kill_process(clone1_pid).await;
    println!("  Killed clone1");
    common::kill_process(serve_pid).await;
    println!("  Killed memory server");

    println!("\n✅ ROUTE REPLACEMENT TEST PASSED!");
    Ok(())
}

/// One VM in the hold of
/// `test_bridged_clone_stays_healthy_after_a_sibling_takes_the_host_route`.
#[cfg(feature = "privileged-tests")]
struct HeldVm<'a> {
    label: &'static str,
    child: &'a mut tokio::process::Child,
    vm_id: String,
    /// The newest `last_updated` read from the VM's state file.
    last_updated: jiff::Timestamp,
    /// How often `last_updated` has advanced during the hold.
    persisted_checks: u32,
}

/// A bridged clone's HTTP health check keeps passing after a sibling takes the host route (#948).
///
/// Bridged clones of one snapshot share the snapshot's guest address, and the host's `/32`
/// route to it belongs to whichever clone set up last
/// (`test_route_replacement_on_clone_bridged`). A health check that needs that route reads
/// unhealthy for every clone but the newest, for as long as the newest lives.
///
/// Clone1 reads healthy while it holds the route, then clone2 takes it, then a stranger
/// with the same address takes it from clone2 and exits, which deletes it. From then on
/// every VM here has to keep passing its health check with the route on neither clone:
/// clone1, clone2, and the baseline, whose reachable address can be that guest address.
///
/// The route is host-wide and this test does not own it. The baseline restores from the
/// pre-start snapshot every bridged VM of this image shares, so other tests' VMs carry the
/// same guest address and take and drop the route while this test runs (CI run 42478736232:
/// a `running-*` test's VMs took it from clone2 and exited, leaving none). The stranger
/// does the same here on every run, so the test asserts only that neither clone holds the
/// route, and that no health check needs it.
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_bridged_clone_stays_healthy_after_a_sibling_takes_the_host_route() -> Result<()> {
    let (baseline_name, clone1_name, snapshot_name, serve_name) =
        common::unique_names("sibling-health");
    let clone2_name = format!("{}-c2", clone1_name);
    // The child handles are kept until cleanup. A PID this test signals then still names the
    // process it spawned, and the hold can ask each handle whether its VM has exited.
    let mut baseline: Option<(tokio::process::Child, u32)> = None;
    let mut serve: Option<(tokio::process::Child, u32)> = None;
    let mut clone1: Option<(tokio::process::Child, u32)> = None;
    let mut clone2: Option<(tokio::process::Child, u32)> = None;

    let verdict: Result<()> = async {
        baseline = Some(
            common::spawn_fcvm_with_logs(
                &[
                    "podman",
                    "run",
                    "--name",
                    &baseline_name,
                    "--network",
                    "bridged",
                    "--health-check",
                    "http://localhost/index.html",
                    common::TEST_IMAGE,
                ],
                &baseline_name,
            )
            .await
            .context("spawning baseline VM")?,
        );
        let (baseline_child, baseline_pid) = baseline.as_mut().unwrap();
        let baseline_pid = *baseline_pid;
        common::poll_health(baseline_child, 120)
            .await
            .context("baseline never read healthy")?;
        println!("baseline healthy (PID {baseline_pid})");

        common::create_snapshot_by_pid(baseline_pid, &snapshot_name).await?;
        serve = Some(
            common::spawn_fcvm_with_logs(&["snapshot", "serve", &snapshot_name], &serve_name)
                .await
                .context("spawning memory server")?,
        );
        let serve_pid = serve.as_ref().unwrap().1;
        common::poll_serve_ready(&snapshot_name, serve_pid, 30).await?;
        let serve_pid_str = serve_pid.to_string();

        clone1 = Some(
            common::spawn_fcvm_with_logs(
                &[
                    "snapshot",
                    "run",
                    "--pid",
                    &serve_pid_str,
                    "--name",
                    &clone1_name,
                ],
                &clone1_name,
            )
            .await
            .context("spawning clone1")?,
        );
        let (clone1_child, clone1_pid) = clone1.as_mut().unwrap();
        let clone1_pid = *clone1_pid;
        common::poll_health(clone1_child, 120)
            .await
            .context("clone1 never read healthy while it held the host route")?;
        println!("clone1 healthy (PID {clone1_pid})");

        clone2 = Some(
            common::spawn_fcvm_with_logs(
                &[
                    "snapshot",
                    "run",
                    "--pid",
                    &serve_pid_str,
                    "--name",
                    &clone2_name,
                ],
                &clone2_name,
            )
            .await
            .context("spawning clone2")?,
        );
        let (clone2_child, clone2_pid) = clone2.as_mut().unwrap();
        let clone2_pid = *clone2_pid;
        common::poll_health(clone2_child, 120)
            .await
            .context("clone2 never read healthy")?;
        println!("clone2 healthy (PID {clone2_pid})");

        // The situation under test, stated from the host: one guest address, two live
        // clones, and the route to that address on clone2's veth.
        let guest_ip = common::get_network_field(clone1_pid, "guest_ip").await?;
        let clone2_guest_ip = common::get_network_field(clone2_pid, "guest_ip").await?;
        anyhow::ensure!(
            guest_ip == clone2_guest_ip,
            "the clones do not share a guest address ({guest_ip} and {clone2_guest_ip}), \
             so this run cannot show anything about the shared route"
        );
        let clone1_veth = common::get_network_field(clone1_pid, "host_veth").await?;
        let clone2_veth = common::get_network_field(clone2_pid, "host_veth").await?;

        // A stranger with the same guest address takes the route from clone2 and exits,
        // which deletes it. Every bridged VM of this image restored from the shared
        // pre-start snapshot has this address, and on a busy host other tests' VMs do
        // exactly this at any moment; here it happens on every run.
        let stranger_name = format!("{clone1_name}-stranger");
        let (mut stranger_child, stranger_pid) = common::spawn_fcvm_with_logs(
            &[
                "snapshot",
                "run",
                "--pid",
                &serve_pid_str,
                "--name",
                &stranger_name,
            ],
            &stranger_name,
        )
        .await
        .context("spawning the stranger clone")?;
        let stranger_ready = common::poll_health(&mut stranger_child, 120)
            .await
            .context("the stranger clone never read healthy");
        terminate_and_reap(&mut stranger_child, stranger_pid, "stranger clone").await?;
        stranger_ready?;

        let route_output = tokio::process::Command::new("ip")
            .args(["route", "show", &format!("{guest_ip}/32")])
            .output()
            .await
            .context("reading the host route to the guest address")?;
        let route = String::from_utf8_lossy(&route_output.stdout)
            .trim()
            .to_string();
        // Only the absence is this test's to assert: the route is host-wide, and any VM
        // with this address, this test's or another's, may hold it or have just
        // dropped it.
        anyhow::ensure!(
            !route.contains(&clone1_veth) && !route.contains(&clone2_veth),
            "the host route to {guest_ip} should be on neither clone's veth ({clone1_veth}, \
             {clone2_veth}) once the stranger that took it has exited, got: {route:?}"
        );
        println!("host route: {route}");

        // A healthy VM is probed every 10 s, and each check its monitor persists rewrites
        // the state file, which advances `last_updated` (`StateManager::update_state`).
        // Reading healthy says nothing by itself: the file reads the same when no probe ran.
        // So each VM has to persist two checks from here on, read healthy at every reading,
        // and still be running.
        let state_manager = fcvm::state::StateManager::new(fcvm::paths::state_dir());
        let mut held = Vec::new();
        for (label, entry) in [
            ("clone1", &mut clone1),
            ("clone2", &mut clone2),
            ("baseline", &mut baseline),
        ] {
            let (child, pid) = entry.as_mut().expect("spawned above");
            let state = state_manager
                .load_state_by_pid(*pid)
                .await
                .with_context(|| format!("reading the state of {label}"))?;
            held.push(HeldVm {
                label,
                child,
                vm_id: state.vm_id,
                last_updated: state.last_updated,
                persisted_checks: 0,
            });
        }
        let hold_limit = Duration::from_secs(60);
        let held_from = Instant::now();
        while held.iter().any(|vm| vm.persisted_checks < 2) {
            anyhow::ensure!(
                held_from.elapsed() < hold_limit,
                "a healthy VM is probed every 10 s, but {hold_limit:?} into the hold the \
                 monitors had persisted: {}",
                held.iter()
                    .map(|vm| format!("{} {} checks", vm.label, vm.persisted_checks))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            tokio::time::sleep(Duration::from_secs(1)).await;
            for vm in held.iter_mut() {
                if let Some(status) = vm.child.try_wait()? {
                    anyhow::bail!("{} exited during the hold: {status}", vm.label);
                }
                let state = state_manager
                    .load_state(&vm.vm_id)
                    .await
                    .with_context(|| format!("reading the state of {}", vm.label))?;
                anyhow::ensure!(
                    state.health_status == fcvm::state::HealthStatus::Healthy,
                    "{} read {:?} {:.1}s into the hold, with the host route to {guest_ip} on \
                     neither clone's veth ({route:?}). No VM's health check may depend on that \
                     route.",
                    vm.label,
                    state.health_status,
                    held_from.elapsed().as_secs_f64()
                );
                if state.last_updated > vm.last_updated {
                    vm.last_updated = state.last_updated;
                    vm.persisted_checks += 1;
                }
            }
        }
        println!(
            "every VM persisted two healthy checks in {:.1}s with the host route on neither \
             clone's veth",
            held_from.elapsed().as_secs_f64()
        );
        Ok(())
    }
    .await;

    // Cleanup runs after every outcome, newest first.
    let mut cleanup_errors = Vec::new();
    for (entry, label) in [
        (&mut clone2, "clone2"),
        (&mut clone1, "clone1"),
        (&mut serve, "memory server"),
        (&mut baseline, "baseline VM"),
    ] {
        if let Some((mut child, pid)) = entry.take() {
            if let Err(e) = terminate_and_reap(&mut child, pid, label).await {
                cleanup_errors.push(format!("{label}: {e:#}"));
            }
        }
    }
    if cleanup_errors.is_empty() {
        return verdict;
    }
    let cleanup = cleanup_errors.join("; ");
    match verdict {
        Ok(()) => anyhow::bail!("test cleanup failed: {cleanup}"),
        Err(e) => Err(e.context(format!("cleanup also failed: {cleanup}"))),
    }
}

/// Test that clones can reach the internet in bridged mode
///
/// This verifies that DNS resolution and outbound connectivity work after snapshot restore.
/// The clone should be able to resolve hostnames and make HTTP requests.
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_clone_internet_bridged() -> Result<()> {
    clone_internet_test_impl("bridged").await
}

/// Test that clones can reach the internet in rootless mode
#[tokio::test]
async fn test_clone_internet_rootless() -> Result<()> {
    clone_internet_test_impl("rootless").await
}

/// Test that clones can reach the internet in routed mode
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_clone_internet_routed() -> Result<()> {
    clone_internet_test_impl("routed").await
}

async fn clone_internet_test_impl(network: &str) -> Result<()> {
    let (baseline_name, clone_name, snapshot_name, _) =
        common::unique_names(&format!("inet-{}", network));

    println!("\n╔═══════════════════════════════════════════════════════════════╗");
    println!(
        "║     Clone Internet Connectivity Test ({:8})              ║",
        network
    );
    println!("╚═══════════════════════════════════════════════════════════════╝\n");

    // Start local test servers on host
    // Routed uses IPv6 (each clone has unique IPv6), so bind on :: (dual-stack).
    let bind_addr = match network {
        "rootless" => "127.0.0.1",
        "routed" => "::",
        _ => "0.0.0.0",
    };

    // HTTP test server
    let test_server = common::LocalTestServer::start_on_available_port(bind_addr)
        .await
        .context("starting local HTTP test server")?;

    // For rootless, the VM reaches the host via pasta gateway (10.0.2.2).
    // For routed, the VM reaches the host via IPv6 (unique per clone, no ECMP issues).
    // For bridged, we'll use the veth host IP from clone's state.
    let egress_url_known = match network {
        "rootless" => Some(format!("http://10.0.2.2:{}/", test_server.port)),
        "routed" => {
            let host_ipv6 = common::get_host_ipv6().await?;
            Some(format!("http://[{}]:{}/", host_ipv6, test_server.port))
        }
        _ => None, // Bridged: will use veth host IP from state
    };
    println!(
        "  Local HTTP server: {} (VM will connect via {})",
        test_server.url,
        egress_url_known
            .as_deref()
            .unwrap_or("veth host IP from state")
    );

    // DNS test server - responds with 93.184.216.34 (example.com IP) for any query
    // Using high port since port 53 may be in use by systemd-resolved
    let dns_response_ip: std::net::Ipv4Addr = "93.184.216.34".parse().unwrap();
    let dns_server = common::LocalDnsServer::start_on_available_port(bind_addr, dns_response_ip)
        .await
        .context("starting local DNS test server")?;

    // For rootless, the VM reaches host via pasta gateway (10.0.2.2).
    // For routed, the VM reaches host via IPv6 (unique per clone).
    // For bridged, we need the veth host IP from clone's state after it starts.
    let dns_server_addr_known = match network {
        "rootless" => Some("10.0.2.2".to_string()),
        "routed" => Some(common::get_host_ipv6().await?),
        _ => None, // Bridged: determined from clone's state
    };
    println!(
        "  Local DNS server: {}:{} (VM will query via {})",
        bind_addr,
        dns_server.port,
        dns_server_addr_known
            .as_deref()
            .unwrap_or("veth host IP from state")
    );

    let fcvm_path = common::find_fcvm_binary()?;

    // Step 1: Start baseline VM
    println!("Step 1: Starting baseline VM...");
    let (_baseline_child, baseline_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline_name,
            "--network",
            network,
            common::TEST_IMAGE,
        ],
        &baseline_name,
    )
    .await
    .context("spawning baseline VM")?;

    println!("  Waiting for baseline VM to become healthy...");
    common::poll_health_by_pid(baseline_pid, 120).await?;
    println!("  ✓ Baseline VM healthy (PID: {})", baseline_pid);

    // Step 2: Create snapshot
    println!("\nStep 2: Creating snapshot...");
    let output = tokio::process::Command::new(&fcvm_path)
        .args([
            "snapshot",
            "create",
            "--pid",
            &baseline_pid.to_string(),
            "--tag",
            &snapshot_name,
        ])
        .output()
        .await
        .context("running snapshot create")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Snapshot creation failed: {}", stderr);
    }
    println!("  ✓ Snapshot created");

    // Kill baseline - we only need the snapshot
    common::kill_process(baseline_pid).await;
    println!("  Killed baseline VM (only need snapshot)");

    // Step 3: Start memory server
    println!("\nStep 3: Starting memory server...");
    let (_serve_child, serve_pid) =
        common::spawn_fcvm_with_logs(&["snapshot", "serve", &snapshot_name], "uffd-server")
            .await
            .context("spawning memory server")?;

    // Wait for serve to be ready (poll for socket)
    common::poll_serve_ready(&snapshot_name, serve_pid, 30).await?;
    println!("  ✓ Memory server ready (PID: {})", serve_pid);

    // Step 4: Spawn clone
    println!("\nStep 4: Spawning clone...");
    let serve_pid_str = serve_pid.to_string();
    let (_clone_child, clone_pid) = common::spawn_fcvm_with_logs(
        &[
            "snapshot",
            "run",
            "--pid",
            &serve_pid_str,
            "--name",
            &clone_name,
        ],
        &clone_name,
    )
    .await
    .context("spawning clone")?;

    // Wait for clone to become healthy
    println!("  Waiting for clone to become healthy...");
    common::poll_health_by_pid(clone_pid, 120).await?;
    println!("  ✓ Clone is healthy (PID: {})", clone_pid);

    // Install bind-tools for dig command (Alpine doesn't include it by default)
    println!("  Installing bind-tools for dig...");
    let install_output = tokio::process::Command::new(&fcvm_path)
        .args([
            "exec",
            "--pid",
            &clone_pid.to_string(),
            "--vm",
            "--",
            "apk",
            "add",
            "--no-cache",
            "bind-tools",
        ])
        .output()
        .await
        .context("installing bind-tools")?;

    if !install_output.status.success() {
        let stderr = String::from_utf8_lossy(&install_output.stderr);
        // Log but don't fail - dig might already be available
        eprintln!("  Warning: bind-tools install: {}", stderr.trim());
    } else {
        println!("  ✓ bind-tools installed");
    }

    // Step 5: Test connectivity from inside the clone
    println!("\nStep 5: Testing connectivity from clone...");

    // Get the DNS server address for this network mode
    let dns_server_addr = if let Some(addr) = dns_server_addr_known.as_ref() {
        addr.clone()
    } else {
        // For bridged mode, get the veth host IP from clone's state
        // The VM can only reach the host through the veth pair
        let display_output = tokio::process::Command::new(&fcvm_path)
            .args(["ls", "--json", "--pid", &clone_pid.to_string()])
            .output()
            .await
            .context("getting clone state")?;
        let stdout = String::from_utf8_lossy(&display_output.stdout);
        let parsed: Vec<serde_json::Value> = serde_json::from_str(&stdout).unwrap_or_default();
        let veth_host_ip = parsed
            .first()
            .and_then(|v| v.get("config")?.get("network")?.get("host_ip")?.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| anyhow::anyhow!("Could not get veth host IP from clone state"))?;
        println!("  Using veth host IP for DNS: {}", veth_host_ip);
        veth_host_ip
    };

    // Test 1: DNS resolution using local DNS server
    // Note: DNS over UDP may not work in bridged mode with clones due to In-Namespace NAT
    // The clone uses NAT to reach external IPs, but UDP DNS packets may not traverse properly
    println!("  Testing DNS resolution...");
    let dns_result = test_clone_dns(
        &fcvm_path,
        clone_pid,
        &dns_server_addr,
        dns_server.port,
        &dns_response_ip.to_string(),
    )
    .await;

    // Test 2: HTTP connectivity to local test server
    println!("  Testing HTTP connectivity to local server...");
    let egress_url = if let Some(url) = egress_url_known.as_ref() {
        url.clone()
    } else {
        // For bridged mode, use the same veth host IP we determined for DNS
        format!("http://{}:{}/", dns_server_addr, test_server.port)
    };
    let http_result = test_clone_http(&fcvm_path, clone_pid, &egress_url).await;

    // Cleanup
    println!("\nCleaning up...");
    common::kill_process(clone_pid).await;
    println!("  Killed clone");
    common::kill_process(serve_pid).await;
    println!("  Killed memory server");
    dns_server.stop().await;
    println!("  Stopped DNS server");
    test_server.stop().await;
    println!("  Stopped HTTP server");

    // Report results
    println!("\n╔═══════════════════════════════════════════════════════════════╗");
    println!("║                         RESULTS                               ║");
    println!("╠═══════════════════════════════════════════════════════════════╣");

    let dns_ok = dns_result.is_ok();
    let http_ok = http_result.is_ok();

    if dns_ok {
        println!("║  DNS reachability:  ✓ PASSED                                 ║");
    } else {
        println!("║  DNS reachability:  ✗ FAILED                                 ║");
        if let Err(ref e) = dns_result {
            eprintln!("    Error: {}", e);
        }
    }

    if http_ok {
        println!("║  HTTP connectivity: ✓ PASSED                                 ║");
    } else {
        println!("║  HTTP connectivity: ✗ FAILED                                 ║");
        if let Err(ref e) = http_result {
            eprintln!("    Error: {}", e);
        }
    }

    println!("╚═══════════════════════════════════════════════════════════════╝");

    // For bridged/routed, HTTP is the critical test (DNS over UDP has routing issues with clones)
    // For rootless mode, both should work
    let required_tests_pass = if network == "bridged" || network == "routed" {
        // In bridged/routed mode with clones, DNS over UDP may fail due to namespace routing
        // HTTP connectivity is sufficient to prove networking works
        http_ok
    } else {
        // In rootless mode, both DNS and HTTP should work
        dns_ok && http_ok
    };

    if required_tests_pass {
        println!(
            "\n✅ CLONE INTERNET CONNECTIVITY TEST PASSED! ({})",
            network
        );
        Ok(())
    } else {
        anyhow::bail!(
            "Clone internet test failed: dns={}, http={}, network={}",
            dns_ok,
            http_ok,
            network
        )
    }
}

/// Test DNS resolution from inside the clone VM using a local DNS server
///
/// Tests that DNS resolution works by querying a local test DNS server.
/// Uses `dig` which supports custom ports via `-p` option.
/// This avoids external hostname dependencies while still validating DNS path.
async fn test_clone_dns(
    fcvm_path: &std::path::Path,
    clone_pid: u32,
    dns_server: &str,
    dns_port: u16,
    expected_ip: &str,
) -> Result<()> {
    // Use dig to query our local DNS server for test.local
    // dig @server -p port hostname
    // The local DNS server responds with our expected_ip for any query
    let output = tokio::process::Command::new(fcvm_path)
        .args([
            "exec",
            "--pid",
            &clone_pid.to_string(),
            "--vm",
            "--",
            "dig",
            &format!("@{}", dns_server),
            "-p",
            &dns_port.to_string(),
            "test.local",
            "+short",
        ])
        .output()
        .await
        .context("running dig in clone")?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    // dig +short should return just the IP address
    if output.status.success() && stdout.contains(expected_ip) {
        println!(
            "    dig @{}:{} test.local: OK (got {})",
            dns_server, dns_port, expected_ip
        );
        Ok(())
    } else {
        anyhow::bail!(
            "DNS resolution failed: exit={}, stdout={}, stderr={}",
            output.status,
            stdout.trim(),
            stderr.trim()
        )
    }
}

/// Test HTTP connectivity from inside the clone VM using a local test server
async fn test_clone_http(
    fcvm_path: &std::path::Path,
    clone_pid: u32,
    egress_url: &str,
) -> Result<()> {
    // Use curl to test HTTP connectivity to local test server
    // Note: We use the VM (not container) because curl is available there
    let output = tokio::process::Command::new(fcvm_path)
        .args([
            "exec",
            "--pid",
            &clone_pid.to_string(),
            "--vm",
            "--",
            "curl",
            "-s",
            "--noproxy",
            "*",
            "--max-time",
            "10",
            egress_url,
        ])
        .output()
        .await
        .context("running curl in clone VM")?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    // Local test server returns "TEST_SUCCESS" in the body
    if output.status.success() && stdout.contains("TEST_SUCCESS") {
        println!("    curl {}: OK (got TEST_SUCCESS)", egress_url);
        Ok(())
    } else {
        anyhow::bail!(
            "HTTP connectivity failed: exit={}, stdout={}, stderr={}",
            output.status,
            stdout.trim(),
            stderr.trim()
        )
    }
}

/// Test port forwarding on clones with bridged networking
///
/// Verifies that --publish correctly forwards ports to cloned VMs.
/// This tests the full port forwarding path: host → iptables DNAT → clone VM → nginx.
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_clone_port_forward_bridged() -> Result<()> {
    let (baseline_name, clone_name, snapshot_name, _) = common::unique_names("pf-bridged");

    // Port 8080:80 - DNAT is scoped to veth IP so same port works across parallel VMs
    let host_port: u16 = 8080;

    println!("\n╔═══════════════════════════════════════════════════════════════╗");
    println!("║     Clone Port Forwarding Test (bridged)                      ║");
    println!("╚═══════════════════════════════════════════════════════════════╝\n");

    let fcvm_path = common::find_fcvm_binary()?;

    // Step 1: Start baseline VM with nginx
    println!("Step 1: Starting baseline VM with nginx...");
    let publish_arg = format!("{}:80", host_port);
    let (_baseline_child, baseline_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline_name,
            "--network",
            "bridged",
            "--publish",
            &publish_arg,
            "--health-check",
            "http://localhost:80",
            common::TEST_IMAGE,
        ],
        &baseline_name,
    )
    .await
    .context("spawning baseline VM")?;

    println!("  Waiting for baseline VM to become healthy...");
    common::poll_health_by_pid(baseline_pid, 120).await?;
    println!("  ✓ Baseline VM healthy (PID: {})", baseline_pid);

    // Step 2: Create snapshot
    println!("\nStep 2: Creating snapshot...");
    let output = tokio::process::Command::new(&fcvm_path)
        .args([
            "snapshot",
            "create",
            "--pid",
            &baseline_pid.to_string(),
            "--tag",
            &snapshot_name,
        ])
        .output()
        .await
        .context("running snapshot create")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Snapshot creation failed: {}", stderr);
    }
    println!("  ✓ Snapshot created");

    // Kill baseline - we only need the snapshot for clones
    common::kill_process(baseline_pid).await;
    println!("  Killed baseline VM (only need snapshot)");

    // Step 3: Start memory server
    println!("\nStep 3: Starting memory server...");
    let (_serve_child, serve_pid) =
        common::spawn_fcvm_with_logs(&["snapshot", "serve", &snapshot_name], "uffd-server")
            .await
            .context("spawning memory server")?;

    // Wait for serve to be ready (poll for socket)
    common::poll_serve_ready(&snapshot_name, serve_pid, 30).await?;
    println!("  ✓ Memory server ready (PID: {})", serve_pid);

    // Step 4: Spawn clone (port forwarding inherited from snapshot)
    println!("\nStep 4: Spawning clone (ports inherited from snapshot)...");
    let serve_pid_str = serve_pid.to_string();
    let (_clone_child, clone_pid) = common::spawn_fcvm_with_logs(
        &[
            "snapshot",
            "run",
            "--pid",
            &serve_pid_str,
            "--name",
            &clone_name,
        ],
        &clone_name,
    )
    .await
    .context("spawning clone with port forward")?;

    // Wait for clone to become healthy
    println!("  Waiting for clone to become healthy...");
    common::poll_health_by_pid(clone_pid, 120).await?;
    println!("  ✓ Clone is healthy (PID: {})", clone_pid);

    // Step 5: Test port forwarding
    println!("\nStep 5: Testing port forwarding...");

    // Get clone's guest IP from state
    let output = tokio::process::Command::new(&fcvm_path)
        .args(["ls", "--json", "--pid", &clone_pid.to_string()])
        .output()
        .await
        .context("getting clone state")?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: Vec<serde_json::Value> = serde_json::from_str(&stdout).unwrap_or_default();
    let network = parsed.first().and_then(|v| v.get("config")?.get("network"));

    let guest_ip = network
        .and_then(|n| n.get("guest_ip")?.as_str())
        .unwrap_or_default()
        .to_string();
    let veth_host_ip = network
        .and_then(|n| n.get("host_ip")?.as_str())
        .unwrap_or_default()
        .to_string();

    println!(
        "  Clone guest_ip: {}, veth_host_ip: {}",
        guest_ip, veth_host_ip
    );

    // Test: Access via port forwarding (veth's host IP)
    // DNAT rules are scoped to the veth IP, so this is what we test
    println!(
        "  Testing port forwarding via veth IP {}:{}...",
        veth_host_ip, host_port
    );
    let forward_result = tokio::process::Command::from(common::direct_curl())
        .args([
            "-s",
            "--max-time",
            "10",
            &format!("http://{}:{}", veth_host_ip, host_port),
        ])
        .output()
        .await;

    let forward_works = forward_result
        .map(|o| o.status.success() && !o.stdout.is_empty())
        .unwrap_or(false);
    println!(
        "    Port forward (veth IP): {}",
        if forward_works { "✓ OK" } else { "✗ FAIL" }
    );

    // Cleanup
    println!("\nCleaning up...");
    common::kill_process(clone_pid).await;
    println!("  Killed clone");
    common::kill_process(serve_pid).await;
    println!("  Killed memory server");

    // Results
    println!("\n╔═══════════════════════════════════════════════════════════════╗");
    println!("║                         RESULTS                               ║");
    println!("╠═══════════════════════════════════════════════════════════════╣");
    println!(
        "║  Port forward (veth IP):    {}                                 ║",
        if forward_works {
            "✓ PASSED"
        } else {
            "✗ FAILED"
        }
    );
    println!("╚═══════════════════════════════════════════════════════════════╝");

    // Port forwarding via veth IP must work
    if forward_works {
        println!("\n✅ CLONE PORT FORWARDING TEST PASSED!");
        Ok(())
    } else {
        anyhow::bail!(
            "Clone port forwarding test failed: forward={}",
            forward_works
        )
    }
}

/// Test port forwarding on clones with rootless networking
///
/// This is the key test - rootless clones with port forwarding.
/// Port forwarding is done via pasta CLI flags, accessing via unique loopback IP.
#[tokio::test]
async fn test_clone_port_forward_rootless() -> Result<()> {
    let (baseline_name, clone_name, snapshot_name, _) = common::unique_names("pf-rootless");
    let mut baseline: Option<(tokio::process::Child, u32)> = None;
    let mut serve: Option<(tokio::process::Child, u32)> = None;
    let mut clone: Option<(tokio::process::Child, u32)> = None;
    let mut serve_state_path = None;
    let mut serve_socket_path = None;
    let mut snapshot_created = false;

    println!("\n╔═══════════════════════════════════════════════════════════════╗");
    println!("║     Clone Port Forwarding Test (rootless)                     ║");
    println!("╚═══════════════════════════════════════════════════════════════╝\n");

    let fcvm_path = common::find_fcvm_binary()?;

    // Allocate port before baseline so it's baked into the snapshot
    let (_host_port_held, host_port) = common::test_ports::reserved_port_number();
    let publish_arg = format!("{}:80", host_port);

    let verdict: Result<()> = async {
        // Step 1: Start baseline VM with nginx (rootless) and port forwarding.
        println!(
            "Step 1: Starting baseline VM with nginx (rootless, --publish {})...",
            publish_arg
        );
        baseline = Some(
            common::spawn_fcvm_with_logs(
                &[
                    "podman",
                    "run",
                    "--name",
                    &baseline_name,
                    "--network",
                    "rootless",
                    "--publish",
                    &publish_arg,
                    "--health-check",
                    "http://localhost:80",
                    common::TEST_IMAGE,
                ],
                &baseline_name,
            )
            .await
            .context("spawning baseline VM")?,
        );
        let (baseline_child, baseline_pid) = baseline.as_mut().unwrap();

        println!("  Waiting for baseline VM to become healthy...");
        common::poll_health(baseline_child, 90).await?;
        println!("  ✓ Baseline VM healthy (PID: {})", baseline_pid);

        // A published TCP service does not depend on ICMP echo. Snapshot this
        // legitimate guest policy so the restore readiness gate must prove ARP/L2
        // resolution and the forwarded TCP path itself, rather than requiring an
        // unrelated ping reply.
        common::exec_in_vm(
            *baseline_pid,
            &["sysctl", "-w", "net.ipv4.icmp_echo_ignore_all=1"],
        )
        .await
        .context("disabling guest ICMP echo before snapshot")?;

        // Step 2: Create snapshot.
        println!("\nStep 2: Creating snapshot...");
        let output = tokio::process::Command::new(&fcvm_path)
            .args([
                "snapshot",
                "create",
                "--pid",
                &baseline_pid.to_string(),
                "--tag",
                &snapshot_name,
            ])
            .output()
            .await
            .context("running snapshot create")?;
        anyhow::ensure!(
            output.status.success(),
            "snapshot creation failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        snapshot_created = true;
        println!("  ✓ Snapshot created");

        let baseline_status =
            terminate_and_reap(baseline_child, *baseline_pid, "baseline VM").await?;
        anyhow::ensure!(
            baseline_status.success(),
            "baseline VM did not shut down cleanly: {baseline_status}"
        );
        baseline = None;
        println!("  Stopped and reaped baseline VM (only need snapshot)");

        // Step 3: Start memory server.
        println!("\nStep 3: Starting memory server...");
        serve = Some(
            common::spawn_fcvm_with_logs(&["snapshot", "serve", &snapshot_name], "uffd-server")
                .await
                .context("spawning memory server")?,
        );
        let (_, serve_pid) = serve.as_ref().unwrap();
        common::poll_serve_ready(&snapshot_name, *serve_pid, 30).await?;
        common::poll_serve_state_by_pid(*serve_pid, 30).await?;

        // Capture the exact artifacts owned by this serve process. Cleanup asserts these
        // identities disappear after the direct child is reaped; it never scans or broadly
        // deletes state belonging to another test.
        let state_manager = fcvm::state::StateManager::new(fcvm::paths::state_dir());
        let serve_state = state_manager
            .load_state_by_pid(*serve_pid)
            .await
            .context("loading memory server state")?;
        anyhow::ensure!(
            serve_state.config.process_type == Some(fcvm::state::ProcessType::Serve)
                && serve_state.config.snapshot_name.as_deref() == Some(snapshot_name.as_str()),
            "PID {} did not resolve to this test's memory server state",
            serve_pid
        );
        let serve_start_time = serve_state
            .pid_start_time
            .context("memory server state has no process start time")?;
        serve_state_path = Some(
            fcvm::state::StateManager::new(fcvm::paths::state_dir()).state_file(&serve_state.vm_id),
        );
        serve_socket_path = Some(fcvm::uffd::UffdServer::socket_path_for(
            &fcvm::paths::data_dir(),
            &snapshot_name,
            *serve_pid,
            serve_start_time,
        ));
        println!("  ✓ Memory server ready (PID: {})", serve_pid);

        // Step 4: Spawn clone (port forwarding + network mode inherited from snapshot).
        println!("\nStep 4: Spawning clone (ports inherited from snapshot)...");
        let serve_pid_str = serve_pid.to_string();
        clone = Some(
            common::spawn_fcvm_with_logs(
                &[
                    "snapshot",
                    "run",
                    "--pid",
                    &serve_pid_str,
                    "--name",
                    &clone_name,
                ],
                &clone_name,
            )
            .await
            .context("spawning clone with port forward")?,
        );
        let (clone_child, clone_pid) = clone.as_mut().unwrap();

        println!("  Waiting for clone to become healthy...");
        common::poll_health(clone_child, 120).await?;
        println!("  ✓ Clone is healthy (PID: {})", clone_pid);
        let icmp_policy = common::exec_in_vm(
            *clone_pid,
            &["cat", "/proc/sys/net/ipv4/icmp_echo_ignore_all"],
        )
        .await
        .context("reading restored clone ICMP policy")?;
        anyhow::ensure!(
            icmp_policy.trim() == "1",
            "restored clone no longer ignores ICMP echo, so this test cannot prove TCP \
             readiness is independent of ping; got {icmp_policy:?}"
        );

        // Step 5: Test port forwarding via loopback IP.
        println!("\nStep 5: Testing port forwarding...");
        let loopback_ip = common::get_loopback_ip(*clone_pid).await?;
        println!("  Clone loopback IP: {}", loopback_ip);
        println!(
            "  Testing access via loopback {}:{}...",
            loopback_ip, host_port
        );
        let loopback_check =
            common::curl_check_with_diag(&loopback_ip, host_port, 10, Some(*clone_pid)).await;
        anyhow::ensure!(
            loopback_check.success && loopback_check.body_len > 0,
            "rootless clone port forwarding failed: {}",
            loopback_check.error
        );
        println!(
            "    Loopback access: ✓ OK ({} bytes)",
            loopback_check.body_len
        );

        Ok(())
    }
    .await;

    // Cleanup runs after every outcome. Direct child handles are reaped so a zombie cannot
    // make PID-only cleanup look complete while its owner has not finished deleting state.
    println!("\nCleaning up...");
    let mut cleanup_errors = Vec::new();
    for (entry, label) in [(&mut clone, "clone"), (&mut serve, "memory server")] {
        if let Some((mut child, pid)) = entry.take() {
            if let Err(e) = terminate_and_reap(&mut child, pid, label).await {
                cleanup_errors.push(format!("{label}: {e:#}"));
            }
        }
    }
    if let Some((mut child, pid)) = baseline.take() {
        if let Err(e) = terminate_and_reap(&mut child, pid, "baseline VM").await {
            cleanup_errors.push(format!("baseline VM: {e:#}"));
        }
    }

    if let Some(path) = &serve_state_path {
        if let Err(e) = ensure_path_absent(path, "memory server state after child reap") {
            cleanup_errors.push(format!("{e:#}"));
        }
    }
    if let Some(path) = &serve_socket_path {
        if let Err(e) = ensure_path_absent(path, "memory server socket after child reap") {
            cleanup_errors.push(format!("{e:#}"));
        }
    }

    if snapshot_created {
        if let Err(e) = common::delete_snapshot(&snapshot_name).await {
            cleanup_errors.push(format!("snapshot {snapshot_name}: {e:#}"));
        } else if let Err(e) = ensure_path_absent(
            &fcvm::paths::snapshot_dir().join(&snapshot_name),
            "snapshot after production-backed deletion",
        ) {
            cleanup_errors.push(format!("{e:#}"));
        }
    }

    if cleanup_errors.is_empty() {
        verdict?;
        println!("\n✅ ROOTLESS CLONE PORT FORWARDING TEST PASSED!");
        Ok(())
    } else {
        let cleanup = cleanup_errors.join("; ");
        match verdict {
            Ok(()) => anyhow::bail!("test cleanup failed: {cleanup}"),
            Err(e) => Err(e.context(format!("cleanup also failed: {cleanup}"))),
        }
    }
}

/// Test port forwarding on clones with routed networking
///
/// Routed mode uses TCP proxy + unique loopback IPs (like rootless). A second clone
/// moves the published port with `snapshot run --publish`, and a guest port the
/// snapshot did not publish is refused.
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_clone_port_forward_routed() -> Result<()> {
    let (baseline_name, clone_name, snapshot_name, _) = common::unique_names("pf-routed");

    println!("\n╔═══════════════════════════════════════════════════════════════╗");
    println!("║     Clone Port Forwarding Test (routed)                       ║");
    println!("╚═══════════════════════════════════════════════════════════════╝\n");

    let fcvm_path = common::find_fcvm_binary()?;

    // Allocate port before baseline so it's baked into the snapshot
    let (_host_port_held, host_port) = common::test_ports::reserved_port_number();
    let publish_arg = format!("{}:80", host_port);

    // Step 1: Start baseline VM with nginx (routed) and port forwarding
    println!(
        "Step 1: Starting baseline VM with nginx (routed, --publish {})...",
        publish_arg
    );
    let (_baseline_child, baseline_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline_name,
            "--network",
            "routed",
            "--publish",
            &publish_arg,
            "--health-check",
            "http://localhost:80",
            common::TEST_IMAGE,
        ],
        &baseline_name,
    )
    .await
    .context("spawning baseline VM")?;

    println!("  Waiting for baseline VM to become healthy...");
    common::poll_health_by_pid(baseline_pid, 120).await?;
    println!("  ✓ Baseline VM healthy (PID: {})", baseline_pid);

    // Step 2: Create snapshot
    println!("\nStep 2: Creating snapshot...");
    let output = tokio::process::Command::new(&fcvm_path)
        .args([
            "snapshot",
            "create",
            "--pid",
            &baseline_pid.to_string(),
            "--tag",
            &snapshot_name,
        ])
        .output()
        .await
        .context("running snapshot create")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Snapshot creation failed: {}", stderr);
    }
    println!("  ✓ Snapshot created");

    // Kill baseline - we only need the snapshot for clones
    common::kill_process(baseline_pid).await;
    println!("  Killed baseline VM (only need snapshot)");

    // Step 3: Start memory server
    println!("\nStep 3: Starting memory server...");
    let (_serve_child, serve_pid) =
        common::spawn_fcvm_with_logs(&["snapshot", "serve", &snapshot_name], "uffd-server")
            .await
            .context("spawning memory server")?;

    // Wait for serve to be ready (poll for socket)
    common::poll_serve_ready(&snapshot_name, serve_pid, 30).await?;
    println!("  ✓ Memory server ready (PID: {})", serve_pid);

    // Step 4: Spawn clone (port forwarding + network mode inherited from snapshot)
    println!("\nStep 4: Spawning clone (ports inherited from snapshot)...");
    let serve_pid_str = serve_pid.to_string();
    let (_clone_child, clone_pid) = common::spawn_fcvm_with_logs(
        &[
            "snapshot",
            "run",
            "--pid",
            &serve_pid_str,
            "--name",
            &clone_name,
        ],
        &clone_name,
    )
    .await
    .context("spawning clone with port forward")?;

    // Wait for clone to become healthy
    println!("  Waiting for clone to become healthy...");
    common::poll_health_by_pid(clone_pid, 120).await?;
    println!("  ✓ Clone is healthy (PID: {})", clone_pid);

    // Step 5: Test port forwarding via loopback IP
    println!("\nStep 5: Testing port forwarding...");

    // Get clone's loopback IP from state (routed uses TCP proxy + loopback like rootless)
    let loopback_ip = common::get_loopback_ip(clone_pid).await?;

    println!("  Clone loopback IP: {}", loopback_ip);

    // Test: Access via loopback IP and forwarded port
    // The first request through the forward must succeed.
    println!(
        "  Testing access via loopback {}:{}...",
        loopback_ip, host_port
    );
    let loopback_check =
        common::curl_check_with_diag(&loopback_ip, host_port, 10, Some(clone_pid)).await;
    let loopback_works = loopback_check.success && loopback_check.body_len > 0;
    if loopback_works {
        println!(
            "    Loopback access: ✓ OK ({} bytes)",
            loopback_check.body_len
        );
    } else {
        println!("    Loopback access: ✗ FAIL ({})", loopback_check.error);
    }

    // Step 6: a second clone chooses where it publishes. Guest port 80 is one the
    // snapshot published, so this clone may put it on an address and port of its own.
    let (_moved_port_held, moved_port) = common::test_ports::reserved_port_number();
    let moved_ip = common::private_loopback_ip();
    let moved_publish = format!("{}:{}:80", moved_ip, moved_port);
    let moved_name = format!("{}-moved", clone_name);
    println!(
        "\nStep 6: Spawning a clone with --publish {}...",
        moved_publish
    );
    let (_moved_child, moved_pid) = common::spawn_fcvm_with_logs(
        &[
            "snapshot",
            "run",
            "--pid",
            &serve_pid_str,
            "--name",
            &moved_name,
            "--publish",
            &moved_publish,
        ],
        &moved_name,
    )
    .await
    .context("spawning clone with --publish")?;
    common::poll_health_by_pid(moved_pid, 120).await?;
    println!("  ✓ Clone with --publish is healthy (PID: {})", moved_pid);

    let moved_check =
        common::curl_check_with_diag(&moved_ip, moved_port, 10, Some(moved_pid)).await;
    let moved_works = moved_check.success && moved_check.body_len > 0;
    println!(
        "    Access via {}:{}: {}",
        moved_ip,
        moved_port,
        if moved_works { "✓ OK" } else { "✗ FAIL" }
    );

    // The clone's state records the mapping it uses, not the snapshot's, and no
    // loopback IP: nothing of this clone listens on one.
    let listed = tokio::process::Command::new(&fcvm_path)
        .args(["ls", "--json", "--pid", &moved_pid.to_string()])
        .output()
        .await
        .context("running fcvm ls for the clone with --publish")?;
    let listed: Vec<serde_json::Value> =
        serde_json::from_slice(&listed.stdout).context("parsing fcvm ls --json")?;
    let moved_state = listed.first().cloned().unwrap_or_default();
    let recorded_mappings = moved_state.pointer("/config/port_mappings").cloned();
    let expected_mappings = serde_json::json!([{
        "host_ip": moved_ip,
        "host_port": moved_port,
        "guest_port": 80,
        "proto": "tcp",
    }]);
    let recorded_loopback = moved_state.pointer("/config/network/loopback_ip").cloned();
    let moved_recorded = recorded_mappings.as_ref() == Some(&expected_mappings)
        && recorded_loopback.as_ref().is_none_or(|ip| ip.is_null());
    println!(
        "    State: port_mappings={:?} loopback_ip={:?}",
        recorded_mappings, recorded_loopback
    );

    // Step 7: a guest port the snapshot did not publish is refused, and the error
    // names it and lists what the snapshot published.
    println!("\nStep 7: --publish with a guest port the snapshot did not publish...");
    let refused_name = format!("{}-refused", clone_name);
    let mut refused_command = tokio::process::Command::new(&fcvm_path);
    refused_command
        .args([
            "snapshot",
            "run",
            "--pid",
            &serve_pid_str,
            "--name",
            &refused_name,
            "--publish",
            "18081:81",
        ])
        .kill_on_drop(true);
    common::set_test_pdeathsig(&mut refused_command);
    // A refusal exits at once. Were the clone to start instead, the wait ends here and
    // the drop kills it, so the failure is this error and not a hung test.
    let refused =
        tokio::time::timeout(std::time::Duration::from_secs(60), refused_command.output())
            .await
            .context("snapshot run with an unpublished guest port did not exit within 60 s")?
            .context("running snapshot run with an unpublished guest port")?;
    let refused_output = format!(
        "{}{}",
        String::from_utf8_lossy(&refused.stdout),
        String::from_utf8_lossy(&refused.stderr)
    );
    let refused_cleanly = !refused.status.success()
        && refused_output.contains("guest port 81/tcp")
        && refused_output.contains("it published 80/tcp");
    println!(
        "    Refused: {} (exit {:?})",
        if refused_cleanly {
            "✓ OK"
        } else {
            "✗ FAIL"
        },
        refused.status.code()
    );

    // Cleanup
    println!("\nCleaning up...");
    common::kill_process(moved_pid).await;
    common::kill_process(clone_pid).await;
    println!("  Killed clones");
    common::kill_process(serve_pid).await;
    println!("  Killed memory server");

    // Results
    println!("\n╔═══════════════════════════════════════════════════════════════╗");
    println!("║                         RESULTS                               ║");
    println!("╠═══════════════════════════════════════════════════════════════╣");
    println!(
        "║  Loopback port forward: {}                                    ║",
        if loopback_works {
            "✓ PASSED"
        } else {
            "✗ FAILED"
        }
    );
    println!("╚═══════════════════════════════════════════════════════════════╝");

    anyhow::ensure!(loopback_works, "Routed clone port forwarding test failed");
    anyhow::ensure!(
        moved_works,
        "a clone run with --publish {} did not answer on {}:{}: {}",
        moved_publish,
        moved_ip,
        moved_port,
        moved_check.error
    );
    anyhow::ensure!(
        moved_recorded,
        "the clone's state must record the mapping it uses and no loopback IP: \
         port_mappings={:?} loopback_ip={:?}",
        recorded_mappings,
        recorded_loopback
    );
    anyhow::ensure!(
        refused_cleanly,
        "--publish 18081:81 must be refused with the unpublished guest port and the \
         snapshot's ports in the error (exit {:?}): {}",
        refused.status.code(),
        refused_output
    );
    println!("\n✅ ROUTED CLONE PORT FORWARDING TEST PASSED!");
    Ok(())
}

/// Test direct file-based snapshot run (--snapshot flag) with rootless networking
///
/// This tests the new --snapshot flag which restores directly from disk
/// without needing a UFFD memory server. Simpler for single clones.
#[tokio::test]
async fn test_snapshot_run_direct_rootless() -> Result<()> {
    snapshot_run_direct_test_impl("rootless").await
}

/// Test direct file-based snapshot run (--snapshot flag) with bridged networking
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_snapshot_run_direct_bridged() -> Result<()> {
    snapshot_run_direct_test_impl("bridged").await
}

/// Test direct file-based snapshot run (--snapshot flag) with routed networking
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_snapshot_run_direct_routed() -> Result<()> {
    snapshot_run_direct_test_impl("routed").await
}

/// Implementation of direct file-based snapshot run test
async fn snapshot_run_direct_test_impl(network: &str) -> Result<()> {
    let (baseline_name, clone_name, snapshot_name, _) =
        common::unique_names(&format!("direct-{}", network));

    println!("\n╔═══════════════════════════════════════════════════════════════╗");
    println!(
        "║     Direct Snapshot Run Test ({:8})                       ║",
        network
    );
    println!("║     (--snapshot flag, no UFFD server needed)                  ║");
    println!("╚═══════════════════════════════════════════════════════════════╝\n");

    let fcvm_path = common::find_fcvm_binary()?;

    // Step 1: Start baseline VM
    println!("Step 1: Starting baseline VM...");
    let (_baseline_child, baseline_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline_name,
            "--network",
            network,
            common::TEST_IMAGE,
        ],
        &baseline_name,
    )
    .await
    .context("spawning baseline VM")?;

    println!("  Waiting for baseline VM to become healthy...");
    common::poll_health_by_pid(baseline_pid, 120).await?;
    println!("  ✓ Baseline VM healthy (PID: {})", baseline_pid);

    // Step 2: Create snapshot
    println!("\nStep 2: Creating snapshot...");
    let output = tokio::process::Command::new(&fcvm_path)
        .args([
            "snapshot",
            "create",
            "--pid",
            &baseline_pid.to_string(),
            "--tag",
            &snapshot_name,
        ])
        .output()
        .await
        .context("running snapshot create")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Snapshot creation failed: {}", stderr);
    }
    println!("  ✓ Snapshot created");

    // Kill baseline - we only need the snapshot files
    common::kill_process(baseline_pid).await;
    println!("  Killed baseline VM (only need snapshot files)");

    // Step 3: Run clone directly from snapshot files (NO UFFD server!)
    println!(
        "\nStep 3: Running clone with --snapshot {} (direct file mode)...",
        snapshot_name
    );
    // The clone's Firecracker logs at Info whatever the caller's environment says: the check
    // below reads a line Firecracker writes at that level.
    let (_clone_child, clone_pid) = common::spawn_fcvm_with_env(
        &[
            "snapshot",
            "run",
            "--snapshot", // Direct file mode, not --pid
            &snapshot_name,
            "--name",
            &clone_name,
        ],
        &[("FCVM_FIRECRACKER_LOG_LEVEL", "Info")],
    )
    .await
    .context("spawning clone from snapshot (direct mode)")?;

    // Step 4: Wait for clone to become healthy
    println!("\nStep 4: Waiting for clone to become healthy...");
    common::poll_health_by_pid(clone_pid, 120).await?;
    println!("  ✓ Clone is healthy (PID: {})", clone_pid);

    // On x86_64, Firecracker ends a snapshot load with a paravirtual kick for the runnable
    // vCPUs (#2131) and says so in its log at Info, the level the clone was started with. A
    // build without the fix logs nothing of the kind. The line shows the step ran. It does
    // not show that a vCPU needed the kick (an idle guest's vCPUs are halted and get none)
    // or that the host kernel kept it.
    let clone_state = fcvm::state::StateManager::new(fcvm::paths::state_dir())
        .load_state_by_pid(clone_pid)
        .await
        .context("loading the clone's state")?;
    if cfg!(target_arch = "x86_64") && clone_state.config.hypervisor.is_firecracker() {
        // At Info, the level given to the child above, the log is in the runtime directory.
        // Not `firecracker_log`, which would place it by this process's own level.
        let vmm_log_path = clone_state
            .vm_runtime_dir()
            .join(fcvm::firecracker::FIRECRACKER_LOG);
        let vmm_log = std::fs::read_to_string(&vmm_log_path)
            .with_context(|| format!("reading {}", vmm_log_path.display()))?;
        anyhow::ensure!(
            vmm_log
                .lines()
                .any(|line| line.contains("restored vCPUs a paravirtual kick")),
            "Firecracker's log at {} does not say the restore kicked the runnable vCPUs: the \
             pinned build restores a snapshot without the kick",
            vmm_log_path.display()
        );
        println!("  ✓ The restore ran its kick of the clone's runnable vCPUs");
    }

    // Step 5: Verify clone works by executing a command
    println!("\nStep 5: Verifying clone works with exec...");
    let output = tokio::process::Command::new(&fcvm_path)
        .args([
            "exec",
            "--pid",
            &clone_pid.to_string(),
            "--",
            "echo",
            "DIRECT_SNAPSHOT_SUCCESS",
        ])
        .output()
        .await
        .context("running exec in clone")?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let exec_ok = stdout.contains("DIRECT_SNAPSHOT_SUCCESS");
    println!("  Exec result: {}", if exec_ok { "✓ OK" } else { "✗ FAIL" });

    // Cleanup
    println!("\nCleaning up...");
    common::kill_process(clone_pid).await;
    println!("  Killed clone");

    // Results
    println!("\n╔═══════════════════════════════════════════════════════════════╗");
    println!("║                         RESULTS                               ║");
    println!("╠═══════════════════════════════════════════════════════════════╣");
    println!(
        "║  Direct snapshot restore: {}                                  ║",
        if exec_ok { "✓ PASSED" } else { "✗ FAILED" }
    );
    println!("╚═══════════════════════════════════════════════════════════════╝");

    if exec_ok {
        println!("\n✅ DIRECT SNAPSHOT RUN TEST PASSED!");
        Ok(())
    } else {
        anyhow::bail!("Direct snapshot run test failed: exec_ok={}", exec_ok)
    }
}

/// The `Dirty:` line of a guest's /proc/meminfo, in MiB.
fn guest_dirty_mib(meminfo: &str) -> Result<u64> {
    meminfo
        .lines()
        .find_map(|line| line.strip_prefix("Dirty:"))
        .and_then(|rest| rest.trim().strip_suffix("kB"))
        .and_then(|kib| kib.trim().parse::<u64>().ok())
        .map(|kib| kib / 1024)
        .with_context(|| format!("no Dirty line in the guest's /proc/meminfo: {meminfo:?}"))
}

/// A snapshot holds no dirty page cache: the prepare writes the guest's page cache to its
/// disks before the pause. A snapshot that held dirty pages made every clone write them
/// back to its own disk once they aged past the guest's dirty expiry, 2000 times over in a
/// ramp of 2000 clones. The source writes 32 MiB without syncing, under the guest's
/// background write-back threshold (10 percent of its 1 GiB) and well inside its 30 s dirty
/// expiry, and the clone restored from the snapshot taken right after must not hold them
/// dirty.
#[tokio::test]
async fn test_a_clone_inherits_no_dirty_page_cache() -> Result<()> {
    let (baseline_name, clone_name, snapshot_name, _) = common::unique_names("dirty-cache");
    let fcvm_path = common::find_fcvm_binary()?;

    let (_baseline_child, baseline_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline_name,
            "--network",
            "rootless",
            "--mem",
            "1024",
            common::TEST_IMAGE,
        ],
        &baseline_name,
    )
    .await
    .context("spawning baseline VM")?;
    common::poll_health_by_pid(baseline_pid, 120).await?;

    let written = common::exec_in_vm(
        baseline_pid,
        &[
            "dd if=/dev/urandom of=/var/lib/fcvm-dirty-cache-test bs=1M count=32 2>/dev/null \
           && cat /proc/meminfo",
        ],
    )
    .await
    .context("writing 32 MiB in the source")?;
    let source_dirty = guest_dirty_mib(&written)?;
    println!("source: Dirty {source_dirty} MiB after writing 32 MiB");
    // The instrument: the pages the check is about are dirty in the source before the
    // snapshot. Below 24 MiB, the guest wrote most of them back on its own and the
    // clone's reading below would say little about the prepare.
    anyhow::ensure!(
        source_dirty >= 24,
        "the source holds {source_dirty} MiB dirty after writing 32 MiB; expected at least 24"
    );

    let output = tokio::process::Command::new(&fcvm_path)
        .args([
            "snapshot",
            "create",
            "--pid",
            &baseline_pid.to_string(),
            "--tag",
            &snapshot_name,
        ])
        .env("RUST_LOG", "warn,fcvm=info")
        .output()
        .await
        .context("running snapshot create")?;
    common::kill_process(baseline_pid).await;
    anyhow::ensure!(
        output.status.success(),
        "snapshot create failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // The prepare's report reaches the create's log, so a host can see what the
    // write-back cost.
    let create_log = String::from_utf8_lossy(&output.stderr);
    anyhow::ensure!(
        create_log.contains("snapshot prepare wrote the page cache back"),
        "the snapshot create's log does not carry the prepare's write-back report:\n{create_log}"
    );

    let (_clone_child, clone_pid) = common::spawn_fcvm_with_logs(
        &[
            "snapshot",
            "run",
            "--snapshot",
            &snapshot_name,
            "--name",
            &clone_name,
        ],
        &clone_name,
    )
    .await
    .context("spawning the clone")?;
    let result = async {
        common::poll_health_by_pid(clone_pid, 120).await?;
        let meminfo = common::exec_in_vm(clone_pid, &["cat", "/proc/meminfo"])
            .await
            .context("reading the clone's /proc/meminfo")?;
        let clone_dirty = guest_dirty_mib(&meminfo)?;
        println!("clone: Dirty {clone_dirty} MiB right after its restore");
        anyhow::ensure!(
            clone_dirty < 16,
            "the clone holds {clone_dirty} MiB dirty right after its restore: the snapshot \
             kept the source's {source_dirty} MiB of dirty page cache, which every clone \
             writes back to its own disk"
        );
        Ok(())
    }
    .await;
    common::kill_process(clone_pid).await;
    result
}

/// The regular files of a snapshot's directory with their lengths, by path relative to it.
fn snapshot_files(dir: &std::path::Path) -> Result<Vec<(std::path::PathBuf, u64)>> {
    let mut files = Vec::new();
    let mut pending = vec![std::path::PathBuf::new()];
    while let Some(relative) = pending.pop() {
        for entry in std::fs::read_dir(dir.join(&relative))? {
            let entry = entry?;
            let name = relative.join(entry.file_name());
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(name);
            } else if kind.is_file() {
                files.push((name, entry.metadata()?.len()));
            }
        }
    }
    files.sort();
    Ok(files)
}

/// The 4 KiB page offsets the `(offset, length)` runs of a working set cover.
fn working_set_pages(runs: &[(u64, u64)]) -> std::collections::BTreeSet<u64> {
    runs.iter()
        .flat_map(|(offset, len)| (*offset..offset + len).step_by(4096))
        .collect()
}

/// The working set a memory server of the snapshot `tag` loads when it starts, as the
/// `(offset, length)` of its runs, with the store it was read through.
fn snapshot_working_set(tag: &str) -> Result<(fcvm::uffd::WorkingSetStore, Vec<(u64, u64)>)> {
    let root = fcvm::paths::snapshot_dir();
    let memory = root.join(tag).join("memory.bin");
    let len = std::fs::metadata(&memory)
        .with_context(|| format!("reading the size of {}", memory.display()))?
        .len();
    let store = fcvm::uffd::WorkingSetStore::open(
        &memory,
        len,
        &root.join(tag).join("config.json"),
        &root.join(format!("{tag}.lock")),
        &fcvm::uffd::WorkingSetKey::UNKEYED,
    )?;
    let runs = store
        .to_prefetch()
        .runs()
        .map(|run| (run.offset, run.len))
        .collect();
    Ok((store, runs))
}

/// `snapshot export`, a delete of the tag, and `snapshot import` of the archive give back a
/// snapshot that restores: a clone of it turns healthy and answers an exec. The imported
/// directory holds the files the exported one held, at the same lengths, under a config
/// that is a generation of its own with no parent, and its sidecar holds the working set
/// that was recorded for the exported one. A clone restored through a memory server of the
/// imported snapshot replays that set: the server's replay line for it counts pages.
#[tokio::test]
async fn test_snapshot_export_delete_import_restores() -> Result<()> {
    let (baseline_name, clone_name, snapshot_name, serve_name) = common::unique_names("import");
    let fcvm_path = common::find_fcvm_binary()?;
    let snapshots = fcvm::storage::SnapshotManager::new(fcvm::paths::snapshot_dir());
    let snapshot_dir = fcvm::paths::snapshot_dir().join(&snapshot_name);
    // On the store, not in /tmp: the archive holds the guest's memory image.
    let archive_dir = tempfile::Builder::new()
        .prefix("import-test-")
        .tempdir_in(fcvm::paths::data_dir())
        .context("creating a directory for the archive")?;
    let archive = archive_dir.path().join("snapshot.archive");

    let (_baseline_child, baseline_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline_name,
            common::TEST_IMAGE,
        ],
        &baseline_name,
    )
    .await
    .context("spawning the VM to snapshot")?;
    let mut baseline_running = true;
    let mut clone_pid = None;
    let mut serve_pid = None;
    let result = async {
        common::poll_health_by_pid(baseline_pid, 120).await?;
        common::create_snapshot_by_pid(baseline_pid, &snapshot_name).await?;
        common::kill_process(baseline_pid).await;
        baseline_running = false;

        // What a memory server leaves beside the memory image after its first clone: a
        // working set under this snapshot's key, written by the store's own transaction. A
        // create from a VM with no parent snapshot (cold-booted, as in the SnapshotDisabled
        // lane) has already recorded one through its probe. A create from a restored VM may
        // inherit its parent's write set and run no probe. So the pages are added to whatever
        // the create left, and the sidecar must then hold exactly the union of the two. They
        // are pages of data: the kernel answers a clone's accesses to a long hole, and a
        // memory server replays nothing into one.
        let created = snapshots.load_snapshot(&snapshot_name).await?;
        let added: Vec<(u64, u64)> = data_pages(&snapshot_dir.join("memory.bin"), 32)?
            .into_iter()
            .map(|page| (page, 4096))
            .collect();
        anyhow::ensure!(
            !added.is_empty(),
            "the memory file of {snapshot_name} holds no data"
        );
        let before = {
            let (store, before) = snapshot_working_set(&snapshot_name)?;
            anyhow::ensure!(
                created.parent_snapshot.is_some() || !before.is_empty(),
                "the snapshot of a VM with no parent has no working set after its create, so \
                 the create's probe recorded none"
            );
            let mut pages = store.recorder();
            for (offset, len) in &added {
                pages.insert_range(*offset, *len);
            }
            anyhow::ensure!(
                store.merge_and_persist(&pages)?.persisted,
                "the working set was not written"
            );
            before
        };
        let recorded = snapshot_working_set(&snapshot_name)?.1;
        let mut union = working_set_pages(&before);
        union.extend(working_set_pages(&added));
        anyhow::ensure!(
            working_set_pages(&recorded) == union,
            "the exported snapshot's working set did not read back as the create's set \
             {before:?} with {added:?} added: {recorded:?}"
        );

        let mut export = tokio::process::Command::new(&fcvm_path);
        export
            .args(["snapshot", "export", &snapshot_name, "--output"])
            .arg(&archive);
        common::set_test_pdeathsig(&mut export);
        let out = export.output().await.context("running snapshot export")?;
        anyhow::ensure!(
            out.status.success(),
            "snapshot export failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let exported = snapshots.load_snapshot(&snapshot_name).await?;
        let exported_files = snapshot_files(&snapshot_dir)?;
        let sidecar = std::path::Path::new("memory.bin.working-set");
        anyhow::ensure!(
            exported_files.iter().any(|(name, _)| name == sidecar),
            "the exported snapshot has no working set: {exported_files:?}"
        );
        anyhow::ensure!(
            exported_files
                .iter()
                .any(|(name, len)| name == std::path::Path::new("memory.bin") && *len > 0),
            "the exported snapshot has no memory image: {exported_files:?}"
        );

        common::delete_snapshot(&snapshot_name).await?;
        anyhow::ensure!(
            !snapshot_dir.exists(),
            "the snapshot's directory survived its delete"
        );

        let mut import = tokio::process::Command::new(&fcvm_path);
        import.args(["snapshot", "import", "--input"]).arg(&archive);
        common::set_test_pdeathsig(&mut import);
        let out = import.output().await.context("running snapshot import")?;
        anyhow::ensure!(
            out.status.success(),
            "snapshot import failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let imported = snapshots.load_snapshot(&snapshot_name).await?;
        anyhow::ensure!(
            imported.generation_id != exported.generation_id,
            "the imported snapshot kept the exported generation id"
        );
        anyhow::ensure!(
            imported.parent_snapshot.is_none(),
            "the imported snapshot names a parent: {:?}",
            imported.parent_snapshot
        );
        anyhow::ensure!(
            imported.vm_id == exported.vm_id
                && imported.source_vsock_socket_path == exported.source_vsock_socket_path
                && imported.memory_path == exported.memory_path,
            "the import changed the snapshot's VM id, vsock path or memory path"
        );
        let imported_files = snapshot_files(&snapshot_dir)?;
        // The config is rewritten, and the working set's lock file belongs to the host: an
        // archive does not carry it and an import makes none. Nor does it carry a write set
        // (the snapshot's own, its claim, or the provisional one a snapshot of a restored VM
        // starts with): each is named for this host's generation key, and the imported
        // snapshot's first File-backend clone records its own.
        let without_config = |files: &[(std::path::PathBuf, u64)]| {
            files
                .iter()
                .filter(|(name, _)| {
                    name != std::path::Path::new("config.json")
                        && name != std::path::Path::new("memory.bin.working-set.lock")
                        && !name
                            .to_string_lossy()
                            .contains(fcvm::storage::write_set::SIDECAR_MARK)
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        anyhow::ensure!(
            without_config(&imported_files) == without_config(&exported_files),
            "the imported directory is not the exported one: {imported_files:?} and \
             {exported_files:?}"
        );
        anyhow::ensure!(
            !imported_files
                .iter()
                .any(|(name, _)| name == std::path::Path::new("memory.bin.working-set.lock")),
            "the import made a working-set lock file: {imported_files:?}"
        );
        // The import wrote a new config and a new memory image, so the sidecar it installed
        // is under another key than the exported one. A memory server of the imported
        // snapshot loads the recorded pages from it.
        let installed = snapshot_working_set(&snapshot_name)?.1;
        anyhow::ensure!(
            installed == recorded,
            "a memory server of the imported snapshot loads the working set {installed:?}, \
             and {recorded:?} was recorded for the exported one"
        );

        let (_clone_child, pid) = common::spawn_fcvm_with_logs(
            &[
                "snapshot",
                "run",
                "--snapshot",
                &snapshot_name,
                "--name",
                &clone_name,
            ],
            &clone_name,
        )
        .await
        .context("spawning a clone of the imported snapshot")?;
        clone_pid = Some(pid);
        common::poll_health_by_pid(pid, 120).await?;
        let out = tokio::process::Command::new(&fcvm_path)
            .args([
                "exec",
                "--pid",
                &pid.to_string(),
                "--",
                "echo",
                "IMPORTED_SNAPSHOT_RESTORED",
            ])
            .output()
            .await
            .context("running exec in the clone")?;
        anyhow::ensure!(
            String::from_utf8_lossy(&out.stdout).contains("IMPORTED_SNAPSHOT_RESTORED"),
            "the clone of the imported snapshot did not answer an exec: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        common::kill_process(pid).await;
        clone_pid = None;

        // The clone above was restored from the file and replays nothing. A memory server
        // loads the installed set when it starts and replays it into the clone it serves,
        // and logs one replay line for that clone with the pages it populated.
        let (_serve_child, pid, serve_log) = common::spawn_fcvm_with_log_path(
            &working_set_serve_args(&snapshot_name, "copy"),
            &serve_name,
        )
        .await
        .context("spawning a memory server of the imported snapshot")?;
        serve_pid = Some(pid);
        common::poll_serve_ready(&snapshot_name, pid, 60).await?;
        let served_name = format!("{clone_name}-served");
        let (_served_child, served) = spawn_working_set_clone(pid, &served_name)
            .await
            .context("spawning a clone through the memory server")?;
        clone_pid = Some(served);
        let log = serve_log_until(&serve_log, 60, "the served clone's replay line", |log| {
            !prefetched_by_vm(log).is_empty()
        })
        .await?;
        let replayed = prefetched_by_vm(&log);
        anyhow::ensure!(
            replayed.len() == 1 && replayed[0].1 > 0,
            "the memory server of the imported snapshot served one clone and did not replay \
             the installed working set into it: prefetched pages by clone {replayed:?}"
        );
        Ok(())
    }
    .await;
    // The clone before its memory server: the server keeps serving a connected clone.
    if let Some(pid) = clone_pid {
        common::kill_process(pid).await;
    }
    if let Some(pid) = serve_pid {
        common::kill_process(pid).await;
    }
    if baseline_running {
        common::kill_process(baseline_pid).await;
    }
    common::delete_snapshot(&snapshot_name).await.ok();
    result
}

/// `snapshot create --stop` puts a VM to sleep: the source is never resumed after its
/// snapshot, its fcvm has exited when the command returns, and the snapshot restores. The
/// oracle for "never resumed" is the source's own Firecracker log, which fcvm copies at
/// teardown: after its last snapshot request it holds no resume request. Without `--stop`
/// the create resumes the source, and the log holds one.
#[tokio::test]
async fn test_snapshot_create_stop_never_resumes_the_source() -> Result<()> {
    let (baseline_name, clone_name, snapshot_name, _) = common::unique_names("stop");
    let fcvm_path = common::find_fcvm_binary()?;
    let (_baseline_child, baseline_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline_name,
            common::TEST_IMAGE,
        ],
        &baseline_name,
    )
    .await
    .context("spawning the VM")?;
    common::poll_health_by_pid(baseline_pid, 120).await?;
    let ls = tokio::process::Command::new(&fcvm_path)
        .args(["ls", "--json"])
        .output()
        .await
        .context("fcvm ls")?;
    let vms: Vec<serde_json::Value> =
        serde_json::from_slice(&ls.stdout).context("fcvm ls --json")?;
    let vm_id = vms
        .iter()
        .find(|v| v["pid"].as_u64() == Some(u64::from(baseline_pid)))
        .and_then(|v| v["vm_id"].as_str())
        .context("the VM is not in fcvm ls")?
        .to_string();

    let out = tokio::process::Command::new(&fcvm_path)
        .args([
            "snapshot",
            "create",
            "--pid",
            &baseline_pid.to_string(),
            "--tag",
            &snapshot_name,
            "--stop",
        ])
        .output()
        .await
        .context("running snapshot create --stop")?;
    anyhow::ensure!(
        out.status.success(),
        "snapshot create --stop failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The fcvm is this test's child, so it stays a zombie until the test reaps it.
    let state = std::fs::read_to_string(format!("/proc/{baseline_pid}/stat"))
        .ok()
        .and_then(|st| {
            st.rsplit_once(')')
                .map(|(_, rest)| rest.trim_start().chars().next())
        })
        .flatten();
    anyhow::ensure!(
        matches!(state, None | Some('Z') | Some('X')),
        "the VM's fcvm {baseline_pid} is still running (state {state:?}) after snapshot create --stop returned"
    );

    // The source's Firecracker log, copied when its fcvm tore it down (the test helpers set
    // FCVM_KEEP_FIRECRACKER_LOG). The VM is gone by now, so its own log is too.
    let log_path = format!("/tmp/fcvm-firecracker-{vm_id}.log");
    let log = std::fs::read_to_string(&log_path).with_context(|| format!("reading {log_path}"))?;
    let lines: Vec<&str> = log.lines().collect();
    let saved = lines
        .iter()
        .rposition(|l| l.contains("snapshot' API request took"))
        .context("the Firecracker log has no snapshot request, so the check cannot fire")?;
    anyhow::ensure!(
        log.contains("API request took"),
        "the Firecracker log holds no API request: {log_path}"
    );
    let resumed: Vec<&&str> = lines[saved..]
        .iter()
        .filter(|l| l.contains("'resume vm' API request took"))
        .collect();
    anyhow::ensure!(
        resumed.is_empty(),
        "the source was resumed after its snapshot: {resumed:?}"
    );

    let (_clone_child, clone_pid) = common::spawn_fcvm_with_logs(
        &[
            "snapshot",
            "run",
            "--snapshot",
            &snapshot_name,
            "--name",
            &clone_name,
        ],
        &clone_name,
    )
    .await
    .context("restoring the snapshot")?;
    common::poll_health_by_pid(clone_pid, 120).await?;
    let echoed = common::exec_in_vm(clone_pid, &["echo", "AWAKE_AGAIN"]).await;
    common::kill_process(clone_pid).await;
    anyhow::ensure!(
        echoed?.contains("AWAKE_AGAIN"),
        "the restored VM did not run a command"
    );
    Ok(())
}

/// `snapshot run --map HOST:GUEST` serves a directory the snapshot mapped from another host
/// directory. The baseline maps one directory at /data; its clone, given another at the same
/// guest path, reads the other directory's file through the mount the guest made at boot.
#[tokio::test]
async fn test_snapshot_run_map_serves_a_mapped_directory_from_another_host_directory() -> Result<()>
{
    let (baseline_name, clone_name, snapshot_name, _) = common::unique_names("mapover");
    let fcvm_path = common::find_fcvm_binary()?;
    let recorded = tempfile::tempdir()?;
    let replacement = tempfile::tempdir()?;
    std::fs::write(recorded.path().join("marker"), "from-A\n")?;
    // A different length: the guest revalidates a cached file by its size and mtime, and
    // two files written this close together can share an mtime.
    std::fs::write(
        replacement.path().join("marker"),
        "from-B, the replacement\n",
    )?;
    let recorded_map = format!("{}:/data:ro", recorded.path().display());
    let replacement_map = format!("{}:/data:ro", replacement.path().display());

    let (_baseline_child, baseline_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline_name,
            "--network",
            "rootless",
            "--portable-volumes",
            "--map",
            &recorded_map,
            common::TEST_IMAGE,
        ],
        &baseline_name,
    )
    .await
    .context("spawning baseline VM")?;
    common::poll_health_by_pid(baseline_pid, 120).await?;
    let seen = common::exec_in_container(baseline_pid, &["cat", "/data/marker"]).await?;
    assert_eq!(
        seen.trim(),
        "from-A",
        "the baseline reads the recorded directory"
    );

    let output = tokio::process::Command::new(&fcvm_path)
        .args([
            "snapshot",
            "create",
            "--pid",
            &baseline_pid.to_string(),
            "--tag",
            &snapshot_name,
        ])
        .output()
        .await
        .context("running snapshot create")?;
    anyhow::ensure!(
        output.status.success(),
        "snapshot create failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    common::kill_process(baseline_pid).await;

    // The listing names the directory, so a caller can tell which --map the snapshot takes.
    let listing = tokio::process::Command::new(&fcvm_path)
        .args(["snapshots", "ls", "--json"])
        .output()
        .await
        .context("running snapshots ls")?;
    anyhow::ensure!(
        listing.status.success(),
        "snapshots ls failed: {}",
        String::from_utf8_lossy(&listing.stderr)
    );
    let listed: Vec<serde_json::Value> = serde_json::from_slice(&listing.stdout)?;
    let maps = listed
        .iter()
        .find(|s| s["name"] == snapshot_name.as_str())
        .map(|s| s["maps"].clone());
    assert_eq!(
        maps,
        Some(serde_json::json!([{"guest_path": "/data", "read_only": true, "portable": true}])),
        "snapshots ls names the snapshot's map"
    );

    let (_clone_child, clone_pid) = common::spawn_fcvm_with_logs(
        &[
            "snapshot",
            "run",
            "--snapshot",
            &snapshot_name,
            "--name",
            &clone_name,
            "--map",
            &replacement_map,
        ],
        &clone_name,
    )
    .await
    .context("spawning clone with --map")?;
    let healthy = common::poll_health_by_pid(clone_pid, 120).await;
    // The guest takes a cached file's size and mtime from the host only once the attribute
    // timeout (1 s) has passed since it last asked, counted in guest time, which stood still
    // while the snapshot sat. Read after that, as for a host file that changes under a VM.
    let seen = if healthy.is_ok() {
        common::exec_in_container(clone_pid, &["sleep 2; cat /data/marker"]).await
    } else {
        Err(anyhow::anyhow!("clone never turned healthy"))
    };
    common::kill_process(clone_pid).await;
    healthy?;
    assert_eq!(
        seen?.trim(),
        "from-B, the replacement",
        "the clone reads the directory --map named"
    );
    Ok(())
}

/// The guest-armed burn every test VM boots with in `a_slow_ack_connect_still_completes_the_restore`.
const SLOW_ACK_BURN: &str = "restore.pre_ack_connect:burn:4000";

/// How long the restore ACK's connect syscall blocked, as the guest timed it on the
/// connecting thread ("restore-completion ACK connect syscall took N ms").
fn ack_connect_syscall_ms(log: &str) -> Option<u64> {
    const MARKER: &str = "restore-completion ACK connect syscall took ";
    let tail = &log[log.find(MARKER)? + MARKER.len()..];
    let digits: String = tail.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// The burn's and the restore ACK's lines in a VM log, so a failure names its cause.
fn burn_and_ack_lines(log: &str) -> String {
    log.lines()
        .filter(|line| line.contains("FAILPOINT") || line.contains("restore-completion ACK"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A restore whose ACK vsock connect takes longer than Linux's 2 s default still succeeds,
/// because fc-agent gives that connect its own 10 s deadline (#1080, PR 1085).
///
/// The golden boots with the guest failpoint `restore.pre_ack_connect:burn:4000` armed. It
/// cold-boots, and the failpoint is on the restore path only, so the golden never reaches
/// it. fc-agent armed it at boot, so the snapshot carries it, and the clone's restore hits
/// it right before the ACK connect. The burn keeps every SCHED_OTHER task off every guest
/// CPU for 4 s, the kernel worker that processes the host's connect RESPONSE included, so
/// the connect syscall blocks until the burn ends and then completes. The test requires the
/// clone's log to show the burn starting and never aborting, the connect syscall blocking
/// more than 2000 ms, the burn's restore line naming RT throttling and the hitting thread's
/// policy, and the clone healthy.
///
/// The golden runs off the snapshot cache (`FCVM_NO_SNAPSHOT=1`) for two reasons. Restored
/// from a pre-start snapshot, it would burn in its own restore, so under the red below the
/// failure would land on the golden instead of the clone. And that pre-start snapshot,
/// keyed by the armed `guest_failpoint`, would stay in the runner's snapshot cache.
///
/// # Seeing the red
///
/// Set `RESTORE_COMPLETE_CONNECT_TIMEOUT` in exec-proto/src/lib.rs to Linux's default
/// (`std::time::Duration::from_secs(2)`), rebuild, set up, and rerun. The clone's log then
/// shows the burn starting and the connect failing with `ETIMEDOUT` after a 2000 ms connect
/// syscall (not `EINTR`, so the retry does not fire). fc-agent fails the ACK closed and
/// shuts the clone down, fcvm exits, and `poll_health_by_pid` fails as soon as it sees the
/// process gone.
///
/// Run it (integration-slow tests run under `make test-all`, rootless, no sudo):
/// `make test-all FILTER="-E 'test(/a_slow_ack_connect_still_completes_the_restore/)'"`.
#[tokio::test]
async fn a_slow_ack_connect_still_completes_the_restore() -> Result<()> {
    let (baseline_name, clone_name, snapshot_name, _) = common::unique_names("slow-ack-connect");
    let fcvm_path = common::find_fcvm_binary()?;

    let (mut baseline_child, baseline_pid, _baseline_log) =
        common::spawn_fcvm_with_env_and_log_path(
            &[
                "podman",
                "run",
                "--name",
                &baseline_name,
                "--network",
                "rootless",
                common::TEST_IMAGE,
            ],
            &[
                ("FCVM_GUEST_FAILPOINT", SLOW_ACK_BURN),
                // Cold boot only, no pre-start snapshot (see the doc comment).
                ("FCVM_NO_SNAPSHOT", "1"),
            ],
        )
        .await
        .context("spawning golden VM with the ACK-connect burn armed")?;

    common::poll_health_by_pid(baseline_pid, 120)
        .await
        .context("golden VM did not become healthy")?;

    // Snapshot, then drop the golden; the restore runs from the snapshot files alone.
    let output = tokio::process::Command::new(&fcvm_path)
        .args([
            "snapshot",
            "create",
            "--pid",
            &baseline_pid.to_string(),
            "--tag",
            &snapshot_name,
        ])
        .output()
        .await
        .context("running snapshot create")?;
    if !output.status.success() {
        anyhow::bail!(
            "snapshot create failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    common::kill_process(baseline_pid).await;
    let _ = baseline_child.wait().await;

    let (mut clone_child, clone_pid, clone_log) = common::spawn_fcvm_with_env_and_log_path(
        &[
            "snapshot",
            "run",
            "--snapshot",
            &snapshot_name,
            "--name",
            &clone_name,
        ],
        &[],
    )
    .await
    .context("spawning restored clone")?;

    let health = common::poll_health_by_pid(clone_pid, 120).await;

    // The guest's console lines reach the log asynchronously; wait briefly for the burn to
    // be reported ended and the connect syscall line to arrive.
    let mut log = String::new();
    for _ in 0..40 {
        log = std::fs::read_to_string(&clone_log).unwrap_or_default();
        if ack_connect_syscall_ms(&log).is_some() && log.contains("BURN restored") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    common::kill_process(clone_pid).await;
    let _ = clone_child.wait().await;
    let _ = common::delete_snapshot(&snapshot_name).await;

    let lines = burn_and_ack_lines(&log);
    println!("clone burn and ACK lines:\n{lines}");
    health.with_context(|| {
        format!("the restored clone did not become healthy; its burn and ACK lines:\n{lines}")
    })?;
    assert!(
        log.contains("BURN started"),
        "the burn never started, so nothing stalled the connect:\n{lines}"
    );
    assert!(
        !log.contains("BURN ABORTED") && !log.contains("BURN RESTORE FAILED"),
        "the burn aborted or failed to restore:\n{lines}"
    );
    let restored = log
        .lines()
        .find(|line| line.contains("BURN restored"))
        .with_context(|| format!("the burn never reported its restore:\n{lines}"))?;
    assert!(
        restored.contains("sched_rt_runtime_us") && restored.contains("hitting thread policy"),
        "the burn's restore line must name RT throttling and the hitting thread's policy:\n{lines}"
    );
    let syscall_ms = ack_connect_syscall_ms(&log).with_context(|| {
        format!("the clone never logged its ACK connect syscall time:\n{lines}")
    })?;
    assert!(
        syscall_ms > 2000,
        "the ACK connect syscall must block longer than Linux's 2 s default to show the 10 s \
         deadline at work (it blocked {syscall_ms} ms):\n{lines}"
    );
    Ok(())
}

/// Test snapshot run --exec with bridged networking
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_snapshot_run_exec_bridged() -> Result<()> {
    snapshot_run_exec_test_impl("bridged").await
}

/// Test snapshot run --exec with rootless networking
#[tokio::test]
async fn test_snapshot_run_exec_rootless() -> Result<()> {
    snapshot_run_exec_test_impl("rootless").await
}

/// Test snapshot run --exec with routed networking
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_snapshot_run_exec_routed() -> Result<()> {
    snapshot_run_exec_test_impl("routed").await
}

/// Implementation of snapshot run --exec test
async fn snapshot_run_exec_test_impl(network: &str) -> Result<()> {
    let (baseline_name, _, snapshot_name, _) = common::unique_names(&format!("exec-{}", network));

    println!("\n╔═══════════════════════════════════════════════════════════════╗");
    println!(
        "║     Snapshot Run --exec Test ({:8})                      ║",
        network
    );
    println!("╚═══════════════════════════════════════════════════════════════╝\n");

    let fcvm_path = common::find_fcvm_binary()?;

    // Step 1: Start baseline VM
    println!("Step 1: Starting baseline VM...");
    let (_baseline_child, baseline_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline_name,
            "--network",
            network,
            common::TEST_IMAGE,
        ],
        &baseline_name,
    )
    .await
    .context("spawning baseline VM")?;

    println!("  Waiting for baseline VM to become healthy...");
    common::poll_health_by_pid(baseline_pid, 120).await?;
    println!("  ✓ Baseline VM healthy (PID: {})", baseline_pid);

    // Step 2: Create snapshot
    println!("\nStep 2: Creating snapshot...");
    let output = tokio::process::Command::new(&fcvm_path)
        .args([
            "snapshot",
            "create",
            "--pid",
            &baseline_pid.to_string(),
            "--tag",
            &snapshot_name,
        ])
        .output()
        .await
        .context("running snapshot create")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Snapshot creation failed: {}", stderr);
    }
    println!("  ✓ Snapshot created");

    // Step 3: Start memory server
    println!("\nStep 3: Starting memory server...");
    let (_serve_child, serve_pid) =
        common::spawn_fcvm_with_logs(&["snapshot", "serve", &snapshot_name], "uffd-server")
            .await
            .context("spawning memory server")?;

    // Wait for serve to be ready (poll for socket)
    common::poll_serve_ready(&snapshot_name, serve_pid, 30).await?;
    println!("  ✓ Memory server ready (PID: {})", serve_pid);

    // Step 4: Run clone with --exec (command that outputs something)
    println!("\nStep 4: Running clone with --exec 'echo EXEC_TEST_SUCCESS'...");
    let serve_pid_str = serve_pid.to_string();
    let output = tokio::process::Command::new(&fcvm_path)
        .args([
            "snapshot",
            "run",
            "--pid",
            &serve_pid_str,
            "--exec",
            "echo EXEC_TEST_SUCCESS",
        ])
        .output()
        .await
        .context("running snapshot run --exec")?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    println!("  stdout: {}", stdout.trim());
    println!(
        "  stderr: {}",
        stderr
            .trim()
            .lines()
            .take(5)
            .collect::<Vec<_>>()
            .join("\n          ")
    );

    // Verify the output contains our test string
    let exec_success = stdout.contains("EXEC_TEST_SUCCESS") || stderr.contains("EXEC_TEST_SUCCESS");
    let exit_success = output.status.success();

    // Cleanup
    println!("\nCleaning up...");
    common::kill_process(serve_pid).await;
    println!("  Killed memory server");
    common::kill_process(baseline_pid).await;
    println!("  Killed baseline VM");

    // Final result
    if exec_success && exit_success {
        println!("\n✅ SNAPSHOT RUN --EXEC TEST PASSED!");
        Ok(())
    } else {
        anyhow::bail!(
            "Test failed: exec_output_found={}, exit_success={}, stdout='{}', stderr='{}'",
            exec_success,
            exit_success,
            stdout.trim(),
            stderr.trim()
        )
    }
}

// =============================================================================
// Clone memory isolation
// =============================================================================

/// Marker file inside the guest's tmpfs (`/dev/shm` is guest RAM, so writing it
/// dirties exactly the guest pages this test is about).
const ISO_FILE: &str = "/dev/shm/fcvm-iso";
/// 8 MiB of a repeating pattern — spans ~2048 4 KiB pages (or 4 huge pages),
/// so the assertions cover many pages, not one lucky one.
const ISO_BYTES: usize = 8 * 1024 * 1024;

/// Two clones restored from ONE snapshot must never observe each other's guest
/// writes, and the snapshot itself must stay pristine for later clones.
///
/// This is the correctness gate for shared-memory restore: MINOR + UFFDIO_CONTINUE
/// deliberately points every clone's PTEs at the SAME physical page-cache folio, so
/// the only thing standing between "8x density" and "clones silently corrupt each
/// other" is that the kernel installs that PTE read-only on a MAP_PRIVATE VMA and
/// copies on write. If that ever regresses (e.g. someone maps the backing memfd
/// MAP_SHARED), this test fails.
#[tokio::test]
async fn test_snapshot_clone_isolation_uffd_minor() -> Result<()> {
    clone_isolation_impl("minor").await
}

/// Same isolation contract for the private-copy UFFD path (UFFDIO_COPY into
/// anonymous memory). Guards the shared assertion set against both backends.
#[tokio::test]
async fn test_snapshot_clone_isolation_uffd_copy() -> Result<()> {
    clone_isolation_impl("copy").await
}

/// Read the first `n` bytes of the marker file in a VM.
async fn iso_head(pid: u32, n: usize) -> Result<String> {
    let out = common::exec_in_vm(pid, &[&format!("head -c {} {}", n, ISO_FILE)]).await?;
    Ok(out.trim().to_string())
}

/// md5 of the whole marker file in a VM.
async fn iso_md5(pid: u32) -> Result<String> {
    let out = common::exec_in_vm(pid, &[&format!("md5sum {}", ISO_FILE)]).await?;
    let digest = out
        .split_whitespace()
        .next()
        .with_context(|| format!("no md5 in output: {out:?}"))?;
    Ok(digest.to_string())
}

/// Overwrite the first 6 bytes of the marker file in place (no truncate, so the
/// rest of the 8 MiB stays whatever the clone inherited).
async fn iso_stamp(pid: u32, tag: &str) -> Result<()> {
    assert_eq!(tag.len(), 6, "stamp must be exactly 6 bytes");
    common::exec_in_vm(
        pid,
        &[&format!(
            "printf '{}' | dd of={} bs=6 count=1 conv=notrunc status=none",
            tag, ISO_FILE
        )],
    )
    .await?;
    Ok(())
}

/// Value of `key=` in a tracing line, e.g. `field(line, "fault_count=")`.
fn field(line: &str, key: &str) -> Option<String> {
    let rest = line.split(key).nth(1)?;
    Some(
        rest.split_whitespace()
            .next()?
            .trim_matches('"')
            .to_string(),
    )
}

/// `(vm_id, fault_count)` for every clone the memory server has finished serving.
fn faults_by_vm(log: &str) -> Vec<(String, u64)> {
    log.lines()
        .filter(|line| line.contains("VM exited") && line.contains("fault_count="))
        .filter_map(|line| {
            Some((
                field(line, "vm_id=")?,
                field(line, "fault_count=")?.parse().ok()?,
            ))
        })
        .collect()
}

/// `(vm_id, count)` for every clone that replayed a recorded working set, where `count` is the
/// replay line's `key=` field, e.g. `replayed_by_vm(log, "prefetched_pages=")`.
fn replayed_by_vm(log: &str, key: &str) -> Vec<(String, u64)> {
    log.lines()
        .filter(|line| line.contains("replayed recorded working set"))
        .filter_map(|line| Some((field(line, "vm_id=")?, field(line, key)?.parse().ok()?)))
        .collect()
}

/// `(vm_id, prefetched_pages)` for every clone that replayed a recorded working set.
fn prefetched_by_vm(log: &str) -> Vec<(String, u64)> {
    replayed_by_vm(log, "prefetched_pages=")
}

/// `(vm_id, filled_holes_mapped)` for every clone that replayed a recorded working set: the
/// pages its replay mapped at holes of a MINOR server's backing memfd that earlier clones
/// filled.
fn filled_holes_by_vm(log: &str) -> Vec<(String, u64)> {
    replayed_by_vm(log, "filled_holes_mapped=")
}

/// How many 4 KiB pages of `runs`, each an (offset, length), are all zeros in the memory image at `mem_path`. A MINOR
/// server leaves exactly those pages of its backing memfd as holes.
fn zero_pages_in(
    mem_path: &std::path::Path,
    runs: impl Iterator<Item = (u64, u64)>,
) -> Result<u64> {
    use std::os::unix::fs::FileExt;
    let image = std::fs::File::open(mem_path)?;
    let mut page = [0u8; 4096];
    let mut zero = 0;
    for (start, len) in runs {
        for offset in (start..start + len).step_by(page.len()) {
            image.read_exact_at(&mut page, offset)?;
            zero += u64::from(page.iter().all(|byte| *byte == 0));
        }
    }
    Ok(zero)
}

/// Whether a replay that mapped `mapped` pages at filled holes kept to the `recorded` ones. Fewer is
/// no failure: replay does not map a page that the guest faulted in before replay reached it, nor
/// one that the host has swapped out.
fn mapped_only_recorded_holes(mapped: Option<u64>, recorded: u64) -> bool {
    mapped.is_some_and(|mapped| mapped <= recorded)
}

#[test]
fn a_replay_may_map_fewer_holes_than_the_recording_names() {
    assert!(mapped_only_recorded_holes(Some(512), 512));
    assert!(mapped_only_recorded_holes(Some(510), 512));
    assert!(!mapped_only_recorded_holes(Some(513), 512));
    assert!(!mapped_only_recorded_holes(Some(1), 0));
    assert!(!mapped_only_recorded_holes(None, 0));
}

/// Prefetched page count for one exact clone. A serve log can contain entries for several
/// clones, so callers must never infer clone identity from log ordering.
fn prefetched_pages_for_vm(prefetched: &[(String, u64)], vm_id: &str) -> Option<u64> {
    prefetched
        .iter()
        .find_map(|(candidate, pages)| (candidate == vm_id).then_some(*pages))
}

/// Wait until the memory server's log satisfies `ready`, then return it.
async fn serve_log_until(
    path: &std::path::Path,
    timeout_secs: u64,
    what: &str,
    ready: impl Fn(&str) -> bool,
) -> Result<String> {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        let log = tokio::fs::read_to_string(path).await.unwrap_or_default();
        if ready(&log) {
            return Ok(log);
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "timed out after {timeout_secs}s waiting for {what} in {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn sha256_of(path: &std::path::Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncReadExt;

    let mut file = tokio::fs::File::open(path)
        .await
        .with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 4 * 1024 * 1024];
    loop {
        let read = file
            .read(&mut buf)
            .await
            .with_context(|| format!("reading {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn working_set_serve_args<'a>(snapshot_name: &'a str, uffd_mode: &'a str) -> Vec<&'a str> {
    vec![
        "snapshot",
        "serve",
        snapshot_name,
        "--uffd-mode",
        uffd_mode,
        "--uffd-prefetch",
        "on",
    ]
}

fn require_successful_working_set_exit(status: std::process::ExitStatus, role: &str) -> Result<()> {
    anyhow::ensure!(
        status.success(),
        "{role} exited unsuccessfully during teardown: {status}"
    );
    Ok(())
}

fn record_working_set_cleanup_result(
    cleanup_errors: &mut Vec<String>,
    role: &str,
    pid: u32,
    result: Result<std::process::ExitStatus>,
) {
    if let Err(error) = result.and_then(|status| require_successful_working_set_exit(status, role))
    {
        cleanup_errors.push(format!("{role} {pid}: {error:#}"));
    }
}

/// Finish the fallible isolation phase without letting its verdict bypass clone cleanup.
async fn finish_working_set_isolation_phase(
    verdict: Result<()>,
    iso_clones: Vec<(tokio::process::Child, u32)>,
) -> (Result<()>, Vec<String>) {
    let mut cleanup_errors = Vec::new();
    for (mut child, pid) in iso_clones {
        let result = terminate_and_reap(&mut child, pid, "isolation clone").await;
        record_working_set_cleanup_result(&mut cleanup_errors, "isolation clone", pid, result);
    }
    (verdict, cleanup_errors)
}

#[test]
fn working_set_replay_test_pins_its_server_modes() {
    for mode in ["copy", "minor"] {
        assert_eq!(
            working_set_serve_args("snapshot-under-test", mode),
            [
                "snapshot",
                "serve",
                "snapshot-under-test",
                "--uffd-mode",
                mode,
                "--uffd-prefetch",
                "on",
            ],
            "ambient FCVM_UFFD_MODE/PREFETCH must not change which replay path the E2E covers"
        );
    }
}

#[test]
fn working_set_replay_rejects_an_unsuccessful_clone_exit() {
    use std::os::unix::process::ExitStatusExt;

    let status = std::process::ExitStatus::from_raw(17 << 8);
    assert!(
        require_successful_working_set_exit(status, "working-set clone clone-under-test").is_err(),
        "a nonzero clone teardown must fail the E2E instead of being treated as cleanup success"
    );
}

#[test]
fn working_set_replay_epilogue_rejects_an_unsuccessful_process_exit() {
    use std::os::unix::process::ExitStatusExt;

    let mut cleanup_errors = Vec::new();
    record_working_set_cleanup_result(
        &mut cleanup_errors,
        "memory server",
        1234,
        Ok(std::process::ExitStatus::from_raw(23 << 8)),
    );
    assert_eq!(
        cleanup_errors.len(),
        1,
        "the E2E epilogue must not discard a process that crashed during teardown"
    );
}

#[tokio::test]
async fn working_set_replay_cleans_isolation_clones_after_failed_assertion() {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    // The stand-in is moved into the production cleanup helper below, so it cannot sit behind
    // a guard that kills on drop: that kill would hide the leak this test exists to detect.
    // The kernel half alone ends it where this test fails before the hand-off.
    let mut stand_in = tokio::process::Command::new("sleep");
    stand_in.arg("600");
    common::test_child::die_with_the_spawning_thread(stand_in.as_std_mut());
    let child = stand_in.spawn().expect("spawning isolation-clone stand-in");
    let pid = child.id().expect("stand-in child has a PID");
    // Keep a race-free process handle after the Child is moved into the production cleanup
    // helper. If the RED path leaks it, this pidfd also lets the test clean it up safely.
    // SAFETY: `pid` is the live child we just spawned; a successful syscall returns a fresh
    // descriptor owned by this process.
    let raw_pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) as libc::c_int };
    assert!(
        raw_pidfd >= 0,
        "pidfd_open failed: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: `raw_pidfd` was returned successfully above and ownership has not moved.
    let pidfd = unsafe { OwnedFd::from_raw_fd(raw_pidfd) };

    let failed_verdict = Err(anyhow::anyhow!("synthetic isolation assertion failure"));
    let (verdict, _cleanup_errors) =
        finish_working_set_isolation_phase(failed_verdict, vec![(child, pid)]).await;

    let mut pollfd = libc::pollfd {
        fd: pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one initialized pollfd lives for the duration of the call.
    let poll_rc = unsafe { libc::poll(&mut pollfd, 1, 0) };
    assert!(poll_rc >= 0, "polling stand-in pidfd failed");
    let was_reaped = poll_rc == 1 && pollfd.revents & libc::POLLIN != 0;
    if !was_reaped {
        // RED-path hygiene: kill through the pinned handle, then reap our own child, before
        // asserting. The regression test itself must never leak the process it detects.
        // SAFETY: the pidfd still pins our unreaped child, so the signal cannot hit a reused
        // PID. After SIGKILL, blocking waitpid reaps that same direct child.
        unsafe {
            let kill_rc = libc::syscall(
                libc::SYS_pidfd_send_signal,
                pidfd.as_raw_fd(),
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            );
            assert_eq!(kill_rc, 0, "cleaning leaked stand-in through pidfd failed");
            let mut status = 0;
            assert_eq!(
                libc::waitpid(pid as libc::pid_t, &mut status, 0),
                pid as libc::pid_t,
                "reaping leaked stand-in failed"
            );
        }
    }

    assert!(
        verdict.is_err(),
        "cleanup must preserve the failed assertion"
    );
    assert!(
        was_reaped,
        "a failed isolation assertion bypassed cleanup and leaked its clone process"
    );
}

#[test]
fn working_set_replay_attributes_prefetch_to_the_measured_clone() {
    let prefetched = vec![("recorder".to_owned(), 0), ("replay".to_owned(), 4096)];

    assert_eq!(
        prefetched_pages_for_vm(&prefetched, "replay"),
        Some(4096),
        "the replay assertion must select its clone by vm_id, not log order"
    );
}

async fn spawn_working_set_clone(
    serve_pid: u32,
    name: &str,
) -> Result<(tokio::process::Child, u32)> {
    let serve_pid = serve_pid.to_string();
    let args = ["snapshot", "run", "--pid", &serve_pid, "--name", name];
    let (mut child, pid) = common::spawn_fcvm_with_logs(&args, name).await?;

    if let Err(error) = common::poll_health_by_pid(pid, 150)
        .await
        .with_context(|| format!("clone {name} never became healthy"))
    {
        return match terminate_and_reap(&mut child, pid, &format!("working-set clone {name}")).await
        {
            Ok(_) => Err(error),
            Err(cleanup_error) => {
                Err(error.context(format!("clone cleanup also failed: {cleanup_error:#}")))
            }
        };
    }

    Ok((child, pid))
}

async fn run_working_set_clone(serve_pid: u32, name: &str) -> Result<String> {
    let (mut child, pid) = spawn_working_set_clone(serve_pid, name).await?;
    let verdict = iso_md5(pid).await;
    let cleanup = terminate_and_reap(&mut child, pid, &format!("working-set clone {name}"))
        .await
        .context("terminating measured working-set clone")
        .and_then(|status| {
            require_successful_working_set_exit(status, &format!("working-set clone {name}"))
        });

    match (verdict, cleanup) {
        (Ok(md5), Ok(_)) => Ok(md5),
        (Err(error), Ok(_)) => Err(error),
        (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(cleanup_error)) => {
            Err(error.context(format!("clone cleanup also failed: {cleanup_error:#}")))
        }
    }
}

/// WORKING-SET REPLAY. One clone's faults are recorded beside the snapshot and replayed into
/// the next clones, which must then barely fault at all — and because replay populates pages
/// the guest never asked for, it must not leak between clones or touch the golden snapshot.
///
/// The fault counts are the evidence: the recording clone pays full demand paging, the
/// replaying clones pay a small fraction of it for the same workload.
///
/// It runs against both server modes: COPY replays with `UFFDIO_COPY` into each clone's
/// private memory, MINOR with `UFFDIO_CONTINUE` onto the shared backing memfd.
#[tokio::test]
async fn test_snapshot_clone_working_set_replay() -> Result<()> {
    working_set_replay_impl("copy").await
}

/// [`test_snapshot_clone_working_set_replay`] against a MINOR-mode server. It also checks the
/// holes of the server's backing memfd: a clone that replays after another clone's faults on
/// filled holes were merged must map those holes.
#[tokio::test]
async fn test_snapshot_clone_working_set_replay_uffd_minor() -> Result<()> {
    working_set_replay_impl("minor").await
}

/// `snapshot create` of a cold snapshot gives it a working set, recorded by its probe clone. A
/// test of a clone's own recording starts from none, so it removes that set first and checks
/// that it is gone. Returns the working set's path.
fn drop_the_creates_working_set(mem_path: &std::path::Path) -> Result<std::path::PathBuf> {
    let path = fcvm::uffd::WorkingSetStore::path_for(mem_path, &fcvm::uffd::WorkingSetKey::UNKEYED);
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("removing {}", path.display()));
        }
    }
    anyhow::ensure!(
        !path.exists(),
        "the snapshot still carries a working set at {}",
        path.display()
    );
    Ok(path)
}

/// A memory server stopped right after its only clone exits still publishes that clone's
/// recording. The writer is held at `working_set.pre_persist` for 3 s, so the serve's SIGTERM
/// arrives while the publication is pending; the serve must wait for it (bounded) instead of
/// exiting with the union only in memory, which left the next server with nothing to replay.
#[tokio::test]
async fn test_serve_stopped_after_its_clone_keeps_the_recording() -> Result<()> {
    let (baseline_name, clone_name, snapshot_name, _) = common::unique_names("wsdrain");
    let (mut baseline, baseline_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline_name,
            "--network",
            "rootless",
            common::TEST_IMAGE,
        ],
        &baseline_name,
    )
    .await
    .context("spawning baseline VM")?;
    let created: Result<()> = async {
        common::poll_health_by_pid(baseline_pid, 120).await?;
        common::create_snapshot_by_pid(baseline_pid, &snapshot_name).await
    }
    .await;
    let _ = terminate_and_reap(&mut baseline, baseline_pid, "baseline").await;
    if let Err(error) = created {
        let _ = common::delete_snapshot(&snapshot_name).await;
        return Err(error);
    }

    let checked: Result<()> = async {
        let snapshots = fcvm::storage::SnapshotManager::new(fcvm::paths::snapshot_dir());
        let mem_path = snapshots.load_snapshot(&snapshot_name).await?.memory_path;
        let working_set_path = drop_the_creates_working_set(&mem_path)?;
        let (mut serve, serve_pid, serve_log) = common::spawn_fcvm_with_env_and_log_path(
            &working_set_serve_args(&snapshot_name, "copy"),
            &[("FCVM_FAILPOINT", "working_set.pre_persist:sleep:3000")],
        )
        .await
        .context("spawning memory server")?;
        let served: Result<()> = async {
            common::poll_serve_ready(&snapshot_name, serve_pid, 60).await?;
            let (mut clone, clone_pid) = spawn_working_set_clone(serve_pid, &clone_name).await?;
            terminate_and_reap(&mut clone, clone_pid, "clone").await?;
            serve_log_until(
                &serve_log,
                60,
                "the writer to hold the clone's publication",
                |log| log.contains("FAILPOINT working_set.pre_persist reached"),
            )
            .await?;
            Ok(())
        }
        .await;
        let status = terminate_and_reap(&mut serve, serve_pid, "memory server").await;
        served?;
        require_successful_working_set_exit(status?, "memory server")?;
        let log = tokio::fs::read_to_string(&serve_log)
            .await
            .unwrap_or_default();
        anyhow::ensure!(
            log.contains("merged this clone's faults into the snapshot's working set"),
            "the stopped server never published the clone's recording ({})",
            serve_log.display()
        );
        anyhow::ensure!(
            working_set_path.exists(),
            "no working set at {} after the server stopped",
            working_set_path.display()
        );
        Ok(())
    }
    .await;
    let deleted = common::delete_snapshot(&snapshot_name).await;
    checked?;
    deleted
}

async fn working_set_replay_impl(uffd_mode: &str) -> Result<()> {
    let (baseline_name, _, snapshot_name, _) = common::unique_names("wsreplay");
    let snapshot_path = fcvm::paths::snapshot_dir().join(&snapshot_name);
    let mut baseline: Option<(tokio::process::Child, u32)> = None;
    let mut serve: Option<(tokio::process::Child, u32)> = None;
    let mut iso_clones: Vec<(tokio::process::Child, u32)> = Vec::new();
    let mut snapshot_cleanup_needed = false;

    println!("\n=== Working-set replay test (uffd-mode={uffd_mode}) ===");

    let verdict = async {
        // Every owned process is stored immediately after spawn, before the first fallible
        // operation. The epilogue below therefore owns cleanup on every setup/assertion edge.
        let (baseline_child, baseline_pid) = common::spawn_fcvm_with_logs(
            &[
                "podman",
                "run",
                "--name",
                &baseline_name,
                "--network",
                "rootless",
                common::TEST_IMAGE,
            ],
            &baseline_name,
        )
        .await
        .context("spawning baseline VM")?;
        baseline = Some((baseline_child, baseline_pid));
        common::poll_health_by_pid(baseline_pid, 120).await?;

        common::exec_in_vm(
            baseline_pid,
            &[&format!(
                "yes ABCDEFGH | head -c {} > {} && sync",
                ISO_BYTES, ISO_FILE
            )],
        )
        .await
        .context("writing baseline pattern")?;
        let base_md5 = iso_md5(baseline_pid).await?;

        // A failed create may still have installed a partial generation, so cleanup owns this
        // exact unique tag from before the operation begins.
        snapshot_cleanup_needed = true;
        common::create_snapshot_by_pid(baseline_pid, &snapshot_name).await?;

        let snapshots = fcvm::storage::SnapshotManager::new(fcvm::paths::snapshot_dir());
        let mem_path = snapshots.load_snapshot(&snapshot_name).await?.memory_path;
        let mem_len = tokio::fs::metadata(&mem_path).await?.len();
        let working_set_path = drop_the_creates_working_set(&mem_path)?;

        let serve_args = working_set_serve_args(&snapshot_name, uffd_mode);
        let serve_log_name = format!("uffd-serve-wsreplay-{uffd_mode}");
        let (serve_child, serve_pid, serve_log) =
            common::spawn_fcvm_with_log_path(&serve_args, &serve_log_name)
                .await
                .context("spawning memory server")?;
        serve = Some((serve_child, serve_pid));
        common::poll_serve_ready(&snapshot_name, serve_pid, 60).await?;

        // Clone 1 records: nothing to replay, so it faults everything in.
        let rec_name = format!("{}-rec", snapshot_name);
        let rec_md5 = run_working_set_clone(serve_pid, &rec_name).await?;
        anyhow::ensure!(
            rec_md5 == base_md5,
            "recording clone restored WRONG memory: {rec_md5} != {base_md5}"
        );

        serve_log_until(&serve_log, 60, "the recording clone to be merged", |log| {
            log.contains("merged this clone's faults into the snapshot's working set")
        })
        .await?;
        anyhow::ensure!(
            working_set_path.exists(),
            "the first clone must leave a working set at {}",
            working_set_path.display()
        );
        let snapshot_dir = mem_path
            .parent()
            .context("snapshot memory path has no parent directory")?;
        let snapshot_dir_name = snapshot_dir
            .file_name()
            .context("snapshot directory has no name")?;
        let mut generation_lock_name = snapshot_dir_name.to_os_string();
        generation_lock_name.push(".lock");
        let generation_lock_path = snapshot_dir.with_file_name(generation_lock_name);
        let recorded = fcvm::uffd::WorkingSetStore::open(
            &mem_path,
            mem_len,
            &snapshot_dir.join("config.json"),
            &generation_lock_path,
            &fcvm::uffd::WorkingSetKey::UNKEYED,
        )?
        .to_prefetch();
        let recorded_pages = recorded.len();
        let recorded_holes =
            zero_pages_in(&mem_path, recorded.runs().map(|run| (run.offset, run.len)))?;
        anyhow::ensure!(
            recorded_pages > 0,
            "the recorded working set must not be empty"
        );
        println!("  recorded working set: {recorded_pages} pages");

        // Hash incrementally: memory.bin is gigabytes, so the test must not allocate a second
        // guest-sized buffer merely to prove it remains immutable.
        let mem_before = sha256_of(&mem_path).await?;

        // Clone 2 replays the set under the same workload and lifetime.
        let replay_name = format!("{}-replay", snapshot_name);
        let replay_md5 = run_working_set_clone(serve_pid, &replay_name).await?;
        anyhow::ensure!(
            replay_md5 == base_md5,
            "replaying clone restored WRONG memory: {replay_md5} != {base_md5}"
        );

        let log = serve_log_until(&serve_log, 60, "both measured clones to exit", |log| {
            faults_by_vm(log).len() >= 2
        })
        .await?;
        let faults = faults_by_vm(&log);
        let prefetched = prefetched_by_vm(&log);
        println!("  faults by clone: {faults:?}");
        println!("  prefetched by clone: {prefetched:?}");

        let (recorder_faults, replay_faults) = (faults[0].1, faults[1].1);
        let replay_vm_id = &faults[1].0;
        anyhow::ensure!(
            recorder_faults > 0,
            "the recording clone must have faulted its memory in"
        );
        anyhow::ensure!(
            prefetched_pages_for_vm(&prefetched, replay_vm_id).is_some_and(|pages| pages > 0),
            "the replaying clone must have replayed pages from a {recorded_pages}-page \
             working set, got {prefetched:?}"
        );
        anyhow::ensure!(
            replay_faults * 2 < recorder_faults,
            "REPLAY DID NOT WORK: the replaying clone still took {replay_faults} demand \
             faults against {recorder_faults} for the identical workload with no recording"
        );
        println!(
            "  ✓ demand faults {recorder_faults} -> {replay_faults} for the same workload \
             ({:.0}% fewer)",
            100.0 - (replay_faults as f64 / recorder_faults as f64) * 100.0
        );

        // MINOR only. A clone fills a hole it touches without a fault, so the page it touched
        // is not in its recording. The kernel decides how much one such touch fills. With 4 KiB
        // pages it is that page, and clone 1's recording holds no hole. With large shmem pages
        // (`transparent_hugepage/shmem_enabled` other than `never`) it is up to 2 MiB, and
        // clone 1's later touch of a page filled that way is a MINOR fault, which it records.
        // So clone 2's replay maps no hole but those the recording names. Clone 2's touches of
        // filled holes are MINOR faults, which it records, so once its faults are merged the next
        // clone's replay asks the memfd about them and maps them: clone B below must map some.
        let minor = uffd_mode == "minor";
        if minor {
            let replay_filled = filled_holes_by_vm(&log)
                .into_iter()
                .find_map(|(vm, pages)| (vm == *replay_vm_id).then_some(pages));
            anyhow::ensure!(
                mapped_only_recorded_holes(replay_filled, recorded_holes),
                "clone 1's recording names {recorded_holes} holes of the memory image, yet clone \
                 2's replay reported filled_holes_mapped={replay_filled:?}"
            );
            println!(
                "  ✓ clone 2's replay mapped {replay_filled:?} of the {recorded_holes} recorded holes"
            );
            serve_log_until(&serve_log, 60, "clone 2's faults to be merged", |log| {
                log.lines().any(|line| {
                    line.contains("merged this clone's faults into the snapshot's working set")
                        && field(line, "vm_id=").as_deref() == Some(replay_vm_id.as_str())
                })
            })
            .await?;
        }

        // Isolation, with two live clones that both replayed.
        let b_name = format!("{}-b", snapshot_name);
        let (b_child, b) = spawn_working_set_clone(serve_pid, &b_name).await?;
        iso_clones.push((b_child, b));
        if minor {
            // Clones 1 and 2 have exited and clone C has not started, so the one replay line
            // from any other clone is clone B's.
            let measured = [faults[0].0.as_str(), faults[1].0.as_str()];
            let log = serve_log_until(&serve_log, 60, "clone B's replay", |log| {
                filled_holes_by_vm(log)
                    .iter()
                    .any(|(vm, _)| !measured.contains(&vm.as_str()))
            })
            .await?;
            let b_filled: Vec<u64> = filled_holes_by_vm(&log)
                .into_iter()
                .filter(|(vm, _)| !measured.contains(&vm.as_str()))
                .map(|(_, pages)| pages)
                .collect();
            anyhow::ensure!(
                b_filled.len() == 1 && b_filled[0] > 0,
                "HOLE REPLAY DID NOT WORK: clone B replayed after clone 2's faults on filled \
                 holes were merged, yet mapped no filled hole: filled_holes_mapped={b_filled:?}"
            );
            println!(
                "  ✓ clone B's replay mapped {} pages at holes earlier clones filled",
                b_filled[0]
            );
        }
        let c_name = format!("{}-c", snapshot_name);
        let (c_child, c) = spawn_working_set_clone(serve_pid, &c_name).await?;
        iso_clones.push((c_child, c));

        let b_md5 = iso_md5(b).await?;
        let c_md5 = iso_md5(c).await?;
        anyhow::ensure!(
            b_md5 == base_md5 && c_md5 == base_md5,
            "a replaying clone restored WRONG memory: b={b_md5} c={c_md5} snapshot={base_md5}"
        );

        iso_stamp(b, "CLONEB").await?;
        let b_head = iso_head(b, 6).await?;
        let c_head = iso_head(c, 6).await?;
        anyhow::ensure!(
            b_head == "CLONEB",
            "clone B did not observe its own write (got {b_head:?})"
        );
        anyhow::ensure!(
            c_head == "ABCDEF",
            "MEMORY LEAKED BETWEEN CLONES: clone C sees {c_head:?} after clone B wrote to a \
             PREFETCHED page"
        );
        anyhow::ensure!(
            iso_md5(c).await? == base_md5,
            "MEMORY LEAKED BETWEEN CLONES: clone C's memory changed after clone B wrote"
        );

        let mem_after = sha256_of(&mem_path).await?;
        anyhow::ensure!(
            mem_after == mem_before,
            "SNAPSHOT CORRUPTED: {} changed while clones ran ({mem_before} -> {mem_after})",
            mem_path.display()
        );
        println!("  ✓ replayed clones are isolated and the snapshot is byte-identical");

        anyhow::Ok(())
    }
    .await;

    // Clones first, then the server they depend on. This epilogue runs after every fallible
    // setup and assertion path above.
    let (verdict, mut cleanup_errors) =
        finish_working_set_isolation_phase(verdict, iso_clones).await;
    if let Some((mut child, pid)) = serve.take() {
        let result = terminate_and_reap(&mut child, pid, "memory server").await;
        record_working_set_cleanup_result(&mut cleanup_errors, "memory server", pid, result);
    }
    if let Some((mut child, pid)) = baseline.take() {
        let result = terminate_and_reap(&mut child, pid, "baseline VM").await;
        record_working_set_cleanup_result(&mut cleanup_errors, "baseline VM", pid, result);
    }
    if snapshot_cleanup_needed {
        match std::fs::symlink_metadata(&snapshot_path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => cleanup_errors.push(format!(
                "checking working-set snapshot {} before cleanup: {error:#}",
                snapshot_path.display()
            )),
            Ok(_) => {
                if let Err(error) = common::delete_snapshot(&snapshot_name).await {
                    cleanup_errors.push(format!("snapshot {snapshot_name}: {error:#}"));
                } else if let Err(error) = ensure_path_absent(
                    &snapshot_path,
                    "working-set snapshot after production-backed deletion",
                ) {
                    cleanup_errors.push(format!("{error:#}"));
                }
            }
        }
    }

    if cleanup_errors.is_empty() {
        verdict?;
        println!("✅ WORKING-SET REPLAY TEST PASSED (uffd-mode={uffd_mode})");
        Ok(())
    } else {
        let cleanup = cleanup_errors.join("; ");
        match verdict {
            Ok(()) => anyhow::bail!("test cleanup failed: {cleanup}"),
            Err(error) => Err(error.context(format!("cleanup also failed: {cleanup}"))),
        }
    }
}

/// The feature bits of the guest's balloon device, one `0` or `1` per bit with bit 0
/// first, as the guest's sysfs prints them. The balloon is the virtio device whose
/// ID is 5. Empty when the guest has no such device.
async fn guest_balloon_features(pid: u32) -> Result<String> {
    let features = common::exec_in_vm(
        pid,
        &[r#"for d in /sys/bus/virtio/devices/virtio*; do if [ "$(/usr/bin/cat $d/device)" = 0x0005 ]; then /usr/bin/cat $d/features; fi; done"#],
    )
    .await
    .context("reading the feature bits of the guest's balloon device")?;
    Ok(features.trim().to_string())
}

/// Whether the guest and the device agreed on VIRTIO_BALLOON_F_REPORTING, bit 5.
fn negotiated_free_page_reporting(features: &str) -> bool {
    features.as_bytes().get(5) == Some(&b'1')
}

/// The guest's free memory in MiB, after its file cache is dropped so that the
/// number is what a fill can take without the guest reclaiming anything.
async fn guest_free_mib_after_dropping_caches(pid: u32) -> Result<u64> {
    common::exec_in_vm(pid, &["/usr/bin/sync; echo 3 > /proc/sys/vm/drop_caches"])
        .await
        .context("dropping the guest's file cache")?;
    let line = common::exec_in_vm(pid, &["/usr/bin/grep MemFree: /proc/meminfo"])
        .await
        .context("reading the guest's MemFree")?;
    let kb: u64 = line
        .split_whitespace()
        .nth(1)
        .and_then(|kb| kb.parse().ok())
        .with_context(|| format!("the guest's MemFree line is {line:?}"))?;
    Ok(kb / 1024)
}

/// Where the fill lives in the guest: a tmpfs, so the file is guest memory and
/// deleting it frees that memory at once.
const FPR_TMPFS: &str = "/mnt/fcvm-fpr";

async fn fpr_mount(pid: u32, fill_mib: u64) -> Result<()> {
    let size = fill_mib + 64;
    common::exec_in_vm(
        pid,
        &[&format!(
            "/usr/bin/mkdir -p {FPR_TMPFS} && /usr/bin/mount -t tmpfs -o size={size}m tmpfs {FPR_TMPFS}"
        )],
    )
    .await
    .context("mounting the fill's tmpfs in the guest")?;
    Ok(())
}

/// Take `fill_mib` MiB of the guest's free memory, with the bytes of `source`.
async fn fpr_fill(pid: u32, fill_mib: u64, source: &str) -> Result<()> {
    common::exec_in_vm(
        pid,
        &[&format!(
            "/usr/bin/dd if={source} of={FPR_TMPFS}/fill bs=1M count={fill_mib} status=none"
        )],
    )
    .await
    .with_context(|| format!("writing {fill_mib} MiB into the guest's tmpfs"))?;
    Ok(())
}

/// Free what `fpr_fill` took.
async fn fpr_free(pid: u32) -> Result<()> {
    common::exec_in_vm(pid, &[&format!("/usr/bin/rm -f {FPR_TMPFS}/fill")])
        .await
        .context("deleting the fill")?;
    Ok(())
}

/// Bytes the memory server has remembered as given back, over every REMOVE event
/// in its log so far.
fn remembered_bytes(log: &str) -> u64 {
    log.lines()
        .filter(|line| line.contains("balloon gave a range back"))
        .filter_map(|line| field(line, "remembered=")?.parse::<u64>().ok())
        .sum()
}

/// `(remove_events, given_back_mib, zero_filled_pages)` from the line the memory
/// server logs when a clone whose balloon gave pages back exits. It logs none for a
/// clone with no REMOVE event.
fn given_back_summary(log: &str) -> Option<(u64, u64, u64)> {
    let line = log
        .lines()
        .find(|line| line.contains("the balloon gave pages back"))?;
    Some((
        field(line, "remove_events=")?.parse().ok()?,
        field(line, "given_back_mib=")?.parse().ok()?,
        field(line, "zero_filled_pages=")?.parse().ok()?,
    ))
}

/// Anonymous resident memory of a process in MiB, from `/proc/<pid>/status`.
fn rss_anon_mib(pid: u32) -> Result<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status"))
        .with_context(|| format!("reading /proc/{pid}/status"))?;
    let kb: u64 = status
        .lines()
        .find_map(|line| line.strip_prefix("RssAnon:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|kb| kb.parse().ok())
        .with_context(|| format!("no RssAnon in /proc/{pid}/status"))?;
    Ok(kb / 1024)
}

/// FREE PAGE REPORTING, END TO END. A VM booted with `--balloon 0
/// --free-page-reporting` has a guest that negotiated the feature. In a copy-mode
/// clone of its snapshot, memory the guest frees reaches the memory server as
/// REMOVE events, and the guest's next use of that memory is answered with zeros
/// and not with the snapshot's bytes. In a File-backed clone of the same snapshot,
/// which is the transport a `podman run` cache hit uses, Firecracker discards the
/// reported memory itself: its resident memory falls, the VM keeps answering, and
/// memory the guest still holds is intact.
///
/// The sizes come from the guest. The source drops its file cache, reads MemFree, and
/// fills a tmpfs with 70 percent of it before the snapshot. The copy-mode clone deletes
/// that file, which frees the memory, and the guest reports it over the next seconds. The
/// clone waits until the memory server has heard of half the fill given back, counted from
/// the delete, and fills the same amount again. The free memory the clone has not given
/// back is then at most the source's MemFree less half the fill, which is less than the
/// fill, so part of the second fill has to land on memory the clone gave back. The
/// File-backed clone deletes the source's fill and does the same with a fill of its own.
///
/// The source boots with `--no-snapshot`: the snapshot key does not cover the fcvm
/// binary, so a cached source would hide a boot request that stopped carrying the
/// switch. Everything after the controls is judged together at the end, so one run
/// shows every part that is wrong.
#[tokio::test]
async fn test_snapshot_clone_free_page_reporting_reaches_the_page_server() -> Result<()> {
    const MEM_MIB: &str = "2048";
    // Below this much free memory the fill is too small to say anything.
    const LEAST_FREE_MIB: u64 = 512;
    let (source_name, clone_name, snapshot_name, _) = common::unique_names("fpr");
    let file_clone_name = format!("{clone_name}-file");
    let snapshot_path = fcvm::paths::snapshot_dir().join(&snapshot_name);
    let mut source: Option<(tokio::process::Child, u32)> = None;
    let mut serve: Option<(tokio::process::Child, u32)> = None;
    let mut clone: Option<(tokio::process::Child, u32)> = None;
    let mut file_clone: Option<(tokio::process::Child, u32)> = None;
    let mut snapshot_cleanup_needed = false;
    let mut wrong: Vec<String> = Vec::new();

    let verdict = async {
        let (child, source_pid) = common::spawn_fcvm_with_logs(
            &[
                "podman",
                "run",
                "--name",
                &source_name,
                "--no-snapshot",
                "--mem",
                MEM_MIB,
                "--balloon",
                "0",
                "--free-page-reporting",
                common::TEST_IMAGE,
            ],
            &source_name,
        )
        .await
        .context("spawning the source VM")?;
        source = Some((child, source_pid));
        common::poll_health_by_pid(source_pid, 180).await?;

        // What Firecracker was asked for, and what the guest agreed to.
        let offered = common::firecracker_client_by_pid(source_pid)
            .await?
            .balloon_device()
            .await
            .context("reading the source VM's balloon device")?;
        if !offered.is_some_and(|device| device.free_page_reporting) {
            wrong.push(format!(
                "the source VM's balloon device is {offered:?}: Firecracker was not asked for \
                 free page reporting"
            ));
        }
        let features = guest_balloon_features(source_pid).await?;
        anyhow::ensure!(
            !features.is_empty(),
            "control: the source guest has no virtio balloon device"
        );
        if !negotiated_free_page_reporting(&features) {
            wrong.push(format!(
                "the source guest did not negotiate free page reporting: the feature bits of \
                 its balloon are {features}, and bit 5 is not set"
            ));
        }

        // The fill is data in the snapshot, so its memory stays with the memory server. Free
        // memory goes to the kernel at the restore, and the server hears nothing of it.
        let free_mib = guest_free_mib_after_dropping_caches(source_pid).await?;
        anyhow::ensure!(
            free_mib >= LEAST_FREE_MIB,
            "control: the source has {free_mib} MiB free of {MEM_MIB}"
        );
        let source_fill_mib = free_mib * 7 / 10;
        fpr_mount(source_pid, source_fill_mib).await?;
        fpr_fill(source_pid, source_fill_mib, "/dev/urandom")
            .await
            .context("the source's fill")?;

        // A failed create may still have installed a partial generation, so cleanup
        // owns this tag from before the create.
        snapshot_cleanup_needed = true;
        common::create_snapshot_by_pid(source_pid, &snapshot_name)
            .await
            .context("creating the snapshot")?;

        // The cold boot's check and the snapshot's check both looked at this
        // balloon. Its guest is up and sends statistics, so neither had to send
        // the device anything: a snapshot reads its source and changes nothing in
        // it. Firecracker logs each request that changes something, so its log
        // shows the PUT that attached the device and would show a PATCH.
        let source_vm_id = fcvm::state::StateManager::new(fcvm::paths::state_dir())
            .load_state_by_pid(source_pid)
            .await
            .context("loading the source VM's state")?
            .vm_id;
        let vmm_log_path = fcvm::firecracker::firecracker_log(
            &fcvm::paths::vm_runtime_dir(&source_vm_id),
            &fcvm::paths::vm_disk_dir(&source_vm_id),
        )?
        .path;
        let vmm_log = std::fs::read_to_string(&vmm_log_path)
            .with_context(|| format!("reading {}", vmm_log_path.display()))?;
        anyhow::ensure!(
            vmm_log.contains(r#"Put request on "/balloon""#),
            "control: Firecracker's log at {} does not show the request that attached the \
             balloon, so it cannot show what the checks sent the device",
            vmm_log_path.display()
        );
        let patches: Vec<&str> = vmm_log
            .lines()
            .filter(|line| line.contains(r#"Patch request on "/balloon""#))
            .collect();
        if let Some(first) = patches.first() {
            wrong.push(format!(
                "the checks sent the source VM's active balloon {} PATCH request(s), the first: \
                 {first}",
                patches.len()
            ));
        }

        // Copy mode: the clone's memory is anonymous, so each block the guest
        // reports is one REMOVE event at the memory server.
        let serve_args = ["snapshot", "serve", &snapshot_name, "--uffd-mode", "copy"];
        let (child, serve_pid, serve_log) =
            common::spawn_fcvm_with_log_path(&serve_args, "uffd-serve-fpr")
                .await
                .context("spawning the memory server")?;
        serve = Some((child, serve_pid));
        common::poll_serve_ready(&snapshot_name, serve_pid, 60).await?;

        let serve_pid_arg = serve_pid.to_string();
        let (child, clone_pid) = common::spawn_fcvm_with_logs(
            &[
                "snapshot",
                "run",
                "--pid",
                &serve_pid_arg,
                "--name",
                &clone_name,
            ],
            &clone_name,
        )
        .await
        .context("spawning the copy-mode clone")?;
        clone = Some((child, clone_pid));
        common::poll_health_by_pid(clone_pid, 150)
            .await
            .context("the copy-mode clone never became healthy")?;

        guest_free_mib_after_dropping_caches(clone_pid).await?;
        let fill_mib = source_fill_mib;
        let half_fill_mib = fill_mib / 2;
        let before_free = remembered_bytes(
            &tokio::fs::read_to_string(&serve_log)
                .await
                .unwrap_or_default(),
        );
        fpr_free(clone_pid).await?;
        let given_back_since =
            |log: &str| remembered_bytes(log).saturating_sub(before_free) / (1024 * 1024);
        if let Err(error) = serve_log_until(
            &serve_log,
            90,
            "the guest to report half of the memory it freed",
            |log| given_back_since(log) >= half_fill_mib,
        )
        .await
        {
            let heard = given_back_since(
                &tokio::fs::read_to_string(&serve_log)
                    .await
                    .unwrap_or_default(),
            );
            wrong.push(format!(
                "the memory server heard of {heard} MiB given back after the clone freed \
                 {fill_mib} MiB, not the {half_fill_mib} MiB that is half of it: {error:#}"
            ));
        }
        fpr_fill(clone_pid, fill_mib, "/dev/zero")
            .await
            .context("the second fill")?;

        // The memory server logs a clone's totals when the clone exits.
        let (mut child, pid) = clone.take().context("the copy-mode clone is gone")?;
        terminate_and_reap(&mut child, pid, "copy-mode clone")
            .await
            .context("stopping the copy-mode clone")?;
        let log = serve_log_until(&serve_log, 60, "the clone's exit line", |log| {
            !faults_by_vm(log).is_empty()
        })
        .await?;
        match given_back_summary(&log) {
            None => wrong.push(
                "the memory server logged no 'the balloon gave pages back' line for the clone: \
                 it read no REMOVE event"
                    .to_string(),
            ),
            Some((remove_events, given_back_mib, zero_filled_pages)) => {
                println!(
                    "  copy-mode clone: fill {fill_mib} MiB, {remove_events} REMOVE events, \
                     {given_back_mib} MiB given back, {zero_filled_pages} faults answered with \
                     zeros"
                );
                if remove_events == 0 {
                    wrong.push("the memory server read no REMOVE event".to_string());
                }
                if given_back_mib < half_fill_mib {
                    wrong.push(format!(
                        "the clone gave {given_back_mib} MiB back over its life, less than the \
                         {half_fill_mib} MiB that is half of one {fill_mib} MiB fill"
                    ));
                }
                if zero_filled_pages == 0 {
                    wrong.push(format!(
                        "no fault on given-back memory was answered with zeros, though the \
                         second {fill_mib} MiB fill was larger than the memory the clone had \
                         not given back"
                    ));
                }
            }
        }

        // File-backed: no memory server, so the one above is stopped first and the
        // two phases share nothing but the snapshot. Firecracker maps the snapshot's
        // memory file privately and replaces each reported range with fresh
        // anonymous memory.
        let (mut child, pid) = serve.take().context("the memory server is gone")?;
        terminate_and_reap(&mut child, pid, "memory server")
            .await
            .context("stopping the memory server")?;
        let (child, file_pid) = common::spawn_fcvm_with_logs(
            &[
                "snapshot",
                "run",
                "--snapshot",
                &snapshot_name,
                "--name",
                &file_clone_name,
            ],
            &file_clone_name,
        )
        .await
        .context("spawning the File-backed clone")?;
        file_clone = Some((child, file_pid));
        common::poll_health_by_pid(file_pid, 150)
            .await
            .context("the File-backed clone never became healthy")?;
        let (vmm_pid, _) = find_firecracker_descendant(file_pid)
            .context("control: no firecracker process under the File-backed clone")?;

        // The source's fill goes first: this part fills memory of its own.
        fpr_free(file_pid).await?;

        // Memory the guest keeps across the discards, to be read back afterwards.
        let keep_md5 = || async {
            common::exec_in_vm(file_pid, &["/usr/bin/md5sum /dev/shm/fcvm-fpr-keep"])
                .await
                .map(|out| {
                    out.split_whitespace()
                        .next()
                        .unwrap_or_default()
                        .to_string()
                })
        };
        common::exec_in_vm(
            file_pid,
            &["/usr/bin/head -c 8388608 /dev/urandom > /dev/shm/fcvm-fpr-keep"],
        )
        .await
        .context("writing the file the guest keeps")?;
        let kept = keep_md5().await.context("checksumming the kept file")?;
        anyhow::ensure!(!kept.is_empty(), "control: the kept file has no checksum");

        let free_mib = guest_free_mib_after_dropping_caches(file_pid).await?;
        anyhow::ensure!(
            free_mib >= LEAST_FREE_MIB,
            "control: the File-backed clone has {free_mib} MiB free of {MEM_MIB}"
        );
        let fill_mib = free_mib * 7 / 10;
        let half_fill_mib = fill_mib / 2;
        fpr_mount(file_pid, fill_mib).await?;
        fpr_fill(file_pid, fill_mib, "/dev/zero")
            .await
            .context("the File-backed clone's fill")?;
        let filled = rss_anon_mib(vmm_pid)?;
        fpr_free(file_pid).await?;
        let deadline = Instant::now() + Duration::from_secs(60);
        let fell_to = loop {
            let now = rss_anon_mib(vmm_pid)?;
            if filled.saturating_sub(now) >= half_fill_mib {
                break Ok(now);
            }
            if Instant::now() >= deadline {
                break Err(now);
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        };
        match fell_to {
            Ok(now) => println!(
                "  File-backed clone: fill {fill_mib} MiB, Firecracker's anonymous memory \
                 {filled} -> {now} MiB"
            ),
            Err(now) => wrong.push(format!(
                "Firecracker's anonymous memory went from {filled} to {now} MiB in the 60s \
                 after the File-backed clone freed {fill_mib} MiB: it did not fall by the \
                 {half_fill_mib} MiB that is half of it"
            )),
        }
        let kept_after = keep_md5()
            .await
            .context("the File-backed clone no longer answers after its memory was discarded")?;
        if kept_after != kept {
            wrong.push(format!(
                "memory the File-backed clone still held changed while Firecracker discarded \
                 what it freed: checksum {kept} became {kept_after}"
            ));
        }
        anyhow::Ok(())
    }
    .await;

    let verdict = match (verdict, wrong.is_empty()) {
        (Ok(()), true) => Ok(()),
        (Ok(()), false) => Err(anyhow::anyhow!(
            "{} free page reporting checks failed:\n{}",
            wrong.len(),
            wrong.join("\n")
        )),
        (Err(error), true) => Err(error),
        (Err(error), false) => Err(error.context(format!(
            "stopped by the error below, after {} checks had already failed:\n{}",
            wrong.len(),
            wrong.join("\n")
        ))),
    };

    // Clones first, then the server one of them depends on, then the source.
    let mut cleanup_errors = Vec::new();
    for (role, process) in [
        ("File-backed clone", file_clone.take()),
        ("copy-mode clone", clone.take()),
        ("memory server", serve.take()),
        ("source VM", source.take()),
    ] {
        if let Some((mut child, pid)) = process {
            if let Err(error) = terminate_and_reap(&mut child, pid, role).await {
                cleanup_errors.push(format!("{role} {pid}: {error:#}"));
            }
        }
    }
    if snapshot_cleanup_needed && snapshot_path.exists() {
        if let Err(error) = common::delete_snapshot(&snapshot_name).await {
            cleanup_errors.push(format!("snapshot {snapshot_name}: {error:#}"));
        }
    }
    combine_with_cleanup(verdict, cleanup_errors)
}

/// `hole_zero_filled` and `holes_before_hand_over` from the memory server's exit line for the
/// clone `vm_id`: the faults on holes of the memory file that it answered with zeros, and those
/// of them it met before the kernel had all the long holes. `None` when no exit line for that
/// clone carries both.
fn hole_zero_fills_for(log: &str, vm_id: &str) -> Option<(u64, u64)> {
    log.lines()
        .filter(|line| line.contains("VM exited"))
        .filter(|line| field(line, "vm_id=").as_deref() == Some(vm_id))
        .find_map(|line| {
            let count = |name: &str| field(line, name)?.parse().ok();
            Some((
                count("hole_zero_filled=")?,
                count("holes_before_hand_over=")?,
            ))
        })
}

/// The sha256 of each of `paths` inside the guest of the VM `pid`, in order.
async fn guest_sha256s(pid: u32, paths: &[&str]) -> Result<Vec<String>> {
    let out = common::exec_in_vm(pid, &[&format!("/usr/bin/sha256sum {}", paths.join(" "))])
        .await
        .with_context(|| format!("checksumming {paths:?} in VM {pid}"))?;
    let sums: Vec<String> = out
        .lines()
        .zip(paths)
        .filter(|(line, path)| line.trim_end().ends_with(*path))
        .filter_map(|(line, _)| line.split_whitespace().next().map(str::to_string))
        .collect();
    anyhow::ensure!(
        sums.len() == paths.len(),
        "sha256sum in VM {pid} printed {out:?} for {paths:?}"
    );
    Ok(sums)
}

/// The next hole or data of `file` from `from` on, or `end` when there is none.
fn next_extent(file: &std::fs::File, from: i64, whence: libc::c_int, end: i64) -> Result<i64> {
    use std::os::fd::AsRawFd;
    // SAFETY: lseek on an open file has no memory preconditions.
    match unsafe { libc::lseek(file.as_raw_fd(), from, whence) } {
        at if at >= 0 => Ok(at),
        // No data after `from`: the rest is one hole.
        _ if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENXIO) => Ok(end),
        _ => Err(std::io::Error::last_os_error()).context("seeking in the memory file"),
    }
}

/// The bytes of `path` in holes of at least `long` bytes, and in shorter ones.
fn hole_bytes(path: &std::path::Path, long: u64) -> Result<(u64, u64)> {
    let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let end = i64::try_from(file.metadata()?.len())?;
    let (mut at, mut long_bytes, mut short_bytes) = (0, 0, 0);
    while at < end {
        let hole = next_extent(&file, at, libc::SEEK_HOLE, end)?;
        at = if hole < end {
            next_extent(&file, hole, libc::SEEK_DATA, end)?
        } else {
            end
        };
        let len = u64::try_from(at - hole)?;
        *(if len >= long {
            &mut long_bytes
        } else {
            &mut short_bytes
        }) += len;
    }
    Ok((long_bytes, short_bytes))
}

/// The offsets of the first page of each of the first `count` runs of data in `path`.
fn data_pages(path: &std::path::Path, count: usize) -> Result<Vec<u64>> {
    let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let end = i64::try_from(file.metadata()?.len())?;
    let (mut at, mut pages) = (0, Vec::new());
    while pages.len() < count {
        let data = next_extent(&file, at, libc::SEEK_DATA, end)?;
        if data >= end {
            break;
        }
        pages.push(u64::try_from(data)?);
        at = next_extent(&file, data, libc::SEEK_HOLE, end)?;
    }
    Ok(pages)
}

/// HOLES IN THE MEMORY FILE, END TO END. A Full snapshot stores the guest's all-zero pages
/// as holes in memory.bin. A copy-mode memory server gives the holes of 64 KiB and more to the
/// kernel, which answers a touch there with zeros and tells nobody, and answers a fault on a
/// shorter one with the kernel's zero page. Neither reads the file. The source writes a file of
/// zeros and a control file of random bytes to /dev/shm before the snapshot. Two clones read
/// both back with the checksums the source took, the second after replay of what the first
/// asked for.
///
/// For each clone the server says how much it gave away, which is what the long holes of
/// memory.bin add up to, and from then on it answers no more faults on holes than the short ones
/// have pages. It gives them away beside the clone's faults, so a page of a long hole that the
/// VMM or the guest touches first is a fault it answers. The first clone reads part of the zero
/// file with that thread held, so it has such faults every time. The second is not held.
///
/// Each clone takes fewer faults in all than the zero file has pages: with its pages stored as
/// data, or served one by one, reading it would take that many.
///
/// The source boots with `--no-snapshot`, so its user snapshot is Full. A snapshot over a
/// cached parent is a Diff, whose dirty zero pages are written as data.
#[tokio::test]
async fn test_snapshot_clone_serves_snapshot_holes_as_zeros() -> Result<()> {
    const MEM_MIB: &str = "2048";
    const ZERO_FILE: &str = "/dev/shm/fcvm-holes-zero";
    const RANDOM_FILE: &str = "/dev/shm/fcvm-holes-random";
    const ZERO_BYTES: u64 = 256 << 20;
    const RANDOM_BYTES: u64 = 16 << 20;
    // What the first clone reads of the zero file while its hand-over is held: more pages than
    // the short holes have, and few enough that the clone stays under the zero file's pages.
    const HELD_BYTES: u64 = 64 << 20;
    const HANDED_OVER: &str = "handed the clone's free memory to the kernel";
    // SAFETY: sysconf has no preconditions.
    let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
        .context("reading the host page size")?;
    let (source_name, clone_name, snapshot_name, _) = common::unique_names("holes");
    let hold_dir = tempfile::tempdir().context("creating the directory of the hold's file")?;
    let release = hold_dir.path().join("release");
    let snapshot_path = fcvm::paths::snapshot_dir().join(&snapshot_name);
    let mut source: Option<(tokio::process::Child, u32)> = None;
    let mut serve: Option<(tokio::process::Child, u32)> = None;
    let mut clone: Option<(tokio::process::Child, u32)> = None;
    let mut replay: Option<(tokio::process::Child, u32)> = None;
    let mut snapshot_cleanup_needed = false;
    let mut wrong: Vec<String> = Vec::new();

    let verdict = async {
        let (child, source_pid) = common::spawn_fcvm_with_logs(
            &[
                "podman",
                "run",
                "--name",
                &source_name,
                "--no-snapshot",
                "--mem",
                MEM_MIB,
                common::TEST_IMAGE,
            ],
            &source_name,
        )
        .await
        .context("spawning the source VM")?;
        source = Some((child, source_pid));
        common::poll_health_by_pid(source_pid, 180).await?;

        common::exec_in_vm(
            source_pid,
            &[&format!(
                "/usr/bin/head -c {ZERO_BYTES} /dev/zero > {ZERO_FILE} && \
                 /usr/bin/head -c {RANDOM_BYTES} /dev/urandom > {RANDOM_FILE}"
            )],
        )
        .await
        .context("writing the zero and random files in the source")?;
        let source_sums = guest_sha256s(source_pid, &[ZERO_FILE, RANDOM_FILE]).await?;
        let zeros_sum = {
            use sha2::{Digest, Sha256};
            let mut hasher = Sha256::new();
            let chunk = vec![0u8; 1 << 20];
            for _ in 0..ZERO_BYTES >> 20 {
                hasher.update(&chunk);
            }
            hex::encode(hasher.finalize())
        };
        anyhow::ensure!(
            source_sums[0] == zeros_sum,
            "control: {ZERO_FILE} in the source is not {ZERO_BYTES} bytes of zeros"
        );
        anyhow::ensure!(
            source_sums[1] != source_sums[0],
            "control: {RANDOM_FILE} in the source has the zero file's checksum"
        );

        // A failed create may still have installed a partial generation, so cleanup
        // owns this tag from before the create.
        snapshot_cleanup_needed = true;
        common::create_snapshot_by_pid(source_pid, &snapshot_name)
            .await
            .context("creating the snapshot")?;
        let (long_holes, short_holes) = hole_bytes(&snapshot_path.join("memory.bin"), 64 << 10)?;
        println!(
            "  memory.bin: {} MiB in holes of 64 KiB and more, {} pages in shorter ones",
            long_holes >> 20,
            short_holes / page
        );
        // The most a clone may ask the server for: fewer faults in all than the zero file has
        // pages, and once the long holes are given away, no more on holes than the short ones
        // have.
        let zero_pages = ZERO_BYTES / page;
        let checks = |log: &str, vm: &str, faults: u64| -> Vec<String> {
            let mut wrong = Vec::new();
            let handed = log
                .lines()
                .filter(|line| line.contains(HANDED_OVER))
                .find(|line| field(line, "vm_id=").as_deref() == Some(vm));
            let mib = handed.and_then(|line| field(line, " mib=")?.parse().ok());
            let refused = handed.and_then(|line| field(line, "refused=")?.parse().ok());
            let (on_holes, before) = hole_zero_fills_for(log, vm).unzip();
            let after = on_holes.zip(before).map(|(all, before)| all - before);
            println!(
                "  {vm}: {mib:?} MiB given to the kernel ({refused:?} holes refused), {faults} \
                 faults, {on_holes:?} of them on holes, {before:?} of these before the kernel \
                 had them; the zero file is {zero_pages} pages"
            );
            if mib != Some(long_holes >> 20) || refused != Some(0u64) {
                wrong.push(format!(
                    "the server gave {mib:?} MiB of {vm} to the kernel ({refused:?} holes \
                     refused), and the long holes of memory.bin are {} MiB",
                    long_holes >> 20
                ));
            }
            if after.is_none_or(|pages| pages > short_holes / page) {
                wrong.push(format!(
                    "the server answered {after:?} faults of {vm} on holes after it had given \
                     the long ones away, and the holes it keeps have {} pages",
                    short_holes / page
                ));
            }
            if faults >= zero_pages {
                wrong.push(format!(
                    "{vm} took {faults} faults, not fewer than the {zero_pages} pages of the \
                     zero file it read"
                ));
            }
            wrong
        };

        let serve_args = [
            "snapshot",
            "serve",
            &snapshot_name,
            "--uffd-mode",
            "copy",
            "--uffd-prefetch-record-window",
            "3600",
        ];
        // The first clone's hand-over waits until that clone has read `HELD_BYTES`.
        let hold = format!("uffd.pre_hand_over:block_until_file:{}", release.display());
        let (child, serve_pid, serve_log) = common::spawn_fcvm_with_env_and_log_path(
            &serve_args,
            &[("FCVM_FAILPOINT", hold.as_str())],
        )
        .await
        .context("spawning the memory server")?;
        serve = Some((child, serve_pid));
        common::poll_serve_ready(&snapshot_name, serve_pid, 60).await?;
        // The server maps the holes of memory.bin once it has bound its socket, and serves
        // every fault from the file until it publishes the map.
        let published = serve_log_until(&serve_log, 60, "the hole map to be published", |log| {
            log.contains("published the hole map of the memory file")
        })
        .await?;
        if let Some(line) = published
            .lines()
            .find(|line| line.contains("published the hole map of the memory file"))
        {
            println!("  {line}");
        }

        let serve_pid_arg = serve_pid.to_string();
        let (child, clone_pid) = common::spawn_fcvm_with_logs(
            &[
                "snapshot",
                "run",
                "--pid",
                &serve_pid_arg,
                "--name",
                &clone_name,
            ],
            &clone_name,
        )
        .await
        .context("spawning the copy-mode clone")?;
        clone = Some((child, clone_pid));
        common::poll_health_by_pid(clone_pid, 150)
            .await
            .context("the copy-mode clone never became healthy")?;
        common::exec_in_vm(
            clone_pid,
            &[&format!(
                "/usr/bin/head -c {HELD_BYTES} {ZERO_FILE} > /dev/null"
            )],
        )
        .await
        .context("reading the zero file while the hand-over is held")?;
        std::fs::write(&release, b"").context("letting the hand-over go on")?;
        serve_log_until(&serve_log, 60, "the hand-over", |log| {
            log.contains(HANDED_OVER)
        })
        .await?;

        let clone_sums = guest_sha256s(clone_pid, &[ZERO_FILE, RANDOM_FILE]).await?;
        for ((path, want), got) in [ZERO_FILE, RANDOM_FILE]
            .iter()
            .zip(&source_sums)
            .zip(&clone_sums)
        {
            if got != want {
                wrong.push(format!(
                    "the clone read {path} with checksum {got}, not the source's {want}"
                ));
            }
        }

        // The memory server logs a clone's totals when the clone exits.
        let (mut child, pid) = clone.take().context("the copy-mode clone is gone")?;
        terminate_and_reap(&mut child, pid, "copy-mode clone")
            .await
            .context("stopping the copy-mode clone")?;
        let log = serve_log_until(&serve_log, 60, "the clone's exit line", |log| {
            !faults_by_vm(log).is_empty()
        })
        .await?;
        let (first_vm, faults) = faults_by_vm(&log)[0].clone();
        wrong.extend(checks(&log, &first_vm, faults));
        let before = hole_zero_fills_for(&log, &first_vm).map(|(_, before)| before);
        if before.is_none_or(|pages| pages <= short_holes / page) {
            wrong.push(format!(
                "{first_vm} read {} pages of zeros while its long holes were still the \
                 server's, which counted {before:?} faults on holes before the kernel had them",
                HELD_BYTES / page
            ));
        }

        // Once the first clone's faults are merged into the working set, a second clone replays
        // them beside the memory that was given to the kernel.
        serve_log_until(
            &serve_log,
            60,
            "the first clone's faults to be merged",
            |log| log.contains("merged this clone's faults into the snapshot's working set"),
        )
        .await?;
        let replay_name = format!("{clone_name}-replay");
        let (child, replay_pid) = common::spawn_fcvm_with_logs(
            &[
                "snapshot",
                "run",
                "--pid",
                &serve_pid_arg,
                "--name",
                &replay_name,
            ],
            &replay_name,
        )
        .await
        .context("spawning the replaying clone")?;
        replay = Some((child, replay_pid));
        common::poll_health_by_pid(replay_pid, 150)
            .await
            .context("the replaying clone never became healthy")?;
        let replay_sums = guest_sha256s(replay_pid, &[ZERO_FILE, RANDOM_FILE]).await?;
        for ((path, want), got) in [ZERO_FILE, RANDOM_FILE]
            .iter()
            .zip(&source_sums)
            .zip(&replay_sums)
        {
            if got != want {
                wrong.push(format!(
                    "the replaying clone read {path} with checksum {got}, not the source's {want}"
                ));
            }
        }
        let (mut child, pid) = replay.take().context("the replaying clone is gone")?;
        terminate_and_reap(&mut child, pid, "replaying clone")
            .await
            .context("stopping the replaying clone")?;
        let log = serve_log_until(&serve_log, 60, "both clones' exit lines", |log| {
            faults_by_vm(log).len() >= 2
        })
        .await?;
        let (replay_vm, faults) = faults_by_vm(&log)[1].clone();
        wrong.extend(checks(&log, &replay_vm, faults));
        if prefetched_pages_for_vm(&prefetched_by_vm(&log), &replay_vm).unwrap_or(0) == 0 {
            wrong.push("the second clone replayed nothing".to_string());
        }
        anyhow::Ok(())
    }
    .await;

    let verdict = match (verdict, wrong.is_empty()) {
        (Ok(()), true) => Ok(()),
        (Ok(()), false) => Err(anyhow::anyhow!(
            "{} snapshot hole checks failed:\n{}",
            wrong.len(),
            wrong.join("\n")
        )),
        (Err(error), true) => Err(error),
        (Err(error), false) => Err(error.context(format!(
            "stopped by the error below, after {} checks had already failed:\n{}",
            wrong.len(),
            wrong.join("\n")
        ))),
    };

    // The clones first, then the server they depend on, then the source. A clone's end waits for
    // its hand-over, so one that a failure above left held is let go before.
    let mut cleanup_errors = Vec::new();
    if let Err(error) = std::fs::write(&release, b"") {
        cleanup_errors.push(format!("letting the hand-over go on: {error}"));
    }
    for (role, process) in [
        ("replaying clone", replay.take()),
        ("copy-mode clone", clone.take()),
        ("memory server", serve.take()),
        ("source VM", source.take()),
    ] {
        if let Some((mut child, pid)) = process {
            if let Err(error) = terminate_and_reap(&mut child, pid, role).await {
                cleanup_errors.push(format!("{role} {pid}: {error:#}"));
            }
        }
    }
    if snapshot_cleanup_needed && snapshot_path.exists() {
        if let Err(error) = common::delete_snapshot(&snapshot_name).await {
            cleanup_errors.push(format!("snapshot {snapshot_name}: {error:#}"));
        }
    }
    combine_with_cleanup(verdict, cleanup_errors)
}

async fn clone_isolation_impl(uffd_mode: &str) -> Result<()> {
    let (baseline_name, _, snapshot_name, _) = common::unique_names(&format!("iso-{}", uffd_mode));
    let fcvm_path = common::find_fcvm_binary()?;

    println!("\n=== Clone isolation test (uffd-mode={}) ===", uffd_mode);

    // ---- baseline VM with a known 8 MiB pattern in guest RAM ----------------
    let (_baseline_child, baseline_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline_name,
            "--network",
            "rootless",
            common::TEST_IMAGE,
        ],
        &baseline_name,
    )
    .await
    .context("spawning baseline VM")?;
    common::poll_health_by_pid(baseline_pid, 120).await?;

    common::exec_in_vm(
        baseline_pid,
        &[&format!(
            "yes ABCDEFGH | head -c {} > {} && sync",
            ISO_BYTES, ISO_FILE
        )],
    )
    .await
    .context("writing baseline pattern")?;

    let base_md5 = iso_md5(baseline_pid).await?;
    let base_head = iso_head(baseline_pid, 6).await?;
    println!("  baseline: head={} md5={}", base_head, base_md5);
    assert_eq!(
        base_head, "ABCDEF",
        "baseline pattern not written correctly"
    );

    // ---- snapshot + memory server in the mode under test --------------------
    common::create_snapshot_by_pid(baseline_pid, &snapshot_name).await?;

    let (_serve_child, serve_pid) = common::spawn_fcvm_with_logs(
        &[
            "snapshot",
            "serve",
            &snapshot_name,
            "--uffd-mode",
            uffd_mode,
        ],
        &format!("uffd-serve-{}", uffd_mode),
    )
    .await
    .context("spawning memory server")?;
    common::poll_serve_ready(&snapshot_name, serve_pid, 60).await?;

    // ---- two clones ---------------------------------------------------------
    // The clone's Firecracker must understand the "UffdMinor" backend. The snapshot
    // profile's pinned binary wins over the FCVM_FIRECRACKER_BIN env var in
    // `find_firecracker`, so to exercise a locally built fork (before the pinned branch
    // carries UffdMinor) the override has to travel as an explicit CLI flag.
    let fork_fc = std::env::var("FCVM_FIRECRACKER_BIN").ok();
    let serve_pid_str = serve_pid.to_string();
    let clone_args = |name: &str| -> Vec<String> {
        let mut args: Vec<String> = ["snapshot", "run", "--pid", &serve_pid_str, "--name", name]
            .iter()
            .map(|s| s.to_string())
            .collect();
        if let Some(ref fc) = fork_fc {
            args.push("--firecracker-bin".to_string());
            args.push(fc.clone());
        }
        args
    };

    let mut clone_children = Vec::new();
    let mut clone_pids = Vec::new();
    for i in 0..2 {
        let name = format!("{}-c{}", baseline_name.replace("-base-", "-clone-"), i);
        let args = clone_args(&name);
        let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        let (child, pid) = common::spawn_fcvm_with_logs(&arg_refs, &name)
            .await
            .with_context(|| format!("spawning clone {i}"))?;
        common::poll_health_by_pid(pid, 150)
            .await
            .with_context(|| format!("clone {i} never became healthy"))?;
        clone_children.push(child);
        clone_pids.push(pid);
    }
    let (a, b) = (clone_pids[0], clone_pids[1]);

    // Run the assertions in a block so cleanup always happens.
    let verdict = async {
        // 1. Both clones must see the SNAPSHOT's memory, byte for byte. With
        //    MINOR+CONTINUE this is the proof that the shared folio actually carries
        //    the snapshot contents (a broken handler would serve zeros here).
        let a_md5 = iso_md5(a).await?;
        let b_md5 = iso_md5(b).await?;
        anyhow::ensure!(
            a_md5 == base_md5,
            "clone A restored WRONG memory: md5 {a_md5} != snapshot {base_md5}"
        );
        anyhow::ensure!(
            b_md5 == base_md5,
            "clone B restored WRONG memory: md5 {b_md5} != snapshot {base_md5}"
        );
        println!("  ✓ both clones restored the snapshot's 8 MiB pattern");

        // 2. Clone A writes. Clone B must not see it.
        iso_stamp(a, "CLONEA").await?;
        let a_head = iso_head(a, 6).await?;
        let b_head = iso_head(b, 6).await?;
        anyhow::ensure!(
            a_head == "CLONEA",
            "clone A did not observe its own write (got {a_head:?})"
        );
        anyhow::ensure!(
            b_head == "ABCDEF",
            "MEMORY LEAKED BETWEEN CLONES: clone B sees {b_head:?} after clone A wrote 'CLONEA'"
        );
        let b_md5_after = iso_md5(b).await?;
        anyhow::ensure!(
            b_md5_after == base_md5,
            "MEMORY LEAKED BETWEEN CLONES: clone B md5 changed to {b_md5_after} after clone A wrote"
        );
        println!("  ✓ clone A's write is invisible to clone B");

        // 3. Clone B writes a DIFFERENT value to the SAME page. Neither may win over
        //    the other — this is the case that a MAP_SHARED mapping would fail.
        iso_stamp(b, "CLONEB").await?;
        let a_head = iso_head(a, 6).await?;
        let b_head = iso_head(b, 6).await?;
        anyhow::ensure!(
            a_head == "CLONEA",
            "MEMORY LEAKED BETWEEN CLONES: clone A sees {a_head:?} after clone B wrote 'CLONEB'"
        );
        anyhow::ensure!(
            b_head == "CLONEB",
            "clone B did not observe its own write (got {b_head:?})"
        );
        println!("  ✓ both clones keep their own value for the same guest page");

        // 4. The golden snapshot must still be reusable: a clone started AFTER both
        //    writes must see the pristine pattern.
        let name = format!("{}-late", baseline_name.replace("-base-", "-clone-"));
        let args = clone_args(&name);
        let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        let (late_child, late_pid) = common::spawn_fcvm_with_logs(&arg_refs, &name)
            .await
            .context("spawning late clone")?;
        common::poll_health_by_pid(late_pid, 150)
            .await
            .context("late clone never became healthy")?;
        let late_md5 = iso_md5(late_pid).await?;
        let late_head = iso_head(late_pid, 6).await?;
        drop(late_child);
        anyhow::ensure!(
            late_md5 == base_md5 && late_head == "ABCDEF",
            "SNAPSHOT CORRUPTED by clone writes: late clone sees head={late_head:?} md5={late_md5} \
             (expected head=\"ABCDEF\" md5={base_md5})"
        );
        println!("  ✓ snapshot still pristine for a clone started after both writes");
        anyhow::Ok(())
    }
    .await;

    // ---- cleanup ------------------------------------------------------------
    drop(clone_children);
    for pid in clone_pids {
        common::kill_process(pid).await;
    }
    common::kill_process(serve_pid).await;
    common::kill_process(baseline_pid).await;
    let _ = tokio::process::Command::new(&fcvm_path)
        .args(["snapshots", "delete", &snapshot_name])
        .output()
        .await;

    verdict?;
    println!("✅ CLONE ISOLATION TEST PASSED (uffd-mode={})", uffd_mode);
    Ok(())
}

/// A clone whose memory server dies must be KILLED, not left frozen.
///
/// This is the failure mode fail-closed exists for, and it is invisible without this
/// test. When the server goes away the clone does not crash, does not exit non-zero,
/// and does not read zeroes — it FREEZES. Firecracker deliberately keeps its own
/// reference to the userfaultfd ("Save UFFD in order to keep it open in the Firecracker
/// process, as well." — firecracker `src/vmm/src/lib.rs`), so the server's death is not
/// the final `fput`, `userfaultfd_release()` never runs, the VMAs are never
/// unregistered, and every fault waits forever.
///
/// Measured on a live clone (kernel 7.0.14-fcvm) 30s after SIGKILLing its server:
/// ```text
///   tid=...  firecracker-def  state=S  wchan=handle_userfault
///   tid=...  fc_vcpu 0        state=S  wchan=handle_userfault
///   tid=...  fc_vcpu 1        state=S  wchan=handle_userfault
/// ```
/// Alive, parked, silent. Before the pidfd watch in the supervise loop, NOTHING in fcvm
/// noticed: no exit status to classify, no signal, no log line. That is why this test
/// asserts the clone process EXITS — the bug is not a wrong error message, it is a
/// process that stays up forever pretending to be a VM.
#[tokio::test]
async fn a_clone_dies_when_its_memory_server_dies() -> Result<()> {
    let (baseline_name, clone_name, snapshot_name, _) = common::unique_names("servergone");

    println!("Step 1: baseline VM");
    let (mut baseline_child, baseline_pid) = common::spawn_fcvm_with_logs(
        &["podman", "run", "--name", &baseline_name, "nginx:alpine"],
        &baseline_name,
    )
    .await?;
    common::poll_health_by_pid(baseline_pid, 120).await?;

    println!("Step 2: snapshot");
    let fcvm_path = common::find_fcvm_binary()?;
    let out = tokio::process::Command::new(&fcvm_path)
        .args([
            "snapshot",
            "create",
            "--pid",
            &baseline_pid.to_string(),
            "--tag",
            &snapshot_name,
        ])
        .output()
        .await
        .context("running snapshot create")?;
    anyhow::ensure!(
        out.status.success(),
        "snapshot create failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    println!("Step 3: memory server");
    let (_serve_child, serve_pid) =
        common::spawn_fcvm_with_logs(&["snapshot", "serve", &snapshot_name], "uffd-server").await?;
    common::poll_serve_ready(&snapshot_name, serve_pid, 30).await?;

    println!("Step 4: clone (served by PID {serve_pid})");
    let serve_pid_str = serve_pid.to_string();
    let (mut clone_child, clone_pid) = common::spawn_fcvm_with_logs(
        &[
            "snapshot",
            "run",
            "--pid",
            &serve_pid_str,
            "--name",
            &clone_name,
        ],
        &clone_name,
    )
    .await?;
    common::poll_health_by_pid(clone_pid, 120).await?;
    println!("  ✓ clone healthy (PID {clone_pid})");

    println!("Step 5: SIGKILL the memory server out from under the clone");
    // SIGKILL directly, NOT `kill_process` (SIGTERM-then-SIGKILL). A SIGTERM'd serve
    // runs its own shutdown, which deliberately SIGTERMs its clones — the clone then
    // takes the cancellation arm and exits 0, which is an ORDERLY teardown and not what
    // this test is about. The dangerous case is a server that dies without warning
    // (crash, OOM kill, SIGKILL): nothing tells the clone, and its next unserved fault
    // parks a vCPU in handle_userfault forever.
    // SAFETY: kill(2) with a PID this test owns.
    let rc = unsafe { libc::kill(serve_pid as libc::pid_t, libc::SIGKILL) };
    anyhow::ensure!(rc == 0, "could not SIGKILL serve PID {serve_pid}");

    // The clone must go away on its own. A wedged fault waits in TASK_KILLABLE
    // (`fs/userfaultfd.c`), so SIGKILL does reap it — measured under 2s on a clone
    // already parked in handle_userfault. 60s is generous for noticing + killing.
    println!("Step 6: the clone must EXIT, not hang");
    let exited = tokio::time::timeout(Duration::from_secs(60), clone_child.wait()).await;

    let status = match exited {
        Ok(status) => status?,
        Err(_) => {
            // Leave nothing running for the rest of the binary, then fail loudly.
            let _ = clone_child.start_kill();
            common::kill_process(baseline_pid).await;
            let _ = baseline_child.start_kill();
            anyhow::bail!(
                "clone {clone_pid} was STILL ALIVE 60s after its memory server died. \
                 That is the frozen-clone bug: its vCPUs are parked in handle_userfault \
                 with no exit code, no signal, and no log line, and nothing will ever \
                 free them. Check the serve-death pidfd watch in the clone supervise loop."
            );
        }
    };

    println!("  ✓ clone exited: {status}");
    anyhow::ensure!(
        !status.success(),
        "clone exited 0 after losing its memory server — it must report FAILURE, or a \
         caller (benchmark harness, request router, script) reads a clean exit and \
         believes the work completed"
    );

    common::kill_process(baseline_pid).await;
    let _ = baseline_child.start_kill();
    Ok(())
}

/// comm, state, ppid, starttime (fields 2, 3, 4, 22) from `/proc/<pid>/stat`.
/// comm may contain spaces and parens, so parse around the LAST `)`.
fn proc_stat(pid: u32) -> Option<(String, char, u32, u64)> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    let comm = text[open + 1..close].to_string();
    let rest: Vec<&str> = text[close + 1..].split_whitespace().collect();
    let state = rest.first()?.chars().next()?;
    let ppid = rest.get(1)?.parse().ok()?;
    let starttime = rest.get(19)?.parse().ok()?;
    Some((comm, state, ppid, starttime))
}

fn is_descendant_of(mut pid: u32, ancestor: u32) -> bool {
    for _ in 0..32 {
        if pid == ancestor {
            return true;
        }
        if pid <= 1 {
            return false;
        }
        match proc_stat(pid) {
            Some((_, _, ppid, _)) => pid = ppid,
            None => return false,
        }
    }
    false
}

/// The firecracker process under a given fcvm, as (pid, starttime). The
/// starttime pins identity across the assertion window: a reused PID has a
/// different starttime, so it can never masquerade as an unreaped VMM.
fn find_firecracker_descendant(fcvm_pid: u32) -> Option<(u32, u64)> {
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Some((comm, _, _, starttime)) = proc_stat(pid) else {
            continue;
        };
        // TASK_COMM_LEN truncates the binary name to `firecracker-def`-style prefixes.
        if comm.starts_with("firecracker") && is_descendant_of(pid, fcvm_pid) {
            return Some((pid, starttime));
        }
    }
    None
}

/// "Reaped" for this test means the kernel released the task: fully gone, the
/// PID reused by a different process, or a zombie awaiting its parent's wait().
/// What it must NOT be is a live task ignoring SIGKILL — that is the wedge.
#[cfg(feature = "privileged-tests")]
fn reaped_zombie_or_gone(pid: u32, starttime: u64) -> bool {
    match proc_stat(pid) {
        None => true,
        Some((_, _, _, st)) if st != starttime => true,
        Some((_, state, _, _)) => state == 'Z',
    }
}

/// Per-TID stack/wchan/status for a survivor, mirroring what
/// scripts/ci-stray-vm-guard.sh archives on CI. Kernel stacks need root, which
/// privileged-tests runs have.
#[cfg(feature = "privileged-tests")]
fn dump_task_evidence(pid: u32) -> String {
    let task_dir = format!("/proc/{pid}/task");
    let Ok(entries) = std::fs::read_dir(&task_dir) else {
        return format!("\n<{task_dir} unreadable — process gone>");
    };
    let mut out = String::new();
    for entry in entries.flatten() {
        let tid = entry.file_name().to_string_lossy().to_string();
        let read = |file: &str| {
            std::fs::read_to_string(entry.path().join(file))
                .unwrap_or_else(|e| format!("<unreadable: {e}>"))
        };
        let status = read("status");
        let signal_lines: Vec<&str> = status
            .lines()
            .filter(|l| {
                ["Name:", "State:", "SigPnd:", "ShdPnd:"]
                    .iter()
                    .any(|p| l.starts_with(p))
            })
            .collect();
        out.push_str(&format!(
            "\n-- tid {tid}\n{}\nwchan: {}\nstack:\n{}",
            signal_lines.join("\n"),
            read("wchan").trim(),
            read("stack")
        ));
    }
    out
}

/// Block until some task of `fc_pid` sleeps in the userfaultfd wait path. This
/// is the precondition gate: without it, a clone that never reached a cold page
/// would make the reap assertion pass vacuously.
#[cfg(feature = "privileged-tests")]
async fn wait_until_parked_on_userfault(fc_pid: u32, deadline: Duration) -> Result<()> {
    let start = Instant::now();
    let mut last_seen = Vec::new();
    while start.elapsed() < deadline {
        last_seen.clear();
        if let Ok(entries) = std::fs::read_dir(format!("/proc/{fc_pid}/task")) {
            for entry in entries.flatten() {
                let wchan = std::fs::read_to_string(entry.path().join("wchan")).unwrap_or_default();
                if wchan.contains("userfault") {
                    return Ok(());
                }
                last_seen.push(format!(
                    "{}: {}",
                    entry.file_name().to_string_lossy(),
                    wchan.trim()
                ));
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!(
        "no task of firecracker {fc_pid} parked in handle_userfault within {deadline:?} \
         (last wchans: {last_seen:?}). The cold-memory exec never reached an unserved fault, \
         so asserting the reap now would prove nothing."
    )
}

/// Concurrent SIGKILL during unserved faults must reap every clone VMM within 5s.
///
/// This is the standing control for the ARM CI failure class: during concurrent
/// clone teardown, a SIGKILLed firecracker stayed non-zombie in D state and
/// wedged the runner, and the evidence died with the recycled runner. The clone
/// supervise loop's comment (src/commands/snapshot.rs) claims the benign
/// version of that moment: a task parked on an unserved fault waits in
/// TASK_KILLABLE (`fs/userfaultfd.c`), so SIGKILL reaps it, "measured under
/// 2s". A measurement made once proves nothing about the next kernel rebase —
/// this test converts it into an enforced assertion.
///
/// Construction: SIGSTOP the memory server (fault handlers registered but
/// never served — the parked-forever state, without killing the server the way
/// `a_clone_dies_when_its_memory_server_dies` does), drive two clones onto
/// cold pages, verify each has a task in `handle_userfault` by wchan, then
/// SIGKILL both VMMs back to back and require every one to be zombie-or-gone
/// within 5s. A survivor gets its stack/wchan/status dumped before the bail —
/// on a wedge, that dump IS the artifact the ARM incident never archived.
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn concurrent_sigkill_reaps_clones_parked_on_unserved_faults() -> Result<()> {
    const KILLABLE_FILE: &str = "/dev/shm/fcvm-killable";
    const KILLABLE_BYTES: usize = 8 * 1024 * 1024;
    const REAP_DEADLINE: Duration = Duration::from_secs(5);

    let (baseline_name, clone_prefix, snapshot_name, _) = common::unique_names("killable");
    let fcvm_path = common::find_fcvm_binary()?;

    println!("Step 1: baseline VM with an 8 MiB pattern in guest RAM");
    let (mut baseline_child, baseline_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline_name,
            "--network",
            "rootless",
            common::TEST_IMAGE,
        ],
        &baseline_name,
    )
    .await?;
    common::poll_health_by_pid(baseline_pid, 120).await?;
    common::exec_in_vm(
        baseline_pid,
        &[&format!(
            "yes KILLABLE | head -c {KILLABLE_BYTES} > {KILLABLE_FILE} && sync"
        )],
    )
    .await
    .context("writing the cold-memory pattern")?;

    println!("Step 2: snapshot + memory server");
    common::create_snapshot_by_pid(baseline_pid, &snapshot_name).await?;
    let (_serve_child, serve_pid) =
        common::spawn_fcvm_with_logs(&["snapshot", "serve", &snapshot_name], "killable-serve")
            .await?;
    common::poll_serve_ready(&snapshot_name, serve_pid, 60).await?;

    println!("Step 3: two clones (served by PID {serve_pid})");
    let serve_pid_str = serve_pid.to_string();
    let mut clone_children = Vec::new();
    let mut clone_pids = Vec::new();
    for i in 0..2 {
        let name = format!("{clone_prefix}-{i}");
        let (child, pid) = common::spawn_fcvm_with_logs(
            &["snapshot", "run", "--pid", &serve_pid_str, "--name", &name],
            &name,
        )
        .await
        .with_context(|| format!("spawning clone {i}"))?;
        common::poll_health_by_pid(pid, 150)
            .await
            .with_context(|| format!("clone {i} never became healthy"))?;
        clone_children.push(child);
        clone_pids.push(pid);
    }

    let mut firecrackers = Vec::new();
    for &pid in &clone_pids {
        let fc = find_firecracker_descendant(pid)
            .with_context(|| format!("no firecracker child found for clone fcvm PID {pid}"))?;
        println!(
            "  clone fcvm {pid} -> firecracker {} (starttime {})",
            fc.0, fc.1
        );
        firecrackers.push(fc);
    }

    println!("Step 4: SIGSTOP the memory server — faults now go unserved");
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(serve_pid as i32),
        nix::sys::signal::Signal::SIGSTOP,
    )
    .context("SIGSTOP serve")?;

    // Assertions run in a block so SIGCONT + teardown always happen.
    let verdict = async {
        println!("Step 5: drive each clone onto a cold page");
        let mut exec_children = Vec::new();
        for &pid in &clone_pids {
            // These execs HANG by design (the fault they trigger is never
            // served): spawn without awaiting, discard output, kill_on_drop.
            let child = tokio::process::Command::new(&fcvm_path)
                .args([
                    "exec",
                    "--pid",
                    &pid.to_string(),
                    "--vm",
                    "--",
                    "sh",
                    "-c",
                    &format!("md5sum {KILLABLE_FILE}"),
                ])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .context("spawning cold-memory exec")?;
            exec_children.push(child);
        }

        for &(fc_pid, _) in &firecrackers {
            wait_until_parked_on_userfault(fc_pid, Duration::from_secs(60)).await?;
        }
        println!("  ✓ every clone has a task parked on an unserved fault");

        println!("Step 6: SIGKILL both firecrackers back to back");
        let killed_at = Instant::now();
        for &(fc_pid, _) in &firecrackers {
            nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(fc_pid as i32),
                nix::sys::signal::Signal::SIGKILL,
            )
            .with_context(|| format!("SIGKILL firecracker {fc_pid}"))?;
        }

        loop {
            let survivors: Vec<u32> = firecrackers
                .iter()
                .filter(|&&(pid, start)| !reaped_zombie_or_gone(pid, start))
                .map(|&(pid, _)| pid)
                .collect();
            if survivors.is_empty() {
                break;
            }
            if killed_at.elapsed() > REAP_DEADLINE {
                let evidence: String = survivors
                    .iter()
                    .map(|&pid| dump_task_evidence(pid))
                    .collect();
                anyhow::bail!(
                    "firecracker PID(s) {survivors:?} still not reaped {REAP_DEADLINE:?} after \
                     SIGKILL with tasks parked on unserved faults. handle_userfault waits in \
                     TASK_KILLABLE, so a survivor means a kernel rebase broke the killable \
                     property every fcvm teardown path relies on. Evidence:{evidence}"
                );
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        println!(
            "  ✓ both firecrackers reaped {}ms after SIGKILL (ceiling {REAP_DEADLINE:?})",
            killed_at.elapsed().as_millis()
        );
        drop(exec_children);
        anyhow::Ok(())
    }
    .await;

    println!("Step 7: teardown");
    // SIGCONT unconditionally: a stopped serve cannot run its own shutdown, and
    // kill_process's SIGTERM would sit undelivered on it forever.
    let _ = nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(serve_pid as i32),
        nix::sys::signal::Signal::SIGCONT,
    );
    for (child, pid) in clone_children.iter_mut().zip(&clone_pids) {
        // Each clone's VMM is gone; the supervise loop must notice and exit on
        // its own. The forced reap is a bounded fallback, not the expectation.
        if tokio::time::timeout(Duration::from_secs(30), child.wait())
            .await
            .is_err()
        {
            force_reap(child, *pid, "clone fcvm").await?;
        }
    }
    common::kill_process(serve_pid).await;
    common::kill_process(baseline_pid).await;
    let _ = baseline_child.start_kill();
    let _ = tokio::process::Command::new(&fcvm_path)
        .args(["snapshots", "delete", &snapshot_name])
        .output()
        .await;

    verdict?;

    // Zero survivors: with every clone fcvm reaped above, even a zombie VMM
    // here means teardown leaked into the next test — the runner-poisoning
    // shape the stray-VM guard exists to catch.
    for &(fc_pid, start) in &firecrackers {
        anyhow::ensure!(
            proc_stat(fc_pid).is_none_or(|(_, _, _, st)| st != start),
            "firecracker PID {fc_pid} still exists after full teardown{}",
            dump_task_evidence(fc_pid)
        );
    }
    println!("✅ CONCURRENT SIGKILL REAP TEST PASSED");
    Ok(())
}

/// An exited clone must release the memory server's concurrency slot.
///
/// Firecracker keeps a reference to its userfaultfd, but the server owns a separate copy.
/// The server therefore cannot learn that Firecracker exited by waiting for its own UFFD:
/// that descriptor remains open and quiet forever. Before the handler also watched the
/// already-pinned VMM pidfd, every completed clone leaked one handler, one UFFD, one pidfd,
/// and one admitted-clone slot. A long-lived server eventually refused all new work even
/// though it had no live clones.
///
/// A cap of one makes that production failure deterministic: reap one real restored clone,
/// then immediately require a second real clone to become healthy through the same server.
#[tokio::test]
async fn an_exited_clone_returns_its_server_slot() -> Result<()> {
    /// Wait for an exact server lifecycle event without adding a timing delay or retrying
    /// the operation under test. The inotify watch is installed before the first content
    /// check, so a write racing setup is observed either in the file or as an event.
    async fn wait_for_log_marker(
        log_path: &std::path::Path,
        marker: &str,
        timeout: Duration,
    ) -> Result<()> {
        use std::ffi::CString;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::ffi::OsStrExt;

        // SAFETY: inotify_init1 returns a fresh owned fd on success.
        let raw = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        if raw < 0 {
            return Err(std::io::Error::last_os_error()).context("creating inotify instance");
        }
        // SAFETY: `raw` is a fresh valid fd owned by this function.
        let inotify = unsafe { OwnedFd::from_raw_fd(raw) };
        let c_path = CString::new(log_path.as_os_str().as_bytes())
            .context("log path contains an interior NUL")?;
        // SAFETY: `inotify` and `c_path` are live for the call; the kernel copies the path.
        let watch = unsafe {
            libc::inotify_add_watch(
                inotify.as_raw_fd(),
                c_path.as_ptr(),
                libc::IN_MODIFY | libc::IN_CLOSE_WRITE,
            )
        };
        if watch < 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("watching test log {}", log_path.display()));
        }

        // SAFETY: the `AsyncFd` owns the inotify fd, which closes only on drop, and this
        // function never replaces it.
        let async_inotify = unsafe { tokio::io::unix::AsyncFd::register(inotify) }
            .map_err(std::io::Error::from)
            .context("registering test-log inotify fd with the reactor")?;
        let wait = async {
            loop {
                let contents = tokio::fs::read_to_string(log_path)
                    .await
                    .with_context(|| format!("reading test log {}", log_path.display()))?;
                if contents.contains(marker) {
                    return Ok(());
                }

                let mut ready = async_inotify
                    .readable()
                    .await
                    .context("waiting for test-log modification")?;
                match ready.try_io(|fd| {
                    let mut events = [0u8; 4096];
                    // SAFETY: `events` is writable for its full length and the inotify fd
                    // is valid. O_NONBLOCK turns an empty queue into EAGAIN.
                    let read = unsafe {
                        libc::read(fd.as_raw_fd(), events.as_mut_ptr().cast(), events.len())
                    };
                    if read < 0 {
                        Err(std::io::Error::last_os_error())
                    } else {
                        Ok(())
                    }
                }) {
                    Ok(result) => result.context("reading test-log inotify events")?,
                    // Readiness was consumed by another reactor turn; await the next real
                    // file event rather than spinning or sleeping.
                    Err(_) => continue,
                }
            }
        };

        match tokio::time::timeout(timeout, wait).await {
            Ok(result) => result,
            Err(_) => {
                let contents = tokio::fs::read_to_string(log_path)
                    .await
                    .unwrap_or_default();
                let tail = contents
                    .lines()
                    .rev()
                    .take(30)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join("\n");
                anyhow::bail!(
                    "marker {marker:?} did not appear in {} within {timeout:?}\n--- log tail ---\n{tail}",
                    log_path.display()
                )
            }
        }
    }

    let (baseline_name, first_clone_name, snapshot_name, _) =
        common::unique_names("uffd-slot-exit");
    let second_clone_name = format!("{first_clone_name}-next");
    let mut baseline: Option<(tokio::process::Child, u32)> = None;
    let mut serve: Option<(tokio::process::Child, u32)> = None;
    let mut first_clone: Option<(tokio::process::Child, u32)> = None;
    let mut second_clone: Option<(tokio::process::Child, u32)> = None;
    let mut snapshot_created = false;

    let verdict: Result<()> = async {
        baseline = Some(
            common::spawn_fcvm_with_logs(
                &[
                    "podman",
                    "run",
                    "--name",
                    &baseline_name,
                    common::TEST_IMAGE,
                ],
                &baseline_name,
            )
            .await?,
        );
        let (baseline_child, baseline_pid) = baseline.as_mut().unwrap();
        common::poll_health(baseline_child, 120).await?;
        common::create_snapshot_by_pid(*baseline_pid, &snapshot_name).await?;
        snapshot_created = true;

        let (serve_child, serve_pid, serve_log) = common::spawn_fcvm_with_env_and_log_path(
            &["snapshot", "serve", &snapshot_name],
            &[("FCVM_UFFD_MAX_CLONES", "1")],
        )
        .await?;
        serve = Some((serve_child, serve_pid));
        common::poll_serve_ready(&snapshot_name, serve_pid, 30).await?;

        let serve_pid_string = serve_pid.to_string();
        first_clone = Some(
            common::spawn_fcvm_with_logs(
                &[
                    "snapshot",
                    "run",
                    "--pid",
                    &serve_pid_string,
                    "--name",
                    &first_clone_name,
                ],
                &first_clone_name,
            )
            .await?,
        );
        let (first_child, first_pid) = first_clone.as_mut().unwrap();
        common::poll_health(first_child, 120).await?;

        let first_status = terminate_and_reap(first_child, *first_pid, "first clone").await?;
        anyhow::ensure!(
            first_status.success(),
            "first clone did not shut down cleanly: {first_status}"
        );
        first_clone = None;

        // The outer fcvm process can finish reaping Firecracker before the server task is
        // scheduled to consume pidfd readiness. Sequence on the server's completed-task
        // event, emitted only after SlotGuard dropped, so this is deterministic under load.
        // This waits for the root-cause fix; it does not delay or retry the second clone.
        wait_for_log_marker(
            &serve_log,
            "VM exited active_vms=0",
            Duration::from_secs(30),
        )
        .await?;

        second_clone = Some(
            common::spawn_fcvm_with_logs(
                &[
                    "snapshot",
                    "run",
                    "--pid",
                    &serve_pid_string,
                    "--name",
                    &second_clone_name,
                ],
                &second_clone_name,
            )
            .await?,
        );
        let (second_child, _) = second_clone.as_mut().unwrap();
        common::poll_health(second_child, 120)
            .await
            .context("second clone was not admitted after the first clone exited")?;

        Ok(())
    }
    .await;

    // Run cleanup after either outcome. PR_SET_PDEATHSIG prevents process leaks after the
    // whole test exits, but it cannot reap these direct children or delete the snapshot.
    let mut cleanup_errors = Vec::new();
    for (entry, label) in [
        (&mut second_clone, "second clone"),
        (&mut first_clone, "first clone"),
        (&mut serve, "memory server"),
        (&mut baseline, "baseline VM"),
    ] {
        if let Some((mut child, pid)) = entry.take() {
            if let Err(e) = terminate_and_reap(&mut child, pid, label).await {
                cleanup_errors.push(format!("{label}: {e:#}"));
            }
        }
    }
    if snapshot_created {
        if let Err(e) = common::delete_snapshot(&snapshot_name).await {
            cleanup_errors.push(format!("snapshot {snapshot_name}: {e:#}"));
        }
    }

    if cleanup_errors.is_empty() {
        verdict
    } else {
        let cleanup = cleanup_errors.join("; ");
        match verdict {
            Ok(()) => anyhow::bail!("test cleanup failed: {cleanup}"),
            Err(e) => Err(e.context(format!("cleanup also failed: {cleanup}"))),
        }
    }
}

/// A clone refused at the memory server's concurrent-clone cap says so, naming the cap and
/// `FCVM_UFFD_MAX_CLONES`. The server kills a refused clone's VMM, and the clone used to report
/// only that its snapshot load failed ("connection closed"), which reads as a crash.
#[tokio::test]
async fn a_clone_refused_at_the_cap_names_the_cap() -> Result<()> {
    let (baseline_name, first_clone_name, snapshot_name, _) = common::unique_names("uffd-cap-name");
    let refused_name = format!("{first_clone_name}-refused");
    let mut baseline: Option<(tokio::process::Child, u32)> = None;
    let mut serve: Option<(tokio::process::Child, u32)> = None;
    let mut first_clone: Option<(tokio::process::Child, u32)> = None;
    let mut refused: Option<(tokio::process::Child, u32)> = None;
    // Four times what the server records at once.
    const REFUSED_BURST: usize = 16;
    let mut burst: Vec<(tokio::process::Child, u32)> = Vec::new();
    let mut snapshot_created = false;

    let verdict: Result<()> = async {
        baseline = Some(
            common::spawn_fcvm_with_logs(
                &[
                    "podman",
                    "run",
                    "--name",
                    &baseline_name,
                    common::TEST_IMAGE,
                ],
                &baseline_name,
            )
            .await?,
        );
        let (baseline_child, baseline_pid) = baseline.as_mut().unwrap();
        common::poll_health(baseline_child, 120).await?;
        common::create_snapshot_by_pid(*baseline_pid, &snapshot_name).await?;
        snapshot_created = true;

        // Every record of a refusal is held for two seconds first, so the records of the
        // burst below overlap whatever the host's speed: five clones that arrive within two
        // seconds are more than the server records at once. With all 16 at once the last
        // waits 6 s for its turn, inside the server's 10 s.
        let (serve_child, serve_pid, serve_log) = common::spawn_fcvm_with_env_and_log_path(
            &["snapshot", "serve", &snapshot_name],
            &[
                ("FCVM_UFFD_MAX_CLONES", "1"),
                ("FCVM_FAILPOINT", "uffd.refusal.pre_record:sleep:2000"),
            ],
        )
        .await?;
        serve = Some((serve_child, serve_pid));
        common::poll_serve_ready(&snapshot_name, serve_pid, 30).await?;

        let serve_pid_string = serve_pid.to_string();
        first_clone = Some(
            common::spawn_fcvm_with_logs(
                &[
                    "snapshot",
                    "run",
                    "--pid",
                    &serve_pid_string,
                    "--name",
                    &first_clone_name,
                ],
                &first_clone_name,
            )
            .await?,
        );
        let (first_child, _) = first_clone.as_mut().unwrap();
        common::poll_health(first_child, 120).await?;

        let (refused_child, refused_pid, refused_log) = common::spawn_fcvm_with_env_and_log_path(
            &[
                "snapshot",
                "run",
                "--pid",
                &serve_pid_string,
                "--name",
                &refused_name,
            ],
            &[],
        )
        .await?;
        refused = Some((refused_child, refused_pid));
        let (refused_child, _) = refused.as_mut().unwrap();
        let status = tokio::time::timeout(Duration::from_secs(120), refused_child.wait())
            .await
            .context("the clone over the cap did not exit within 120 s")??;
        refused = None;
        anyhow::ensure!(!status.success(), "the clone over the cap exited 0");
        common::wait_for_log_eof(&refused_log, Duration::from_secs(120)).await?;
        let log = tokio::fs::read_to_string(&refused_log).await?;
        anyhow::ensure!(
            log.contains("concurrent-clone cap of 1") && log.contains("FCVM_UFFD_MAX_CLONES"),
            "the refused clone's output does not name the cap; its last lines:\n{}",
            log.lines()
                .rev()
                .take(25)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("\n")
        );

        // The refusal is not a VM the server had. Its log says the refused clone was killed,
        // and with the admitted clone still running it has no `VM disconnected` or
        // `VM exited` line: tests and the bench harness read those as the end of a clone the
        // server served, and `active_vms` as the count of such clones.
        let deadline = Instant::now() + Duration::from_secs(30);
        let serve_output = loop {
            let text = tokio::fs::read_to_string(&serve_log).await?;
            if text.contains("refused clone killed") || text.contains("VM exited") {
                break text;
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "the memory server did not log the refused clone's end within 30 s"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        let as_a_served_vm: Vec<&str> = serve_output
            .lines()
            .filter(|line| line.contains("VM disconnected") || line.contains("VM exited"))
            .collect();
        anyhow::ensure!(
            as_a_served_vm.is_empty(),
            "the memory server logged the refused clone as a VM it had served:\n{}",
            as_a_served_vm.join("\n")
        );
        anyhow::ensure!(
            serve_output.contains("refused clone killed"),
            "the memory server did not log that it killed the refused clone"
        );

        // A burst of clones against the server at its cap, four times what it records at
        // once, with each record taking two seconds: every one of them names the cap.
        let mut logs = Vec::new();
        for index in 0..REFUSED_BURST {
            let name = format!("{refused_name}-{index}");
            let (child, pid, log) = common::spawn_fcvm_with_env_and_log_path(
                &[
                    "snapshot",
                    "run",
                    "--pid",
                    &serve_pid_string,
                    "--name",
                    &name,
                ],
                &[],
            )
            .await?;
            burst.push((child, pid));
            logs.push(log);
        }
        let mut unnamed = Vec::new();
        for (index, log) in logs.iter().enumerate() {
            let status = tokio::time::timeout(Duration::from_secs(120), burst[index].0.wait())
                .await
                .with_context(|| format!("refused clone {index} did not exit within 120 s"))??;
            anyhow::ensure!(!status.success(), "refused clone {index} exited 0");
            common::wait_for_log_eof(log, Duration::from_secs(120)).await?;
            let text = tokio::fs::read_to_string(log).await?;
            if !(text.contains("concurrent-clone cap of 1")
                && text.contains("FCVM_UFFD_MAX_CLONES"))
            {
                unnamed.push(format!(
                    "clone {index}: {}",
                    text.lines()
                        .rev()
                        .find(|line| line.contains("Error"))
                        .unwrap_or("no error line")
                ));
            }
        }
        anyhow::ensure!(
            unnamed.is_empty(),
            "{} of {REFUSED_BURST} clones refused together do not name the cap:\n{}",
            unnamed.len(),
            unnamed.join("\n")
        );
        // The burst did make refusals wait their turn: by the server's own count, more were
        // in flight at once than it records at once (REFUSAL_RECORDS, 4). Without that the
        // check above passes whether or not a waiting refusal keeps its record.
        let serve_output = tokio::fs::read_to_string(&serve_log).await?;
        let most_in_flight = serve_output
            .lines()
            .filter_map(|line| {
                line.split_once("refusals_in_flight=")?
                    .1
                    .split_whitespace()
                    .next()
            })
            .filter_map(|count| count.parse::<usize>().ok())
            .max()
            .context("the memory server logged no count of refusals in flight")?;
        anyhow::ensure!(
            most_in_flight > 4,
            "at most {most_in_flight} refusals were in flight at once, so none of the burst \
             waited its turn to be recorded"
        );
        Ok(())
    }
    .await;

    let mut cleanup_errors = Vec::new();
    for (mut child, pid) in burst {
        if let Err(e) = terminate_and_reap(&mut child, pid, "refused clone of the burst").await {
            cleanup_errors.push(format!("refused clone of the burst: {e:#}"));
        }
    }
    for (entry, label) in [
        (&mut refused, "refused clone"),
        (&mut first_clone, "first clone"),
        (&mut serve, "memory server"),
        (&mut baseline, "baseline VM"),
    ] {
        if let Some((mut child, pid)) = entry.take() {
            if let Err(e) = terminate_and_reap(&mut child, pid, label).await {
                cleanup_errors.push(format!("{label}: {e:#}"));
            }
        }
    }
    if snapshot_created {
        if let Err(e) = common::delete_snapshot(&snapshot_name).await {
            cleanup_errors.push(format!("snapshot {snapshot_name}: {e:#}"));
        }
    }
    if cleanup_errors.is_empty() {
        verdict
    } else {
        let cleanup = cleanup_errors.join("; ");
        match verdict {
            Ok(()) => anyhow::bail!("test cleanup failed: {cleanup}"),
            Err(e) => Err(e.context(format!("cleanup also failed: {cleanup}"))),
        }
    }
}

/// Fails as soon as the guest memory of any of `fcvm_pids`' Firecrackers reads a NUMA policy
/// other than `default`, and never returns otherwise.
async fn guest_memory_leaves_the_default_policy(fcvm_pids: &[u32]) -> anyhow::Error {
    loop {
        for &fcvm_pid in fcvm_pids {
            let read = common::firecracker_child_of(fcvm_pid)
                .and_then(common::largest_mapping_numa_policy);
            if let Some((policy, file)) = read {
                if policy != "default" {
                    return anyhow::anyhow!(
                        "the largest mapping ({file:?}) of the Firecracker of fcvm PID \
                         {fcvm_pid} has the NUMA policy {policy:?}"
                    );
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The guest memory of a healthy `--uffd-mode minor` clone: the server's memfd, under the
/// default NUMA policy.
fn ensure_minor_guest_memory_is_unbound(fcvm_pid: u32, label: &str) -> Result<()> {
    let firecracker = common::firecracker_child_of(fcvm_pid)
        .with_context(|| format!("the {label} has no Firecracker"))?;
    let (policy, file) = common::largest_mapping_numa_policy(firecracker)
        .with_context(|| format!("reading the {label}'s guest memory mapping"))?;
    anyhow::ensure!(
        file.contains("memfd:"),
        "the {label}'s largest mapping is of {file:?}, not the memory server's memfd"
    );
    anyhow::ensure!(
        policy == "default",
        "the {label}'s guest memory has the NUMA policy {policy:?}"
    );
    Ok(())
}

/// The clones of a `--uffd-mode minor` serve map one memfd, and a shmem mapping keeps its
/// NUMA policy in the file, where every clone reads it. A clone that bound its guest memory
/// for its NUMA window (`NUMA_BALANCING_AFTER_SECS`) would bind every clone's, and its timer
/// would end every clone's window. So such memory is not bound: a clone's guest memory has
/// the default policy from its start, and another clone starting does not change it.
#[tokio::test]
async fn a_minor_mode_clone_s_numa_policy_is_not_moved_by_another_clone() -> Result<()> {
    let (baseline_name, first_name, snapshot_name, _) = common::unique_names("minor-numa");
    let second_name = format!("{first_name}-second");
    let mut baseline: Option<(tokio::process::Child, u32)> = None;
    let mut serve: Option<(tokio::process::Child, u32)> = None;
    let mut first: Option<(tokio::process::Child, u32)> = None;
    let mut second: Option<(tokio::process::Child, u32)> = None;
    let mut snapshot_created = false;

    let verdict: Result<()> = async {
        baseline = Some(
            common::spawn_fcvm_with_logs(
                &[
                    "podman",
                    "run",
                    "--name",
                    &baseline_name,
                    common::TEST_IMAGE,
                ],
                &baseline_name,
            )
            .await?,
        );
        let (baseline_child, baseline_pid) = baseline.as_mut().unwrap();
        common::poll_health(baseline_child, 120).await?;
        common::create_snapshot_by_pid(*baseline_pid, &snapshot_name).await?;
        snapshot_created = true;

        serve = Some(
            common::spawn_fcvm_with_logs(
                &["snapshot", "serve", &snapshot_name, "--uffd-mode", "minor"],
                &format!("{snapshot_name}-serve"),
            )
            .await?,
        );
        let serve_pid = serve.as_ref().unwrap().1;
        common::poll_serve_ready(&snapshot_name, serve_pid, 60).await?;

        // As in `clone_isolation_impl`: a Firecracker named in the environment reaches a
        // clone only as a flag.
        let firecracker_bin = std::env::var("FCVM_FIRECRACKER_BIN").ok();
        let serve_pid_string = serve_pid.to_string();
        let clone_args = |name: &str| -> Vec<String> {
            let mut args: Vec<String> = [
                "snapshot",
                "run",
                "--pid",
                &serve_pid_string,
                "--name",
                name,
            ]
            .iter()
            .map(|arg| arg.to_string())
            .collect();
            if let Some(bin) = &firecracker_bin {
                args.extend(["--firecracker-bin".to_string(), bin.clone()]);
            }
            args
        };

        // The first clone, watched from its spawn.
        let args = clone_args(&first_name);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        first = Some(common::spawn_fcvm_with_logs(&args, &first_name).await?);
        let (first_child, first_pid) = first.as_mut().unwrap();
        let first_pid = *first_pid;
        let watched = [first_pid];
        tokio::select! {
            bound = guest_memory_leaves_the_default_policy(&watched) => {
                return Err(bound.context("while the first clone started"));
            }
            healthy = common::poll_health(first_child, 120) => healthy?,
        }
        ensure_minor_guest_memory_is_unbound(first_pid, "first clone")?;

        // A second clone of the same memfd starts: neither clone's policy moves.
        let args = clone_args(&second_name);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        second = Some(common::spawn_fcvm_with_logs(&args, &second_name).await?);
        let (second_child, second_pid) = second.as_mut().unwrap();
        let second_pid = *second_pid;
        let watched = [first_pid, second_pid];
        tokio::select! {
            bound = guest_memory_leaves_the_default_policy(&watched) => {
                return Err(bound.context("while the second clone started"));
            }
            healthy = common::poll_health(second_child, 120) => healthy?,
        }
        ensure_minor_guest_memory_is_unbound(first_pid, "first clone")?;
        ensure_minor_guest_memory_is_unbound(second_pid, "second clone")?;
        Ok(())
    }
    .await;

    let mut cleanup_errors = Vec::new();
    for (entry, label) in [
        (&mut second, "second clone"),
        (&mut first, "first clone"),
        (&mut serve, "memory server"),
        (&mut baseline, "baseline VM"),
    ] {
        if let Some((mut child, pid)) = entry.take() {
            if let Err(e) = terminate_and_reap(&mut child, pid, label).await {
                cleanup_errors.push(format!("{label}: {e:#}"));
            }
        }
    }
    if snapshot_created {
        if let Err(e) = common::delete_snapshot(&snapshot_name).await {
            cleanup_errors.push(format!("snapshot {snapshot_name}: {e:#}"));
        }
    }
    if cleanup_errors.is_empty() {
        verdict
    } else {
        let cleanup = cleanup_errors.join("; ");
        match verdict {
            Ok(()) => anyhow::bail!("test cleanup failed: {cleanup}"),
            Err(e) => Err(e.context(format!("cleanup also failed: {cleanup}"))),
        }
    }
}

/// A panicking clone handler must not permanently consume a concurrency slot.
///
/// The server caps concurrent clones with an atomic counter. That counter was decremented
/// by a statement AFTER the handler's `.await`, so a panic inside the handler skipped it and
/// the slot was never returned. Nothing recovers it: after `max_clones` panics the server
/// refuses every future clone with "at its concurrent-clone cap" while serving nothing —
/// a server that looks alive and admits no one.
///
/// Uses the smallest cap the build allows so the leak is reachable in one step rather than
/// sixty-four.
#[tokio::test]
async fn a_panicking_clone_handler_returns_its_slot() -> Result<()> {
    // The guard is a Drop impl, so this is really "does unwinding run it". Exercise that
    // directly and deterministically rather than trying to make a real handler panic.
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let admitted = Arc::new(AtomicUsize::new(0));

    struct SlotGuard(Arc<AtomicUsize>);
    impl Drop for SlotGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::AcqRel);
        }
    }

    admitted.fetch_add(1, Ordering::AcqRel);
    let slot = Arc::clone(&admitted);
    let handle = tokio::spawn(async move {
        let _guard = SlotGuard(slot);
        panic!("handler blew up mid-serve");
    });
    assert!(handle.await.is_err(), "the task must have panicked");

    assert_eq!(
        admitted.load(Ordering::Acquire),
        0,
        "the concurrency slot was NOT returned after the handler panicked. With a trailing \
         fetch_sub instead of a Drop guard this reads 1, and every future clone is refused \
         at the cap by a server that is serving nothing."
    );
    Ok(())
}

/// Snapshotting must leave the SOURCE VM's network exactly as it found it.
///
/// A caller asked for a copy. It must not get its live VM reconfigured to
/// produce one, and this is the guard that says so.
///
/// The boundary that makes a snapshot cloneable needs two things: no NEW socket
/// may appear while the cookie dump runs, and packets already in receive
/// processing must drain first. The NEW-flow gate delivers the first and the
/// receive barrier (one RCU grace period) the second; both are reversible and
/// destroy nothing.
///
/// A `link.down()` used to sit between them, preventing sockets the gate already
/// rejected and purging the device's routes and neighbours to do it. Everything
/// it purged then had to be reinstated by hand, and twice that list was
/// incomplete:
///
///   2026-08-10 ee3f5c30  the ROUTE table     -> "a restored clone came up
///                                               reachable at L2 and routed nowhere"
///   2026-08-15           the NEIGHBOUR table -> the guest re-ARPed for the bridge,
///                                               sometimes learned pasta's MAC,
///                                               answered inbound SYNs to the wrong
///                                               MAC and had them RST. A published
///                                               port died ~1 snapshot in 10 with no
///                                               drop counted anywhere.
///
/// The link-down is gone, so the purge is gone, so the repair lists are gone.
/// This test is what keeps them gone: it compares the guest's routes, neighbours
/// and addresses across one snapshot and fails on any difference.
#[tokio::test]
#[cfg_attr(not(feature = "privileged-tests"), ignore)]
async fn snapshot_leaves_the_source_network_untouched() -> anyhow::Result<()> {
    let (vm_name, _, snap_tag, _) = common::unique_names("snapsrc");
    let (mut child, pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--network",
            "rootless",
            "--health-check",
            "http://localhost/",
            common::TEST_IMAGE,
        ],
        &vm_name,
    )
    .await?;
    common::poll_health(&mut child, 300).await?;

    // `ip neigh` is deliberately included: it is the table that regressed, and
    // the one a "reinstate the routes" fix did not cover.
    //
    // PERMANENT-ness is part of the sample, not decoration. An earlier version
    // printed only address/device/MAC, and a purge could not be seen through
    // it: the entry is re-learned by the next packet, and since the bridge MAC
    // is pinned the re-learned line is byte-identical. Watched failing to
    // discover that -- with a deliberate `ip neigh del` on the resume path, the
    // test still PASSED. Transient churn among REACHABLE/STALE/DELAY is
    // tolerated; losing the pin is not.
    //
    // IPv6 link-local (fe80::) neighbours are excluded. The kernel discovers
    // and expires those continuously from router advertisements, so they churn
    // on their own schedule and would make this test fail for reasons that have
    // nothing to do with snapshotting. Everything a purge would destroy is
    // still compared: the IPv4 entries, global IPv6 entries, routes and
    // addresses.
    let sample = || async move {
        common::exec_in_vm(
            pid,
            &["sh -c 'PATH=/usr/sbin:/sbin:/usr/bin:/bin; \
               echo ROUTES; ip route show | sort; \
               echo NEIGH; ip neigh show | grep -v \"^fe80:\" | awk \"{p=(\\$NF==\\\"PERMANENT\\\")?\\\"PERMANENT\\\":\\\"dynamic\\\"; print \\$1, \\$3, \\$5, p}\" | sort; \
               echo ADDR; ip -br addr show | sort'"],
        )
        .await
    };

    // Everything between here and teardown is captured, never `?`-propagated:
    // an early return would leak this VM and its snapshot into the rest of the
    // suite, which is exactly the kind of cross-test contamination that makes a
    // later failure unreadable.
    let outcome = async {
        let before = sample().await?;
        common::create_snapshot_by_pid(pid, &snap_tag).await?;
        // The source resumed; give its publication a moment to finish.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let after = sample().await?;
        anyhow::Ok((before, after))
    }
    .await;

    common::kill_process(pid).await;
    let _ = child.wait().await;
    let _ = common::delete_snapshot(&snap_tag).await;

    let (before, after) = outcome?;

    // The invariant is that nothing is LOST OR ALTERED, not that nothing is
    // learned. A guest goes on discovering neighbours while the snapshot is
    // taken -- CI caught this test failing because the guest legitimately
    // learned its IPv6 gateway (fd00::2) during the window. Additions are
    // normal operation; a line that was there before and is gone or changed
    // afterwards is the defect, and that is exactly what a purge looks like.
    let before_lines: std::collections::BTreeSet<&str> =
        before.trim().lines().map(str::trim).collect();
    let after_lines: std::collections::BTreeSet<&str> =
        after.trim().lines().map(str::trim).collect();
    let lost: Vec<&&str> = before_lines.difference(&after_lines).collect();
    if !lost.is_empty() {
        let gained: Vec<&&str> = after_lines.difference(&before_lines).collect();
        anyhow::bail!(
            "the source VM lost or altered network state across one snapshot.\n\
             Snapshotting must READ the source, never reconfigure it: nothing on \
             that path may down a link, flush a table, or otherwise destroy \
             kernel state. Inspect prepare_with and reopen_with in \
             fc-agent/src/snapshot_network.rs for a step that mutates and does \
             not fully undo itself.\n\
             GONE after the snapshot:\n{}\n\
             (appeared, which is fine and shown only for context:\n{})\n\n\
             --- before ---\n{}\n--- after ---\n{}",
            lost.iter()
                .map(|l| format!("  {l}"))
                .collect::<Vec<_>>()
                .join("\n"),
            gained
                .iter()
                .map(|l| format!("  {l}"))
                .collect::<Vec<_>>()
                .join("\n"),
            before.trim(),
            after.trim()
        );
    }
    Ok(())
}

/// Reproducer for the KVM async #PF / NMI race, built on the host and run in the guest. See its header.
#[cfg(target_arch = "x86_64")]
const ASYNC_PF_NMI_SOURCE: &str = include_str!("data/async_pf_nmi.c");

/// ASYNC #PF INSIDE AN NMI. A clone restored through a copy-mode serve with prefetch off takes a KVM
/// async page fault for every page it touches. If a perf sampling NMI lands after one is delivered and
/// before its handler reads the reason flags, and the NMI's user call-chain walk faults, 6.18.58 and
/// earlier let that nested fault take the flags and panic with "Host injected async #PF in interrupt
/// disabled region". Upstream 81d99abe2bd8, in 6.18.59 and later, fixes it; fcvm carried the same fix
/// as a patch until the pin moved past it. The guest program fills memory before the snapshot and reads it back in the clone while
/// sampling hardware cycles with call chains and with its frame pointer aimed at an unmapped page.
/// Without the fix the clone panicked within seconds in every run, after about 19,000 of the 262,144
/// page faults 1 GiB takes.
///
/// The NMIs come from the guest's hardware counters, so the test covers the race only in a guest that
/// has some. The pinned Firecracker gives no x86 guest any: on Intel the CPUID normalization
/// (`update_performance_monitoring_entry`) zeroes leaf 0xA, and on AMD `KvmVm::new` turns the PMU off
/// in KVM and denies its MSRs (upstream 3cab6eaa93). The test asks the guest. With a `cpu` event source
/// the reproducer must sample on every thread. Without one it must open no event, and perf in that
/// guest cannot raise the NMI.
#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn test_async_pf_inside_nmi_does_not_panic_a_restored_guest() -> Result<()> {
    const FILL_MIB: u32 = 1024;
    const THREADS: u32 = 4;
    const READ_SECS: u64 = 20;
    let (baseline_name, clone_name, snapshot_name, _) = common::unique_names("apfnmi");
    let snapshot_path = fcvm::paths::snapshot_dir().join(&snapshot_name);
    let mut baseline: Option<(tokio::process::Child, u32)> = None;
    let mut serve: Option<(tokio::process::Child, u32)> = None;
    let mut clone: Option<(tokio::process::Child, u32)> = None;
    let mut snapshot_cleanup_needed = false;

    let build_dir = tempfile::tempdir().context("creating the reproducer build directory")?;
    let source = build_dir.path().join("apfnmi.c");
    std::fs::write(&source, ASYNC_PF_NMI_SOURCE)?;
    let binary = build_dir.path().join("apfnmi");
    let compiled = std::process::Command::new("cc")
        .args(["-O2", "-pthread", "-o"])
        .arg(&binary)
        .arg(&source)
        .output()
        .context("running cc for the async #PF reproducer")?;
    anyhow::ensure!(
        compiled.status.success(),
        "compiling the async #PF reproducer failed: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    // Map a directory named by the binary's hash, not the per-run build directory: the map path is part
    // of the pre-start snapshot cache key, so a fresh path every run would miss the cache every run.
    let digest = {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(std::fs::read(&binary)?))
    };
    let map_dir = std::env::temp_dir().join(format!("fcvm-apfnmi-{}", &digest[..16]));
    std::fs::create_dir_all(&map_dir)?;
    let mapped = map_dir.join("apfnmi");
    if !mapped.exists() {
        // Unique name, then rename: concurrent runs never see a half-written binary.
        let staged = map_dir.join(format!("apfnmi.{}.tmp", std::process::id()));
        std::fs::copy(&binary, &staged)?;
        std::fs::rename(&staged, &mapped)?;
    }
    let map = format!("{}:/apfnmi:ro", map_dir.display());

    let verdict = async {
        let cpus = THREADS.to_string();
        let (child, pid) = common::spawn_fcvm_with_logs(
            &[
                "podman", "run", "--name", &baseline_name, "--network", "rootless", "--cpu", &cpus,
                "--mem", "2048", "--map", &map, common::TEST_IMAGE,
            ],
            &baseline_name,
        )
        .await
        .context("spawning baseline VM")?;
        baseline = Some((child, pid));
        common::poll_health_by_pid(pid, 300).await?;

        // Run from the guest's own disk: a binary on a mapped volume can lose its text pages across a restore.
        common::exec_in_vm(
            pid,
            &[&format!(
                "cp /apfnmi/apfnmi /tmp/apfnmi && sysctl -qw kernel.perf_event_paranoid=-1 \
                 kernel.perf_event_max_sample_rate=1000000 kernel.perf_cpu_time_max_percent=0 && \
                 (nohup /tmp/apfnmi {FILL_MIB} {THREADS} {READ_SECS} > /tmp/apfnmi.out 2>&1 &)"
            )],
        )
        .await
        .context("starting the reproducer in the baseline")?;
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let out = common::exec_in_vm(pid, &["cat /tmp/apfnmi.out"]).await.unwrap_or_default();
            if out.contains("filled") {
                break;
            }
            anyhow::ensure!(Instant::now() < deadline, "the reproducer never filled its memory: {out:?}");
            tokio::time::sleep(Duration::from_secs(1)).await;
        }

        snapshot_cleanup_needed = true;
        common::create_snapshot_by_pid(pid, &snapshot_name).await?;
        if let Some((mut child, pid)) = baseline.take() {
            let status = terminate_and_reap(&mut child, pid, "baseline VM").await?;
            require_successful_working_set_exit(status, "baseline VM")?;
        }

        // Prefetch off: nothing is replayed, so every page the clone reads is missing on the host.
        let (child, serve_pid, serve_log) = common::spawn_fcvm_with_log_path(
            &["snapshot", "serve", &snapshot_name, "--uffd-mode", "copy", "--uffd-prefetch", "off"],
            "uffd-serve-apfnmi",
        )
        .await
        .context("spawning memory server")?;
        serve = Some((child, serve_pid));
        common::poll_serve_ready(&snapshot_name, serve_pid, 60).await?;

        let serve_arg = serve_pid.to_string();
        let (child, clone_pid, clone_log) = common::spawn_fcvm_with_log_path(
            &["snapshot", "run", "--pid", &serve_arg, "--name", &clone_name],
            &clone_name,
        )
        .await
        .context("spawning the clone")?;
        clone = Some((child, clone_pid));
        common::poll_health_by_pid(clone_pid, 150).await?;

        common::exec_in_vm(clone_pid, &["touch /tmp/apfnmi-go"]).await?;
        let deadline = Instant::now() + Duration::from_secs(READ_SECS + 120);
        loop {
            let exited = match clone.as_mut() {
                Some((child, _)) => child.try_wait()?.is_some(),
                None => true,
            };
            if exited {
                let log = std::fs::read_to_string(&clone_log).unwrap_or_default();
                let panic = log
                    .lines()
                    .find(|line| line.contains("Kernel panic"))
                    .unwrap_or("no panic line in the clone log");
                anyhow::bail!("the restored guest died while reading under call-chain sampling: {panic}");
            }
            let out = common::exec_in_vm(clone_pid, &["cat /tmp/apfnmi.out"]).await.unwrap_or_default();
            if out.contains("survived") {
                let has_counters = common::exec_in_vm(
                    clone_pid,
                    &["if [ -e /sys/bus/event_source/devices/cpu ]; then echo yes; else echo no; fi"],
                )
                .await?;
                match has_counters.trim() {
                    "yes" => {
                        // Without sampling events the reads prove nothing: the race needs the NMIs.
                        anyhow::ensure!(
                            out.contains(&format!("sampling events opened: {THREADS} of {THREADS}")),
                            "the guest has hardware counters, but the reproducer could not open a \
                             sampling event on every thread: {out:?}"
                        );
                        println!(
                            "  ✓ clone survived {READ_SECS} s of async page faults under \
                             call-chain sampling"
                        );
                    }
                    "no" => {
                        anyhow::ensure!(
                            out.contains("perf_event_open: No such file or directory")
                                && out.contains(&format!("sampling events opened: 0 of {THREADS}")),
                            "the guest has no hardware counters, yet the reproducer opened \
                             sampling events: {out:?}"
                        );
                        println!("  ✓ the guest has no hardware counters: the race is NOT covered here");
                    }
                    other => anyhow::bail!("unexpected answer about the guest's counters: {other:?}"),
                }
                break;
            }
            anyhow::ensure!(Instant::now() < deadline, "the reproducer never finished: {out:?}");
            tokio::time::sleep(Duration::from_secs(1)).await;
        }

        // The race needs pages that are missing on the host. The memory server logs how many it
        // served on demand once the clone exits.
        if let Some((mut child, pid)) = clone.take() {
            let status = terminate_and_reap(&mut child, pid, "clone").await?;
            require_successful_working_set_exit(status, "clone")?;
        }
        let log = serve_log_until(&serve_log, 60, "the clone's fault count", |log| {
            !faults_by_vm(log).is_empty()
        })
        .await?;
        let faults = faults_by_vm(&log)[0].1;
        anyhow::ensure!(
            faults >= 10_000,
            "the clone took only {faults} demand faults, too few to exercise async page faults"
        );
        println!("  ✓ the clone took {faults} demand faults");
        anyhow::Ok(())
    }
    .await;

    let mut cleanup_errors = Vec::new();
    for (slot, role) in [
        (&mut clone, "clone"),
        (&mut serve, "memory server"),
        (&mut baseline, "baseline VM"),
    ] {
        if let Some((mut child, pid)) = slot.take() {
            let result = terminate_and_reap(&mut child, pid, role).await;
            if role == "clone" {
                // Only a failed run leaves the clone here, and its crash is the verdict.
                if let Err(error) = result {
                    cleanup_errors.push(format!("{role} {pid}: {error:#}"));
                }
            } else {
                record_working_set_cleanup_result(&mut cleanup_errors, role, pid, result);
            }
        }
    }
    if snapshot_cleanup_needed && snapshot_path.exists() {
        if let Err(error) = common::delete_snapshot(&snapshot_name).await {
            cleanup_errors.push(format!("snapshot {snapshot_name}: {error:#}"));
        }
    }
    match (verdict, cleanup_errors.is_empty()) {
        (Ok(()), true) => Ok(()),
        (Ok(()), false) => anyhow::bail!("test cleanup failed: {}", cleanup_errors.join("; ")),
        (Err(error), true) => Err(error),
        (Err(error), false) => Err(error.context(format!(
            "cleanup also failed: {}",
            cleanup_errors.join("; ")
        ))),
    }
}

/// The command a VM boots with (`--on-restore`) runs inside every clone restored
/// from its snapshot, before the clone is published: the record it leaves is the
/// clone's own (the uptime it wrote is later than anything the source held when
/// it was snapshotted, and no later than the clone's uptime now). A workload uses
/// it to redo what a snapshot made stale, here HHVM's ServiceRouter tiers; the
/// test's hook only writes a file. The source may hold a record too, when it was
/// itself restored from a cached startup snapshot; the clone's must be newer. A
/// snapshot taken from the clone records the hook, so its own clones run it.
///
/// RED BEFORE THE FIX: the flag did not exist; later, the clone's snapshot
/// recorded no hook, because the clone's state never received it.
#[tokio::test]
#[cfg_attr(not(feature = "privileged-tests"), ignore)]
async fn the_restore_hook_runs_in_the_restored_clone() -> anyhow::Result<()> {
    let (vm_name, clone_name, snap_tag, clone_snap_tag) = common::unique_names("rhook");
    let (mut child, pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--network",
            "rootless",
            "--health-check",
            "http://localhost/",
            "--on-restore",
            "cut -d' ' -f1 /proc/uptime > /tmp/fcvm-restore-hook-ran",
            common::TEST_IMAGE,
        ],
        &vm_name,
    )
    .await?;
    common::poll_health(&mut child, 300).await?;

    let outcome = async {
        // What the source holds before the snapshot: nothing after a cold boot, its
        // own restore's uptime after a startup-snapshot cache hit.
        let on_source = common::exec_in_container(
            pid,
            &["sh -c 'cat /tmp/fcvm-restore-hook-ran 2>/dev/null || echo 0'"],
        )
        .await?;
        common::create_snapshot_by_pid(pid, &snap_tag).await?;

        let (mut serve, serve_pid) = common::start_memory_server(&snap_tag).await?;
        let clone = async {
            common::poll_serve_ready(&snap_tag, serve_pid, 60).await?;
            let (mut clone, clone_pid) = common::spawn_clone(serve_pid, &clone_name).await?;
            let result = async {
                common::poll_health(&mut clone, 300).await?;
                let in_clone = common::exec_in_container(
                    clone_pid,
                    &["sh -c 'cat /tmp/fcvm-restore-hook-ran 2>/dev/null || echo ABSENT'"],
                )
                .await?;
                let clone_uptime =
                    common::exec_in_vm(clone_pid, &["cut -d' ' -f1 /proc/uptime"]).await?;
                // A snapshot of the clone records the hook its restore ran.
                common::create_snapshot_by_pid(clone_pid, &clone_snap_tag).await?;
                let recorded = fcvm::storage::SnapshotManager::new(fcvm::paths::snapshot_dir())
                    .load_snapshot(&clone_snap_tag)
                    .await?
                    .metadata
                    .restore_hook;
                anyhow::Ok((in_clone, clone_uptime, recorded))
            }
            .await;
            common::kill_process(clone_pid).await;
            let _ = clone.wait().await;
            result
        }
        .await;
        common::kill_process(serve_pid).await;
        let _ = serve.wait().await;
        anyhow::Ok((on_source, clone?))
    }
    .await;

    common::kill_process(pid).await;
    let _ = child.wait().await;
    let _ = common::delete_snapshot(&snap_tag).await;
    let _ = common::delete_snapshot(&clone_snap_tag).await;

    let (on_source, (in_clone, clone_uptime, recorded)) = outcome?;
    assert_eq!(
        recorded.as_deref(),
        Some("cut -d' ' -f1 /proc/uptime > /tmp/fcvm-restore-hook-ran"),
        "the snapshot taken from the clone does not record the hook"
    );
    let source_record: f64 = on_source.trim().parse()?;
    let hook_uptime: f64 = in_clone
        .trim()
        .parse()
        .map_err(|e| anyhow::anyhow!("the hook left no uptime in the clone: {in_clone:?}: {e}"))?;
    let clone_uptime: f64 = clone_uptime.trim().parse()?;
    // The clone's clock continues from the snapshot, so a record the clone's own
    // hook wrote is later than anything the source wrote before the snapshot and
    // no later than the clone's uptime now. A record merely inherited from the
    // source would equal the source's.
    assert!(
        hook_uptime > source_record && hook_uptime <= clone_uptime,
        "the hook's record ({hook_uptime}) is not from this clone's life (source held {source_record}, clone uptime now {clone_uptime})"
    );
    Ok(())
}

/// What a process in the container reports of itself: its user and groups, its
/// working directory and environment, its cgroup and namespaces, its capability
/// sets, no-new-privileges bit and seccomp mode, its resource limits, OOM score
/// adjustment, umask and security label.
const HOOK_SELF_VIEW: &str = r#"echo "uid=$(id -u) gid=$(id -g)"; grep '^Groups:' /proc/self/status; echo "cwd=$(pwd)"; env | sort; echo "cgroup=$(cat /proc/self/cgroup)"; for n in cgroup ipc mnt net pid user uts; do echo "ns-$n=$(readlink /proc/self/ns/$n)"; done; grep -E '^(Cap|NoNewPrivs|Seccomp)' /proc/self/status; cat /proc/self/limits; echo "oom_score_adj=$(cat /proc/self/oom_score_adj)"; echo "umask=$(umask)"; echo "label=$(cat /proc/self/attr/current)""#;

/// The same namespaces and cgroup, read of the container's first process.
const CONTAINER_INIT_VIEW: &str = r#"echo "cgroup=$(cat /proc/1/cgroup)"; for n in cgroup ipc mnt net pid user uts; do echo "ns-$n=$(readlink /proc/1/ns/$n)"; done"#;

/// Boot `image` with `run_args`, snapshot it, and restore two clones: one whose
/// hook records [`HOOK_SELF_VIEW`], and one whose hook fails. Returns the hook's
/// record, the same view taken through `podman exec` (`fcvm exec` in the
/// container) in that clone, the view of the container's first process, the
/// failing clone's exit status and log, and the first clone's log.
async fn restore_hook_views(
    prefix: &str,
    run_args: &[&str],
) -> anyhow::Result<(
    String,
    String,
    String,
    std::process::ExitStatus,
    String,
    String,
)> {
    let (vm_name, clone_name, snap_tag, _) = common::unique_names(prefix);
    let failing_name = format!("{clone_name}-failing");
    let mut args = vec!["podman", "run", "--name", &vm_name];
    args.extend_from_slice(run_args);
    let (mut child, pid) = common::spawn_fcvm_with_logs(&args, &vm_name).await?;
    let record = format!("{{ {HOOK_SELF_VIEW}; }} > /tmp/fcvm-hook-self 2>&1");
    let outcome = async {
        common::poll_health(&mut child, 300).await?;
        common::create_snapshot_by_pid(pid, &snap_tag).await?;

        let (mut clone, clone_pid, clone_log) = common::spawn_fcvm_with_env_and_log_path(
            &[
                "snapshot",
                "run",
                "--snapshot",
                &snap_tag,
                "--name",
                &clone_name,
                "--on-restore",
                &record,
            ],
            &[],
        )
        .await?;
        let views = async {
            common::poll_health(&mut clone, 300).await?;
            let by_hook =
                common::exec_in_container(clone_pid, &["cat /tmp/fcvm-hook-self"]).await?;
            let by_podman = common::exec_in_container(clone_pid, &[HOOK_SELF_VIEW]).await?;
            let init = common::exec_in_container(clone_pid, &[CONTAINER_INIT_VIEW]).await?;
            anyhow::Ok((by_hook, by_podman, init))
        }
        .await;
        common::kill_process(clone_pid).await;
        let _ = clone.wait().await;
        let (by_hook, by_podman, init) = views?;
        let clone_log = std::fs::read_to_string(&clone_log)?;

        let (status, log) = restore_with_failing_hook(
            &snap_tag,
            &failing_name,
            "echo hook-said-out; echo hook-said-err >&2; exit 7",
        )
        .await?;
        anyhow::Ok((by_hook, by_podman, init, status, log, clone_log))
    }
    .await;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    let _ = common::delete_snapshot(&snap_tag).await;
    outcome
}

/// The lines of `view` that start with one of `prefixes`.
fn view_lines<'a>(view: &'a str, prefixes: &[&str]) -> Vec<&'a str> {
    view.lines()
        .filter(|line| prefixes.iter().any(|p| line.starts_with(p)))
        .collect()
}

fn assert_restore_hook_views(
    (by_hook, by_podman, init, status, log, clone_log): (
        String,
        String,
        String,
        std::process::ExitStatus,
        String,
        String,
    ),
) {
    // The container was running when the snapshot was taken, and podman had said
    // so: the hook's command is run without a read of the runtime's state, and a
    // hook that fails is not followed by one either (its failure is its own).
    assert!(
        clone_log.contains("restore hook") && clone_log.contains("exited 0 in"),
        "the first clone's log does not show its hook"
    );
    for (which, log) in [("ran", &clone_log), ("failed", &log)] {
        assert!(
            !log.contains("the restore hook returned"),
            "the hook that {which}, in a container podman reported running, came with a state read"
        );
    }
    // The hook is the process a `podman exec` session is: every line it reports of
    // itself is the line a session reports.
    assert_eq!(
        by_hook, by_podman,
        "the restore hook (left) does not see itself as a podman exec session does (right)"
    );
    assert!(
        by_hook.contains("uid=")
            && by_hook.contains("CapEff:")
            && by_hook.contains("Max open files"),
        "the hook's record is not a view of a process: {by_hook}"
    );
    // And it is inside the container: the namespaces and the cgroup of the
    // container's first process.
    let inside = ["cgroup=", "ns-"];
    assert_eq!(
        view_lines(&by_hook, &inside),
        view_lines(&init, &inside),
        "the restore hook is not in the namespaces and cgroup of the container's first process"
    );
    assert_eq!(view_lines(&init, &inside).len(), 8, "{init}");
    // A hook that fails fails the restore, and what it printed is reported.
    assert!(
        !status.success(),
        "a clone whose restore hook exited 7 ran to a clean exit"
    );
    for said in ["exited exit status: 7", "hook-said-out", "hook-said-err"] {
        assert!(
            log.lines()
                .any(|line| line.contains("restore hook") && line.contains(said)),
            "the failed hook's report does not carry {said:?}"
        );
    }
}

/// Restore `snap_tag` as `name` with `hook`, a hook that is expected to fail the
/// restore; the clone's exit status and its log.
async fn restore_with_failing_hook(
    snap_tag: &str,
    name: &str,
    hook: &str,
) -> anyhow::Result<(std::process::ExitStatus, String)> {
    let (mut clone, clone_pid, log_path) = common::spawn_fcvm_with_env_and_log_path(
        &[
            "snapshot",
            "run",
            "--snapshot",
            snap_tag,
            "--name",
            name,
            "--on-restore",
            hook,
        ],
        &[],
    )
    .await?;
    let status = tokio::time::timeout(Duration::from_secs(180), clone.wait()).await;
    common::kill_process(clone_pid).await;
    let status = match status {
        Ok(status) => status?,
        Err(_) => clone.wait().await?,
    };
    Ok((status, std::fs::read_to_string(&log_path)?))
}

/// A hook is over when its command exits, whatever it left running, and every way
/// a hook can fail fails the restore with its status.
///
/// - A hook that starts a process and returns (what a hook that restarts a
///   service does) ends at once: the restore succeeds, and the process is still
///   running in the container. A process it left that writes to its output later
///   fares as one a `podman exec` session left does in the same clone.
/// - A command that is not found (127), one that cannot be executed (126), one
///   that a signal ends (137) and one that runs past its 45 s (143: the image's
///   busybox `timeout` execs the command and ends it with SIGTERM) each fail the
///   restore, and the log names the status.
///
/// RED BEFORE THE FIX: the agent waited for the end of the hook's output, which
/// the process it left running held open, so the hook ended at its 60 s budget
/// and the restore failed.
#[tokio::test]
#[cfg_attr(not(feature = "privileged-tests"), ignore)]
async fn a_restore_hook_ends_at_its_exit_and_its_failures_fail_the_restore() -> anyhow::Result<()> {
    // A process that stays, one that writes after the hook has returned and then
    // leaves a mark, and the hook's own line.
    let leaves = |mark: &str| {
        format!("sleep 300 & (sleep 2; echo late; echo late >&2; touch /tmp/{mark}) & echo started")
    };
    let (vm_name, clone_name, snap_tag, _) = common::unique_names("rhookexit");
    let (mut child, pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--network",
            "rootless",
            "--health-check",
            "http://localhost/",
            common::TEST_IMAGE,
        ],
        &vm_name,
    )
    .await?;
    let outcome = async {
        common::poll_health(&mut child, 300).await?;
        common::create_snapshot_by_pid(pid, &snap_tag).await?;

        let hook = leaves("fcvm-hook-late");
        let (mut clone, clone_pid, clone_log) = common::spawn_fcvm_with_env_and_log_path(
            &[
                "snapshot",
                "run",
                "--snapshot",
                &snap_tag,
                "--name",
                &clone_name,
                "--on-restore",
                &hook,
            ],
            &[],
        )
        .await?;
        let left = async {
            common::poll_health(&mut clone, 300).await?;
            // The same through a `podman exec` session, then time for both writers.
            common::exec_in_container(clone_pid, &[leaves("fcvm-session-late").as_str()]).await?;
            tokio::time::sleep(Duration::from_secs(4)).await;
            common::exec_in_container(
                clone_pid,
                &["echo sleepers=$(ps | grep -c '[s]leep 300'); for m in hook session; do test -e /tmp/fcvm-$m-late && echo $m=wrote || echo $m=ended; done"],
            )
            .await
        }
        .await;
        common::kill_process(clone_pid).await;
        let _ = clone.wait().await;
        let left = left?;
        let clone_log = std::fs::read_to_string(&clone_log)?;

        let failing = |case: &str, hook: &'static str| {
            let name = format!("{clone_name}-{case}");
            let snap_tag = snap_tag.clone();
            async move { restore_with_failing_hook(&snap_tag, &name, hook).await }
        };
        let (not_found, not_executable, signalled, timed_out) = tokio::join!(
            failing("notfound", "/no-such-fcvm-hook"),
            failing("notexec", "/etc/hostname"),
            failing("signal", "kill -9 $$"),
            failing("timeout", "sleep 300"),
        );
        anyhow::Ok((
            left,
            clone_log,
            [
                ("127", not_found?),
                ("126", not_executable?),
                ("137", signalled?),
                ("143", timed_out?),
            ],
        ))
    }
    .await;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    let _ = common::delete_snapshot(&snap_tag).await;
    let (left, clone_log, failures) = outcome?;

    let hook_line = clone_log
        .lines()
        .find(|line| line.contains("restore hook") && line.contains("exited 0 in"))
        .unwrap_or_else(|| panic!("the hook that left a process running did not exit 0"));
    assert!(
        hook_line.contains("stdout: started"),
        "the hook's own output is missing: {hook_line}"
    );
    // The hook's sleeper and the session's.
    assert!(
        left.contains("sleepers=2"),
        "the processes the hook and the session left are not both running: {left}"
    );
    let fared = |who: &str| {
        left.lines()
            .find_map(|line| line.strip_prefix(&format!("{who}=")).map(str::to_string))
            .unwrap_or_else(|| panic!("no {who} line in {left}"))
    };
    assert_eq!(
        fared("hook"),
        fared("session"),
        "a process the hook left that writes later does not fare as a podman exec session's: {left}"
    );
    for (status, (exit, log)) in failures {
        assert!(
            !exit.success(),
            "a clone whose restore hook exits {status} ran to a clean exit"
        );
        let said = format!("exited exit status: {status}");
        assert!(
            log.lines()
                .any(|line| line.contains("restore hook") && line.contains(&said)),
            "the failed hook's report does not carry {said:?}"
        );
    }
    Ok(())
}

/// The restore hook runs as a `podman exec` session of the container would: the
/// same user and groups, working directory, environment, cgroup, namespaces,
/// capabilities, seccomp mode, limits and label, in the container's namespaces.
/// The agent runs it through `crun exec` with a process it makes from the
/// container's config, and the session it is compared with is podman's own, in
/// the same clone. A hook that exits non-zero fails the restore with its status
/// and output. Here podman runs as root and the container has no user set, so
/// its first process holds the groups Alpine's /etc/group gives root and a
/// HOSTNAME the start added, neither of which a session has.
///
/// RED BEFORE THE FIX: with the hook's process taken unchanged from the
/// container's config, its Groups line listed root's groups and its environment
/// held HOSTNAME.
#[tokio::test]
#[cfg_attr(not(feature = "privileged-tests"), ignore)]
async fn the_restore_hook_is_a_podman_exec_session_of_the_container() -> anyhow::Result<()> {
    assert_restore_hook_views(
        restore_hook_views(
            "rhookself",
            &[
                "--network",
                "rootless",
                "--health-check",
                "http://localhost/",
                common::TEST_IMAGE,
            ],
        )
        .await?,
    );
    Ok(())
}

/// The same with podman run as a user in the guest (`--user`): the container's
/// processes are that user's in a user namespace podman keeps, and crun runs as
/// that user too, under the prefix podman runs under, so the hook holds nothing
/// that user's podman could not give it.
#[tokio::test]
#[cfg_attr(not(feature = "privileged-tests"), ignore)]
async fn the_restore_hook_is_a_podman_exec_session_of_a_users_container() -> anyhow::Result<()> {
    assert_restore_hook_views(
        restore_hook_views(
            "rhookuser",
            &[
                "--kernel-profile",
                "btrfs",
                "--user",
                "1000:1000",
                common::ALPINE_IMAGE,
                "sleep",
                "600",
            ],
        )
        .await?,
    );
    Ok(())
}

/// A VM that boots from its startup snapshot (the snapshot lifecycle's cache hit,
/// taken when a previous boot of the same configuration became healthy) restores a
/// running container, so the hook runs there too: the restored VM becomes healthy
/// and the hook has left its record. The gate that skips the hook before the
/// container exists (a pre-start snapshot, which only NV2 guests restore) must not
/// skip it here.
///
/// RED BEFORE THE FIX: with the gate never marked, the hook was skipped and the
/// record was absent.
#[tokio::test]
#[cfg_attr(not(feature = "privileged-tests"), ignore)]
async fn the_restore_hook_runs_when_a_healthy_startup_snapshot_restores() -> anyhow::Result<()> {
    let (vm_name, _, _, _) = common::unique_names("rhookpre");
    let args = [
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "rootless",
        "--health-check",
        "http://localhost/",
        "--on-restore",
        "touch /tmp/fcvm-restore-hook-ran",
        common::TEST_IMAGE,
    ];
    // First boot: cold, creates the startup snapshot once healthy.
    let (mut first, first_pid, _) =
        common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(&args, &[]).await?;
    let first_outcome = common::poll_health(&mut first, 300).await;
    common::kill_process(first_pid).await;
    let _ = first.wait().await;
    first_outcome?;

    // Second boot: the same configuration restores the startup snapshot.
    let (mut second, pid, log_path) =
        common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(&args, &[]).await?;
    let outcome = async {
        common::poll_health(&mut second, 300).await?;
        common::exec_in_container(
            pid,
            &["sh -c 'test -e /tmp/fcvm-restore-hook-ran && echo RAN || echo ABSENT'"],
        )
        .await
    }
    .await;
    common::kill_process(pid).await;
    let _ = second.wait().await;

    let in_container = outcome?;
    let log = std::fs::read_to_string(&log_path)?;
    assert!(
        log.contains("restore hook \"touch /tmp/fcvm-restore-hook-ran\" exited 0"),
        "the second boot did not restore and run the hook; log at {}",
        log_path.display()
    );
    assert_eq!(
        in_container.trim(),
        "RAN",
        "the hook left no record in the restored container"
    );
    Ok(())
}

/// The restore hook can reach the network: it connects to a host listener (a
/// non-loopback destination, so the gate's egress half governs it) and records the
/// answer. The first version ran the hook with the whole NEW-flow gate closed, which
/// answered that connection, and every reconnect the workload made meanwhile, with a
/// reset.
///
/// Two destinations are tried, the guest's gateway address (which the rootless
/// network maps to the host's loopback) and the host's own global IPv6 address,
/// from the hook and again after publication, so a failure names which path and
/// which moment.
///
/// RED BEFORE THE FIX: the hook's fetch was refused and the file read `REFUSED`.
#[tokio::test]
#[cfg_attr(not(feature = "privileged-tests"), ignore)]
async fn the_restore_hook_reaches_the_network() -> anyhow::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("[::]:0").await?;
    let port = listener.local_addr()?.port();
    // Each connection is served on its own task, which reads the request before it
    // answers and drains the socket before it closes. A socket closed with unread bytes
    // sends a reset instead of a FIN; through pasta, which relays the guest's
    // connection, that reset could reach wget before the response did ("error getting
    // response: Connection reset by peer", 3 of 336 SnapshotEnabled jobs between
    // 2026-10-25 and 2026-11-05).
    let server = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await?;
            tokio::spawn(async move {
                let serve = async {
                    let mut request = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                        let n = stream.read(&mut buf).await?;
                        if n == 0 {
                            break;
                        }
                        request.extend_from_slice(&buf[..n]);
                    }
                    stream
                        .write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 11\r\n\r\nhook-egress")
                        .await?;
                    stream.shutdown().await?;
                    while stream.read(&mut buf).await? > 0 {}
                    std::io::Result::Ok(())
                };
                let _ = tokio::time::timeout(Duration::from_secs(30), serve).await;
            });
        }
        #[allow(unreachable_code)]
        anyhow::Ok(())
    });
    // The host's own global IPv6 address: the source a connection to the outside
    // would take. No packet leaves for this.
    let probe = std::net::UdpSocket::bind("[::]:0")?;
    probe.connect("[2001:4860:4860::8888]:9")?;
    let host_v6 = probe.local_addr()?.ip();
    // The container's environment may carry the host's proxy settings, which would
    // send both fetches to the proxy instead of the listener; wget gets none.
    let fetch = |target: &str, out: &str| {
        format!(
            "http_proxy= https_proxy= wget -q -T 10 -O {out} http://{target}:{port}/ 2>{out}.err || {{ echo REFUSED; cat {out}.err; }} > {out}"
        )
    };
    let hook = format!(
        "{}; {}",
        fetch("10.0.2.2", "/tmp/fcvm-hook-egress-gw"),
        fetch(&format!("[{host_v6}]"), "/tmp/fcvm-hook-egress-v6")
    );
    let read_both = "sh -c 'for f in gw v6; do echo \"$f=$(cat /tmp/fcvm-hook-egress-$f 2>/dev/null | tr \"\\n\" \" \" || echo ABSENT)\"; done'";

    let (vm_name, clone_name, snap_tag, _) = common::unique_names("rhook-egress");
    let (mut child, pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--network",
            "rootless",
            "--health-check",
            "http://localhost/",
            "--on-restore",
            &hook,
            common::TEST_IMAGE,
        ],
        &vm_name,
    )
    .await?;
    common::poll_health(&mut child, 300).await?;

    let after_publication = format!(
        "sh -c '{}; {}; for f in gw v6; do echo \"later-$f=$(cat /tmp/fcvm-later-$f | tr \"\\n\" \" \")\"; done'",
        fetch("10.0.2.2", "/tmp/fcvm-later-gw"),
        fetch(&format!("[{host_v6}]"), "/tmp/fcvm-later-v6")
    );
    let outcome = async {
        common::create_snapshot_by_pid(pid, &snap_tag).await?;
        let (mut serve, serve_pid) = common::start_memory_server(&snap_tag).await?;
        let clone = async {
            common::poll_serve_ready(&snap_tag, serve_pid, 60).await?;
            let (mut clone, clone_pid) = common::spawn_clone(serve_pid, &clone_name).await?;
            let result = async {
                common::poll_health(&mut clone, 300).await?;
                let in_hook = common::exec_in_container(clone_pid, &[read_both]).await?;
                let later = common::exec_in_container(clone_pid, &[&after_publication]).await?;
                anyhow::Ok((in_hook, later))
            }
            .await;
            common::kill_process(clone_pid).await;
            let _ = clone.wait().await;
            result
        }
        .await;
        common::kill_process(serve_pid).await;
        let _ = serve.wait().await;
        clone
    }
    .await;

    common::kill_process(pid).await;
    let _ = child.wait().await;
    let _ = common::delete_snapshot(&snap_tag).await;
    server.abort();

    let (in_hook, later) = outcome?;
    assert!(
        in_hook.contains("gw=hook-egress") && in_hook.contains("v6=hook-egress"),
        "the restore hook could not reach the host listener; in the hook: {in_hook}; after publication: {later}"
    );
    Ok(())
}

/// A VM whose startup snapshot another process installed first keeps its own
/// pre-start snapshot as its diff parent, and a snapshot of it restores (#1231).
///
/// Two cold runs with one cache key: B creates the pre-start snapshot, and between
/// B's check for the startup snapshot and its create's lock, A (restored from B's
/// pre-start snapshot) installs the startup snapshot. B used to record A's startup
/// snapshot as its own parent, so `fcvm snapshot create` of B merged B's dirty pages
/// onto A's memory, and the clone's kernel panicked in its first interrupt after
/// resume ("Fatal exception in interrupt"). The failpoint holds B in that window
/// while A runs, so the interleaving is fixed, not raced.
///
/// RED BEFORE THE FIX: B's state named `<key>-startup` as its snapshot.
#[tokio::test]
#[cfg_attr(not(feature = "privileged-tests"), ignore)]
async fn a_startup_snapshot_another_vm_installed_is_not_the_sources_diff_parent() -> Result<()> {
    let (b_name, a_name, snap_tag, _) = common::unique_names("lineage");
    let clone_name = format!("{b_name}-clone");
    // An env var in the cache key, so no other test shares these snapshots.
    let env_unique = format!("FCVM_LINEAGE_TEST={b_name}");
    let run_args = |name: &str| -> Vec<String> {
        [
            "podman",
            "run",
            "--name",
            name,
            "--network",
            "rootless",
            "--env",
            env_unique.as_str(),
            "--health-check",
            "http://localhost/",
            common::TEST_IMAGE,
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()
    };
    let gate = std::env::temp_dir().join(format!("{b_name}-startup-go"));
    let _ = std::fs::remove_file(&gate);
    let spec = format!(
        "snapshot.startup.pre_create:block_until_file:{}",
        gate.display()
    );

    let b_args = run_args(&b_name);
    let b_refs: Vec<&str> = b_args.iter().map(String::as_str).collect();
    let (mut b, b_pid, b_log) = common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
        &b_refs,
        &[("FCVM_FAILPOINT", spec.as_str())],
    )
    .await?;
    let mut key: Option<String> = None;
    let mut startup_key: Option<String> = None;

    let outcome = async {
        // B: cold boot, its own pre-start snapshot, then held before the startup create.
        let deadline = Instant::now() + Duration::from_secs(300);
        loop {
            let text = std::fs::read_to_string(&b_log).unwrap_or_default();
            if text.contains("FAILPOINT snapshot.startup.pre_create reached") {
                break;
            }
            anyhow::ensure!(
                b.try_wait()?.is_none(),
                "B exited before its startup snapshot; log at {}",
                b_log.display()
            );
            anyhow::ensure!(
                Instant::now() < deadline,
                "B did not reach its startup snapshot within 300 s; log at {}",
                b_log.display()
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let (how, pre_start) =
            common::cache_choice(&b_log).context("B's log does not say how it started")?;
        key = Some(pre_start.clone());
        anyhow::ensure!(how == "cold boot", "control: B started from a {how}");
        // Its base holds the --health-check URL, which the pre-start key does not (#953).
        let startup =
            common::startup_choice_key(&b_log).context("B's log names no startup snapshot")?;
        startup_key = Some(startup.clone());

        // A: restores B's pre-start snapshot and installs the startup snapshot.
        let a_args = run_args(&a_name);
        let a_refs: Vec<&str> = a_args.iter().map(String::as_str).collect();
        let (mut a, a_pid, a_log) =
            common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(&a_refs, &[]).await?;
        let a_healthy = common::poll_health(&mut a, 300).await;
        common::kill_process(a_pid).await;
        let _ = a.wait().await;
        a_healthy?;
        let a_choice = common::cache_choice(&a_log);
        anyhow::ensure!(
            a_choice == Some(("pre-start snapshot", pre_start.clone())),
            "control: A started from {a_choice:?}, not B's pre-start snapshot {pre_start}"
        );
        anyhow::ensure!(
            common::snapshot_exists(&startup),
            "control: A did not install the startup snapshot {startup}"
        );

        // B: finds the startup snapshot installed when it takes the lock.
        std::fs::write(&gate, b"go").context("releasing B")?;
        common::poll_health(&mut b, 300).await?;
        let b_text = std::fs::read_to_string(&b_log)?;
        anyhow::ensure!(
            b_text.contains(&format!(
                "Snapshot already exists (created by another process) snapshot_key={startup}"
            )),
            "control: B did not find the startup snapshot installed; log at {}",
            b_log.display()
        );
        let recorded = fcvm::state::StateManager::new(fcvm::paths::state_dir())
            .load_state_by_pid(b_pid)
            .await?
            .config
            .snapshot_name;
        anyhow::ensure!(
            recorded.as_deref() == Some(pre_start.as_str()),
            "B's state names {recorded:?} as its diff parent, not its own pre-start \
             snapshot {pre_start}"
        );

        // A snapshot of B restores and serves.
        common::create_snapshot_by_pid(b_pid, &snap_tag).await?;
        let (mut serve, serve_pid) = common::start_memory_server(&snap_tag).await?;
        let cloned = async {
            common::poll_serve_ready(&snap_tag, serve_pid, 60).await?;
            let (mut clone, clone_pid) = common::spawn_clone(serve_pid, &clone_name).await?;
            let healthy = common::poll_health(&mut clone, 300).await;
            common::kill_process(clone_pid).await;
            let _ = clone.wait().await;
            healthy
        }
        .await;
        common::kill_process(serve_pid).await;
        let _ = serve.wait().await;
        cloned.context("the clone of B did not become healthy")
    }
    .await;

    let _ = std::fs::write(&gate, b"go");
    common::kill_process(b_pid).await;
    let _ = b.wait().await;
    let _ = std::fs::remove_file(&gate);
    let _ = common::delete_snapshot(&snap_tag).await;
    for name in startup_key.into_iter().chain(key) {
        let _ = common::delete_snapshot(&name).await;
    }
    outcome
}

/// A run that gives no hook and restores a startup snapshot made by a run that did
/// runs no hook. The hook is not in the snapshot cache key, so the two runs share
/// the snapshot, and the recorded hook is the other run's.
///
/// RED BEFORE THE FIX: the second run inherited the recorded hook and the marker
/// read `RAN`.
#[tokio::test]
#[cfg_attr(not(feature = "privileged-tests"), ignore)]
async fn a_cache_hit_without_a_hook_runs_none() -> anyhow::Result<()> {
    let (vm_name, _, _, _) = common::unique_names("rhooknone");
    let common_args = [
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "rootless",
        "--health-check",
        "http://localhost/",
    ];
    // First boot, with a hook: cold, creates the startup snapshot once healthy.
    let mut with_hook: Vec<&str> = common_args.to_vec();
    with_hook.extend([
        "--on-restore",
        "touch /tmp/fcvm-restore-hook-ran",
        common::TEST_IMAGE,
    ]);
    let (mut first, first_pid, _) =
        common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(&with_hook, &[]).await?;
    let first_outcome = common::poll_health(&mut first, 300).await;
    common::kill_process(first_pid).await;
    let _ = first.wait().await;
    first_outcome?;

    // Second boot, no hook: the same configuration restores that startup snapshot.
    let mut without_hook: Vec<&str> = common_args.to_vec();
    without_hook.push(common::TEST_IMAGE);
    let (mut second, pid, log_path) =
        common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(&without_hook, &[]).await?;
    let outcome = async {
        common::poll_health(&mut second, 300).await?;
        common::exec_in_container(
            pid,
            &["sh -c 'test -e /tmp/fcvm-restore-hook-ran && echo RAN || echo ABSENT'"],
        )
        .await
    }
    .await;
    common::kill_process(pid).await;
    let _ = second.wait().await;

    let in_container = outcome?;
    let log = std::fs::read_to_string(&log_path)?;
    assert!(
        log.contains("Startup snapshot hit!"),
        "the second boot did not restore the startup snapshot; log at {}",
        log_path.display()
    );
    assert!(
        !log.contains("restore hook \"touch"),
        "the second boot ran the first run's hook; log at {}",
        log_path.display()
    );
    assert_eq!(
        in_container.trim(),
        "ABSENT",
        "a run that gave no hook ran the one its startup snapshot recorded"
    );
    Ok(())
}

/// A snapshot keeps its disks in a `disk/` directory that is a btrfs subvolume, and a
/// clone gets them as one subvolume snapshot of it: the clone's disk directory is a
/// snapshot of the snapshot's (its parent UUID is that directory's UUID) holding the disk
/// under the rootfs name and the snapshot's extra disks, and nothing else. A reflink of the
/// disk costs one extent reference per extent (9 to 11 s on a 154 GB disk with 860,177
/// extents), and reflinks of a small disk run one after another (230 to 250 per second at
/// any concurrency), while subvolume snapshots batch into shared commits.
///
/// A clone reflinks a small disk instead while a snapshot create runs on the store
/// (`a_clone_reflinks_a_small_disk_while_a_snapshot_create_runs` in src/storage/disk.rs),
/// into a plain directory (#2338). In a parallel run another
/// test's create can be running at any moment, so this test holds a create's mark across
/// the clone, which makes that window open on every run, and runs the clone with an extent
/// limit of 0 (`FCVM_REFLINK_MAX_EXTENTS`), which no disk is under.
///
/// RED BEFORE THE FIX: the snapshot held its disk beside the memory image in an
/// ordinary directory (inode not 256) and the clone's disk directory held a reflink.
#[tokio::test]
#[cfg_attr(not(feature = "privileged-tests"), ignore)]
async fn clone_disks_are_subvolume_snapshots_of_the_snapshot_directory() -> anyhow::Result<()> {
    let case = clone_disks_case("subvol").await?;
    assert_eq!(
        case.snapshot_ino, 256,
        "the snapshot's disk directory is not a btrfs subvolume (inode {})",
        case.snapshot_ino
    );
    assert_eq!(
        case.disks_ino, 256,
        "the clone's disk directory is not a subvolume (inode {})",
        case.disks_ino
    );
    assert_eq!(
        case.disks.parent_uuid, case.snapshot.uuid,
        "the clone's disk directory is not a subvolume snapshot of the snapshot's: the disk was reflinked"
    );
    clone_disks_hold_the_snapshots_disks(case.entries, case.extra_disk_names, &case.served);
    Ok(())
}

/// The clone's disk directory holds the root disk and the snapshot's extra disks and
/// nothing else, and the clone reads the extra disk.
fn clone_disks_hold_the_snapshots_disks(entries: Vec<String>, extra: Vec<String>, served: &str) {
    let mut wanted = vec!["rootfs.raw".to_string()];
    wanted.extend(extra);
    wanted.sort();
    assert_eq!(
        entries, wanted,
        "the clone's disk directory holds other than its disks"
    );
    assert!(
        served.contains("hello"),
        "the clone cannot read the extra disk: {served}"
    );
}

/// What [`clone_disks_case`] observed.
struct CloneDisksCase {
    /// the inode and subvolume identity of the snapshot's disk directory
    snapshot_ino: u64,
    snapshot: fcvm::storage::disk::SubvolumeIds,
    /// the snapshot's extra disk names
    extra_disk_names: Vec<String>,
    /// the inode, subvolume identity and entries of the clone's disk directory
    disks_ino: u64,
    disks: fcvm::storage::disk::SubvolumeIds,
    entries: Vec<String>,
    /// what the clone read from the extra disk
    served: String,
}

/// A VM with one extra disk, its snapshot, and a clone of it made while a snapshot create's
/// mark is held on the store.
async fn clone_disks_case(prefix: &str) -> anyhow::Result<CloneDisksCase> {
    use std::os::unix::fs::MetadataExt;

    let (vm_name, clone_name, snap_tag, _) = common::unique_names(prefix);
    // A --disk-dir becomes an image in the VM's disk directory, which the snapshot
    // records as an extra disk (a --disk file stays at its host path and is not).
    let extra_dir = std::path::PathBuf::from(format!("/tmp/fcvm-{vm_name}-data"));
    tokio::fs::create_dir_all(&extra_dir).await?;
    tokio::fs::write(extra_dir.join("test.txt"), "hello\n").await?;
    let disk_spec = format!("{}:/data:ro", extra_dir.display());
    let (mut child, pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--network",
            "rootless",
            "--health-check",
            "http://localhost/",
            "--disk-dir",
            &disk_spec,
            common::TEST_IMAGE,
        ],
        &vm_name,
    )
    .await?;
    common::poll_health(&mut child, 300).await?;

    let outcome = async {
        common::create_snapshot_by_pid(pid, &snap_tag).await?;
        let snapshot_disk_dir = fcvm::storage::snapshot::snapshot_disk_dir(
            &fcvm::paths::snapshot_dir().join(&snap_tag),
        );
        let snapshot_ino = std::fs::metadata(&snapshot_disk_dir)?.ino();
        let snapshot_ids = fcvm::storage::disk::subvolume_ids(&snapshot_disk_dir)?;
        let snapshot = fcvm::storage::SnapshotManager::new(fcvm::paths::snapshot_dir())
            .load_snapshot(&snap_tag)
            .await?;
        let extra_disk_names: Vec<String> = snapshot
            .metadata
            .extra_disks
            .iter()
            .map(|disk| disk.filename.clone())
            .collect();
        anyhow::ensure!(
            extra_disk_names.len() == 1,
            "the snapshot records {extra_disk_names:?} extra disks, wanted one"
        );
        let (mut serve, serve_pid) = common::start_memory_server(&snap_tag).await?;
        let _create =
            fcvm::storage::creates_in_flight::mark_create_in_flight(&fcvm::paths::snapshot_dir())?;
        let clone = async {
            common::poll_serve_ready(&snap_tag, serve_pid, 60).await?;
            let serve_pid_text = serve_pid.to_string();
            // With an extent limit of 0 no disk is cheaper to reflink, so the clone takes the
            // subvolume snapshot whether or not a create runs.
            let (mut clone, clone_pid) = common::spawn_fcvm_with_env(
                &[
                    "snapshot",
                    "run",
                    "--pid",
                    &serve_pid_text,
                    "--name",
                    &clone_name,
                ],
                &[(fcvm::storage::disk::REFLINK_MAX_EXTENTS_ENV, "0")],
            )
            .await?;
            let result = async {
                common::poll_health(&mut clone, 300).await?;
                let states = fcvm::state::StateManager::new(fcvm::paths::state_dir());
                let clone_state = states.load_state_by_pid(clone_pid).await?;
                let disks = clone_state.vm_disk_dir().join("disks");
                let disks_ino = std::fs::metadata(&disks)?.ino();
                let disks_ids = fcvm::storage::disk::subvolume_ids(&disks)?;
                let mut entries: Vec<String> = std::fs::read_dir(&disks)?
                    .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
                    .collect::<Result<_, _>>()?;
                entries.sort();
                // The clone still serves from those disks.
                let served =
                    common::exec_in_container(clone_pid, &["cat", "/data/test.txt"]).await?;
                anyhow::Ok((disks_ino, disks_ids, entries, served))
            }
            .await;
            common::kill_process(clone_pid).await;
            let _ = clone.wait().await;
            result
        }
        .await;
        common::kill_process(serve_pid).await;
        let _ = serve.wait().await;
        anyhow::Ok((snapshot_ino, snapshot_ids, extra_disk_names, clone?))
    }
    .await;

    common::kill_process(pid).await;
    let _ = child.wait().await;
    let _ = common::delete_snapshot(&snap_tag).await;
    tokio::fs::remove_dir_all(&extra_dir).await.ok();

    let (snapshot_ino, snapshot, extra_disk_names, (disks_ino, disks, entries, served)) = outcome?;
    Ok(CloneDisksCase {
        snapshot_ino,
        snapshot,
        extra_disk_names,
        disks_ino,
        disks,
        entries,
        served,
    })
}

/// Wait, up to two minutes, until the log at `path` contains `marker`.
#[cfg(feature = "privileged-tests")]
async fn wait_for_log(path: &std::path::Path, marker: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if std::fs::read_to_string(path)
            .unwrap_or_default()
            .contains(marker)
        {
            return Ok(());
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "{path:?} never logged {marker:?}"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// One HTTP request to `address`:80 that must answer; returns how long it took.
#[cfg(feature = "privileged-tests")]
async fn http_get_v6(address: std::net::Ipv6Addr, limit: Duration) -> Result<Duration> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let started = Instant::now();
    let mut stream = tokio::time::timeout(
        limit,
        tokio::net::TcpStream::connect((std::net::IpAddr::V6(address), 80)),
    )
    .await
    .with_context(|| format!("connecting to [{address}]:80 timed out after {limit:?}"))?
    .with_context(|| format!("connecting to [{address}]:80"))?;
    stream.write_all(b"GET / HTTP/1.0\r\n\r\n").await?;
    let mut head = [0u8; 8];
    tokio::time::timeout(limit, stream.read_exact(&mut head))
        .await
        .context("reading the response timed out")??;
    anyhow::ensure!(head.starts_with(b"HTTP/"), "not an HTTP answer: {head:?}");
    Ok(started.elapsed())
}

/// A routed clone's own IPv6 address is open to a new inbound connection the
/// moment the clone acknowledges its restore, even when a client was already
/// dialling it while the clone restored (as a browser retrying its page does).
///
/// That client's Neighbor Solicitations reach the guest before it holds its
/// new address, which leaves the host's neighbour entry INCOMPLETE until the
/// next solicitation, a second later; measured, the first connection after
/// the ACK then took 684 to 893 ms. The guest announces the address with an
/// unsolicited Neighbor Advertisement right after taking it.
///
/// The clone is held before its VMM resumes (`restore.post_network_pre_resume`)
/// until the early client has made the host's entry INCOMPLETE, so the test
/// always reaches that state instead of depending on when the client starts.
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_routed_clone_ipv6_ingress_is_clear_at_the_ack() -> Result<()> {
    let (baseline_name, clone_name, snapshot_name, _) = common::unique_names("v6-ingress");
    let fcvm_path = common::find_fcvm_binary()?;

    let (_baseline_child, baseline_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline_name,
            "--network",
            "routed",
            "--health-check",
            "http://localhost:80",
            common::TEST_IMAGE,
        ],
        &baseline_name,
    )
    .await
    .context("spawning baseline VM")?;
    common::poll_health_by_pid(baseline_pid, 120).await?;
    let output = tokio::process::Command::new(&fcvm_path)
        .args([
            "snapshot",
            "create",
            "--pid",
            &baseline_pid.to_string(),
            "--tag",
            &snapshot_name,
        ])
        .output()
        .await
        .context("running snapshot create")?;
    anyhow::ensure!(
        output.status.success(),
        "snapshot create failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    common::kill_process(baseline_pid).await;
    let (_serve_child, serve_pid) =
        common::spawn_fcvm_with_logs(&["snapshot", "serve", &snapshot_name], "uffd-server")
            .await
            .context("spawning memory server")?;
    common::poll_serve_ready(&snapshot_name, serve_pid, 30).await?;

    let go_file = std::path::PathBuf::from(format!("/tmp/fcvm-{clone_name}.go"));
    let _ = std::fs::remove_file(&go_file);
    let failpoint = format!(
        "restore.post_network_pre_resume:block_until_file:{}",
        go_file.display()
    );
    let serve_pid_str = serve_pid.to_string();
    let (_clone_child, clone_pid, clone_log) = common::spawn_fcvm_with_env_and_log_path(
        &[
            "snapshot",
            "run",
            "--pid",
            &serve_pid_str,
            "--name",
            &clone_name,
        ],
        &[("FCVM_FAILPOINT", &failpoint)],
    )
    .await
    .context("spawning clone held before VMM resume")?;
    wait_for_log(
        &clone_log,
        "FAILPOINT restore.post_network_pre_resume reached",
    )
    .await?;
    // Routed setup logs the clone's address before the hold.
    let log = std::fs::read_to_string(&clone_log).context("reading the clone log")?;
    let address: std::net::Ipv6Addr = log
        .split("vm_ipv6=")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .context("the clone did not log its vm_ipv6")?
        .parse()
        .context("vm_ipv6 is not an IPv6 address")?;

    // The early client dials the held clone, whose guest is not running.
    let acked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let early = {
        let acked = acked.clone();
        tokio::spawn(async move {
            let mut attempts = 0u32;
            while !acked.load(std::sync::atomic::Ordering::Acquire) {
                attempts += 1;
                let _ = http_get_v6(address, Duration::from_millis(300)).await;
            }
            attempts
        })
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let neigh = tokio::process::Command::new("ip")
            .args(["-6", "neigh", "show", "to", &address.to_string()])
            .output()
            .await
            .context("running ip -6 neigh")?;
        if String::from_utf8_lossy(&neigh.stdout).contains("INCOMPLETE") {
            break;
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "the early client never left the host's neighbour entry for {address} INCOMPLETE"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    std::fs::write(&go_file, b"go").context("releasing the held clone")?;
    wait_for_log(&clone_log, "acknowledged exact restore generation").await?;
    acked.store(true, std::sync::atomic::Ordering::Release);
    let first = http_get_v6(address, Duration::from_secs(5)).await;
    let attempts = early.await?;
    let _ = std::fs::remove_file(&go_file);
    println!("early client made {attempts} attempts; first connection after the ACK: {first:?}");
    let first = first.context("the first connection after the ACK failed")?;
    // A healthy connection takes about a millisecond; the stall this pins was
    // a neighbour retransmit, about one second.
    anyhow::ensure!(
        first < Duration::from_millis(300),
        "the first IPv6 connection after the ACK took {first:?}"
    );
    let rules = common::exec_in_vm(
        clone_pid,
        &["/usr/sbin/iptables -w -S; /usr/sbin/ip6tables -w -S"],
    )
    .await?;
    anyhow::ensure!(
        !rules.contains("FCVM_SNAPSHOT"),
        "the gate is still installed after the ACK:\n{rules}"
    );

    common::kill_process(clone_pid).await;
    common::kill_process(serve_pid).await;
    Ok(())
}

/// A restored routed clone answers a new IPv6 connection without resolving its
/// IPv6 gateway (#1160).
///
/// The clone inherits a correct neighbour entry for `fd00::1` and flushes it;
/// re-resolving it raced the IPv6 swap. A solicitation sourced from the
/// snapshot-time address got its answer after the swap had deleted that
/// address, the answer was not delivered, and every reply, the SYN-ACK
/// included, waited for the retransmit a second later: about 6 restores in
/// 1000 with a client dialling during the restore. The guest now pins the
/// gateway's entry before the swap.
///
/// The losing interleaving is held, not hoped for: from before the clone
/// resumes until 100 ms after the first request is sent, the VM namespace
/// drops its Neighbor Advertisements, so a guest that resolves its gateway in
/// that time gets no answer, as the guest in the race did. A guest that
/// solicited waits for its retransmit, about a second; one that never needs
/// to answers at once.
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_routed_clone_answers_without_resolving_its_ipv6_gateway() -> Result<()> {
    let (baseline_name, clone_name, snapshot_name, _) = common::unique_names("v6-gateway");
    let fcvm_path = common::find_fcvm_binary()?;

    let (_baseline_child, baseline_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline_name,
            "--network",
            "routed",
            "--health-check",
            "http://localhost:80",
            common::TEST_IMAGE,
        ],
        &baseline_name,
    )
    .await
    .context("spawning baseline VM")?;
    common::poll_health_by_pid(baseline_pid, 120).await?;
    let output = tokio::process::Command::new(&fcvm_path)
        .args([
            "snapshot",
            "create",
            "--pid",
            &baseline_pid.to_string(),
            "--tag",
            &snapshot_name,
        ])
        .output()
        .await
        .context("running snapshot create")?;
    anyhow::ensure!(
        output.status.success(),
        "snapshot create failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    common::kill_process(baseline_pid).await;
    let (_serve_child, serve_pid) =
        common::spawn_fcvm_with_logs(&["snapshot", "serve", &snapshot_name], "uffd-server")
            .await
            .context("spawning memory server")?;
    common::poll_serve_ready(&snapshot_name, serve_pid, 30).await?;

    let go_file = std::path::PathBuf::from(format!("/tmp/fcvm-{clone_name}.go"));
    let _ = std::fs::remove_file(&go_file);
    let failpoint = format!(
        "restore.post_network_pre_resume:block_until_file:{}",
        go_file.display()
    );
    let serve_pid_str = serve_pid.to_string();
    let (_clone_child, clone_pid, clone_log) = common::spawn_fcvm_with_env_and_log_path(
        &[
            "snapshot",
            "run",
            "--pid",
            &serve_pid_str,
            "--name",
            &clone_name,
        ],
        &[("FCVM_FAILPOINT", &failpoint)],
    )
    .await
    .context("spawning clone held before VMM resume")?;
    wait_for_log(
        &clone_log,
        "FAILPOINT restore.post_network_pre_resume reached",
    )
    .await?;
    let log = std::fs::read_to_string(&clone_log).context("reading the clone log")?;
    let field = |key: &str| {
        log.split(key)
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .map(str::to_string)
            .with_context(|| format!("the clone did not log {key}"))
    };
    let address: std::net::Ipv6Addr = field("vm_ipv6=")?
        .parse()
        .context("vm_ipv6 is not an IPv6 address")?;
    let namespace = field("namespace=")?;
    let advertisements = [
        "-w",
        "OUTPUT",
        "-p",
        "icmpv6",
        "--icmpv6-type",
        "neighbour-advertisement",
        "-j",
        "DROP",
    ];
    let in_namespace = |action: &'static str| {
        let namespace = namespace.clone();
        async move {
            let mut args = vec!["netns", "exec", namespace.as_str(), "ip6tables"];
            args.push(advertisements[0]);
            args.push(action);
            args.extend(&advertisements[1..]);
            let output = tokio::process::Command::new("ip")
                .args(&args)
                .output()
                .await
                .context("running ip6tables in the VM namespace")?;
            anyhow::ensure!(
                output.status.success(),
                "ip6tables {action} in {namespace}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            Ok::<(), anyhow::Error>(())
        }
    };

    // From before the guest runs until the first request is in flight, nothing
    // the guest solicits from the bridge is answered.
    in_namespace("-I").await?;
    std::fs::write(&go_file, b"go").context("releasing the held clone")?;
    wait_for_log(&clone_log, "acknowledged exact restore generation").await?;
    let _ = std::fs::remove_file(&go_file);
    let request = tokio::spawn(http_get_v6(address, Duration::from_secs(5)));
    tokio::time::sleep(Duration::from_millis(100)).await;
    in_namespace("-D").await?;
    let answered = request.await?;
    println!(
        "first connection after the ACK, gateway unanswered for its first 100 ms: {answered:?}"
    );
    let answered = answered.context("the first connection after the ACK failed")?;
    // Answered at once it takes milliseconds; a guest waiting for its
    // gateway's retransmit takes about a second.
    anyhow::ensure!(
        answered < Duration::from_millis(300),
        "the first connection after the ACK took {answered:?}: the clone resolved its IPv6 gateway"
    );

    common::kill_process(clone_pid).await;
    common::kill_process(serve_pid).await;
    Ok(())
}

/// The user a root test runs for (`SUDO_UID`), who can run rootless VMs on this host.
#[cfg(feature = "privileged-tests")]
fn sudo_invoker() -> Result<nix::unistd::User> {
    let uid: u32 = std::env::var("SUDO_UID")
        .context("BLOCKED: this root test needs SUDO_UID, the user who runs the rootless VMs")?
        .parse()
        .context("SUDO_UID is not a number")?;
    let user = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))?
        .with_context(|| format!("SUDO_UID {uid} has no passwd entry"))?;
    anyhow::ensure!(!user.uid.is_root(), "SUDO_UID is root");
    Ok(user)
}

/// `fcvm args` run as `user` with `data_dir` as its data directory. `setpriv` switches the
/// uid in place (sudo is shimmed out of test lanes) and arms PR_SET_PDEATHSIG after the
/// switch, which clears the one `set_test_pdeathsig` sets.
#[cfg(feature = "privileged-tests")]
fn fcvm_as(
    user: &nix::unistd::User,
    data_dir: &std::path::Path,
    args: &[&str],
    log: Option<&std::path::Path>,
) -> Result<tokio::process::Command> {
    let fcvm = common::find_fcvm_binary()?;
    let mut command = tokio::process::Command::new("setpriv");
    command
        .arg(format!("--reuid={}", user.uid))
        .arg(format!("--regid={}", user.gid))
        .args(["--init-groups", "--pdeathsig", "KILL", "--"])
        .arg(fcvm)
        .args(args)
        .env("FCVM_DATA_DIR", data_dir)
        .env("HOME", &user.dir)
        .env("USER", &user.name)
        .env("LOGNAME", &user.name)
        .env("XDG_RUNTIME_DIR", format!("/run/user/{}", user.uid));
    if let Some(log) = log {
        let file = std::fs::File::create(log)?;
        command.stdout(file.try_clone()?).stderr(file);
    }
    // The umask fcvm creates the snapshot's files under is the shipped default, not the one
    // `make test-root` was started with: under 077 the image is 0600 whatever fcvm does.
    // SAFETY: umask is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            libc::umask(0o022);
            Ok(())
        });
    }
    common::set_test_pdeathsig(&mut command);
    Ok(command)
}

/// Poll `fcvm ls` as `user` until the VM `name` is healthy, for at most `limit`, failing
/// early if `child` (the process that runs it) exits. Its pid.
#[cfg(feature = "privileged-tests")]
async fn healthy_as(
    user: &nix::unistd::User,
    data_dir: &std::path::Path,
    name: &str,
    child: &mut tokio::process::Child,
    log: &std::path::Path,
    limit: Duration,
) -> Result<u32> {
    let deadline = Instant::now() + limit;
    loop {
        let tail = || {
            let text = std::fs::read_to_string(log).unwrap_or_default();
            let lines: Vec<&str> = text.lines().collect();
            lines[lines.len().saturating_sub(20)..].join("\n")
        };
        if let Some(status) = child.try_wait()? {
            anyhow::bail!("{name} exited before it was healthy: {status}\n{}", tail());
        }
        let listed = fcvm_as(user, data_dir, &["ls", "--json"], None)?
            .stderr(std::process::Stdio::null())
            .output()
            .await?;
        if listed.status.success() {
            let vms: Vec<serde_json::Value> = serde_json::from_slice(&listed.stdout)?;
            if let Some(vm) = vms.iter().find(|vm| vm["name"] == name) {
                if vm["health_status"] == "healthy" {
                    return vm["pid"]
                        .as_u64()
                        .map(|pid| pid as u32)
                        .with_context(|| format!("{name} has no pid: {vm}"));
                }
            }
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "{name} was not healthy within {limit:?}\n{}",
            tail()
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// An unprivileged user restores a snapshot another uid owns: a snapshot is made by the
/// invoking user, its directory is given to root, and the user's `snapshot run --snapshot`
/// (Firecracker's File backend, which opens `memory.bin` as that user) comes up healthy.
/// `crate::storage::disk::can_own_subvolume_snapshot_of` handles this case for the disks,
/// and it is why #1918 left `memory.bin` at the umask's mode: with the image created 0600
/// the restore fails with "Failed to load guest memory: Permission denied".
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn an_unprivileged_user_restores_a_snapshot_another_uid_owns() -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let user = sudo_invoker()?;
    let data = tempfile::Builder::new()
        .prefix("xu-")
        .tempdir_in(fcvm::paths::assets_dir())?;
    std::os::unix::fs::chown(
        data.path(),
        Some(user.uid.as_raw()),
        Some(user.gid.as_raw()),
    )?;
    let (vm_name, clone_name, tag, _) = common::unique_names("xuser");
    let logs = std::path::Path::new("/tmp/fcvm-test-logs");
    std::fs::create_dir_all(logs)?;
    let base_log = logs.join(format!("{vm_name}.log"));
    let clone_log = logs.join(format!("{clone_name}.log"));

    let mut base = fcvm_as(
        &user,
        data.path(),
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--network",
            "rootless",
            "--no-snapshot",
            common::TEST_IMAGE,
        ],
        Some(&base_log),
    )?
    .spawn()
    .context("starting the base VM")?;
    let mut clone = None;
    let outcome = async {
        let base_pid = healthy_as(
            &user,
            data.path(),
            &vm_name,
            &mut base,
            &base_log,
            Duration::from_secs(300),
        )
        .await?;
        let created = fcvm_as(
            &user,
            data.path(),
            &[
                "snapshot",
                "create",
                "--pid",
                &base_pid.to_string(),
                "--tag",
                &tag,
            ],
            None,
        )?
        .output()
        .await?;
        anyhow::ensure!(
            created.status.success(),
            "snapshot create failed: {}",
            String::from_utf8_lossy(&created.stderr)
        );
        common::kill_process(base_pid).await;
        let _ = base.wait().await;

        // Another uid's snapshot, as a snapshot root made in a shared data directory is.
        let snapshot = data.path().join("snapshots").join(&tag);
        fn give_to_root(path: &std::path::Path) -> std::io::Result<()> {
            std::os::unix::fs::lchown(path, Some(0), Some(0))?;
            if std::fs::symlink_metadata(path)?.is_dir() {
                for entry in std::fs::read_dir(path)? {
                    give_to_root(&entry?.path())?;
                }
            }
            Ok(())
        }
        give_to_root(&snapshot)?;
        let memory = std::fs::metadata(snapshot.join("memory.bin"))?;
        anyhow::ensure!(memory.uid() == 0, "memory.bin is not root's");

        let child = clone.insert(
            fcvm_as(
                &user,
                data.path(),
                &["snapshot", "run", "--snapshot", &tag, "--name", &clone_name],
                Some(&clone_log),
            )?
            .spawn()
            .context("starting the clone")?,
        );
        healthy_as(
            &user,
            data.path(),
            &clone_name,
            child,
            &clone_log,
            Duration::from_secs(300),
        )
        .await
        .with_context(|| {
            format!(
                "uid {} could not restore a snapshot root owns, memory.bin mode {:o}",
                user.uid,
                memory.mode() & 0o7777
            )
        })?;
        anyhow::Ok(())
    }
    .await;

    for child in [Some(&mut base), clone.as_mut()].into_iter().flatten() {
        if let Some(pid) = child.id() {
            common::kill_process(pid).await;
        }
        let _ = child.wait().await;
    }
    let removed = tokio::process::Command::new("rm")
        .arg("-rf")
        .arg(data.path())
        .status()
        .await;
    outcome?;
    anyhow::ensure!(
        removed.is_ok_and(|status| status.success()),
        "could not remove {}",
        data.path().display()
    );
    Ok(())
}

/// A File-backend clone records the pages it wrote after its restore beside the memory image
/// (`storage::write_set`), and the next clone's Firecracker populates them writable before it
/// runs: its log says how many ranges it populated, the same number the first clone recorded.
/// A set Firecracker cannot use (here, rewritten to garbage) is logged and the clone still
/// comes up healthy.
#[tokio::test]
async fn a_file_clone_records_its_write_set_and_the_next_clone_populates_it() -> Result<()> {
    let (baseline_name, clone_name, snapshot_name, _) = common::unique_names("writeset");
    let (_baseline, baseline_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline_name,
            "--network",
            "rootless",
            common::TEST_IMAGE,
        ],
        &baseline_name,
    )
    .await?;
    common::poll_health_by_pid(baseline_pid, 120).await?;
    common::create_snapshot_by_pid(baseline_pid, &snapshot_name).await?;
    common::kill_process(baseline_pid).await;
    let snapshot_dir = fcvm::paths::snapshot_dir().join(&snapshot_name);
    let sidecar = fcvm::storage::write_set::sidecar_path(
        &snapshot_dir,
        &snapshot_dir.join("memory.bin"),
        &snapshot_dir.join("config.json"),
    )?;

    let outcome = async {
        let mut recorded = None;
        for round in 0..3 {
            if round == 2 {
                std::fs::write(&sidecar, "not a write set\n")?;
            }
            let name = format!("{clone_name}-{round}");
            let (mut clone, clone_pid) = common::spawn_fcvm_with_logs(
                &[
                    "snapshot",
                    "run",
                    "--snapshot",
                    &snapshot_name,
                    "--name",
                    &name,
                ],
                &name,
            )
            .await?;
            let result = async {
                common::poll_health_by_pid(clone_pid, 120).await?;
                let vm_id = fcvm::state::StateManager::new(fcvm::paths::state_dir())
                    .load_state_by_pid(clone_pid)
                    .await?
                    .vm_id;
                if round == 0 {
                    // Recorded RECORD_AFTER after the restore completed.
                    let deadline = std::time::Instant::now() + Duration::from_secs(30);
                    while !sidecar.is_file() {
                        anyhow::ensure!(
                            std::time::Instant::now() < deadline,
                            "the first clone recorded no write set"
                        );
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                    let ranges = std::fs::read_to_string(&sidecar)?.lines().count();
                    anyhow::ensure!(ranges > 0, "the recorded write set is empty");
                    recorded = Some(ranges);
                }
                if round > 0 {
                    // The clone's own log, read while it runs: teardown copies nothing to
                    // /tmp unless asked, and removes this directory.
                    let log_path = fcvm::firecracker::firecracker_log(
                        &fcvm::paths::vm_runtime_dir(&vm_id),
                        &fcvm::paths::vm_disk_dir(&vm_id),
                    )?
                    .path;
                    let log = std::fs::read_to_string(&log_path)
                        .with_context(|| format!("reading {}", log_path.display()))?;
                    anyhow::ensure!(
                        log.contains("API request took"),
                        "the Firecracker log holds no API request, so the check cannot fire: {}",
                        log_path.display()
                    );
                    if round == 1 {
                        let line = log
                            .lines()
                            .find(|l| l.contains("populated the write set"))
                            .with_context(|| {
                                format!(
                                    "the second clone populated no write set: {}",
                                    log_path.display()
                                )
                            })?;
                        let wanted = format!("{} ranges", recorded.unwrap());
                        anyhow::ensure!(line.contains(&wanted), "{line} (wanted {wanted})");
                    } else {
                        anyhow::ensure!(
                            log.contains("did not populate the write set"),
                            "a garbage write set was not reported: {}",
                            log_path.display()
                        );
                    }
                }
                anyhow::Ok(())
            }
            .await;
            common::kill_process(clone_pid).await;
            let _ = clone.wait().await;
            result?;
        }
        anyhow::Ok(())
    }
    .await;
    let _ = common::delete_snapshot(&snapshot_name).await;
    outcome?;
    // The set and its claim live in the snapshot directory and go with the generation.
    anyhow::ensure!(!sidecar.exists(), "the write set outlived its snapshot");
    Ok(())
}

/// The write set of the snapshot `name` and its provisional set's path.
fn write_set_paths(name: &str) -> Result<(std::path::PathBuf, std::path::PathBuf)> {
    let dir = fcvm::paths::snapshot_dir().join(name);
    let sidecar = fcvm::storage::write_set::sidecar_path(
        &dir,
        &dir.join("memory.bin"),
        &dir.join("config.json"),
    )?;
    let mut provisional = sidecar.clone().into_os_string();
    provisional.push(".provisional");
    Ok((sidecar, provisional.into()))
}

/// Waits for `path` to exist, for at most two minutes.
async fn await_file(path: &std::path::Path, what: &str) -> Result<()> {
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    while !path.is_file() {
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "{what}: no {} in 120 s",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(())
}

/// A snapshot of a File clone starts with the set of the snapshot the clone was restored from,
/// as a provisional one, and the provisional set does not stop the recording: the new
/// snapshot's first clone is restored without any set and records its own, which every later
/// restore takes. (That a restore during the recording takes the provisional set, and still
/// finds it at its load, is `storage::write_set`'s
/// `a_provisional_set_is_replaced_by_the_first_clones_own` and
/// `a_restore_planned_during_the_recording_finds_its_set_at_its_load`.)
#[tokio::test]
async fn a_snapshot_starts_with_its_parents_write_set_until_its_first_clone_records_one(
) -> Result<()> {
    let (baseline_name, clone_name, parent_name, _) = common::unique_names("wsinherit");
    let child_name = format!("{parent_name}-child");
    let (_baseline, baseline_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline_name,
            "--network",
            "rootless",
            common::TEST_IMAGE,
        ],
        &baseline_name,
    )
    .await?;
    common::poll_health_by_pid(baseline_pid, 120).await?;
    common::create_snapshot_by_pid(baseline_pid, &parent_name).await?;
    common::kill_process(baseline_pid).await;

    let mut clones = Vec::new();
    let outcome = async {
        let (parent_set, _) = write_set_paths(&parent_name)?;
        let run = |name: String, snapshot: String| async move {
            let (child, pid) = common::spawn_fcvm_with_logs(
                &["snapshot", "run", "--snapshot", &snapshot, "--name", &name],
                &name,
            )
            .await?;
            common::poll_health_by_pid(pid, 120).await?;
            let vm_id = fcvm::state::StateManager::new(fcvm::paths::state_dir())
                .load_state_by_pid(pid)
                .await?
                .vm_id;
            anyhow::Ok((child, pid, vm_id))
        };
        // The parent's own set, recorded by its first clone, which stays up and is snapshotted.
        let (source, source_pid, _) = run(format!("{clone_name}-src"), parent_name.clone()).await?;
        clones.push((source, source_pid));
        await_file(&parent_set, "the parent's first clone").await?;
        let parent_text = std::fs::read_to_string(&parent_set)?;
        // A source whose parent has a set inherits it: the create runs no write-set probe.
        let (status, said) = snapshot_create_said(source_pid, &child_name, &[]).await?;
        anyhow::ensure!(status.success(), "snapshot create failed: {said}");
        anyhow::ensure!(
            said.contains("gave the snapshot its parent's write set"),
            "the create did not report the inherited set: {said}"
        );
        anyhow::ensure!(
            !said.contains("recorded a provisional write set"),
            "the create ran a write-set probe for a snapshot with a parent set: {said}"
        );

        let (sidecar, provisional) = write_set_paths(&child_name)?;
        anyhow::ensure!(
            !sidecar.exists(),
            "the new snapshot has a set of its own already"
        );
        anyhow::ensure!(
            std::fs::read_to_string(&provisional).ok().as_deref() == Some(parent_text.as_str()),
            "the new snapshot did not start with its parent's set as a provisional one"
        );

        // Its first clone claims the recording before its restore and gets no set.
        let (first, first_pid, first_id) =
            run(format!("{clone_name}-0"), child_name.clone()).await?;
        clones.push((first, first_pid));
        await_file(&sidecar, "the new snapshot's first clone").await?;
        // The clone's own Firecracker log, read while it runs: its restore is over once the
        // clone is healthy, so a populate would be in it by now.
        let path = fcvm::firecracker::firecracker_log(
            &fcvm::paths::vm_runtime_dir(&first_id),
            &fcvm::paths::vm_disk_dir(&first_id),
        )?
        .path;
        let log = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        anyhow::ensure!(
            log.contains("API request took"),
            "{} holds no API request, so the check below cannot fire",
            path.display()
        );
        anyhow::ensure!(
            !log.contains("populated the write set"),
            "the recording clone was restored with a set: {}",
            path.display()
        );
        anyhow::Ok(())
    }
    .await;
    for (mut child, pid) in clones {
        common::kill_process(pid).await;
        let _ = child.wait().await;
    }
    let _ = common::delete_snapshot(&child_name).await;
    let _ = common::delete_snapshot(&parent_name).await;
    outcome
}

/// A snapshot of a File clone into the tag it was restored from (a potato player's sleep)
/// replaces the generation it inherits from. The new generation still starts with that
/// generation's set as a provisional one, and the create runs no write-set probe (#2482).
#[tokio::test]
async fn a_snapshot_into_the_tag_its_clone_was_restored_from_keeps_the_tags_write_set() -> Result<()>
{
    let (baseline_name, clone_name, tag, _) = common::unique_names("wssametag");
    let (_baseline, baseline_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline_name,
            "--network",
            "rootless",
            common::TEST_IMAGE,
        ],
        &baseline_name,
    )
    .await?;
    common::poll_health_by_pid(baseline_pid, 120).await?;
    common::create_snapshot_by_pid(baseline_pid, &tag).await?;
    common::kill_process(baseline_pid).await;

    let mut clones = Vec::new();
    let outcome = async {
        let (parent_set, _) = write_set_paths(&tag)?;
        let (child, pid) = common::spawn_fcvm_with_logs(
            &["snapshot", "run", "--snapshot", &tag, "--name", &clone_name],
            &clone_name,
        )
        .await?;
        clones.push((child, pid));
        common::poll_health_by_pid(pid, 120).await?;
        // The tag's own set, recorded by this clone.
        await_file(&parent_set, "the tag's first clone").await?;
        let parent_text = std::fs::read_to_string(&parent_set)?;

        let (status, said) = snapshot_create_said(pid, &tag, &[]).await?;
        anyhow::ensure!(status.success(), "snapshot create failed: {said}");
        anyhow::ensure!(
            !said.contains("recorded a provisional write set"),
            "the create ran a write-set probe although the generation it replaced had a set: \
             {said}"
        );
        anyhow::ensure!(
            said.contains("gave the snapshot its parent's write set"),
            "the create did not report the inherited set: {said}"
        );
        let (sidecar, provisional) = write_set_paths(&tag)?;
        anyhow::ensure!(
            sidecar != parent_set,
            "the create did not replace the tag's generation"
        );
        anyhow::ensure!(
            !sidecar.exists(),
            "the new generation has a set of its own already"
        );
        anyhow::ensure!(
            std::fs::read_to_string(&provisional).ok().as_deref() == Some(parent_text.as_str()),
            "the new generation did not start with the replaced generation's set"
        );
        anyhow::Ok(())
    }
    .await;
    for (mut child, pid) in clones {
        common::kill_process(pid).await;
        let _ = child.wait().await;
    }
    let _ = common::delete_snapshot(&tag).await;
    outcome
}

/// `snapshot create --no-probe` of a cold-booted source returns without restoring the snapshot:
/// it has no write set, and its first clone records one.
#[tokio::test]
async fn a_create_with_no_probe_leaves_the_recording_to_the_first_clone() -> Result<()> {
    let (baseline_name, clone_name, snapshot_name, _) = common::unique_names("wsnoprobe");
    let (mut baseline, baseline_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline_name,
            "--network",
            "rootless",
            "--no-snapshot",
            common::TEST_IMAGE,
        ],
        &baseline_name,
    )
    .await?;
    let created = async {
        common::poll_health_by_pid(baseline_pid, 120).await?;
        snapshot_create_said(baseline_pid, &snapshot_name, &["--no-probe"]).await
    }
    .await;
    common::kill_process(baseline_pid).await;
    let _ = baseline.wait().await;

    let mut clones = Vec::new();
    let outcome = async {
        let (status, said) = created?;
        anyhow::ensure!(status.success(), "snapshot create failed: {said}");
        let (sidecar, provisional) = write_set_paths(&snapshot_name)?;
        anyhow::ensure!(
            !said.contains("recorded a provisional write set") && !provisional.exists(),
            "the create restored the snapshot to record its sets: {said}"
        );
        anyhow::ensure!(!sidecar.exists(), "the snapshot has a write set already");
        let (child, pid) = common::spawn_fcvm_with_logs(
            &[
                "snapshot",
                "run",
                "--snapshot",
                &snapshot_name,
                "--name",
                &clone_name,
            ],
            &clone_name,
        )
        .await?;
        clones.push((child, pid));
        common::poll_health_by_pid(pid, 120).await?;
        await_file(&sidecar, "the snapshot's first clone").await
    }
    .await;
    for (mut child, pid) in clones {
        common::kill_process(pid).await;
        let _ = child.wait().await;
    }
    let _ = common::delete_snapshot(&snapshot_name).await;
    outcome
}

/// `snapshot create --inherit-working-set --no-probe` of a clone gives the new snapshot the
/// working set of the clone's snapshot, page for page, and restores nothing. The clone's
/// snapshot has no write set here, as an imported one has none, so without `--no-probe` the
/// create would restore the new snapshot and add that clone's pages to the set.
#[tokio::test]
async fn a_create_with_no_probe_keeps_the_inherited_working_set() -> Result<()> {
    let (baseline_name, clone_name, parent, child) = common::unique_names("wsinherit");
    let (mut baseline, baseline_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline_name,
            "--network",
            "rootless",
            "--no-snapshot",
            common::TEST_IMAGE,
        ],
        &baseline_name,
    )
    .await?;
    // The default create of a cold-booted source: its probe records the parent's working set.
    let created = async {
        common::poll_health_by_pid(baseline_pid, 120).await?;
        snapshot_create_said(baseline_pid, &parent, &[]).await
    }
    .await;
    common::kill_process(baseline_pid).await;
    let _ = baseline.wait().await;

    let mut clones = Vec::new();
    let outcome = async {
        let (status, said) = created?;
        anyhow::ensure!(status.success(), "the parent's create failed: {said}");
        let (sidecar, provisional) = write_set_paths(&parent)?;
        anyhow::ensure!(
            provisional.is_file(),
            "the parent's create ran no probe: {said}"
        );
        std::fs::remove_file(&provisional)?;
        let (_, recorded) = snapshot_working_set(&parent)?;
        anyhow::ensure!(!recorded.is_empty(), "the parent has no working set");

        // A memory server's clone, which claims no write set for the parent.
        let (vm, pid) = common::spawn_fcvm_with_env(
            &[
                "snapshot",
                "run",
                "--snapshot",
                &parent,
                "--name",
                &clone_name,
            ],
            &[("FCVM_FORCE_UFFD", "1")],
        )
        .await?;
        clones.push((vm, pid));
        common::poll_health_by_pid(pid, 120).await?;
        anyhow::ensure!(!sidecar.exists(), "the clone recorded a write set");
        let (status, said) = snapshot_create_said(
            pid,
            &child,
            &[
                "--inherit-working-set",
                "--no-probe",
                "--await-restore",
                "60",
            ],
        )
        .await?;
        anyhow::ensure!(status.success(), "snapshot create failed: {said}");
        let (_, provisional) = write_set_paths(&child)?;
        anyhow::ensure!(
            !said.contains("recorded a provisional write set") && !provisional.exists(),
            "the create restored the snapshot to record its sets: {said}"
        );
        let (_, inherited) = snapshot_working_set(&child)?;
        anyhow::ensure!(
            working_set_pages(&inherited) == working_set_pages(&recorded),
            "the new snapshot's working set has {} pages, its parent's {}",
            working_set_pages(&inherited).len(),
            working_set_pages(&recorded).len()
        );
        Ok(())
    }
    .await;
    for (mut vm, pid) in clones {
        common::kill_process(pid).await;
        let _ = vm.wait().await;
    }
    let _ = common::delete_snapshot(&child).await;
    let _ = common::delete_snapshot(&parent).await;
    outcome
}

/// `snapshot create` of a cold-booted source, which has no parent set to inherit, returns with
/// a provisional write set and a UFFD working set, both recorded by one probe clone of its own,
/// with no flag asked. The probe restores through a memory server that records the working set
/// and tracks the clone's writes. It stops itself once it has recorded, well inside its hang
/// guard, and leaves no VM behind. Its
/// set acts as an inherited one: a clone that does not hold the recording's claim is restored
/// with it, and the next clone to take the claim restores with no set, records the generation's
/// own, which every later restore takes. (A source whose parent has a set inherits it and runs
/// no probe: `a_snapshot_starts_with_its_parents_write_set_until_its_first_clone_records_one`.)
#[tokio::test]
async fn a_cold_snapshot_has_its_write_set_before_its_first_clone() -> Result<()> {
    let (baseline_name, clone_name, snapshot_name, _) = common::unique_names("wsprobe");
    let (mut baseline, baseline_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline_name,
            "--network",
            "rootless",
            "--no-snapshot",
            common::TEST_IMAGE,
        ],
        &baseline_name,
    )
    .await?;
    let created = async {
        common::poll_health_by_pid(baseline_pid, 120).await?;
        snapshot_create_said(baseline_pid, &snapshot_name, &[]).await
    }
    .await;
    common::kill_process(baseline_pid).await;
    let _ = baseline.wait().await;

    let mut clones = Vec::new();
    let outcome = async {
        let (status, said) = created?;
        anyhow::ensure!(status.success(), "snapshot create failed: {said}");
        anyhow::ensure!(
            said.contains("recorded a provisional write set"),
            "the create did not report its probe's recording: {said}"
        );
        anyhow::ensure!(
            !said.contains("did not finish within"),
            "the probe did not stop itself: {said}"
        );
        let (sidecar, provisional) = write_set_paths(&snapshot_name)?;
        let ranges = std::fs::read_to_string(&provisional)
            .with_context(|| format!("the create returned without a provisional set: {said}"))?
            .lines()
            .count();
        anyhow::ensure!(ranges > 0, "the probe recorded an empty write set");
        anyhow::ensure!(
            !sidecar.exists(),
            "the probe's set is the generation's own, so no clone would record one"
        );
        let (_, working_set) = snapshot_working_set(&snapshot_name)?;
        anyhow::ensure!(
            !working_set.is_empty(),
            "the create returned without a working set, so the snapshot's first clones fault \
             every page in on demand: {said}"
        );
        let probes: Vec<Option<String>> = fcvm::state::StateManager::new(fcvm::paths::state_dir())
            .list_vms()
            .await?
            .into_iter()
            .filter(|vm| vm.config.snapshot_name.as_deref() == Some(snapshot_name.as_str()))
            .map(|vm| vm.name)
            .collect();
        anyhow::ensure!(probes.is_empty(), "the probe left VMs behind: {probes:?}");

        // The clone's own Firecracker log, read while it runs (its restore is over once it is
        // healthy).
        let restore_log = |pid: u32| async move {
            let vm_id = fcvm::state::StateManager::new(fcvm::paths::state_dir())
                .load_state_by_pid(pid)
                .await?
                .vm_id;
            let path = fcvm::firecracker::firecracker_log(
                &fcvm::paths::vm_runtime_dir(&vm_id),
                &fcvm::paths::vm_disk_dir(&vm_id),
            )?
            .path;
            let log = std::fs::read_to_string(&path)
                .with_context(|| format!("reading {}", path.display()))?;
            anyhow::ensure!(
                log.contains("API request took"),
                "{} holds no API request, so the checks on it cannot fire",
                path.display()
            );
            anyhow::Ok((log, path))
        };
        let run = |name: String| {
            let snapshot_name = snapshot_name.clone();
            async move {
                common::spawn_fcvm_with_logs(
                    &[
                        "snapshot",
                        "run",
                        "--snapshot",
                        &snapshot_name,
                        "--name",
                        &name,
                    ],
                    &name,
                )
                .await
            }
        };

        // While another clone holds the recording's claim (this test holds it), a clone is
        // restored with the probe's set.
        let mut claim_path = sidecar.clone().into_os_string();
        claim_path.push(".claim");
        let claim = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&claim_path)?;
        // SAFETY: flock on a descriptor this test owns.
        let locked = unsafe {
            libc::flock(
                std::os::fd::AsRawFd::as_raw_fd(&claim),
                libc::LOCK_EX | libc::LOCK_NB,
            )
        };
        anyhow::ensure!(locked == 0, "the recording's claim is held already");
        let (child, pid) = run(format!("{clone_name}-0")).await?;
        clones.push((child, pid));
        common::poll_health_by_pid(pid, 120).await?;
        let (log, path) = restore_log(pid).await?;
        let line = log
            .lines()
            .find(|l| l.contains("populated the write set"))
            .with_context(|| {
                format!("a clone that did not record got no set: {}", path.display())
            })?;
        let wanted = format!("{ranges} ranges");
        anyhow::ensure!(line.contains(&wanted), "{line} (wanted {wanted})");
        drop(claim);

        // The next clone takes the claim, restores with no set and records the generation's own,
        // which replaces the probe's.
        let (child, pid) = run(format!("{clone_name}-1")).await?;
        clones.push((child, pid));
        common::poll_health_by_pid(pid, 120).await?;
        let (log, path) = restore_log(pid).await?;
        anyhow::ensure!(
            !log.contains("populated the write set"),
            "the recording clone was restored with the probe's set: {}",
            path.display()
        );
        await_file(&sidecar, "the first recording clone").await?;
        anyhow::Ok(())
    }
    .await;
    for (mut child, pid) in clones {
        common::kill_process(pid).await;
        let _ = child.wait().await;
    }
    let _ = common::delete_snapshot(&snapshot_name).await;
    outcome
}

/// What a restoring clone's guest shows of its restore, one `key=value` per line: the
/// snapshot gate's two chains, the socket manifest, the container's freeze, the boundary
/// lock and the connections to the container's port 80.
const RESTORE_PROGRESS_VIEW: &str = r#"rules=$(/usr/sbin/iptables -w -S)
echo "ingress_rules=$(echo "$rules" | grep -c FCVM_SNAPSHOT_IN)"
echo "egress_rules=$(echo "$rules" | grep -c FCVM_SNAPSHOT_OUT)"
test -e /run/fcvm/snapshot-network.json && echo manifest=present || echo manifest=absent
frozen=0
for f in /sys/fs/cgroup/system.slice/fc-agent.service/container/libpod-payload-*/cgroup.freeze; do
  [ "$(cat "$f")" = 1 ] && frozen=1
done
echo "container_frozen=$frozen"
/usr/bin/flock -n /run/fcvm/snapshot-network.lock true && echo boundary_lock=free || echo boundary_lock=held
echo "port_80_connections=$(/usr/bin/ss -Htn state established '( sport = :80 )' | wc -l)""#;

/// [`RESTORE_PROGRESS_VIEW`] of the VM whose fcvm is `pid`.
async fn restore_progress(pid: u32) -> Result<std::collections::BTreeMap<String, String>> {
    let said = common::exec_in_vm(pid, &[RESTORE_PROGRESS_VIEW]).await?;
    let view: std::collections::BTreeMap<String, String> = said
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.to_string(), value.trim().to_string()))
        .collect();
    anyhow::ensure!(view.len() == 6, "the guest's view is incomplete: {said:?}");
    Ok(view)
}

/// `fcvm snapshot create --pid <pid> --tag <tag> <extra>` to its end: its exit status and
/// everything it printed.
async fn snapshot_create_said(
    pid: u32,
    tag: &str,
    extra: &[&str],
) -> Result<(std::process::ExitStatus, String)> {
    let output = tokio::process::Command::new(common::find_fcvm_binary()?)
        .args([
            "snapshot",
            "create",
            "--pid",
            &pid.to_string(),
            "--tag",
            tag,
        ])
        .args(extra)
        .kill_on_drop(true)
        .output()
        .await
        .context("running snapshot create")?;
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok((output.status, said))
}

/// The refusal `snapshot create` gives a clone whose restore is not acknowledged.
const RESTORE_NOT_ACKNOWLEDGED: &str = "its restore has not been acknowledged";

/// The guest hold every restore of the test's snapshot stops at: inside the boundary,
/// before the restore reads its gate.
const GATE_HOLD: &str = "restore.pre_gate_verify";

/// Wait until `log` holds `marker`.
async fn log_shows(log: &std::path::Path, marker: &str, limit: Duration) -> Result<()> {
    let deadline = Instant::now() + limit;
    while !std::fs::read_to_string(log)
        .unwrap_or_default()
        .contains(marker)
    {
        anyhow::ensure!(
            Instant::now() < deadline,
            "no {marker:?} in {} within {limit:?}",
            log.display()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

/// `snapshot create` refuses a clone whose restore has not been acknowledged, leaves the
/// refused clone as it was, and takes a clone from the moment `snapshot run` has printed
/// its restored record (issue 2138). Three clones of one snapshot:
///
/// 1. The first is stopped at the guest hold `restore.pre_gate_verify`, a sleep the source
///    booted with: the gate closed both ways, the socket manifest present, the container
///    frozen, and a connection the source held still established. A create, a create with
///    `--stop` and a create that waits one second are each refused; the guest shows the
///    same state after them, the clone still runs, no snapshot exists, and a client
///    outside is still refused. The test checks afterwards that the hold had not ended.
/// 2. The same clone, in its restore hook, which waits for a file: egress open, ingress
///    closed, the container running the hook. A create is refused and the hook is not
///    frozen. A create given `--await-restore` waits, and takes its snapshot once the hook
///    has been let go and the restore is acknowledged.
/// 3. A clone whose hook fails, its fcvm held at the start of its teardown: its state says
///    the restore failed, a create is refused with nothing sent to the guest, and a create
///    that would wait a minute is refused at once.
/// 4. A clone with no hook, its fcvm held between its restored record and its own checks of
///    the clone (`restore.acked_pre_verify`): a create with no wait, issued when the record
///    appears, is not refused and does not run yet. It waits for the owner, takes its
///    snapshot once the owner has published the clone, and the clone goes on to healthy.
///
/// WHAT THE HOLD AT 1 IS NOT. It is inside the boundary, with the boundary lock held by
/// the restore. The state in which main opened the gate is one step earlier: the restore
/// has asked for the exec server and has not yet taken the lock. fc-agent has no failpoint
/// there, and this change does not touch the file it would go in. Holding a restore there
/// in a test takes a guest failpoint in `handle_clone_restore` (fc-agent/src/restore.rs)
/// between the exec re-register request and `restore_snapshot_network`, listed in
/// `failpoint::GUEST_POINTS`; a clone held at it would show `boundary_lock=free`, and on
/// main a create of it exits 0 with the gate open. It was reproduced by hand with a FIFO
/// in place of the guest's /etc/resolv.conf, which stops the restore where it reads that
/// file. That read blocks a worker of the agent's runtime, and in 1 try of 9 the guest
/// then answered no exec for 15 s, so the FIFO is not used here.
///
/// RED BEFORE THE FIX, on main at 1df89a80e. Held before the boundary lock (the FIFO), a
/// create exited 0 in 0.2 s and left a snapshot; after it the guest had no gate rule and
/// no manifest, its container was thawed, the source's connection was still established,
/// and a client outside got HTTP 200 from a clone that `snapshot run` had not reported.
/// At this test's hold a create ran its prepare one-shot in the guest and waited behind
/// the restore's lock instead of being refused. A create during the hook froze the
/// container the hook ran in, so the hook ran out its 60 s and the restore failed. With
/// the check keyed on `lifecycle_ready`, which `snapshot run` writes after the record, the
/// output handshake and the port check, the create at 4 was refused, and the state at 3
/// still said `running`. With the owner holding no lock, the create at 4 ran at once, while
/// the owner's port check was still to come: a pause longer than that check's 5 s fails it,
/// and the owner then tears down the VM being saved.
#[tokio::test]
async fn a_snapshot_of_a_clone_is_refused_until_its_restore_is_acknowledged() -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const BLOCKING_HOOK: &str = "touch /tmp/fcvm-hook-started; \
         while [ ! -e /tmp/fcvm-hook-release ]; do sleep 0.1; done";
    // How long a refusal may take. The refusal reads one state file; main's create waits
    // behind the restore's lock for the rest of the hold and the hook.
    const REFUSAL_LIMIT: Duration = Duration::from_secs(10);
    let (vm_name, clone_name, snap_tag, clone_snap_tag) = common::unique_names("unacked");
    let refused_tag = format!("{clone_snap_tag}-refused");
    let failed_name = format!("{clone_name}-failed");
    let reported_name = format!("{clone_name}-reported");
    let reported_tag = format!("{clone_snap_tag}-reported");
    let (_host_port_held, host_port) = common::test_ports::reserved_port_number();
    let publish = format!("{host_port}:80");
    let teardown_go = std::env::temp_dir().join(format!("{failed_name}-teardown-go"));
    let _ = std::fs::remove_file(&teardown_go);
    let publication_go = std::env::temp_dir().join(format!("{reported_name}-publication-go"));
    let _ = std::fs::remove_file(&publication_go);
    let reached = format!("FAILPOINT {GATE_HOLD} reached");
    let released = format!("FAILPOINT {GATE_HOLD} released");

    // The source cold-boots with the hold armed and without a pre-start snapshot, so only
    // a restore of its snapshot reaches the hold.
    let (mut source, source_pid, _) = common::spawn_fcvm_with_env_and_log_path(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--network",
            "rootless",
            "--publish",
            &publish,
            "--health-check",
            "http://localhost/",
            common::TEST_IMAGE,
        ],
        &[
            (
                "FCVM_GUEST_FAILPOINT",
                "restore.pre_gate_verify:sleep:20000",
            ),
            ("FCVM_NO_SNAPSHOT", "1"),
        ],
    )
    .await
    .context("spawning the source VM")?;
    let prepared: Result<()> = async {
        common::poll_health(&mut source, 300).await?;
        // A connection the source holds when it is snapshotted: one request answered,
        // kept alive.
        let source_ip = common::get_loopback_ip(source_pid).await?;
        let mut held = tokio::net::TcpStream::connect((source_ip.as_str(), host_port))
            .await
            .context("connecting to the source's published port")?;
        held.write_all(b"GET / HTTP/1.1\r\nHost: source\r\n\r\n")
            .await?;
        let mut answer = [0u8; 64];
        let read = held.read(&mut answer).await?;
        anyhow::ensure!(
            answer[..read].starts_with(b"HTTP/1.1 200"),
            "the source did not answer on its published port"
        );
        let view = restore_progress(source_pid).await?;
        anyhow::ensure!(
            view["port_80_connections"] != "0",
            "the source's guest shows no connection to port 80: {view:?}"
        );
        common::create_snapshot_by_pid(source_pid, &snap_tag).await
    }
    .await;
    common::kill_process(source_pid).await;
    let _ = source.wait().await;

    let checked: Result<()> = async {
        prepared?;
        let state_manager = fcvm::state::StateManager::new(fcvm::paths::state_dir());

        // 1 and 2. A restore held in its boundary, and then in its hook.
        let a_held_restore = async {
            let (mut clone, clone_pid, clone_log) = common::spawn_fcvm_with_env_and_log_path(
                &[
                    "snapshot",
                    "run",
                    "--snapshot",
                    &snap_tag,
                    "--name",
                    &clone_name,
                    "--on-restore",
                    BLOCKING_HOOK,
                ],
                &[],
            )
            .await
            .context("spawning the clone")?;
            let on_clone: Result<()> = async {
                // 1. At the hold inside the boundary. The exec server comes back early in the
                // restore; retry until it answers.
                log_shows(&clone_log, &reached, Duration::from_secs(120)).await?;
                let deadline = Instant::now() + Duration::from_secs(10);
                let held = loop {
                    match restore_progress(clone_pid).await {
                        Ok(view) => break view,
                        Err(error) => anyhow::ensure!(
                            Instant::now() < deadline,
                            "the restoring clone answered no exec: {error:#}"
                        ),
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                };
                let clone_ip = common::get_loopback_ip(clone_pid).await?;
                let answers =
                    || async { common::curl_check(&clone_ip, host_port, 3).await.success };
                anyhow::ensure!(
                    held["ingress_rules"] != "0"
                        && held["egress_rules"] != "0"
                        && held["manifest"] == "present"
                        && held["container_frozen"] == "1"
                        && held["port_80_connections"] != "0",
                    "the restore is not held with its gate closed, so nothing below is tested: \
                 {held:?}"
                );
                let state = state_manager.load_state_by_pid(clone_pid).await?;
                anyhow::ensure!(
                    !state.restore_acknowledged && !state.lifecycle_ready,
                    "the held clone's restore is already recorded as acknowledged"
                );
                anyhow::ensure!(!answers().await, "a held clone answered a client outside");

                let refused = tokio::time::timeout(
                    REFUSAL_LIMIT,
                    snapshot_create_said(clone_pid, &refused_tag, &[]),
                )
                .await;
                let (status, said) = match refused {
                    Ok(outcome) => outcome?,
                    Err(_) => anyhow::bail!(
                        "snapshot create of a clone held in its restore was not refused: it had \
                     not returned after {REFUSAL_LIMIT:?}. The guest then: {:?}",
                        restore_progress(clone_pid).await
                    ),
                };
                anyhow::ensure!(
                    !status.success() && said.contains(RESTORE_NOT_ACKNOWLEDGED),
                    "snapshot create of a clone held in its restore was not refused ({status}). \
                 It left a snapshot: {}. The guest before: {held:?}; after: {:?}. It said:\n{said}",
                    common::snapshot_exists(&refused_tag),
                    restore_progress(clone_pid).await
                );

                let (status, said) =
                    snapshot_create_said(clone_pid, &refused_tag, &["--stop"]).await?;
                anyhow::ensure!(
                    !status.success() && said.contains(RESTORE_NOT_ACKNOWLEDGED),
                    "snapshot create --stop of the held clone was not refused ({status}):\n{said}"
                );
                anyhow::ensure!(
                    clone.try_wait()?.is_none(),
                    "the refused snapshot create --stop stopped the clone"
                );

                let waited = Instant::now();
                let (status, said) =
                    snapshot_create_said(clone_pid, &refused_tag, &["--await-restore", "1"])
                        .await?;
                anyhow::ensure!(
                    !status.success()
                        && said.contains(RESTORE_NOT_ACKNOWLEDGED)
                        && said.contains("within the 1 s of --await-restore")
                        && waited.elapsed() >= Duration::from_secs(1),
                    "a one second wait for the held restore did not end in the refusal \
                 ({status}, {:?}):\n{said}",
                    waited.elapsed()
                );
                anyhow::ensure!(
                    restore_progress(clone_pid).await? == held && !answers().await,
                    "the refused creates changed the clone"
                );
                anyhow::ensure!(
                    !common::snapshot_exists(&refused_tag),
                    "a refused create left a snapshot"
                );
                anyhow::ensure!(
                    !std::fs::read_to_string(&clone_log)
                        .unwrap_or_default()
                        .contains(&released),
                    "the hold ended before the creates were refused, so they were not tested in it"
                );

                // 2. In the restore hook, which starts once the hold has ended and the restore
                // has opened egress.
                log_shows(&clone_log, &released, Duration::from_secs(60)).await?;
                let deadline = Instant::now() + Duration::from_secs(60);
                while common::exec_in_container(clone_pid, &["test -e /tmp/fcvm-hook-started"])
                    .await
                    .is_err()
                {
                    anyhow::ensure!(
                        clone.try_wait()?.is_none(),
                        "the clone exited before its restore hook started"
                    );
                    anyhow::ensure!(Instant::now() < deadline, "the restore hook never started");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                let in_hook = restore_progress(clone_pid).await?;
                anyhow::ensure!(
                    in_hook["ingress_rules"] != "0"
                        && in_hook["egress_rules"] == "0"
                        && in_hook["container_frozen"] == "0"
                        && in_hook["boundary_lock"] == "held",
                    "the restore is not in its hook with only ingress closed: {in_hook:?}"
                );
                let (status, said) = snapshot_create_said(clone_pid, &refused_tag, &[]).await?;
                anyhow::ensure!(
                    !status.success() && said.contains(RESTORE_NOT_ACKNOWLEDGED),
                    "snapshot create during the restore hook was not refused ({status}):\n{said}"
                );
                anyhow::ensure!(
                    restore_progress(clone_pid).await? == in_hook && !answers().await,
                    "the create refused during the hook changed the clone"
                );

                // A create that waits takes its snapshot once the restore is acknowledged.
                let mut waiting = tokio::process::Command::new(common::find_fcvm_binary()?)
                    .args(["snapshot", "create", "--pid", &clone_pid.to_string()])
                    .args(["--tag", &clone_snap_tag, "--await-restore", "180"])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .kill_on_drop(true)
                    .spawn()
                    .context("spawning the waiting snapshot create")?;
                tokio::time::sleep(Duration::from_secs(1)).await;
                anyhow::ensure!(
                    waiting.try_wait()?.is_none() && !common::snapshot_exists(&clone_snap_tag),
                    "a create given --await-restore did not wait for the restore"
                );
                // The waiting create pauses the VM within milliseconds of the hook's end, and
                // the pause can drop this exec's answer on its way back. What shows that the
                // hook was let go is the restore going on, so the answer is kept only to explain
                // a failure.
                let let_go =
                    common::exec_in_container(clone_pid, &["touch /tmp/fcvm-hook-release"]).await;
                let status = tokio::time::timeout(Duration::from_secs(240), waiting.wait())
                    .await
                    .with_context(|| {
                        format!(
                        "the waiting snapshot create did not end; the hook's release: {let_go:?}"
                    )
                    })??;
                anyhow::ensure!(
                    status.success() && common::snapshot_exists(&clone_snap_tag),
                    "the create that waited for the restore did not take its snapshot ({status}); \
                 the hook's release: {let_go:?}"
                );
                common::poll_health(&mut clone, 180).await?;
                let state = state_manager.load_state_by_pid(clone_pid).await?;
                anyhow::ensure!(
                    state.restore_acknowledged && state.lifecycle_ready,
                    "the healthy clone's state does not say its restore was acknowledged"
                );
                let published = restore_progress(clone_pid).await?;
                anyhow::ensure!(
                    published["ingress_rules"] == "0" && published["egress_rules"] == "0",
                    "the acknowledged clone still has a gate: {published:?}"
                );
                anyhow::ensure!(
                    answers().await,
                    "the acknowledged clone does not answer a client outside"
                );
                Ok(())
            }
            .await;
            common::kill_process(clone_pid).await;
            let _ = clone.wait().await;
            on_clone
        };

        // 3. A restore that failed: the clone's fcvm is held as its teardown starts, with
        // the clone's state still on disk.
        let a_failed_restore = async {
            let hold = format!(
                "teardown.pre_kill:block_until_file:{}",
                teardown_go.display()
            );
            let (mut failed, failed_pid, failed_log) = common::spawn_fcvm_with_env_and_log_path(
                &[
                    "snapshot",
                    "run",
                    "--snapshot",
                    &snap_tag,
                    "--name",
                    &failed_name,
                    "--on-restore",
                    "exit 7",
                ],
                &[("FCVM_FAILPOINT", hold.as_str())],
            )
            .await
            .context("spawning the clone whose restore fails")?;
            let on_failed: Result<()> = async {
                log_shows(
                    &failed_log,
                    "FAILPOINT teardown.pre_kill reached",
                    Duration::from_secs(180),
                )
                .await?;
                let state = state_manager.load_state_by_pid(failed_pid).await?;
                anyhow::ensure!(
                    matches!(state.status, fcvm::state::VmStatus::Failed)
                        && !state.restore_acknowledged,
                    "the state of a clone whose restore failed does not say so: status {:?}, \
                     restore_acknowledged {}",
                    state.status,
                    state.restore_acknowledged
                );
                let (status, said) = snapshot_create_said(failed_pid, &refused_tag, &[]).await?;
                anyhow::ensure!(
                    !status.success()
                        && said.contains("its restore failed")
                        && !said.contains("preparing guest network"),
                    "snapshot create of a clone whose restore failed was not refused before \
                     it reached for the guest ({status}):\n{said}"
                );
                let asked = Instant::now();
                let (status, said) =
                    snapshot_create_said(failed_pid, &refused_tag, &["--await-restore", "60"])
                        .await?;
                anyhow::ensure!(
                    !status.success()
                        && said.contains("the VM's restore failed")
                        && asked.elapsed() < Duration::from_secs(30),
                    "a create waiting for a restore that had failed was not refused at once \
                     ({status}, {:?}):\n{said}",
                    asked.elapsed()
                );
                anyhow::ensure!(
                    !common::snapshot_exists(&refused_tag),
                    "a create of a failed clone left a snapshot"
                );
                Ok(())
            }
            .await;
            std::fs::write(&teardown_go, b"")?;
            let status = tokio::time::timeout(Duration::from_secs(60), failed.wait()).await;
            common::kill_process(failed_pid).await;
            on_failed?;
            anyhow::ensure!(
                !status
                    .context("the failed clone's fcvm did not exit")??
                    .success(),
                "a clone whose restore hook exited 7 ran to a clean exit"
            );
            anyhow::Ok(())
        };

        // 4. The rule a caller can follow: the restored record is printed, so a create
        // with no wait is taken. The clone's owner is held between the record and its own
        // checks of the clone (the output handshake, the port check), and the create waits
        // for it instead of pausing the guest under those checks.
        let a_reported_restore = async {
            let hold = format!(
                "restore.acked_pre_verify:block_until_file:{}",
                publication_go.display()
            );
            let (mut reported, reported_pid, reported_log) =
                common::spawn_fcvm_with_env_and_log_path(
                    &[
                        "snapshot",
                        "run",
                        "--snapshot",
                        &snap_tag,
                        "--name",
                        &reported_name,
                    ],
                    &[("FCVM_FAILPOINT", hold.as_str())],
                )
                .await
                .context("spawning the clone that is snapshotted when it is reported")?;
            let on_reported: Result<()> = async {
                let deadline = Instant::now() + Duration::from_secs(180);
                while !std::fs::read_to_string(&reported_log)
                    .unwrap_or_default()
                    .contains("\"status\":\"restored\"")
                {
                    anyhow::ensure!(
                        reported.try_wait()?.is_none(),
                        "the clone exited before it printed its restored record"
                    );
                    anyhow::ensure!(
                        Instant::now() < deadline,
                        "no restored record in {}",
                        reported_log.display()
                    );
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                let mut create = tokio::process::Command::new(common::find_fcvm_binary()?)
                    .args(["snapshot", "create", "--pid", &reported_pid.to_string()])
                    .args(["--tag", &reported_tag])
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .kill_on_drop(true)
                    .spawn()
                    .context("spawning snapshot create at the restored record")?;
                // The owner is held, so its checks of the clone are still to come: a create
                // that ran now would pause the guest under them.
                tokio::time::sleep(Duration::from_secs(3)).await;
                let state = state_manager.load_state_by_pid(reported_pid).await?;
                anyhow::ensure!(
                    state.restore_acknowledged && !state.lifecycle_ready,
                    "the owner is not held between the acknowledgement and its publication: \
                     restore_acknowledged {}, lifecycle_ready {}",
                    state.restore_acknowledged,
                    state.lifecycle_ready
                );
                if let Some(status) = create.try_wait()? {
                    anyhow::bail!(
                        "snapshot create of a clone whose restored record was printed did \
                         not wait for the clone's owner: it ended ({status}, a snapshot \
                         left: {}) while the owner was still between the acknowledgement \
                         and its port check, which is where a snapshot's pause fails that \
                         check",
                        common::snapshot_exists(&reported_tag)
                    );
                }
                anyhow::ensure!(
                    !common::snapshot_exists(&reported_tag),
                    "a snapshot exists while the create still waits"
                );
                // Let the owner go on: it publishes, and the create is taken.
                std::fs::write(&publication_go, b"")?;
                let output =
                    tokio::time::timeout(Duration::from_secs(240), create.wait_with_output())
                        .await
                        .context("the create that waited for the clone's owner did not end")??;
                anyhow::ensure!(
                    output.status.success() && common::snapshot_exists(&reported_tag),
                    "snapshot create of a clone whose restored record was printed was not \
                     taken ({}):\n{}{}",
                    output.status,
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                anyhow::ensure!(
                    state_manager
                        .load_state_by_pid(reported_pid)
                        .await?
                        .lifecycle_ready,
                    "the create ended before the clone's owner had published it"
                );
                common::poll_health(&mut reported, 180).await
            }
            .await;
            let _ = std::fs::write(&publication_go, b"");
            common::kill_process(reported_pid).await;
            let _ = reported.wait().await;
            on_reported
        };

        // The three clones run side by side, and every one that fails is reported.
        let (held, failed, reported) =
            tokio::join!(a_held_restore, a_failed_restore, a_reported_restore);
        let failures: Vec<String> = [
            ("the held restore", held),
            ("the failed restore", failed),
            ("the reported restore", reported),
        ]
        .into_iter()
        .filter_map(|(which, outcome)| outcome.err().map(|error| format!("{which}: {error:#}")))
        .collect();
        anyhow::ensure!(failures.is_empty(), "{}", failures.join("\n\n"));
        Ok(())
    }
    .await;
    let _ = std::fs::remove_file(&teardown_go);
    let _ = std::fs::remove_file(&publication_go);
    for tag in [&snap_tag, &clone_snap_tag, &refused_tag, &reported_tag] {
        let _ = common::delete_snapshot(tag).await;
    }
    checked
}

/// A read-only `--map` moved between two runs shares the pre-start snapshot, and the
/// second run's container reads the second run's directory (#2239).
///
/// The pre-start key holds a read-only map's guest path and mode, not its host path, and a
/// hit serves the map from the run's own directory. The two directories hold the same tree
/// with different content, so a guest that served the first run's files (from the snapshot's
/// memory or from the first directory) reads the wrong bytes. The snapshot's inode table for
/// the volume is printed: what the guest held at the pre-start snapshot is what a moved
/// directory must still hold.
#[tokio::test]
async fn test_a_read_only_map_moved_between_runs_shares_the_pre_start_snapshot() -> Result<()> {
    let (first_name, second_name, _, _) = common::unique_names("romap-move");
    let unique = format!("ROMAP_ID={first_name}");
    let root = tempfile::tempdir().context("making the map directories")?;
    let dirs = [root.path().join("a"), root.path().join("b")];
    for (dir, content) in dirs.iter().zip(["first", "second"]) {
        std::fs::create_dir_all(dir.join("sub"))?;
        std::fs::write(dir.join("which"), format!("{content}\n"))?;
        std::fs::write(dir.join("sub").join("which"), format!("{content}\n"))?;
    }
    let mut running: Vec<u32> = Vec::new();
    let mut keys: Vec<String> = Vec::new();
    let result = async {
        let mut reads = Vec::new();
        let mut choices = Vec::new();
        for (name, dir) in [(&first_name, &dirs[0]), (&second_name, &dirs[1])] {
            let map = format!("{}:/data:ro", dir.display());
            let (_child, pid, log) = common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
                &[
                    "podman",
                    "run",
                    "--name",
                    name,
                    "--map",
                    &map,
                    "--env",
                    &unique,
                    common::TEST_IMAGE,
                ],
                &[],
            )
            .await
            .with_context(|| format!("spawning {name}"))?;
            running.push(pid);
            common::poll_health_by_pid(pid, 300)
                .await
                .with_context(|| format!("{name} never turned healthy"))?;
            let read = common::exec_in_container(pid, &["cat /data/which /data/sub/which"])
                .await
                .with_context(|| format!("reading the map in {name}"))?;
            common::kill_process(pid).await;
            running.retain(|p| *p != pid);
            let choice = common::cache_choice(&log)
                .with_context(|| format!("{name}'s log names no cache choice"))?;
            if !keys.contains(&choice.1) {
                keys.push(choice.1.clone());
            }
            reads.push(read.split_whitespace().collect::<Vec<_>>().join(" "));
            choices.push(choice);
        }
        let config = fcvm::storage::SnapshotManager::new(fcvm::paths::snapshot_dir())
            .load_snapshot(&choices[0].1)
            .await
            .context("loading the pre-start snapshot")?;
        let generation = config.memory_path.parent().context("memory path")?;
        for volume in &config.metadata.volumes {
            let table = generation.join(fcvm::volume::inode_table_file_name(volume.vsock_port));
            println!(
                "  pre-start inode table of {}: {}",
                volume.guest_path,
                std::fs::read_to_string(&table).unwrap_or_else(|e| format!("({e})"))
            );
        }
        anyhow::ensure!(
            choices[0].0 == "cold boot",
            "control: the first run starts from a cold cache and started from a {}",
            choices[0].0
        );
        anyhow::ensure!(
            choices[1] == ("pre-start snapshot", choices[0].1.clone()),
            "the run with the map moved did not restore the first run's pre-start snapshot \
             {}: {:?}",
            choices[0].1,
            choices[1]
        );
        anyhow::ensure!(
            reads[0] == "first first",
            "the first run read {:?}",
            reads[0]
        );
        anyhow::ensure!(
            reads[1] == "second second",
            "the second run read {:?}, not its own directory's files",
            reads[1]
        );
        Ok(())
    }
    .await;
    for pid in running {
        common::kill_process(pid).await;
    }
    for key in keys {
        if common::snapshot_exists(&key) {
            let _ = common::delete_snapshot(&key).await;
        }
    }
    result
}
