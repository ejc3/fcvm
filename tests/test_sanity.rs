//! Sanity integration test - verifies basic VM startup and health checks
//!
//! Uses common::spawn_fcvm() to prevent pipe buffer deadlock.
//! See CLAUDE.md "Pipe Buffer Deadlock in Tests" for details.

#![cfg(feature = "integration-fast")]

mod common;

use anyhow::{Context, Result};

#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_sanity_bridged() -> Result<()> {
    sanity_test_impl("bridged").await
}

#[tokio::test]
async fn test_sanity_rootless() -> Result<()> {
    sanity_test_impl("rootless").await
}

#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_sanity_routed() -> Result<()> {
    sanity_test_impl("routed").await
}

/// Each vCPU's enabled SGIs and PPIs as KVM holds them, written out as GICR_ISENABLER0:
/// the E flag of the first 32 interrupts in debugfs `vgic-state`. Needs root. KVM names a
/// VM's debugfs directory after the thread that created it and the VM's descriptor.
#[cfg(all(feature = "privileged-tests", target_arch = "aarch64"))]
fn kvm_enabled_private_interrupts(fcvm_pid: u32) -> Result<Vec<u32>> {
    let vmm = common::firecracker_child_of(fcvm_pid).context("fcvm has no Firecracker child")?;
    let threads: Vec<String> = std::fs::read_dir(format!("/proc/{vmm}/task"))?
        .filter_map(|task| Some(task.ok()?.file_name().to_string_lossy().into_owned()))
        .collect();
    let dir = std::fs::read_dir("/sys/kernel/debug/kvm")
        .context("reading /sys/kernel/debug/kvm (is debugfs mounted, and is this root?)")?
        .filter_map(|entry| entry.ok())
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .split_once('-')
                .is_some_and(|(thread, _)| threads.iter().any(|t| t == thread))
        })
        .with_context(|| format!("no KVM debugfs directory for Firecracker {vmm}"))?;
    let state = std::fs::read_to_string(dir.path().join("vgic-state"))?;
    let mut enabled: Vec<u32> = Vec::new();
    for line in state.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        match fields.as_slice() {
            ["VCPU", ..] => enabled.push(0),
            // TYP ID TGT_ID PLAEHCG ...
            ["SGI" | "PPI", id, _, flags, ..] if flags.len() == 7 => {
                if flags.as_bytes()[3] == b'1' {
                    *enabled
                        .last_mut()
                        .context("an interrupt row before the first VCPU header")? |=
                        1 << id.parse::<u32>()?;
                }
            }
            _ => {}
        }
    }
    anyhow::ensure!(!enabled.is_empty(), "no vCPU in {}", dir.path().display());
    Ok(enabled)
}

/// #2172: Firecracker's arm64 restore wrote the saved enable bits to GICR_ICENABLER0 and
/// then to GICR_ISENABLER0, which leaves `current | saved`. KVM creates a vCPU with its
/// sixteen SGIs enabled, so every SGI the guest had disabled came back enabled: SGIs 8 to
/// 15 of an online CPU, and all sixteen of a CPU the guest had taken offline.
///
/// The guest takes CPU 1 offline, so the two vCPUs' enables differ and vCPU 1 has none.
/// KVM's own state of a clone has to equal the source's, vCPU by vCPU.
#[cfg(all(feature = "privileged-tests", target_arch = "aarch64"))]
#[tokio::test]
async fn test_restore_keeps_each_vcpus_enabled_interrupts() -> Result<()> {
    use std::time::Duration;

    let (vm_name, clone_name, tag, _) = common::unique_names("gic-enables");
    // Cold boot: the source's state is then what the guest made it, not what an earlier
    // restore left.
    let (_child, pid) = common::spawn_fcvm_with_env(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--cpu",
            "2",
            common::TEST_IMAGE,
        ],
        &[("FCVM_NO_SNAPSHOT", "1")],
    )
    .await?;
    let result = async {
        common::poll_health_by_pid(pid, 240).await?;
        let online = common::exec_in_vm(
            pid,
            &["echo 0 > /sys/devices/system/cpu/cpu1/online; cat /sys/devices/system/cpu/online"],
        )
        .await?;
        anyhow::ensure!(
            online.trim() == "0",
            "guest CPU 1 did not go offline: {online}"
        );
        let source = kvm_enabled_private_interrupts(pid)?;
        anyhow::ensure!(
            source.len() == 2 && source[0] & (1 << 27) != 0 && source[1] == 0,
            "the source's vCPU 0 should have its timer interrupt enabled and its offline \
             vCPU 1 nothing: {source:#010x?}"
        );

        tokio::time::timeout(
            Duration::from_secs(120),
            common::create_snapshot_by_pid(pid, &tag),
        )
        .await
        .context("snapshot create timed out")??;
        let (_clone, clone_pid) =
            common::spawn_fcvm(&["snapshot", "run", "--snapshot", &tag, "--name", &clone_name])
                .await?;
        let clone = async {
            common::poll_health_by_pid(clone_pid, 120).await?;
            let restored = kvm_enabled_private_interrupts(clone_pid)?;
            anyhow::ensure!(
                restored == source,
                "the clone's enabled SGIs and PPIs (GICR_ISENABLER0 per vCPU) are \
                 {restored:#010x?}, and the source's were {source:#010x?}"
            );
            Ok(())
        }
        .await;
        common::kill_process(clone_pid).await;
        clone
    }
    .await;
    common::kill_process(pid).await;
    let _ = std::fs::remove_dir_all(fcvm::paths::snapshot_dir().join(&tag));
    result
}

async fn sanity_test_impl(network: &str) -> Result<()> {
    use std::time::Duration;

    println!("\nfcvm sanity test (network: {})", network);
    println!("================");
    println!("Starting a single VM to verify health checks work");

    // Start the VM using spawn_fcvm helper (uses Stdio::inherit to prevent deadlock)
    println!("Starting VM...");
    let (vm_name, _, _, _) = common::unique_names(&format!("sanity-{}", network));
    let (mut child, fcvm_pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        network,
        common::TEST_IMAGE,
    ])
    .await
    .context("spawning fcvm podman run")?;
    println!("  fcvm process started (PID: {})", fcvm_pid);

    println!("  Waiting for VM to become healthy...");

    // Spawn health check task
    // Use 300 second timeout to account for rootfs creation on first run
    // (cloud image download ~7s, virt-customize ~10-60s, extraction ~30s, packages ~60s)
    let health_task = tokio::spawn(common::poll_health_by_pid(fcvm_pid, 300));

    // Monitor process for unexpected exits
    let monitor_task: tokio::task::JoinHandle<Result<(), anyhow::Error>> =
        tokio::spawn(async move {
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        return Err(anyhow::anyhow!(
                            "fcvm process exited unexpectedly with status: {}",
                            status
                        ));
                    }
                    Ok(None) => {
                        // Still running
                    }
                    Err(e) => {
                        return Err(anyhow::anyhow!("Failed to check process status: {}", e));
                    }
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });

    // Wait for either health check or process exit
    let result = tokio::select! {
        health_result = health_task => {
            match health_result {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(e)) => Err(e),
                Err(e) => Err(anyhow::anyhow!("Health check task panicked: {}", e)),
            }
        }
        monitor_result = monitor_task => {
            match monitor_result {
                Ok(Err(e)) => Err(e),
                Ok(Ok(_)) => unreachable!("Monitor task should never return Ok"),
                Err(e) => Err(anyhow::anyhow!("Monitor task panicked: {}", e)),
            }
        }
    };

    // Cleanup
    println!("  Stopping fcvm process...");
    common::kill_process(fcvm_pid).await;

    // Print result
    match &result {
        Ok(_) => {
            println!("✅ SANITY TEST PASSED!");
            println!("  Health checks are working correctly!");
        }
        Err(e) => {
            println!("❌ SANITY TEST FAILED!");
            println!("  Error: {}", e);
        }
    }

    result
}

/// A VM's guest memory starts out of automatic NUMA balancing: fcvm asks Firecracker to bind
/// it MPOL_LOCAL for `NUMA_BALANCING_AFTER_SECS` after creating or restoring it
/// (`--numa-balancing-after-secs`), so `/proc/<firecracker>/numa_maps` reports the guest
/// memory's policy as `local` for that long, and as `default` without the flag.
///
/// The policy returns to `default` when the window ends, so this polls from the spawn and
/// passes at the first `local` it reads. It does not wait for the VM to turn healthy: on a
/// host where that takes longer than the window, a read taken afterwards finds `default` in a
/// correct build. It gives up after 100 s, before nextest ends a test of the default profile
/// (120 s), so a build without the window fails with what was read, not as a timeout.
#[tokio::test]
async fn a_new_vms_guest_memory_starts_out_of_numa_balancing() -> Result<()> {
    use std::time::{Duration, Instant};

    let (vm_name, _, _, _) = common::unique_names("numa-window");
    let (mut child, fcvm_pid) =
        common::spawn_fcvm(&["podman", "run", "--name", &vm_name, common::TEST_IMAGE])
            .await
            .context("spawning fcvm podman run")?;
    let result = async {
        let deadline = Instant::now() + Duration::from_secs(100);
        let mut last_read = None;
        loop {
            if let Some(status) = child.try_wait()? {
                anyhow::bail!(
                    "fcvm exited ({status}) before its guest memory's policy read `local` \
                     (last read: {last_read:?})"
                );
            }
            let read = common::firecracker_child_of(fcvm_pid)
                .and_then(common::largest_mapping_numa_policy);
            if let Some((policy, _)) = read {
                if policy == "local" {
                    return Ok(());
                }
                last_read = Some(policy);
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "the guest memory's policy never read `local` in the 100 s after the spawn \
                 (last read: {last_read:?}), so NUMA balancing scans it from the start"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    .await;
    common::kill_process(fcvm_pid).await;
    result
}

/// A drive on a local file reads ahead 128 KiB in the guest. Firecracker offers such a drive
/// the default I/O topology, whose optimal I/O size is 64 KiB, and the guest kernel sets a
/// queue's readahead to twice the optimal I/O size when there is one. Without a topology the
/// guest reads ahead 2 x max_sectors_kb (8 MiB), and in a small guest a fault on a mapped file
/// then reads up to 8 MiB around itself and pushes out pages the guest uses, which every clone
/// of its snapshot reads back from the host. Every drive of this VM is a file on the host's
/// local store. A drive on FUSE or NFS (a nested guest's) is offered no topology and keeps the
/// 8 MiB readahead (rootfs-config.toml, `[firecracker]`).
#[tokio::test]
async fn a_drive_on_a_local_file_reads_ahead_128_kib() -> Result<()> {
    let (vm_name, _, _, _) = common::unique_names("drive-topology");
    let (_child, fcvm_pid) =
        common::spawn_fcvm(&["podman", "run", "--name", &vm_name, common::TEST_IMAGE])
            .await
            .context("spawning fcvm podman run")?;
    let result = async {
        common::poll_health_by_pid(fcvm_pid, 300).await?;
        let out = common::exec_in_vm(
            fcvm_pid,
            &["for q in /sys/block/vd*/queue; do \
               echo \"$q $(cat $q/optimal_io_size) $(cat $q/read_ahead_kb) $(cat $q/max_sectors_kb)\"; \
               done"],
        )
        .await?;
        let mut drives = 0;
        for line in out.lines().filter(|l| l.starts_with("/sys/block/")) {
            let f: Vec<&str> = line.split_whitespace().collect();
            anyhow::ensure!(f.len() == 4, "unexpected queue line {line:?} in {out:?}");
            let (opt, ra, max): (u64, u64, u64) = (f[1].parse()?, f[2].parse()?, f[3].parse()?);
            anyhow::ensure!(
                opt == 65536 && ra == 128,
                "{}: optimal_io_size {opt}, read_ahead_kb {ra}, max_sectors_kb {max}: a drive on a \
                 local file should be offered the default topology (optimal_io_size 65536) and \
                 read ahead 128 KiB",
                f[0]
            );
            drives += 1;
        }
        anyhow::ensure!(drives > 0, "no virtio block queue in the guest: {out:?}");
        Ok(())
    }
    .await;
    common::kill_process(fcvm_pid).await;
    result
}

/// Test that VM exits gracefully when container finishes (PSCI shutdown)
/// This tests the full shutdown path: container exit → fc-agent poweroff -f → PSCI SYSTEM_OFF → KVM exit
#[tokio::test]
async fn test_graceful_shutdown() -> Result<()> {
    use std::time::Duration;

    println!("\nGraceful shutdown test");
    println!("======================");
    println!("Verifies VM exits cleanly when container finishes (no SIGTERM)");

    let (vm_name, _, _, _) = common::unique_names("graceful");

    // Start VM with container that exits immediately (rootless mode)
    // Use public ECR image to avoid Docker Hub rate limits
    println!("Starting VM with container that exits immediately...");
    let (mut child, fcvm_pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        common::TEST_IMAGE, // nginx:alpine from ECR
        "true",             // Exit immediately with code 0
    ])
    .await
    .context("spawning fcvm")?;

    println!("  fcvm PID: {}", fcvm_pid);
    println!("  Waiting for VM to exit gracefully (max 60s)...");

    // Wait for process to exit on its own (NO kill!)
    let start = std::time::Instant::now();
    // With snapshots enabled, cache-ack wait adds ~30s to startup before
    // the container even runs, plus image load and PSCI shutdown time.
    let timeout = Duration::from_secs(120);

    loop {
        match child.try_wait()? {
            Some(status) => {
                let elapsed = start.elapsed();
                println!(
                    "  VM exited after {:.1}s with status: {}",
                    elapsed.as_secs_f32(),
                    status
                );

                if status.success() {
                    println!("✅ GRACEFUL SHUTDOWN PASSED!");
                    println!("  PSCI shutdown worked correctly");
                    return Ok(());
                } else {
                    anyhow::bail!("VM exited with non-zero status: {}", status);
                }
            }
            None => {
                if start.elapsed() > timeout {
                    // Kill the stuck process before failing
                    common::kill_process(fcvm_pid).await;
                    anyhow::bail!(
                        "VM did not exit within {}s - PSCI shutdown is broken!",
                        timeout.as_secs()
                    );
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}

/// Test Ftrace utility works for kernel tracing
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_ftrace_sanity() -> Result<()> {
    println!("\nTest Ftrace utility");
    println!("===================");

    // Create tracer
    let tracer = common::Ftrace::new().context("creating Ftrace")?;

    // List KVM events
    let events = tracer.list_kvm_events()?;
    println!("  Available KVM events: {}", events.len());
    assert!(!events.is_empty(), "Should have KVM events");
    assert!(
        events.iter().any(|e| e.contains("kvm_exit")),
        "Should have kvm_exit event"
    );

    // Enable some events
    tracer.enable_events(&["kvm:kvm_exit", "kvm:kvm_entry"])?;
    println!("  Enabled kvm_exit and kvm_entry events");

    // Start tracing
    tracer.start()?;

    // Run a quick VM to generate trace events
    let (vm_name, _, _, _) = common::unique_names("ftrace-test");
    let (mut child, _) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "bridged",
        common::TEST_IMAGE, // Use ECR to avoid Docker Hub rate limits
        "true",
    ])
    .await?;

    // Wait for exit — snapshot creation adds ~10-15s overhead (image pull + pause/resume)
    let _ = tokio::time::timeout(std::time::Duration::from_secs(120), child.wait()).await??;

    // Stop and read
    tracer.stop()?;
    let trace = tracer.read_grep("kvm_exit", 20)?;
    println!("  Trace output (last 20 kvm_exit lines):");
    for line in trace.lines().take(5) {
        println!("    {}", line);
    }

    assert!(
        trace.contains("kvm_exit"),
        "Should have captured kvm_exit events"
    );
    println!("✅ FTRACE SANITY PASSED!");
    Ok(())
}

/// Test trailing args syntax: fcvm podman run ... image cmd args
#[tokio::test]
async fn test_trailing_args_command() -> Result<()> {
    use std::time::Duration;

    println!("\nTest trailing args command syntax");
    println!("==================================");

    let (vm_name, _, _, _) = common::unique_names("trailing-args");

    // Use trailing args: image echo "test-marker-12345" (rootless mode)
    // Use ECR image to avoid Docker Hub rate limits
    let (mut child, fcvm_pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        common::TEST_IMAGE,
        "echo",
        "test-marker-12345",
    ])
    .await
    .context("spawning fcvm with trailing args")?;

    println!("  fcvm PID: {}", fcvm_pid);

    // Wait for exit — snapshot creation adds ~10-15s overhead (image pull + pause/resume)
    let status = tokio::time::timeout(Duration::from_secs(120), child.wait())
        .await
        .context("timeout waiting for VM")?
        .context("waiting for child")?;

    println!("  Exit status: {}", status);
    assert!(status.success(), "VM should exit successfully");
    println!("✅ TRAILING ARGS TEST PASSED!");
    Ok(())
}

/// P0.5 (#632): fc-agent fetches its boot plan over vsock instead of MMDS.
///
/// `FCVM_BOOTPLAN=vsock` forces the vsock boot-plan transport on Firecracker (the
/// transport Cloud Hypervisor requires, since it has no MMDS). This proves the path
/// end-to-end: the host serves the plan on the boot-plan vsock port, fc-agent reads it
/// and configures + runs the container. If vsock plan delivery were broken, fc-agent
/// would never receive its plan and the container would never run, so a clean exit is
/// definitive proof the vsock boot-plan works.
///
/// It also proves the forced-vsock run shares the snapshot cache (#806). Its pre-start
/// snapshot is cached under the same key an MMDS run computes, and a restore serves the
/// restore epoch on the boot-plan vsock listener on every backend, which is where the
/// restored agent's watcher reads it. So the second run, the SAME command with the normal
/// transport, must restore that snapshot and run the container. Both runs share a unique
/// echo token, so no other run can have populated their key.
///
/// RED BEFORE THE FIX: a forced-vsock run opted out of the cache, so the second run missed
/// and booted cold.
#[tokio::test]
async fn test_bootplan_over_vsock() -> Result<()> {
    use std::time::Duration;

    println!("\nTest boot plan over vsock (FCVM_BOOTPLAN=vsock)");
    println!("================================================");

    let (vm_vsock, vm_mmds, token, _) = common::unique_names("bootplan-vsock");

    // Run 1: forced vsock boot plan, a cache miss that creates the pre-start snapshot.
    let (mut child, fcvm_pid, log1) = common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
        &[
            "podman",
            "run",
            "--name",
            &vm_vsock,
            common::TEST_IMAGE,
            "echo",
            &token,
        ],
        &[("FCVM_BOOTPLAN", "vsock")],
    )
    .await
    .context("spawning fcvm with FCVM_BOOTPLAN=vsock")?;
    println!("  fcvm PID: {} (FCVM_BOOTPLAN=vsock)", fcvm_pid);
    let status = tokio::time::timeout(Duration::from_secs(120), child.wait())
        .await
        .context("timeout waiting for vsock-boot-plan VM")?
        .context("waiting for child")?;
    println!("  Run 1 (vsock) exit status: {}", status);
    assert!(
        status.success(),
        "VM should boot via the vsock boot-plan and run the container"
    );
    let first = std::fs::read_to_string(&log1)?;
    assert!(
        first.contains("Pre-start snapshot created successfully"),
        "the forced-vsock run did not cache its pre-start snapshot ({})",
        log1.display()
    );

    // Run 2: same command, normal transport. It must restore run 1's snapshot.
    let (mut child2, fcvm_pid2, log2) = common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
        &[
            "podman",
            "run",
            "--name",
            &vm_mmds,
            common::TEST_IMAGE,
            "echo",
            &token,
        ],
        &[],
    )
    .await
    .context("spawning normal-MMDS fcvm for the same command")?;
    println!("  fcvm PID: {} (normal MMDS, same key)", fcvm_pid2);
    let status2 = tokio::time::timeout(Duration::from_secs(120), child2.wait())
        .await
        .context("timeout waiting for the run that restores the forced-vsock snapshot")?
        .context("waiting for child2")?;
    println!("  Run 2 (MMDS) exit status: {}", status2);
    let second = std::fs::read_to_string(&log2)?;
    assert!(
        second.contains("Pre-start snapshot hit"),
        "the normal run did not restore the forced-vsock run's snapshot ({})",
        log2.display()
    );
    assert!(
        status2.success(),
        "restoring the forced-vsock run's snapshot must run the container ({})",
        log2.display()
    );
    println!("✅ VSOCK BOOT-PLAN + SHARED CACHE TEST PASSED!");
    Ok(())
}

/// P1 (#632): Cloud Hypervisor cold-boots and runs a container.
///
/// End-to-end proof of the `CloudHypervisorBackend`: cloud-hypervisor spawns, the VM is
/// created + booted via the REST API, fc-agent fetches its plan over vsock (CH has no
/// MMDS), and the container runs to completion. Rootless (no sudo). Requires a
/// cloud-hypervisor binary on PATH (or `FCVM_CLOUD_HYPERVISOR_BIN`); on aarch64 SVE hosts a
/// post-#8268 build is only needed for snapshots (P2), not for this cold boot.
#[tokio::test]
async fn test_cloud_hypervisor_cold_boot() -> Result<()> {
    use std::time::Duration;

    println!("\nTest Cloud Hypervisor cold boot (--hypervisor cloud-hypervisor)");
    println!("================================================================");

    // Cloud Hypervisor is an optional VMM backend. Gate on the SAME resolution fcvm uses
    // (FCVM_CLOUD_HYPERVISOR_BIN, else the build of the commit the config pins): when
    // resolvable (local dev, or CI after `fcvm setup --cloud-hypervisor`) the test runs and
    // its assertion is definitive; when absent, skip rather than fail. The binary must live
    // on a namespace-accessible path (the content-addressed assets_dir works, like the
    // firecracker fork binary), NOT a 0700 home dir, since the rootless user namespace
    // cannot exec a file owned by an unmapped uid.
    if !common::cloud_hypervisor_built()? {
        return Ok(());
    }

    let (vm_name, _, _, _) = common::unique_names("ch-coldboot");

    let (mut child, fcvm_pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--hypervisor",
        "cloud-hypervisor",
        common::TEST_IMAGE,
        "echo",
        "ch-cold-boot-ok",
    ])
    .await
    .context("spawning fcvm --hypervisor cloud-hypervisor")?;

    println!("  fcvm PID: {} (cloud-hypervisor)", fcvm_pid);

    let status = tokio::time::timeout(Duration::from_secs(180), child.wait())
        .await
        .context("timeout waiting for Cloud Hypervisor VM")?
        .context("waiting for child")?;

    println!("  Exit status: {}", status);
    assert!(
        status.success(),
        "Cloud Hypervisor should cold-boot and run the container to completion"
    );
    println!("✅ CLOUD HYPERVISOR COLD-BOOT TEST PASSED!");
    Ok(())
}

/// #806: `podman run --hypervisor cloud-hypervisor` uses the snapshot cache like a
/// Firecracker run. The first run of a command takes the pre-start snapshot; the second,
/// the same command, restores it and runs the container. A unique echo token makes the key
/// this test's own.
///
/// RED BEFORE THE FIX: a Cloud Hypervisor run opted out of the cache, so neither run took
/// or restored a snapshot.
#[tokio::test]
async fn test_cloud_hypervisor_podman_run_uses_the_snapshot_cache() -> Result<()> {
    if !common::cloud_hypervisor_built()? {
        return Ok(());
    }
    ch_cache_round_trip("ch-cache", &[]).await
}

/// The same with `--balloon`: the second run restores the snapshot and sets its own target
/// on the restored VM. RED BEFORE THE FIX: the Cloud Hypervisor restore refused any target,
/// so the second run failed once the cache was wired.
#[tokio::test]
async fn test_cloud_hypervisor_podman_run_with_a_balloon_uses_the_snapshot_cache() -> Result<()> {
    if !common::cloud_hypervisor_built()? {
        return Ok(());
    }
    ch_cache_round_trip("ch-cache-balloon", &["--balloon", "64"]).await
}

/// Two `podman run --hypervisor cloud-hypervisor` of one command with `extra` flags: the
/// first takes the pre-start snapshot, the second restores it and exits 0.
async fn ch_cache_round_trip(prefix: &str, extra: &[&str]) -> Result<()> {
    use std::time::Duration;
    let (first_name, second_name, token, _) = common::unique_names(prefix);
    let mut logs = Vec::new();
    for name in [&first_name, &second_name] {
        let mut args = vec![
            "podman",
            "run",
            "--name",
            name.as_str(),
            "--hypervisor",
            "cloud-hypervisor",
        ];
        args.extend_from_slice(extra);
        args.extend_from_slice(&[common::TEST_IMAGE, "echo", token.as_str()]);
        let (mut child, fcvm_pid, log) =
            common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(&args, &[])
                .await
                .context("spawning fcvm --hypervisor cloud-hypervisor")?;
        println!("  fcvm PID: {fcvm_pid} ({name})");
        let status = tokio::time::timeout(Duration::from_secs(240), child.wait())
            .await
            .context("timeout waiting for the Cloud Hypervisor VM")?
            .context("waiting for child")?;
        assert!(
            status.success(),
            "{name} failed: {status} ({})",
            log.display()
        );
        logs.push(log);
    }
    let first = std::fs::read_to_string(&logs[0])?;
    assert!(
        first.contains("Pre-start snapshot created successfully"),
        "the first Cloud Hypervisor run took no pre-start snapshot ({})",
        logs[0].display()
    );
    let second = std::fs::read_to_string(&logs[1])?;
    assert!(
        second.contains("Pre-start snapshot hit"),
        "the second Cloud Hypervisor run did not restore the first one's snapshot ({})",
        logs[1].display()
    );
    Ok(())
}

/// #806: a Cloud Hypervisor guest keeps the kernel's `eth0` for its PCI virtio-net NIC.
/// fc-agent and fcvm configure the guest's network by that name (IPv6 address and route,
/// the gateway's neighbour entry, the snapshot gate) and the rootfs's networkd unit matches
/// `Name=eth0`; udev's predictable naming renamed the NIC to `enp0s<slot>` before CH boots
/// passed `net.ifnames=0`. The container shares the guest's network namespace
/// (`--network=host`), so it lists the guest's interfaces.
#[tokio::test]
async fn test_cloud_hypervisor_guest_nic_is_eth0() -> Result<()> {
    use std::time::Duration;

    if !common::cloud_hypervisor_built()? {
        return Ok(());
    }
    let (vm_name, _, _, _) = common::unique_names("ch-nic");
    let marker = format!("nics-{vm_name}:");
    let script = format!("echo {marker}$(ls /sys/class/net | tr '\\n' ,)");
    let (mut child, fcvm_pid, log_path) = common::spawn_fcvm_with_log_path(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--hypervisor",
            "cloud-hypervisor",
            common::TEST_IMAGE,
            "sh",
            "-c",
            &script,
        ],
        &vm_name,
    )
    .await
    .context("spawning fcvm --hypervisor cloud-hypervisor")?;
    println!("  fcvm PID: {fcvm_pid} (cloud-hypervisor)");
    let status = tokio::time::timeout(Duration::from_secs(180), child.wait())
        .await
        .context("timeout waiting for Cloud Hypervisor VM")?
        .context("waiting for child")?;
    assert!(status.success(), "the CH VM failed: {status}");

    let contents = std::fs::read_to_string(&log_path)
        .with_context(|| format!("reading {}", log_path.display()))?;
    let listed = contents
        .lines()
        .filter(|line| !line.contains("args=") && !line.contains("\"cmd\""))
        .find_map(|line| {
            line.split_once(&marker)
                .map(|(_, nics)| nics.trim().to_string())
        })
        .with_context(|| format!("no {marker} line in {}", log_path.display()))?;
    let nics: Vec<&str> = listed.split(',').filter(|nic| !nic.is_empty()).collect();
    assert!(
        nics.contains(&"eth0"),
        "the CH guest's interfaces are {nics:?}, without eth0"
    );
    assert!(
        !nics.iter().any(|nic| nic.starts_with("enp")),
        "the CH guest's NIC was renamed: {nics:?}"
    );
    Ok(())
}

/// Cloud Hypervisor snapshot create → restore (clone) roundtrip (#632 P2).
///
/// Proves the full CH snapshot lifecycle: a running CH VM is snapshotted (pause →
/// `vm.snapshot` → resume), then a clone is restored from it (`cloud-hypervisor --restore`,
/// disk via mount-redirect) and the restored guest reconnects its vsock channels via the
/// vsock restore-epoch watcher (`handle_clone_restore`) so it becomes healthy and its
/// container still runs. Gated on a `cloud-hypervisor` binary being present (see #61).
#[tokio::test]
async fn test_cloud_hypervisor_snapshot_roundtrip() -> Result<()> {
    use std::time::Duration;

    println!("\nTest Cloud Hypervisor snapshot create + restore roundtrip");
    println!("==========================================================");

    if !common::cloud_hypervisor_built()? {
        return Ok(());
    }

    let (vm_name, clone_name, snap, _) = common::unique_names("ch-roundtrip");
    let fcvm_path = common::find_fcvm_binary()?;

    // 1. Boot a long-running CH VM (nginx daemon stays up to be snapshotted).
    let (mut baseline, baseline_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--hypervisor",
            "cloud-hypervisor",
            common::TEST_IMAGE,
        ],
        &vm_name,
    )
    .await
    .context("spawning CH baseline VM")?;
    common::poll_health_by_pid(baseline_pid, 300)
        .await
        .context("CH baseline VM should become healthy")?;
    println!("  ✓ CH baseline healthy (PID {baseline_pid})");

    // 2. Snapshot the running VM (CH pause → vm.snapshot → resume + disk reflink).
    let out = tokio::process::Command::new(&fcvm_path)
        .args([
            "snapshot",
            "create",
            "--pid",
            &baseline_pid.to_string(),
            "--tag",
            &snap,
        ])
        .output()
        .await
        .context("running snapshot create")?;
    assert!(
        out.status.success(),
        "CH snapshot create failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    println!("  ✓ CH snapshot '{snap}' created");

    // 3. Restore a clone from the snapshot (file-backed CH --restore copy mode).
    let (mut clone, clone_pid) = common::spawn_fcvm_with_logs(
        &[
            "snapshot",
            "run",
            "--snapshot",
            &snap,
            "--name",
            &clone_name,
        ],
        &clone_name,
    )
    .await
    .context("spawning CH clone from snapshot")?;

    // 4. The clone must become healthy — this proves the restored guest reconnected its
    //    output + exec vsock channels via the vsock restore-epoch → handle_clone_restore.
    common::poll_health_by_pid(clone_pid, 300)
        .await
        .context("CH clone should become healthy after restore")?;
    println!("  ✓ CH clone healthy (PID {clone_pid})");

    // 5. Exec in the clone's container to prove it actually runs post-restore.
    let exec_out = common::exec_in_container(clone_pid, &["echo", "ch-clone-ok"])
        .await
        .context("exec in CH clone container")?;
    assert!(
        exec_out.contains("ch-clone-ok"),
        "clone container exec output should contain 'ch-clone-ok', got: {exec_out:?}"
    );
    println!("✅ CLOUD HYPERVISOR SNAPSHOT ROUNDTRIP PASSED!");

    // Cleanup: stop clone and baseline.
    common::kill_process(clone_pid).await;
    common::kill_process(baseline_pid).await;
    let _ = tokio::time::timeout(Duration::from_secs(15), clone.wait()).await;
    let _ = tokio::time::timeout(Duration::from_secs(15), baseline.wait()).await;
    Ok(())
}

/// Each vCPU's GICR_ISENABLER0 and GICR_PENDBASER in a Cloud Hypervisor snapshot's `rdist`
/// array (hypervisor/src/kvm/aarch64/gic/redist_regs.rs upstream): every vCPU's 7 words
/// of redistributor registers first, of which GICR_PENDBASER is the fifth and sixth, then
/// every vCPU's 17 words of SGI and PPI registers, of which GICR_ISENABLER0 is the third.
#[cfg(target_arch = "aarch64")]
fn saved_enables_and_pending_tables(state_json: &std::path::Path) -> Result<Vec<(u32, u64)>> {
    let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(state_json)?)?;
    let gic = doc["snapshots"]["device-manager"]["snapshots"]["gic-v3-its"]["snapshot_data"]
        ["state"]
        .as_str()
        .context("the snapshot's state file has no vGIC state")?;
    let gic: serde_json::Value = serde_json::from_str(gic)?;
    let rdist: Vec<u32> = serde_json::from_value(gic["Kvm"]["rdist"].clone())
        .context("the vGIC state has no rdist array")?;
    anyhow::ensure!(
        !rdist.is_empty() && rdist.len().is_multiple_of(24),
        "rdist has {} words, not 24 per vCPU",
        rdist.len()
    );
    let vcpus = rdist.len() / 24;
    Ok((0..vcpus)
        .map(|v| {
            let pendbaser = u64::from(rdist[v * 7 + 4]) | u64::from(rdist[v * 7 + 5]) << 32;
            (rdist[vcpus * 7 + v * 17 + 2], pendbaser)
        })
        .collect())
}

/// #2155: the Cloud Hypervisor fcvm built before it moved to upstream's main (a fork at
/// v52.0 plus 49 commits) saved, for a VM that was booted and not restored, vCPU 0's
/// redistributor and CPU interface registers once per vCPU, because the identities that
/// address each vCPU's registers were set on the restore path only. Upstream derives them
/// from the vCPU ids at every save and restore since v54.0 (18366e1b7). A clone then ran every
/// vCPU on vCPU 0's interrupt state. When vCPU 0 was inside an interrupt handler at the
/// pause, the clone's CPU 1 inherited an active priority that nothing ended: it took no
/// interrupt again, and the restore never completed.
///
/// No race is needed to see the save: guest CPU 1 is taken offline, which disables its timer
/// interrupt (PPI 27), so the two vCPUs' enable registers differ for certain. The snapshot
/// has to hold each vCPU's own, and a clone of it has to bring CPU 1 back with a working
/// timer.
#[cfg(target_arch = "aarch64")]
#[tokio::test]
async fn test_cloud_hypervisor_snapshot_saves_each_vcpus_own_gic_state() -> Result<()> {
    use std::time::Duration;

    if !common::cloud_hypervisor_built()? {
        return Ok(());
    }
    const TIMER_PPI: u32 = 1 << 27;
    let (vm_name, clone_name, tag, _) = common::unique_names("ch-gic");

    // Cold boot: only a VM that was never restored had the defect.
    let (_child, pid) = common::spawn_fcvm_with_env(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--hypervisor",
            "cloud-hypervisor",
            "--cpu",
            "2",
            common::TEST_IMAGE,
        ],
        &[("FCVM_NO_SNAPSHOT", "1")],
    )
    .await?;
    let result = async {
        common::poll_health_by_pid(pid, 240).await?;
        let online = common::exec_in_vm(
            pid,
            &["echo 0 > /sys/devices/system/cpu/cpu1/online; cat /sys/devices/system/cpu/online"],
        )
        .await?;
        anyhow::ensure!(
            online.trim() == "0",
            "guest CPU 1 did not go offline: {online}"
        );

        tokio::time::timeout(
            Duration::from_secs(120),
            common::create_snapshot_by_pid(pid, &tag),
        )
        .await
        .context("snapshot create timed out")??;
        let saved = saved_enables_and_pending_tables(
            &fcvm::paths::snapshot_dir()
                .join(&tag)
                .join("ch")
                .join("state.json"),
        )?;
        println!("saved (GICR_ISENABLER0, GICR_PENDBASER) per vCPU: {saved:x?}");
        anyhow::ensure!(saved.len() == 2, "expected two vCPUs, found {saved:x?}");
        let enables = [saved[0].0, saved[1].0];
        anyhow::ensure!(
            enables[0] & TIMER_PPI != 0,
            "vCPU 0's saved GICR_ISENABLER0 {:#x} has no timer interrupt",
            enables[0]
        );
        anyhow::ensure!(
            enables[1] & TIMER_PPI == 0,
            "guest CPU 1 is offline, and the snapshot says its timer interrupt is enabled: \
             vCPU 1's saved GICR_ISENABLER0 {:#x} is vCPU 0's ({:#x})",
            enables[1],
            enables[0]
        );
        // The guest gives each redistributor an LPI pending table of its own.
        anyhow::ensure!(
            saved[0].1 != 0 && saved[0].1 != saved[1].1,
            "the snapshot holds one LPI pending table for both vCPUs: {saved:x?}"
        );

        // The clone: CPU 1 comes back and takes timer interrupts.
        let (_clone, clone_pid) =
            common::spawn_fcvm(&["snapshot", "run", "--snapshot", &tag, "--name", &clone_name])
                .await?;
        let clone = async {
            common::poll_health_by_pid(clone_pid, 120).await?;
            let ticks = common::exec_in_vm(
                clone_pid,
                &["echo 1 > /sys/devices/system/cpu/cpu1/online; \
                   t() { awk '/arch_timer/ {print $3; exit}' /proc/interrupts; }; \
                   a=$(t); sleep 2; b=$(t); echo $(nproc) $((b - a))"],
            )
            .await?;
            let fields: Vec<u64> = ticks
                .split_whitespace()
                .filter_map(|field| field.parse().ok())
                .collect();
            anyhow::ensure!(
                fields.len() == 2 && fields[0] == 2 && fields[1] > 0,
                "the clone's CPU 1 did not come back with a timer (cpus, timer interrupts on \
                 CPU 1 in 2 s): {ticks}"
            );
            Ok(())
        }
        .await;
        common::kill_process(clone_pid).await;
        clone
    }
    .await;
    common::kill_process(pid).await;
    let _ = std::fs::remove_dir_all(fcvm::paths::snapshot_dir().join(&tag));
    result
}

/// Seconds since the guest booted (`/proc/uptime`, CLOCK_BOOTTIME), read through exec.
async fn guest_uptime(pid: u32) -> Result<f64> {
    let out = common::exec_in_vm(pid, &["cat", "/proc/uptime"]).await?;
    out.split_whitespace()
        .next()
        .and_then(|seconds| seconds.parse().ok())
        .with_context(|| format!("no uptime in {out:?}"))
}

/// Boot the nginx VM the Cloud Hypervisor snapshot tests start from.
async fn ch_baseline(vm_name: &str) -> Result<(tokio::process::Child, u32)> {
    let (child, pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            vm_name,
            "--hypervisor",
            "cloud-hypervisor",
            common::TEST_IMAGE,
        ],
        vm_name,
    )
    .await
    .context("spawning the Cloud Hypervisor baseline VM")?;
    common::poll_health_by_pid(pid, 300)
        .await
        .context("the Cloud Hypervisor baseline VM should become healthy")?;
    Ok((child, pid))
}

/// `fcvm snapshot create --pid <pid> --tag <tag>`, failing with its stderr.
async fn ch_snapshot(pid: u32, tag: &str) -> Result<()> {
    let out = tokio::process::Command::new(common::find_fcvm_binary()?)
        .args([
            "snapshot",
            "create",
            "--pid",
            &pid.to_string(),
            "--tag",
            tag,
        ])
        .output()
        .await
        .context("running snapshot create")?;
    anyhow::ensure!(
        out.status.success(),
        "snapshot create of {tag} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

/// A Cloud Hypervisor clone's clock continues from the snapshot: it does not jump by the
/// snapshot's age.
///
/// Cloud Hypervisor's default on restore (`clock_restore_mode=advance`) adds the wall time
/// since the snapshot to the guest's counter, so a clone of a day-old snapshot would start
/// with CLOCK_MONOTONIC a day ahead and every armed timer expired at once. fcvm passes
/// `preserve`, and the guest's wall clock is set by fc-agent's restore handler. The clone is
/// restored `AGE` seconds after the snapshot: with `preserve` its uptime is the source's at
/// the snapshot plus the time it has run since, with `advance` it is `AGE` more.
///
/// It also prints how far the SOURCE's clock moved across the snapshot create, which pauses
/// and resumes it in place (#2173).
#[tokio::test]
async fn test_cloud_hypervisor_clone_keeps_the_snapshots_clock() -> Result<()> {
    use std::time::{Duration, Instant};
    const AGE: Duration = Duration::from_secs(20);
    // What the reads through exec and the restore's own bookkeeping can add.
    const SLACK: f64 = 2.0;

    if !common::cloud_hypervisor_built()? {
        return Ok(());
    }
    let (vm_name, clone_name, snap, _) = common::unique_names("ch-clock");
    let (mut baseline, baseline_pid) = ch_baseline(&vm_name).await?;

    let before = guest_uptime(baseline_pid).await?;
    let create_started = Instant::now();
    ch_snapshot(baseline_pid, &snap).await?;
    let create_took = create_started.elapsed().as_secs_f64();
    let after = guest_uptime(baseline_pid).await?;
    println!(
        "  source: uptime {before:.2} s before the snapshot create and {after:.2} s after \
         (+{:.2} s); the create took {create_took:.2} s on the host",
        after - before
    );
    // The pause lies between the two reads, so the snapshot's clock does too.
    assert!(
        AGE.as_secs_f64() > (after - before) + 2.0 * SLACK,
        "the snapshot create moved the source's clock {:.1} s, too close to the {} s the clone \
         waits for the two restore modes to be told apart",
        after - before,
        AGE.as_secs()
    );

    tokio::time::sleep(AGE).await;

    let restore_started = Instant::now();
    let (mut clone, clone_pid) = common::spawn_fcvm_with_logs(
        &[
            "snapshot",
            "run",
            "--snapshot",
            &snap,
            "--name",
            &clone_name,
        ],
        &clone_name,
    )
    .await
    .context("spawning the clone")?;
    common::poll_health_by_pid(clone_pid, 300)
        .await
        .context("the clone should become healthy")?;
    let clone_uptime = guest_uptime(clone_pid).await?;
    let since_restore = restore_started.elapsed().as_secs_f64();
    println!(
        "  clone: uptime {clone_uptime:.2} s, {since_restore:.2} s after its restore began, \
         {} s after the snapshot",
        AGE.as_secs()
    );
    assert!(
        clone_uptime >= before,
        "the clone's clock ({clone_uptime:.2} s) is behind the source's before the snapshot \
         ({before:.2} s)"
    );
    assert!(
        clone_uptime <= after + since_restore + SLACK,
        "the clone's clock jumped: uptime {clone_uptime:.2} s, when the source was at \
         {after:.2} s after the snapshot and the clone has run for at most {since_restore:.2} s \
         (a restore that adds the snapshot's age would read {:.2} s or more)",
        before + AGE.as_secs_f64() + since_restore
    );

    // The wall clock is the host's, set by the guest agent's restore handler.
    let guest_now: f64 = common::exec_in_vm(clone_pid, &["date", "+%s.%N"])
        .await?
        .trim()
        .parse()
        .context("parsing the clone's date")?;
    let host_now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs_f64();
    assert!(
        (guest_now - host_now).abs() < SLACK,
        "the clone's wall clock is {:.2} s from the host's",
        guest_now - host_now
    );

    common::kill_process(clone_pid).await;
    common::kill_process(baseline_pid).await;
    let _ = tokio::time::timeout(Duration::from_secs(15), clone.wait()).await;
    let _ = tokio::time::timeout(Duration::from_secs(15), baseline.wait()).await;
    let _ = std::fs::remove_dir_all(fcvm::paths::snapshot_dir().join(&snap));
    Ok(())
}

/// A Cloud Hypervisor source's clock does not count the pause of its `snapshot create`
/// (#2173), as on Firecracker. KVM's counter offsets do not move while a vCPU is out of
/// KVM_RUN, so a Cloud Hypervisor that leaves them alone across a pause and resume in place
/// gives the guest a counter ahead by the whole pause, and every timer that came due fires
/// at once. The failpoint holds the paused source `HOLD` after the save, so the pause is
/// at least that long whatever the save takes: the guest's uptime has to move by the host's
/// time across the create less the pause. Measured on an arm64 bare-metal host: the guest's
/// uptime moved 3.58 s across a 3.58 s create on upstream's a42bc5231d44, and 0.06 s across
/// a 3.57 s create on the pinned fork commit.
///
/// The guest's wall clock still matches the host's once the create returns: the source's
/// resume steps it forward over the pause (`resume_paused_source`).
///
/// arm64 only: the x86_64 build keeps kvmclock running through a pause.
#[cfg(target_arch = "aarch64")]
#[tokio::test]
async fn test_cloud_hypervisor_source_clock_stops_during_snapshot_create() -> Result<()> {
    use std::time::{Duration, Instant};
    const HOLD: Duration = Duration::from_secs(3);
    // What the reads through exec add to the guest's side.
    const SLACK: f64 = 0.5;

    if !common::cloud_hypervisor_built()? {
        return Ok(());
    }
    let (vm_name, _, snap, _) = common::unique_names("ch-srcclock");
    let (mut baseline, baseline_pid) = ch_baseline(&vm_name).await?;

    let measured: Result<(f64, f64, f64)> = async {
        let before = guest_uptime(baseline_pid).await?;
        let started = Instant::now();
        let out = tokio::process::Command::new(common::find_fcvm_binary()?)
            .args([
                "snapshot",
                "create",
                "--pid",
                &baseline_pid.to_string(),
                "--tag",
                &snap,
            ])
            .env(
                "FCVM_FAILPOINT",
                format!("snapshot.post_save_pre_resume:sleep:{}", HOLD.as_millis()),
            )
            .kill_on_drop(true)
            .output()
            .await
            .context("running snapshot create")?;
        let host = started.elapsed().as_secs_f64();
        anyhow::ensure!(
            out.status.success(),
            "snapshot create failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let after = guest_uptime(baseline_pid).await?;
        let guest_now: f64 = common::exec_in_vm(baseline_pid, &["date", "+%s.%N"])
            .await?
            .trim()
            .parse()
            .context("parsing the source's date")?;
        let host_now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs_f64();
        Ok((after - before, host, guest_now - host_now))
    }
    .await;
    common::kill_process(baseline_pid).await;
    let _ = tokio::time::timeout(Duration::from_secs(15), baseline.wait()).await;
    let deleted = common::delete_snapshot(&snap).await;

    let (moved, host, wall) = measured?;
    deleted?;
    println!(
        "  source: host {host:.2} s across the create (held paused {} s), guest uptime moved \
         {moved:.2} s, host minus guest {:.2} s; wall clock {wall:+.3} s from the host's after",
        HOLD.as_secs(),
        host - moved
    );
    assert!(
        moved <= host - HOLD.as_secs_f64() + SLACK,
        "the source's clock counted the pause: its uptime moved {moved:.2} s across a create \
         that took {host:.2} s on the host and held it paused at least {} s",
        HOLD.as_secs()
    );
    assert!(
        wall.abs() < SLACK,
        "the source's wall clock is {wall:+.3} s from the host's after the create"
    );
    Ok(())
}

/// A snapshot of a Cloud Hypervisor clone stands on its own: it restores after the snapshot
/// the clone came from is deleted.
///
/// A clone maps its snapshot's memory file, and Cloud Hypervisor writes a snapshot of such a
/// VM by cloning that file's extents (FICLONERANGE) and then writing only the pages the clone
/// changed. The new file must hold every page all the same: what the source wrote before the
/// first snapshot (inherited through the clone, never written by it) and what the clone
/// wrote. Both are files in the guest's tmpfs, so they exist in guest memory only.
#[tokio::test]
async fn test_cloud_hypervisor_snapshot_of_a_clone_outlives_its_parent_snapshot() -> Result<()> {
    use std::time::Duration;

    if !common::cloud_hypervisor_built()? {
        return Ok(());
    }
    let (vm_name, clone_name, parent_snap, _) = common::unique_names("ch-lineage");
    let child_snap = format!("{parent_snap}-child");
    let grandchild_name = format!("{clone_name}-2");
    // 32 MiB of bytes no page of which is zero or repeats, with its checksum.
    let fill = |name: &str| {
        format!(
            "head -c 33554432 /dev/urandom > /dev/shm/{name} && sha256sum /dev/shm/{name} | cut -d' ' -f1"
        )
    };
    let sum = |name: &str| format!("sha256sum /dev/shm/{name} | cut -d' ' -f1");

    let (mut baseline, baseline_pid) = ch_baseline(&vm_name).await?;
    let from_source = common::exec_in_vm(baseline_pid, &[&fill("from-source")])
        .await?
        .trim()
        .to_string();
    ch_snapshot(baseline_pid, &parent_snap).await?;

    let (mut clone, clone_pid) = common::spawn_fcvm_with_logs(
        &[
            "snapshot",
            "run",
            "--snapshot",
            &parent_snap,
            "--name",
            &clone_name,
        ],
        &clone_name,
    )
    .await?;
    common::poll_health_by_pid(clone_pid, 300).await?;
    let from_clone = common::exec_in_vm(clone_pid, &[&fill("from-clone")])
        .await?
        .trim()
        .to_string();
    ch_snapshot(clone_pid, &child_snap).await?;

    // The clone and the parent snapshot go; the child snapshot is all that is left of them.
    common::kill_process(clone_pid).await;
    let _ = tokio::time::timeout(Duration::from_secs(30), clone.wait()).await;
    common::kill_process(baseline_pid).await;
    let _ = tokio::time::timeout(Duration::from_secs(30), baseline.wait()).await;
    let delete = tokio::process::Command::new(common::find_fcvm_binary()?)
        .args(["snapshots", "delete", "--force", &parent_snap])
        .output()
        .await?;
    assert!(
        delete.status.success(),
        "deleting the parent snapshot failed: {}",
        String::from_utf8_lossy(&delete.stderr)
    );

    let (mut grandchild, grandchild_pid) = common::spawn_fcvm_with_logs(
        &[
            "snapshot",
            "run",
            "--snapshot",
            &child_snap,
            "--name",
            &grandchild_name,
        ],
        &grandchild_name,
    )
    .await?;
    common::poll_health_by_pid(grandchild_pid, 300)
        .await
        .context("a clone of the child snapshot should become healthy without the parent")?;
    assert_eq!(
        from_source.len(),
        64,
        "no checksum from the source: {from_source:?}"
    );
    assert_eq!(
        common::exec_in_vm(grandchild_pid, &[&sum("from-source")])
            .await?
            .trim(),
        from_source,
        "memory the source wrote before the first snapshot did not survive"
    );
    assert_eq!(
        common::exec_in_vm(grandchild_pid, &[&sum("from-clone")])
            .await?
            .trim(),
        from_clone,
        "memory the clone wrote did not survive"
    );

    common::kill_process(grandchild_pid).await;
    let _ = tokio::time::timeout(Duration::from_secs(15), grandchild.wait()).await;
    let _ = std::fs::remove_dir_all(fcvm::paths::snapshot_dir().join(&child_snap));
    Ok(())
}

/// Test that container stdout streams to host after snapshot.
///
/// Snapshot creation resets all vsock connections (VIRTIO_VSOCK_EVENT_TRANSPORT_RESET).
/// The output listener must re-accept connections so container output continues flowing.
/// Without the fix, output after snapshot is silently lost.
#[tokio::test]
async fn test_output_survives_snapshot() -> Result<()> {
    use std::time::Duration;

    println!("\nOutput after snapshot test");
    println!("=========================");
    println!("Verifies container stdout streams to host after snapshot vsock reset");

    let (vm_name, _, _, _) = common::unique_names("output-snap");
    let marker = format!("SNAPSHOT-OUTPUT-MARKER-{}", std::process::id());

    // Run container that prints output before and after the snapshot window.
    // Snapshots are enabled by default, so the output listener must survive
    // the vsock reset after snapshot creation.
    //
    // Timeline:
    //   0s: container starts, prints pre-snapshot lines immediately
    //   ~2-5s: snapshot happens (image already cached from previous test)
    //   5s: container prints post-snapshot marker
    //   6s: container prints many lines to stress pipe buffer
    //
    // This catches both the vsock reconnect bug AND the pipe buffer deadlock.
    let script = format!(
        "echo 'PRE-SNAPSHOT-LINE-1'; \
         echo 'PRE-SNAPSHOT-LINE-2'; \
         sleep 5; \
         echo '{}'; \
         for i in $(seq 1 100); do echo \"OUTPUT-LINE-$i\"; done; \
         echo 'ALL-OUTPUT-DONE'",
        marker
    );
    println!("  Starting VM with marker: {}", marker);
    let (mut child, fcvm_pid, log_path) = common::spawn_fcvm_with_log_path(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            common::ALPINE_IMAGE,
            "sh",
            "-c",
            &script,
        ],
        &vm_name,
    )
    .await
    .context("spawning fcvm")?;

    println!("  fcvm PID: {}", fcvm_pid);
    println!("  Waiting for VM to exit (max 120s)...");

    // Wait for process to exit
    let status = tokio::time::timeout(Duration::from_secs(120), child.wait())
        .await
        .context("timeout waiting for VM")?
        .context("waiting for child")?;

    println!("  Exit status: {}", status);
    assert!(status.success(), "VM should exit successfully");

    // Check the debug log for our marker in actual container output lines.
    // The marker must appear as stdout from the output listener (prefixed "[name]"),
    // NOT just in the command args or plan response body.
    println!("  Log path: {}", log_path.display());
    let contents = std::fs::read_to_string(&log_path)
        .with_context(|| format!("reading log file: {}", log_path.display()))?;

    let mut found_marker = false;
    for line in contents.lines() {
        // Look for the marker in stdout lines (output listener forwards as
        // "[name] content" for stdout). Exclude lines containing "args=",
        // "plan response", or "cmd" which just echo the command, not output.
        if line.contains(&marker)
            && !line.contains("args=")
            && !line.contains("plan response")
            && !line.contains("\"cmd\"")
        {
            println!("  Found marker in container output: {}", line.trim());
            found_marker = true;
            break;
        }
    }

    assert!(
        found_marker,
        "Container output marker '{}' not found in test logs — output listener \
         did not survive snapshot vsock reset",
        marker
    );

    // Also verify the bulk output didn't get stuck (pipe buffer deadlock)
    assert!(
        contents.contains("ALL-OUTPUT-DONE"),
        "ALL-OUTPUT-DONE sentinel not found — pipe buffer deadlock after snapshot"
    );

    println!("✅ OUTPUT AFTER SNAPSHOT PASSED!");
    println!("  Container stdout survived snapshot vsock reset");
    println!("  100 lines + sentinel all received (no pipe deadlock)");
    Ok(())
}

/// Test that VM shuts down when container fails to start (e.g., invalid image)
///
/// This is critical: if the container can't start (image pull fails, etc.),
/// the VM should exit instead of hanging indefinitely.
#[tokio::test]
async fn test_container_startup_failure_triggers_shutdown() -> Result<()> {
    use std::time::Duration;

    println!("\nContainer startup failure test");
    println!("===============================");
    println!("Verifies VM exits when container fails to start (no hang)");

    let (vm_name, _, _, _) = common::unique_names("startup-fail");

    // Use a nonexistent image that will definitely fail to pull
    // This tests that fc-agent properly triggers VM shutdown on error
    println!("Starting VM with nonexistent image...");
    let (mut child, fcvm_pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "nonexistent.invalid/this-image-does-not-exist:v999",
    ])
    .await
    .context("spawning fcvm")?;

    println!("  fcvm PID: {}", fcvm_pid);
    println!("  Waiting for VM to exit (max 120s)...");

    // Wait for process to exit - should NOT hang
    let start = std::time::Instant::now();
    let timeout = Duration::from_secs(120);

    loop {
        match child.try_wait()? {
            Some(status) => {
                let elapsed = start.elapsed();
                println!(
                    "  VM exited after {:.1}s with status: {}",
                    elapsed.as_secs_f32(),
                    status
                );

                // VM should exit with non-zero status (container failed to start)
                assert!(
                    !status.success(),
                    "VM should exit with error status when container fails to start"
                );
                println!("✅ STARTUP FAILURE SHUTDOWN PASSED!");
                println!("  fc-agent correctly triggered VM shutdown on error");
                return Ok(());
            }
            None => {
                if start.elapsed() > timeout {
                    // Kill the stuck process before failing
                    common::kill_process(fcvm_pid).await;
                    anyhow::bail!(
                        "VM did not exit within {}s - fc-agent is NOT shutting down on startup failure!",
                        timeout.as_secs()
                    );
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}

/// #683: a NON-root container process must be able to read a rootless `--map`'d volume.
///
/// The rootless volume server runs unprivileged (no CAP_SETUID), so the per-request
/// fs-credential switch in fuse-backend-rs used to hard-fail with EIO for non-root readers
/// (e.g. nginx's worker → HTTP 500), while root readers and bridged mode worked. The
/// fuse-backend-rs cap-gate skips the switch when unprivileged (the guest mount's
/// DefaultPermissions still enforces DAC). This test runs the VM ROOTLESS *as the
/// unprivileged user* (no sudo) so it actually reproduces the failure — a privileged run
/// would hold CAP_SETUID and mask the bug.
#[tokio::test]
async fn test_rootless_map_nonroot_reader() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    println!("\nTest rootless --map readable by a non-root container process (#683)");

    let (vm_name, _, _, _) = common::unique_names("map-nonroot");
    let host_dir = format!("/tmp/{}", vm_name);
    tokio::fs::create_dir_all(&host_dir).await?;
    let marker = "rootless-map-nonroot-ok";
    let file = format!("{}/data.txt", host_dir);
    tokio::fs::write(&file, marker).await?;
    // 0644 so a non-root reader is allowed by DAC — the check exercises the credential
    // mechanism, not a real permission denial.
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644))?;

    let map_arg = format!("{}:/data:ro", host_dir);
    let (mut child, fcvm_pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "rootless",
        "--map",
        &map_arg,
        common::TEST_IMAGE,
    ])
    .await
    .context("spawning rootless fcvm with --map")?;
    let _ = &mut child;

    if let Err(e) = common::poll_health_by_pid(fcvm_pid, 180).await {
        common::kill_process(fcvm_pid).await;
        let _ = tokio::fs::remove_dir_all(&host_dir).await;
        return Err(e.context("VM failed to become healthy"));
    }

    // Control: root reads the mapped file (this always worked).
    let root_read = common::exec_in_container(fcvm_pid, &["cat", "/data/data.txt"]).await;
    // Regression: a NON-root user reads it (returned EIO before the cap-gate fix).
    // exec_in_container joins argv with spaces and runs it under `sh -c`, so the inner
    // `su -c <CMD>` must be a single pre-quoted element — otherwise `su -c cat /data/...`
    // parses only `cat` as the command and `cat` reads empty stdin (exit 0, no output).
    let nonroot_read =
        common::exec_in_container(fcvm_pid, &["su -s /bin/sh nobody -c 'cat /data/data.txt'"])
            .await;

    common::kill_process(fcvm_pid).await;
    let _ = tokio::fs::remove_dir_all(&host_dir).await;

    let root_out = root_read.context("root read of mapped file failed")?;
    assert!(
        root_out.contains(marker),
        "root should read the mapped file; got: {root_out:?}"
    );
    let nonroot_out =
        nonroot_read.context("non-root read of mapped file failed (#683 EIO regression)")?;
    assert!(
        nonroot_out.contains(marker),
        "non-root container process must read the rootless --map'd file (#683); got: {nonroot_out:?}"
    );
    println!("✅ #683: non-root read of rootless --map'd volume works");
    Ok(())
}

/// The guest actually has NTP sources, from the config fc-agent wrote.
///
/// fc-agent's chrony setup used to fail SILENTLY in both halves. It read the NTP
/// servers from `/etc-host/chrony.conf`, a path nothing ever mounts, so the list
/// was always empty and the `chronyc add server` loop it slept a second for ran
/// zero times. And it started `chronyd -u root` with no `-f`, so the config it
/// wrote — carrying `makestep 1 -1`, which is what lets a restored VM step a
/// multi-hour clock jump — was read by nobody; chronyd loaded the rootfs's
/// `/etc/chrony/chrony.conf` (`makestep 1.0 3`) instead. Nothing logged an error
/// in either case, and a VM with no correctable clock looks perfectly healthy.
///
/// So this asserts the POSITIVE, all three links of the chain:
/// 1. chronyd is running against the config fc-agent wrote (`-f`),
/// 2. that config carries `makestep 1 -1`,
/// 3. the daemon really has NTP sources configured.
#[tokio::test]
async fn test_sanity_chrony_ntp_configured() -> Result<()> {
    println!("\nTest guest chrony has NTP sources from fc-agent's config");
    println!("========================================================");

    let (vm_name, _, _, _) = common::unique_names("chrony-ntp");
    let (mut child, fcvm_pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "rootless",
        common::TEST_IMAGE,
    ])
    .await
    .context("spawning fcvm for chrony check")?;
    let _ = &mut child;

    if let Err(e) = common::poll_health_by_pid(fcvm_pid, 180).await {
        common::kill_process(fcvm_pid).await;
        return Err(e.context("VM failed to become healthy"));
    }

    // chronyd runs off the boot critical path, so it can still be coming up when
    // the VM first reports healthy, and a `pool` directive only materializes its
    // sources once the pool name resolves. Retry until sources actually appear —
    // the loop ends on the real condition, and the bound is what fails the test.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let source_lines = loop {
        let attempt = match common::exec_in_vm(fcvm_pid, &["chronyc", "-n", "sources"]).await {
            Ok(out) => {
                // `chronyc -n sources` prints a header, a `=====` rule, then one
                // line per source.
                let count = out
                    .lines()
                    .skip_while(|line| !line.contains("====="))
                    .skip(1)
                    .filter(|line| !line.trim().is_empty())
                    .count();
                if count > 0 {
                    break count;
                }
                format!("chronyd answered but reported 0 sources; it said:\n{out}")
            }
            Err(e) => format!("chronyc did not answer: {e:#}"),
        };
        if std::time::Instant::now() >= deadline {
            common::kill_process(fcvm_pid).await;
            return Err(anyhow::anyhow!(
                "guest never reported an NTP source within 60s — its clock would silently \
                 drift with nothing to correct it. Last attempt: {attempt}"
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    };

    let chronyd_argv = common::exec_in_vm(fcvm_pid, &["ps", "-o", "args=", "-C", "chronyd"]).await;
    let written_conf = common::exec_in_vm(fcvm_pid, &["cat", "/etc/chrony.conf"]).await;

    common::kill_process(fcvm_pid).await;

    // 1. EVERY running chronyd is fc-agent's, reading the config fc-agent wrote.
    // Without the `-f` the config is inert; a daemon without it is either the
    // systemd-started one fc-agent is supposed to have replaced, or fc-agent's
    // own falling back to the distro default.
    let chronyd_argv = chronyd_argv.context("reading chronyd argv in the guest")?;
    let daemons: Vec<&str> = chronyd_argv
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    assert!(
        !daemons.is_empty(),
        "no chronyd running in the guest, yet chronyc answered: {chronyd_argv:?}"
    );
    assert!(
        daemons
            .iter()
            .all(|argv| argv.contains("-f /etc/chrony.conf")),
        "every chronyd must run against fc-agent's config (-f /etc/chrony.conf), \
         else the config it writes is inert; got: {daemons:?}"
    );

    // 2. That config carries the restore-critical makestep.
    let written_conf = written_conf.context("reading /etc/chrony.conf in the guest")?;
    assert!(
        written_conf.contains("makestep 1 -1"),
        "fc-agent's chrony config must allow stepping the clock at any time \
         (makestep 1 -1) for snapshot restore; got: {written_conf:?}"
    );

    // 3. The config states where its sources came from, and its source lines match
    // that claim. When they come from the host they must be literal addresses: the
    // host resolves them in ITS namespace precisely because a guest on a restricted
    // network may resolve nothing, so a name surviving to here would mean the
    // resolution step silently did not happen.
    let origin = written_conf
        .lines()
        .find_map(|l| l.trim().strip_prefix("# NTP sources from "))
        .unwrap_or_else(|| {
            panic!(
                "fc-agent's chrony config must record where its sources came from; \
                 got: {written_conf:?}"
            )
        });
    let sources: Vec<&str> = written_conf
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("server ") || l.starts_with("pool "))
        .collect();
    assert!(
        !sources.is_empty(),
        "chrony config names NO time source, so the guest clock drifts unchecked; \
         got: {written_conf:?}"
    );
    if origin.contains("host") {
        for line in &sources {
            let addr = line.split_whitespace().nth(1).unwrap_or_default();
            assert!(
                addr.parse::<std::net::IpAddr>().is_ok(),
                "host-supplied NTP source must be a resolved address, not the name \
                 {addr:?} the guest may be unable to resolve; config was: {written_conf:?}"
            );
        }
    }

    // 4. The daemon really has sources — established by the loop above, which
    // only exits on source_lines > 0 or by failing the test.
    println!("✅ chrony: {source_lines} NTP source(s) from {origin}");
    Ok(())
}

/// fcvm runs `fcvm exec` to confirm that a container is running before it snapshots it, and it
/// has to find itself for that whatever its file is called. It used to look for a file named
/// `fcvm`, so a prepare by a binary with another name waited until its timeout.
#[tokio::test]
async fn test_prepare_by_a_binary_with_another_name() -> Result<()> {
    let (vm_name, _, tag, _) = common::unique_names("renamed");
    let fcvm = std::fs::canonicalize(common::find_fcvm_binary()?)?;
    // Beside the original, where its fc-agent is.
    let renamed = fcvm.with_file_name(&vm_name);
    std::fs::copy(&fcvm, &renamed)?;
    // Not the checkout, whose ./target/release/fcvm would do.
    let elsewhere = tempfile::tempdir()?;
    let mut command = tokio::process::Command::new(&renamed);
    command
        .args(["podman", "prepare", "--name", &vm_name, "--tag", &tag])
        .args(["--ready-timeout", "120", "--no-record-working-set"])
        .arg(common::TEST_IMAGE)
        .current_dir(&elsewhere)
        .env_remove("FCVM_NO_SNAPSHOT")
        .stdin(std::process::Stdio::null());
    common::set_test_pdeathsig(&mut command);
    let status = command.status().await;
    std::fs::remove_file(&renamed)?;
    let _ = std::fs::remove_dir_all(fcvm::paths::snapshot_dir().join(&tag));
    let status = status?;
    assert!(status.success(), "the prepare ended with {status}");
    Ok(())
}

/// `podman prepare` forwards none of the container's output, so a prepare whose container fails
/// must still leave that output on the host: teardown copies it to `/tmp/fcvm-container-<vm_id>.log`.
/// Before that file existed, a prepare that failed before its snapshot left no record of why.
#[tokio::test]
async fn test_failed_prepare_keeps_the_container_output() -> Result<()> {
    use std::time::{Duration, SystemTime};

    let (vm_name, _, tag, _) = common::unique_names("prepare-output");
    let marker = format!("{vm_name}-marker");
    let script = format!("echo {marker}-out; echo {marker}-err >&2; exit 1");
    let started = SystemTime::now();
    // Prepare is the snapshot lifecycle, which the SnapshotDisabled lane switches off with
    // FCVM_NO_SNAPSHOT (prepare then refuses to run); opt back in so the test means the same in every lane.
    let (mut child, _pid, log) = common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
        &[
            "podman",
            "prepare",
            "--name",
            &vm_name,
            "--tag",
            &tag,
            "--ready-timeout",
            "300",
            common::TEST_IMAGE,
            "sh",
            "-c",
            &script,
        ],
        &[],
    )
    .await
    .context("spawning fcvm podman prepare")?;
    let status = tokio::time::timeout(Duration::from_secs(600), child.wait())
        .await
        .context("the prepare did not end within 600 s")??;
    assert!(
        !status.success(),
        "a prepare whose container exits 1 must fail, got {status}"
    );

    check_failed_prepare_output(&log, &marker, started).await
}

/// What a failed prepare must leave: the container's output in a /tmp/fcvm-container-*.log
/// written after `started`, and an error in `log` that names the container's exit code and
/// that file and ends with the output.
async fn check_failed_prepare_output(
    log: &std::path::Path,
    marker: &str,
    started: std::time::SystemTime,
) -> Result<()> {
    use std::time::Duration;
    let mut kept = None;
    for entry in std::fs::read_dir("/tmp")? {
        let path = entry?.path();
        let is_container_log = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("fcvm-container-") && n.ends_with(".log"));
        if !is_container_log || std::fs::metadata(&path)?.modified()? < started {
            continue;
        }
        let text = std::fs::read_to_string(&path)?;
        if text.contains(marker) {
            kept = Some((path, text));
            break;
        }
    }
    let (path, text) = kept.context(
        "no /tmp/fcvm-container-*.log written by this prepare holds the container's output",
    )?;
    assert!(
        text.contains(&format!("stdout: {marker}-out")),
        "{}: {text}",
        path.display()
    );
    assert!(
        text.contains(&format!("stderr: {marker}-err")),
        "{}: {text}",
        path.display()
    );

    // The error names the container's exit code and that file, and ends with the output.
    common::wait_for_log_eof(log, Duration::from_secs(10)).await?;
    let printed = std::fs::read_to_string(log)?;
    let names_the_file = format!("(the output fcvm kept is in {})", path.display());
    let after = printed
        .find(&names_the_file)
        .map(|at| &printed[at..])
        .with_context(|| format!("the prepare's error does not name {}", path.display()))?;
    assert!(
        after.contains(&format!("stdout: {marker}-out"))
            && after.contains(&format!("stderr: {marker}-err")),
        "the error does not end with the container's output: {after}"
    );
    assert!(
        printed.contains("the container exited with code 1"),
        "the error does not name the container's exit code: {printed}"
    );
    let _ = std::fs::remove_file(&path);
    Ok(())
}

/// A prepare that restores a pre-start snapshot reports a failed container as a cold one
/// does: the exit code, and the output it kept. Before, the restored path returned the bare
/// "source stopped" error and the caller saw neither.
#[tokio::test]
async fn test_failed_prepare_from_a_pre_start_snapshot_keeps_the_container_output() -> Result<()> {
    use std::time::{Duration, SystemTime};

    let (vm_name, run_name, tag, _) = common::unique_names("prepare-output-hit");
    let marker = format!("{vm_name}-marker");
    let script = format!("echo {marker}-out; echo {marker}-err >&2; exit 1");
    // A run of the same image and command leaves the pre-start snapshot; its container
    // fails the same way.
    let (mut run, _pid, _run_log) = common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
        &[
            "podman",
            "run",
            "--name",
            &run_name,
            common::TEST_IMAGE,
            "sh",
            "-c",
            &script,
        ],
        &[],
    )
    .await
    .context("spawning fcvm podman run")?;
    tokio::time::timeout(Duration::from_secs(600), run.wait())
        .await
        .context("the run did not end within 600 s")??;

    let started = SystemTime::now();
    let (mut child, _pid, log) = common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
        &[
            "podman",
            "prepare",
            "--name",
            &vm_name,
            "--tag",
            &tag,
            "--ready-timeout",
            "300",
            common::TEST_IMAGE,
            "sh",
            "-c",
            &script,
        ],
        &[],
    )
    .await
    .context("spawning fcvm podman prepare")?;
    let status = tokio::time::timeout(Duration::from_secs(600), child.wait())
        .await
        .context("the prepare did not end within 600 s")??;
    assert!(
        !status.success(),
        "a prepare whose container exits 1 must fail, got {status}"
    );
    // The prepare's output reaches the log through copy tasks that can outlive it.
    let logged = common::wait_for_log_eof(&log, Duration::from_secs(10)).await;
    let choice = common::cache_choice(&log);
    // The run's snapshot is named for this test's unique command; remove it either way.
    if let Some((_, key)) = &choice {
        let _ = common::delete_snapshot(key).await;
    }
    logged?;
    anyhow::ensure!(
        choice
            .as_ref()
            .is_some_and(|(how, _)| *how == "pre-start snapshot"),
        "the prepare must restore the run's pre-start snapshot; it chose {choice:?}"
    );
    check_failed_prepare_output(&log, &marker, started).await
}

/// A prepare whose snapshot cannot fit on the snapshot filesystem is refused before its VM
/// exists (#968). A prepare fails without its snapshot, so a refusal at snapshot time loses
/// the whole boot and warm-up. `--mem` asks for about 3.7 PiB, more than any host's snapshot
/// filesystem holds, so the full snapshot a cold prepare takes can never fit.
#[tokio::test]
async fn test_prepare_refuses_a_snapshot_that_cannot_fit_before_booting() -> Result<()> {
    use std::time::Duration;

    let (vm_name, _, tag, _) = common::unique_names("prepare-space");
    let (mut child, _pid, log) = common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
        &[
            "podman",
            "prepare",
            "--name",
            &vm_name,
            "--tag",
            &tag,
            "--mem",
            "4000000000",
            "--ready-timeout",
            "300",
            common::TEST_IMAGE,
        ],
        &[],
    )
    .await
    .context("spawning fcvm podman prepare")?;
    let status = tokio::time::timeout(Duration::from_secs(300), child.wait())
        .await
        .context("the prepare did not end within 300 s")??;
    assert!(
        !status.success(),
        "a prepare whose snapshot cannot fit must fail, got {status}"
    );

    // The log is written from the child's pipes; give the writer a moment after the exit.
    let mut text = String::new();
    for _ in 0..50 {
        text = std::fs::read_to_string(&log).unwrap_or_default();
        if text.contains("no VM was started") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(
        text.contains("podman prepare's startup snapshot needs up to 4000000000 MiB")
            && text.contains("no VM was started"),
        "the prepare was not refused for its snapshot's space before booting; log {}",
        log.display()
    );
    assert!(
        !text.contains("starting Firecracker process"),
        "the prepare started Firecracker before refusing; log {}",
        log.display()
    );
    let _ = common::delete_snapshot(&tag).await;
    Ok(())
}

/// A VM started with 900 environment variables (32 KB of `KEY=VALUE` text) boots, and its
/// container holds the last one.
///
/// The plan reaches Firecracker as one `PUT /mmds`, and parsing it takes more heap than the
/// API thread has used before. A glibc build grows that thread's own malloc arena with
/// mprotect: a body of 22 KB made the API thread call it, and one of 15 KB did not. That
/// call stopped a confined VMM while the confined policy's api class did not list it. A
/// confined launch also sets `MALLOC_ARENA_MAX=1` (`confine::CONFINED_VMM_ENV`), so that no
/// thread has an arena of its own to grow. `make test-confine` runs this
/// with every VMM confined. `--no-snapshot` keeps the start a cold boot, the only start
/// that sends the whole plan.
#[tokio::test]
async fn test_large_boot_plan_rootless() -> Result<()> {
    let (vm_name, _, _, _) = common::unique_names("large-plan");
    let variables: Vec<String> = (0..900)
        .map(|i| format!("FCVM_PLAN_{i:05}=value-{i:05}-xxxxxxxx"))
        .collect();
    let mut args = vec![
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "rootless",
        "--no-snapshot",
    ];
    for variable in &variables {
        args.push("--env");
        args.push(variable);
    }
    args.push(common::TEST_IMAGE);
    let (mut child, fcvm_pid) = common::spawn_fcvm(&args)
        .await
        .context("spawning fcvm podman run with a large boot plan")?;
    let result = async {
        common::poll_health_by_pid(fcvm_pid, 300).await?;
        // The helper runs its words as one `sh -c` script in the container.
        let out = common::exec_in_container(fcvm_pid, &["echo", "$FCVM_PLAN_00899"]).await?;
        anyhow::ensure!(
            out.contains("value-00899-xxxxxxxx"),
            "the container's last variable: {out}"
        );
        Ok(())
    }
    .await;
    common::kill_process(fcvm_pid).await;
    let _ = child.wait().await;
    result
}

/// A VM whose Firecracker logs errors only keeps running after its API thread writes the
/// first one.
///
/// glibc reads the zone file (`/etc/localtime`) at the first log line of a process, with
/// read and lseek. At the default level that line is written while Firecracker starts. With
/// `FCVM_FIRECRACKER_LOG_LEVEL=Error` nothing is logged until something fails, so the first
/// line is written under a seccomp filter, by the thread that has the error. The confined
/// policy's api class is the filter of a musl build, which maps the file instead, and it
/// listed no lseek: the API thread's first error line stopped a confined VMM. Here the API
/// thread answers a request whose body has the wrong type, which it logs at Error.
/// `make test-confine` runs this with every VMM confined.
#[tokio::test]
async fn test_first_firecracker_log_line_from_the_api_thread_rootless() -> Result<()> {
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (vm_name, _, _, _) = common::unique_names("first-log");
    let (mut child, fcvm_pid) = common::spawn_fcvm_with_env(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--network",
            "rootless",
            common::TEST_IMAGE,
        ],
        &[("FCVM_FIRECRACKER_LOG_LEVEL", "Error")],
    )
    .await
    .context("spawning fcvm podman run with Firecracker logging errors only")?;
    let result = async {
        common::poll_health_by_pid(fcvm_pid, 300).await?;
        let state = fcvm::state::StateManager::new(fcvm::paths::state_dir())
            .load_state_by_pid(fcvm_pid)
            .await
            .with_context(|| format!("loading the state of fcvm process {fcvm_pid}"))?;
        let socket = state.vm_runtime_dir().join("firecracker.sock");
        let body = r#"{"vcpu_count": "x"}"#;
        let request = format!(
            "PUT /machine-config HTTP/1.1\r\nHost: localhost\r\nContent-Type: \
             application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut stream = tokio::net::UnixStream::connect(&socket)
            .await
            .with_context(|| format!("connecting to {}", socket.display()))?;
        stream.write_all(request.as_bytes()).await?;
        let mut response = vec![0u8; 1024];
        let read = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut response))
            .await
            .context("Firecracker's API did not answer within 10 s")??;
        let response = String::from_utf8_lossy(&response[..read]);
        anyhow::ensure!(
            response.starts_with("HTTP/1.1 400"),
            "Firecracker's answer to a machine-config of the wrong type: {response:?}"
        );
        // The line is written before the answer is sent; the VMM is still there if the
        // guest still answers.
        let out = common::exec_in_container(fcvm_pid, &["echo", "still-running"]).await?;
        anyhow::ensure!(out.contains("still-running"), "exec output: {out}");
        Ok(())
    }
    .await;
    common::kill_process(fcvm_pid).await;
    let _ = child.wait().await;
    result
}

/// Where a VM's Firecracker log is while it runs, at `level`, and that teardown still copies it
/// to `/tmp/fcvm-firecracker-<vm_id>.log`, where CI collects the VMM logs it uploads. Below
/// Debug the log is in the VM's runtime directory (tmpfs) and the store holds none; at Debug it
/// is on the store and the runtime directory holds none.
async fn firecracker_log_is_placed_and_kept(level: &str, on_store: bool) -> Result<()> {
    let (vm_name, _, _, _) = common::unique_names(&format!("fclog-{}", level.to_lowercase()));
    let (mut child, fcvm_pid) = common::spawn_fcvm_with_env(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--network",
            "rootless",
            common::TEST_IMAGE,
        ],
        &[("FCVM_FIRECRACKER_LOG_LEVEL", level)],
    )
    .await
    .with_context(|| format!("spawning fcvm podman run with Firecracker logging at {level}"))?;
    let placed = async {
        common::poll_health_by_pid(fcvm_pid, 300).await?;
        let state = fcvm::state::StateManager::new(fcvm::paths::state_dir())
            .load_state_by_pid(fcvm_pid)
            .await
            .with_context(|| format!("loading the state of fcvm process {fcvm_pid}"))?;
        let in_runtime = state
            .vm_runtime_dir()
            .join(fcvm::firecracker::FIRECRACKER_LOG);
        let in_store = state.vm_disk_dir().join(fcvm::firecracker::FIRECRACKER_LOG);
        let (placed, absent) = if on_store {
            (in_store, in_runtime)
        } else {
            (in_runtime, in_store)
        };
        let log = std::fs::read_to_string(&placed)
            .with_context(|| format!("reading {} at {level}", placed.display()))?;
        anyhow::ensure!(
            log.contains(":INFO:"),
            "{} holds no INFO line at {level}",
            placed.display()
        );
        anyhow::ensure!(
            !absent.exists(),
            "{} exists at {level}, beside {}",
            absent.display(),
            placed.display()
        );
        Ok(state.vm_id)
    }
    .await;
    common::kill_process(fcvm_pid).await;
    let _ = child.wait().await;
    let vm_id = placed?;
    let kept = std::path::PathBuf::from(format!("/tmp/fcvm-firecracker-{vm_id}.log"));
    let copy = std::fs::read_to_string(&kept)
        .with_context(|| format!("teardown kept no Firecracker log at {}", kept.display()));
    let _ = std::fs::remove_file(&kept);
    anyhow::ensure!(
        copy?.contains(":INFO:"),
        "the copy teardown kept at {} holds no INFO line",
        kept.display()
    );
    Ok(())
}

#[tokio::test]
async fn test_firecracker_log_at_info_is_in_the_runtime_dir_rootless() -> Result<()> {
    firecracker_log_is_placed_and_kept("Info", false).await
}

#[tokio::test]
async fn test_firecracker_log_at_debug_is_on_the_store_rootless() -> Result<()> {
    firecracker_log_is_placed_and_kept("Debug", true).await
}

/// The number behind `key` in /proc/<pid>/`file`.
fn proc_number(pid: u32, file: &str, key: &str) -> Result<u64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/{file}"))?;
    let line = text.lines().find_map(|line| line.strip_prefix(key));
    let number = line.and_then(|rest| rest.split_whitespace().next());
    number
        .with_context(|| format!("no {key} in {text}"))?
        .parse()
        .context("a number")
}

/// Firecracker makes its table of open files as large as its limit when it starts. fcvm's own
/// limit is the hard one, 524,288 on many hosts. A table for that is 4 MiB, which the kernel
/// takes in pages of 2 MiB, and on a host without free ones that kept Firecracker from starting
/// for more than 5 s. So Firecracker gets at most 65,536. The namespace holder and pasta keep
/// fcvm's limit, and none of the processes has a large table.
#[tokio::test]
async fn test_only_the_vmm_gets_a_lower_limit_of_open_files_rootless() -> Result<()> {
    let (name, _, _, _) = common::unique_names("open-files");
    let args = ["podman", "run", "--name", &name, common::TEST_IMAGE];
    let (_child, pid) = common::spawn_fcvm_with_logs(&args, &name).await?;
    common::poll_health_by_pid(pid, 180).await?;

    let limit = |pid| proc_number(pid, "limits", "Max open files");
    let own = limit(pid)?;
    let vmm = common::firecracker_child_of(pid).context("fcvm has no Firecracker")?;
    let mut others = Vec::new();
    for child in common::descendants_of(pid) {
        let read = || -> Result<(String, u64, u64)> {
            let comm = std::fs::read_to_string(format!("/proc/{child}/comm"))?;
            let table = proc_number(child, "status", "FDSize:")?;
            Ok((comm.trim().to_string(), limit(child)?, table))
        };
        let (comm, limit, table) = match read() {
            Ok(read) => read,
            // A health check's process, which has ended.
            Err(_) if !std::path::Path::new(&format!("/proc/{child}")).exists() => continue,
            Err(error) => return Err(error),
        };
        println!("{comm:?} {child}: limit {limit}, table {table}");
        assert!(table <= 65536, "{comm:?} has a table for {table} files");
        if child == vmm {
            assert_eq!(limit, own.min(65536), "{comm:?}, fcvm has {own}");
        } else {
            assert_eq!(limit, own, "{comm:?}");
            others.push(comm);
        }
    }
    let holder = fcvm::network::netns_agent::COMM.to_str()?;
    for helper in [holder, "pasta"] {
        let found = others.iter().any(|comm| comm.starts_with(helper));
        assert!(found, "no {helper} among {others:?}");
    }
    common::kill_process(pid).await;
    Ok(())
}
