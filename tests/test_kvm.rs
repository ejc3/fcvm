//! Integration tests for nested virtualization.
//!
//! # Nested Virtualization Support
//!
//! Supports both architectures:
//! - **ARM64**: FEAT_NV2 (Graviton3+, c7g.metal) with `kvm-arm.mode=nested`
//! - **x86_64**: Intel VT-x / AMD-V with nested=1 (c5.metal or similar)
//!
//! ## L1→L2 Working!
//! - Host runs L1 with nested kernel (6.18) and `--privileged --map /mnt/fcvm-btrfs`
//! - L1 runs fcvm inside container to start L2
//! - L2 executes commands successfully
//!
//! ## Key Components
//! - **ARM64 host kernel**: 6.18 with `kvm-arm.mode=nested`
//! - **x86 host kernel**: Intel VT-x/AMD-V with `nested=1`
//! - **Nested kernel**: 6.18 with `CONFIG_KVM=y`, FUSE_REMAP_FILE_RANGE support
//! - **Firecracker**: NV2 fork with `--enable-nv2` (ARM64 only)
//! - **Shared storage**: `/mnt/fcvm-btrfs` mounted via FUSE-over-vsock
//!
//! ## How L2 Works
//! 1. Host writes L1 script to shared storage (`/mnt/fcvm-btrfs/l1-nested.sh`)
//! 2. Host runs: `fcvm podman run --kernel-profile nested --map /mnt/fcvm-btrfs --cmd /mnt/fcvm-btrfs/l1-nested.sh`
//! 3. L1's script: imports image from shared cache, runs `fcvm podman run --cmd "echo MARKER"`
//! 4. L2 echoes marker, exits
//!
//! ## Hardware Requirements
//! - **ARM64**: c7g.metal (Graviton3 / Neoverse-V1) with FEAT_NV2
//! - **x86_64**: c5.metal or bare metal with Intel VT-x / AMD-V nested support

#![cfg(feature = "privileged-tests")]

mod common;

use anyhow::{bail, Context, Result};
use std::process::Stdio;

/// Mount method for sharing the image cache directory with L1 VM
#[derive(Debug, Clone, Copy, PartialEq)]
enum ImageCacheMount {
    /// --map: FUSE-over-vsock (current default)
    Fuse,
    /// --nfs: shares directory via NFS over network
    Nfs,
}

impl ImageCacheMount {
    fn flag(&self) -> &'static str {
        match self {
            ImageCacheMount::Fuse => "--map",
            ImageCacheMount::Nfs => "--nfs",
        }
    }

    fn name(&self) -> &'static str {
        match self {
            ImageCacheMount::Fuse => "fuse",
            ImageCacheMount::Nfs => "nfs",
        }
    }
}

#[tokio::test]
async fn test_kvm_available_in_vm() -> Result<()> {
    println!("\nNested KVM test");
    println!("==================");
    println!("Verifying /dev/kvm works with nested kernel profile");

    let fcvm_path = common::find_fcvm_binary()?;
    let (vm_name, _, _, _) = common::unique_names("nested-kvm");

    // Start the VM with nested kernel profile
    // Use --privileged so the container can access /dev/kvm
    println!("\nStarting VM with nested kernel profile (privileged mode)...");
    let (mut child, fcvm_pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "bridged",
        "--kernel-profile",
        "nested",
        "--privileged",
        common::TEST_IMAGE,
    ])
    .await
    .context("spawning fcvm podman run with nested profile")?;
    println!("  fcvm process started (PID: {})", fcvm_pid);

    // Wait for VM to become healthy
    println!("  Waiting for VM to become healthy...");
    if let Err(e) = common::poll_health(&mut child, 180).await {
        let _ = child.kill().await;
        return Err(e.context("VM failed to become healthy"));
    }
    println!("  ✓ VM is healthy!");

    // Test 1: Check if /dev/kvm exists - MUST EXIST
    println!("\nTest 1: Check /dev/kvm exists");
    let output = tokio::process::Command::new(&fcvm_path)
        .args([
            "exec",
            "--pid",
            &fcvm_pid.to_string(),
            "--vm",
            "--",
            "ls",
            "-la",
            "/dev/kvm",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .context("running fcvm exec")?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    if !stderr.is_empty() {
        println!("  stderr: {}", stderr.trim());
    }

    if !output.status.success() {
        common::kill_process(fcvm_pid).await;
        bail!(
            "/dev/kvm NOT FOUND!\n\
            \n\
            The nested kernel was used but /dev/kvm doesn't exist.\n\
            stderr: {}\n\
            \n\
            Check:\n\
            1. Kernel built with CONFIG_KVM=y and CONFIG_VIRTUALIZATION=y\n\
            2. fc-agent creates /dev/kvm at boot (check fc-agent logs)\n\
            3. Host has /dev/kvm (nested virtualization requires host KVM)",
            stderr
        );
    }

    println!("  ✓ /dev/kvm exists: {}", stdout.trim());

    // Verify it's a character device
    assert!(
        stdout.contains("crw") || stdout.contains("c-"),
        "/dev/kvm must be a character device, got: {}",
        stdout
    );

    // Test 2: Check KVM is accessible from VM
    println!("\nTest 2: Verify /dev/kvm is accessible from VM");
    let output = tokio::process::Command::new(&fcvm_path)
        .args([
            "exec",
            "--pid",
            &fcvm_pid.to_string(),
            "--vm",
            "--",
            "sh",
            "-c",
            "test -r /dev/kvm && test -w /dev/kvm && echo 'OK' || echo 'FAIL'",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .context("running fcvm exec")?;

    let stdout = String::from_utf8_lossy(&output.stdout);

    if !stdout.contains("OK") {
        common::kill_process(fcvm_pid).await;
        bail!(
            "/dev/kvm exists but is NOT accessible from VM!\n\
            Check permissions: got '{}'",
            stdout.trim()
        );
    }
    println!("  ✓ /dev/kvm is readable and writable from VM");

    // Test 3: Check KVM is accessible from CONTAINER
    // This is the real test for nested virtualization - the container needs to use KVM
    println!("\nTest 3: Verify /dev/kvm is accessible from CONTAINER");
    let output = tokio::process::Command::new(&fcvm_path)
        .args([
            "exec",
            "--pid",
            &fcvm_pid.to_string(),
            // No --vm flag = runs inside container
            "--",
            "sh",
            "-c",
            "test -e /dev/kvm && test -r /dev/kvm && test -w /dev/kvm && echo 'OK' || echo 'FAIL'",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .context("running fcvm exec in container")?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    if !stdout.contains("OK") {
        common::kill_process(fcvm_pid).await;
        bail!(
            "/dev/kvm NOT accessible from container!\n\
            stdout: {}\n\
            stderr: {}\n\
            The container needs --privileged and --device /dev/kvm to access KVM.",
            stdout.trim(),
            stderr.trim()
        );
    }
    println!("  ✓ /dev/kvm is accessible from container");

    // Clean up
    common::kill_process(fcvm_pid).await;

    println!("\n✅ NESTED TEST PASSED - container can use /dev/kvm!");
    Ok(())
}

/// The PPI numbers of a device tree timer node's `interrupts` property, from
/// `od -An -v -tu1` of it: big-endian cells in threes (type, number, flags).
#[cfg(target_arch = "aarch64")]
fn timer_interrupt_ppis(od_output: &str) -> Result<Vec<u32>> {
    let bytes = od_output
        .split_whitespace()
        .map(|byte| {
            byte.parse::<u8>()
                .with_context(|| format!("od byte {byte:?}"))
        })
        .collect::<Result<Vec<u8>>>()?;
    anyhow::ensure!(
        !bytes.is_empty() && bytes.len() % 12 == 0,
        "the timer node's interrupts property is {} bytes, not a list of 12-byte entries",
        bytes.len()
    );
    bytes
        .chunks(12)
        .map(|entry| {
            let cell =
                |i: usize| u32::from_be_bytes([entry[i], entry[i + 1], entry[i + 2], entry[i + 3]]);
            anyhow::ensure!(cell(0) == 1, "interrupt type {} is not a PPI", cell(0));
            Ok(cell(4))
        })
        .collect()
}

/// The GIC interrupt number of the `arch_timer` line in `/proc/interrupts`.
#[cfg(target_arch = "aarch64")]
fn arch_timer_intid(proc_interrupts: &str) -> Result<u32> {
    let line = proc_interrupts
        .lines()
        .find(|line| line.split_whitespace().last() == Some("arch_timer"))
        .context("no arch_timer line in /proc/interrupts")?;
    let mut words = line
        .split_whitespace()
        .skip_while(|word| !word.starts_with("GIC"));
    words
        .next()
        .with_context(|| format!("no GIC column in {line:?}"))?;
    words
        .next()
        .with_context(|| format!("no interrupt number after the GIC column in {line:?}"))?
        .parse()
        .with_context(|| format!("interrupt number in {line:?}"))
}

/// A guest that has EL2 must be told the interrupt of the EL2 virtual timer.
///
/// A kernel that boots at EL2 with VHE keeps time on the EL2 virtual timer when its
/// device tree lists that timer's interrupt as the fifth of the timer node (PPI 12,
/// INTID 28, KVM's default for it). Without it the kernel prints
/// "arch_timer: [Firmware Bug]: VHE-capable CPU without EL2 virtual timer interrupt"
/// and falls back to the EL2 physical timer (PPI 10, INTID 26). Firecracker listed four
/// interrupts for every guest, so every guest of the nested profile ran on that
/// fallback, and so did the guests it started. On it the kernel keeps time on the
/// physical counter while its vDSO reads the virtual one, which is what let a wrong
/// counter offset turn into #2246's clock, and `test_nested_l3` took 276.7 s from L2's
/// marker to L3's against 202.5 s with the interrupt listed
/// (docs/reference/nested-virtualization.md, "Why the kernel and the vDSO read different
/// counters at all").
///
/// The name avoids "nested" so the CI root lane's filter keeps the test: it boots one
/// guest and starts nothing inside it.
#[cfg(target_arch = "aarch64")]
#[tokio::test]
async fn test_a_guest_with_el2_gets_the_hypervisor_virtual_timer_interrupt() -> Result<()> {
    let (vm_name, _, _, _) = common::unique_names("el2-timer");
    let (mut child, fcvm_pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "bridged",
        "--kernel-profile",
        "nested",
        "--privileged",
        common::TEST_IMAGE,
    ])
    .await
    .context("spawning fcvm podman run with the nested profile")?;
    if let Err(e) = common::poll_health(&mut child, 180).await {
        let _ = child.kill().await;
        return Err(e.context("VM failed to become healthy"));
    }

    let checks = async {
        let property = common::exec_in_vm(
            fcvm_pid,
            &[
                "/usr/bin/od",
                "-An",
                "-v",
                "-tu1",
                "/sys/firmware/devicetree/base/timer/interrupts",
            ],
        )
        .await
        .context("reading the timer node's interrupts property in the guest")?;
        let ppis = timer_interrupt_ppis(&property)?;
        anyhow::ensure!(
            ppis == [13, 14, 11, 10, 12],
            "the guest's timer node lists PPIs {ppis:?}; a guest with EL2 needs the EL2 virtual \
             timer's PPI 12 after the four every guest gets (13, 14, 11, 10)"
        );

        let interrupts = common::exec_in_vm(fcvm_pid, &["/usr/bin/cat", "/proc/interrupts"])
            .await
            .context("reading /proc/interrupts in the guest")?;
        let intid = arch_timer_intid(&interrupts)?;
        anyhow::ensure!(
            intid == 28,
            "the guest kernel's arch_timer interrupt is INTID {intid}; on the EL2 virtual timer \
             it is 28 (26 is the EL2 physical timer, the kernel's fallback)"
        );
        Ok(())
    }
    .await;
    common::kill_process(fcvm_pid).await;
    checks
}

/// A guest that single-steps a program must not leave its vCPU for every access to MDSCR_EL1.
///
/// Linux reads and writes MDSCR_EL1 twice each per step, with SS set and KDE and MDE clear. KVM
/// traps the first of these and hands the debug registers over, and the rest do not trap. The
/// nested profile's KVM withheld them unless KDE or MDE was set, so all four trapped, in every
/// guest that a nested guest started (#3250).
/// `a_trapped_debug_access_hands_the_registers_over_unless_it_traps_anyway` has the whole rule.
/// This runs the guest `tests/fixtures/nv-debug-single-step/step_guest.c` on the nested profile's
/// KVM.
///
/// The name avoids "nested" so the CI root lane's filter keeps the test: it boots one guest, and
/// the one inside it is a page of code.
#[cfg(target_arch = "aarch64")]
#[tokio::test]
async fn test_a_guest_that_single_steps_does_not_exit_for_every_access() -> Result<()> {
    let probe = tempfile::Builder::new()
        .prefix("fcvm-step-guest-")
        .tempdir_in("/mnt/fcvm-btrfs")
        .context("creating the probe's directory")?;
    let source = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/nv-debug-single-step/step_guest.c"
    );
    let binary = probe.path().join("step_guest");
    let built = tokio::process::Command::new("cc")
        .args(["-O2", "-Wall", "-Wextra", "-Werror", "-static", "-o"])
        .arg(&binary)
        .arg(source)
        .output()
        .await
        .context("running cc")?;
    anyhow::ensure!(
        built.status.success(),
        "cc failed on {source}:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );

    let (vm_name, _, _, _) = common::unique_names("step-guest");
    let map = format!("{}:/probe:ro", probe.path().display());
    let (mut child, fcvm_pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "bridged",
        "--kernel-profile",
        "nested",
        "--privileged",
        "--map",
        &map,
        common::TEST_IMAGE,
    ])
    .await
    .context("spawning fcvm podman run with the nested profile")?;
    if let Err(e) = common::poll_health(&mut child, 180).await {
        let _ = child.kill().await;
        return Err(e.context("VM failed to become healthy"));
    }

    let output = common::exec_in_container(fcvm_pid, &["/probe/step_guest"]).await;
    common::kill_process(fcvm_pid).await;
    let output = output.context("running the single-stepping guest in the VM")?;
    println!("{}", output.trim());
    let words: Vec<&str> = output.split_whitespace().collect();
    let ["steps", steps, "exits", exits] = words[..] else {
        bail!("step_guest printed {output:?}");
    };
    let (steps, exits): (u64, u64) = (steps.parse()?, exits.parse()?);
    // One exit hands the registers over, and so does one after each time the vCPU's thread is
    // scheduled out. Four a step is what withholding them costs.
    anyhow::ensure!(
        steps > 0 && exits < steps / 10,
        "the guest left its vCPU {exits} times in {steps} single steps"
    );
    Ok(())
}

/// A pause and a resume with no snapshot between them must leave the guest reachable
/// over vsock.
///
/// Firecracker's vsock device holds back host-to-guest delivery while a
/// `TRANSPORT_RESET` event it published waits for the guest's acknowledgment. Only a
/// snapshot's save publishes one. The nested profile's Firecracker armed that wait on
/// every resume, so after a resume with no save the guest had nothing to acknowledge
/// and every host-initiated vsock connection, `fcvm exec` included, hung for good
/// (#2180). fcvm resumes a VM without a save when a snapshot create fails between its
/// pause and its save.
///
/// The name avoids "nested" so the CI root lane's filter keeps the test: it boots one
/// guest and starts nothing inside it.
#[cfg(target_arch = "aarch64")]
#[tokio::test]
async fn test_exec_answers_after_a_pause_and_resume_with_no_snapshot() -> Result<()> {
    // `fcvm exec` answers in milliseconds; a gated vsock device never answers.
    const EXEC_HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(90);

    let (vm_name, _, _, _) = common::unique_names("bare-resume");
    let (mut child, fcvm_pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "bridged",
        "--kernel-profile",
        "nested",
        "--privileged",
        common::TEST_IMAGE,
    ])
    .await
    .context("spawning fcvm podman run with the nested profile")?;
    if let Err(e) = common::poll_health(&mut child, 180).await {
        let _ = child.kill().await;
        return Err(e.context("VM failed to become healthy"));
    }

    let checks = async {
        let before = tokio::time::timeout(
            EXEC_HANG_GUARD,
            common::exec_in_vm(fcvm_pid, &["/usr/bin/echo", "before"]),
        )
        .await
        .map_err(|_| {
            anyhow::anyhow!("fcvm exec did not answer within {EXEC_HANG_GUARD:?} before the pause")
        })?
        .context("fcvm exec before the pause")?;
        anyhow::ensure!(
            before.trim() == "before",
            "exec before the pause printed {before:?}"
        );

        let client = common::firecracker_client_by_pid(fcvm_pid).await?;
        client
            .patch_vm_state(fcvm::firecracker::api::VmState {
                state: "Paused".to_string(),
            })
            .await
            .context("pausing the VM through the Firecracker API")?;
        client
            .patch_vm_state(fcvm::firecracker::api::VmState {
                state: "Resumed".to_string(),
            })
            .await
            .context("resuming the VM through the Firecracker API")?;

        let after = tokio::time::timeout(
            EXEC_HANG_GUARD,
            common::exec_in_vm(fcvm_pid, &["/usr/bin/echo", "after"]),
        )
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "fcvm exec did not answer within {EXEC_HANG_GUARD:?} after a pause and a resume \
                 with no snapshot between: the vsock device holds host-to-guest delivery for a \
                 TRANSPORT_RESET acknowledgment the guest was never asked for (#2180)"
            )
        })?
        .context("fcvm exec after the pause and resume")?;
        anyhow::ensure!(
            after.trim() == "after",
            "exec after the resume printed {after:?}"
        );
        Ok(())
    }
    .await;
    common::kill_process(fcvm_pid).await;
    checks
}

#[cfg(target_arch = "aarch64")]
#[test]
fn the_timer_interrupt_parsers_read_what_a_guest_prints() {
    // A four-interrupt timer node (13, 14, 11, 10), then the fifth (12): type 1, flags 4.
    let four = "0 0 0 1 0 0 0 13 0 0 0 4 0 0 0 1 0 0 0 14 0 0 0 4\n \
                0 0 0 1 0 0 0 11 0 0 0 4 0 0 0 1 0 0 0 10 0 0 0 4\n";
    assert_eq!(timer_interrupt_ppis(four).unwrap(), [13, 14, 11, 10]);
    let five = format!("{four} 0 0 0 1 0 0 0 12 0 0 0 4\n");
    assert_eq!(timer_interrupt_ppis(&five).unwrap(), [13, 14, 11, 10, 12]);
    assert!(timer_interrupt_ppis("0 0 0 1 0 0 0 13\n").is_err());
    assert!(timer_interrupt_ppis("").is_err());

    let interrupts = "           CPU0       CPU1\n \
        11:       5210       4873     GICv3  28 Level     arch_timer\n \
        13:          0          0     GICv3  27 Level     kvm guest vtimer\n";
    assert_eq!(arch_timer_intid(interrupts).unwrap(), 28);
    assert!(arch_timer_intid("  9:  1  GICv3  33 Level  uart-pl011\n").is_err());
}

/// Read one file inside a VM. `Err` carries what the guest said about the
/// failure, so an unreadable file is distinguishable from an empty one.
async fn read_file_in_vm(
    fcvm_path: &std::path::Path,
    pid: u32,
    path: &str,
) -> Result<Result<String, String>> {
    let output = tokio::process::Command::new(fcvm_path)
        .args(["exec", "--pid", &pid.to_string(), "--vm", "--", "cat", path])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .with_context(|| format!("exec cat {path} in VM {pid}"))?;

    if output.status.success() {
        return Ok(Ok(String::from_utf8_lossy(&output.stdout).into_owned()));
    }

    // The exec's stderr carries fcvm's own log lines as well as the guest's,
    // and the guest's complaint is the last of them.
    let stderr = String::from_utf8_lossy(&output.stderr);
    let reason = stderr
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| line.chars().take(200).collect::<String>())
        .unwrap_or_else(|| format!("exec exited with {}", output.status));
    Ok(Err(reason))
}

/// Fail unless L1 names a nameserver the inner fcvm can hand to L2.
///
/// The verdict comes from the same function the inner fcvm's own launch uses
/// (`nameservers_from_sources`), so this cannot pass an L1 the inner fcvm would
/// reject, or reject one it would accept. On failure it prints the L1 state
/// that produced the verdict: both resolv.conf sources and the command line
/// fc-agent configured them from.
async fn assert_l1_dns_is_usable(fcvm_path: &std::path::Path, pid: u32) -> Result<()> {
    let mut sources = Vec::new();
    for path in fcvm::network::RESOLV_CONF_SOURCES {
        sources.push(fcvm::network::ResolvSource {
            path: path.to_string(),
            content: read_file_in_vm(fcvm_path, pid, path).await?,
        });
    }

    match fcvm::network::nameservers_from_sources(&sources) {
        Ok(servers) => {
            println!("   ✓ L1 nameservers usable by the inner fcvm: {servers:?}");
            Ok(())
        }
        Err(verdict) => {
            let cmdline = read_file_in_vm(fcvm_path, pid, "/proc/cmdline").await?;
            let mut state = String::new();
            for source in &sources {
                state.push_str(&format!("--- {} ---\n", source.path));
                match &source.content {
                    Ok(body) => state.push_str(body),
                    Err(reason) => state.push_str(&format!("<unreadable: {reason}>\n")),
                }
            }
            state.push_str("--- /proc/cmdline ---\n");
            match &cmdline {
                Ok(body) => state.push_str(body),
                Err(reason) => state.push_str(&format!("<unreadable: {reason}>\n")),
            }
            bail!(
                "L1 reports healthy with no nameserver the inner fcvm can use: {verdict:#}\n\
                 L1 state:\n{state}"
            )
        }
    }
}

/// The host's side of a nested run that has not finished: the load, and every thread of
/// the outer fcvm (whose fuse-pipe server serves L1's map of the store, where L2's disk
/// is) and of its children (the outer firecracker) with its state and wchan, and the
/// kernel stack of each thread in D state (#2476).
fn host_stall_state(outer_pid: u32) -> String {
    let read = |path: String| std::fs::read_to_string(path).unwrap_or_default();
    let mut out = format!("   host loadavg: {}", read("/proc/loadavg".into()));
    let mut pids = vec![outer_pid];
    pids.extend(common::children_of(outer_pid));
    for pid in pids {
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
            continue;
        };
        let mut tids: Vec<u32> = tasks
            .flatten()
            .filter_map(|t| t.file_name().to_str()?.parse().ok())
            .collect();
        tids.sort_unstable();
        for tid in tids {
            let base = format!("/proc/{pid}/task/{tid}");
            let comm = read(format!("{base}/comm"));
            let stat = read(format!("{base}/stat"));
            let state = stat
                .rsplit_once(") ")
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .unwrap_or("?");
            let wchan = read(format!("{base}/wchan"));
            out.push_str(&format!("   {pid}/{tid} {state} {wchan} {}\n", comm.trim()));
            if state == "D" {
                for line in read(format!("{base}/stack")).lines() {
                    out.push_str(&format!("       {line}\n"));
                }
            }
        }
    }
    out
}

/// Test running fcvm inside an fcvm VM (single level nesting)
///
/// This test:
/// 1. Starts an outer VM with nested kernel + privileged mode
/// 2. Mounts host fcvm binary and assets into the VM
/// 3. Verifies /dev/kvm is accessible from the guest
/// 4. Tests if nested KVM actually works (KVM_CREATE_VM ioctl)
/// 5. If nested KVM works, runs fcvm inside the outer VM
///
/// REQUIRES: ARM64 with FEAT_NV2 and kvm-arm.mode=nested, or x86 with Intel VT-x/AMD-V nested=1
/// Skips if nested KVM isn't available.
#[tokio::test]
async fn test_nested_run_fcvm_inside_vm() -> Result<()> {
    println!("\nNested VM Test: Run fcvm inside fcvm");
    println!("=====================================");

    let fcvm_path = common::find_fcvm_binary()?;
    let fcvm_dir = fcvm_path.parent().unwrap();
    let (vm_name, _, _, _) = common::unique_names("nested-full");

    // 1. Start outer VM with nested kernel profile
    println!("\n1. Starting outer VM with nested kernel profile...");
    println!("   Mounting: /mnt/fcvm-btrfs (assets) and fcvm binary");

    let fcvm_volume = format!("{}:/opt/fcvm", fcvm_dir.display());
    // Mount the active isolated config so inner fcvm uses this exact worktree.
    let config_dir = common::active_fcvm_config_dir();
    let config_mount = format!("{}:/root/.config/fcvm:ro", config_dir.display());
    // Use nginx so health check works (bridged networking does HTTP health check to port 80)
    // Note: firecracker is in /mnt/fcvm-btrfs/bin which is mounted via the btrfs mount
    let (mut _child, outer_pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "bridged",
        "--kernel-profile",
        "nested",
        "--privileged",
        "--map",
        "/mnt/fcvm-btrfs:/mnt/fcvm-btrfs",
        "--map",
        &fcvm_volume,
        "--map",
        &config_mount,
        common::TEST_IMAGE, // nginx:alpine - has HTTP server on port 80
    ])
    .await
    .context("spawning outer VM")?;

    println!("   Outer VM started (PID: {})", outer_pid);

    // Wait for outer VM
    println!("   Waiting for outer VM to be healthy...");
    if let Err(e) = common::poll_health_by_pid(outer_pid, 120).await {
        common::kill_process(outer_pid).await;
        return Err(e.context("outer VM failed to become healthy"));
    }
    println!("   ✓ Outer VM is healthy!");

    // The inner fcvm picks the L2 guest's resolver by reading L1's resolv.conf
    // sources, so a healthy L1 that has no usable nameserver fails the inner
    // run with an error about the host's DNS, naming nothing about L1 (#875).
    // Assert the invariant here, where the state that decided it can be shown.
    if let Err(e) = assert_l1_dns_is_usable(&fcvm_path, outer_pid).await {
        common::kill_process(outer_pid).await;
        return Err(e);
    }

    // 2. Verify mounts and /dev/kvm inside outer VM
    println!("\n2. Verifying mounts inside outer VM...");
    let output = tokio::process::Command::new(&fcvm_path)
        .args([
            "exec",
            "--pid",
            &outer_pid.to_string(),
            "--vm",
            "--",
            "sh",
            "-c",
            "ls -la /opt/fcvm/fcvm /mnt/fcvm-btrfs/kernels/ /dev/kvm 2>&1 | head -10",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    println!("   {}", stdout.trim().replace('\n', "\n   "));

    if !stdout.contains("fcvm") || !stdout.contains("vmlinux") {
        common::kill_process(outer_pid).await;
        bail!("Required files not mounted in outer VM:\n{}", stdout);
    }
    println!("   ✓ All required files mounted");

    // 3. Test if nested KVM actually works
    println!("\n3. Testing if nested KVM works (KVM_CREATE_VM ioctl)...");

    // First, check kernel config and dmesg for KVM-related messages
    let debug_output = tokio::process::Command::new(&fcvm_path)
        .args([
            "exec", "--pid", &outer_pid.to_string(), "--vm",
            "sh", "-c", r#"
echo "=== Kernel config (KVM/VIRTUALIZATION) ==="
zcat /proc/config.gz 2>/dev/null | grep -E "^CONFIG_(KVM|VIRTUALIZATION)" || echo "config.gz not available"

echo ""
echo "=== dmesg: KVM messages ==="
dmesg 2>/dev/null | grep -i kvm | head -20 || echo "dmesg not available"

echo ""
echo "=== dmesg: VHE/EL2 messages ==="
dmesg 2>/dev/null | grep -iE "(vhe|el2|hyp)" | head -10 || echo "none found"

echo ""
echo "=== CPU features ==="
cat /proc/cpuinfo | grep -E "^(Features|CPU implementer)" | head -2

echo ""
echo "=== /dev/kvm status ==="
ls -la /dev/kvm 2>&1
"#,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .context("getting debug info")?;

    let debug_stdout = String::from_utf8_lossy(&debug_output.stdout);
    println!(
        "   Debug info:\n{}",
        debug_stdout
            .lines()
            .map(|l| format!("   {}", l))
            .collect::<Vec<_>>()
            .join("\n")
    );

    let output = tokio::process::Command::new(&fcvm_path)
        .args([
            "exec",
            "--pid",
            &outer_pid.to_string(),
            "--vm",
            "--",
            "python3",
            "-c",
            r#"
import os
import fcntl
KVM_GET_API_VERSION = 0xAE00
KVM_CREATE_VM = 0xAE01
try:
    fd = os.open("/dev/kvm", os.O_RDWR)
    version = fcntl.ioctl(fd, KVM_GET_API_VERSION, 0)
    vm_fd = fcntl.ioctl(fd, KVM_CREATE_VM, 0)
    os.close(vm_fd)
    os.close(fd)
    print("NESTED_KVM_WORKS")
except OSError as e:
    print(f"NESTED_KVM_FAILED: {e}")
"#,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .context("testing nested KVM")?;

    let stdout = String::from_utf8_lossy(&output.stdout);

    if !stdout.contains("NESTED_KVM_WORKS") {
        // Nested KVM not available - skip the test
        common::kill_process(outer_pid).await;
        println!("SKIPPED: Nested KVM not available (KVM_CREATE_VM failed)");
        println!("         This requires: ARM64 with FEAT_NV2 + kvm-arm.mode=nested, or x86 with nested=1");
        if stdout.contains("NESTED_KVM_FAILED") {
            println!("         Error: {}", stdout.trim());
        }
        return Ok(());
    }
    println!("   ✓ Nested KVM works! Proceeding with nested VM test.");

    // 4. Run fcvm inside the outer VM (only if nested KVM works)
    println!("\n4. Running fcvm inside outer VM (NESTED)...");
    println!("   This will create a nested VM inside the outer VM");

    // Run fcvm with bridged networking inside the outer VM
    // The outer VM has --privileged so iptables/namespaces work
    // Use --cmd for the container command (fcvm doesn't support trailing args after IMAGE)
    // Set HOME explicitly to ensure config file is found
    // Assembled by the guest from two halves (see the assertion below), so this literal
    // cannot appear in the argv fcvm echoes into the stderr this test captures.
    const NESTED_MARKER: &str = "NESTED_SUCCESS_INNER_VM_WORKS";

    let inner_snapshot_env = std::env::var("FCVM_NO_SNAPSHOT")
        .ok()
        .filter(|value| !value.is_empty())
        .map(|_| "export FCVM_NO_SNAPSHOT=1")
        .unwrap_or("");
    let inner_cmd = format!(
        r#"
        export PATH=/opt/fcvm:/mnt/fcvm-btrfs/bin:$PATH
        export HOME=/root
        # RUST_LOG does not cross the exec boundary, and the inner fcvm's
        # default level suppresses the INFO-tier lines that carry the L2
        # serial console it streams. Without this the captured tail is a
        # few hundred bytes of health-monitor warnings (measured 262 bytes
        # over a full 600s wedge) instead of the console evidence the
        # bounded run exists to surface.
        export RUST_LOG=info
        {inner_snapshot_env}
        # Load tun kernel module (needed for TAP device creation)
        modprobe tun 2>/dev/null || true
        mkdir -p /dev/net
        mknod /dev/net/tun c 10 200 2>/dev/null || true
        chmod 666 /dev/net/tun
        cd /mnt/fcvm-btrfs
        # Use bridged networking (outer VM is privileged so iptables works)
        # Use ECR image to avoid Docker Hub rate limits
        #
        # Bound the inner run so a wedged L2 fails inside this exec instead of
        # tripping the outer per-test timeout: nextest kills the whole test
        # before the exec returns, which discards everything the inner fcvm
        # wrote (including the L2 serial console it streams), leaving a bare
        # TIMEOUT with no evidence. The file redirect (rather than a command
        # substitution) matters too: a surviving grandchild holding the pipe
        # would block the capture even after timeout(1) reaps the inner fcvm.
        # SIGTERM from timeout(1) lets the inner fcvm tear the L2 VM down.
        inner_log=/tmp/inner-fcvm-run.log
        # A data dir of L1's own on the mapped store (the same filesystem as the
        # base rootfs, so the L2 disk is a reflink). The host's data dir holds
        # host root's owner records, and flock over fuse-pipe is granted in each
        # guest kernel, so an L1 reclaim pass there could take a live host
        # owner's lock and undo its resources (#1393).
        NESTED_DATA=/mnt/fcvm-btrfs/nd/$(cut -c1-8 /proc/sys/kernel/random/uuid)
        mkdir -p $NESTED_DATA/state $NESTED_DATA/vm-disks
        # The inner run goes in the background so that the state of one that
        # stalls is taken while it is stalled (#2476): every 120 s, L1's load,
        # memory, reclaim and pressure counters, pending FUSE requests (L2's
        # disk is a file on L1's FUSE map of the host store), the state and
        # wchan of every fcvm and firecracker thread, the kernel stacks of
        # firecracker's threads and of every thread in D state, and what can
        # be read in L2 through an exec.
        FCVM_DATA_DIR=$NESTED_DATA timeout 600 fcvm podman run \
            --name inner-test \
            --network bridged \
            --cmd "printf '%s_%s\n' NESTED_SUCCESS INNER_VM_WORKS" \
            public.ecr.aws/nginx/nginx:alpine >"$inner_log" 2>&1 </dev/null &
        inner=$!
        started=$(date +%s)
        stall_log=/tmp/inner-fcvm-stall.log
        stall_state() {{
            echo "=== inner fcvm still running $(( $(date +%s) - started )) s after its start ($(date -u +%T)) ==="
            echo "--- L1 loadavg: $(cat /proc/loadavg)"
            grep -E '^(MemTotal|MemFree|MemAvailable|Cached|AnonPages|Dirty|Writeback|WritebackTmp):' /proc/meminfo
            grep -E '^(pgmajfault|workingset_refault_file|pgsteal_direct|allocstall_normal|oom_kill) ' /proc/vmstat
            for f in memory io cpu; do echo "pressure $f: $(cat /proc/pressure/$f 2>/dev/null | tr '\n' ' ')"; done
            echo "--- L1 FUSE connections ---"
            for c in /sys/fs/fuse/connections/*; do
                [ -d "$c" ] && echo "$c waiting=$(cat "$c/waiting") max_background=$(cat "$c/max_background")"
            done
            echo "--- L1 threads of fcvm and firecracker (pid tid stat wchan time comm) ---"
            pids=$(ps -eo pid=,comm= | awk '$2 ~ /^(fcvm|firecracker)/ {{print $1}}')
            for p in $pids; do ps -L -o pid=,tid=,stat=,wchan:32=,time=,comm= -p "$p"; done
            echo "--- L1 kernel stacks: firecracker's threads, and every thread in D state ---"
            tids=$(
                for p in $pids; do
                    case "$(cat /proc/$p/comm)" in firecracker*) ls /proc/$p/task ;; esac
                done
                ps -eLo tid=,stat= | awk '$2 ~ /^D/ {{print $1}}'
            )
            for t in $(printf '%s\n' $tids | sort -un); do
                echo "-- tid $t $(cat /proc/$t/comm 2>/dev/null) wchan=$(cat /proc/$t/wchan 2>/dev/null)"
                cat /proc/$t/stack 2>/dev/null
            done
            inner_fcvm=$(pgrep -P "$inner" -x fcvm)
            [ -n "$inner_fcvm" ] || return 0
            echo "--- L2, through fcvm exec (bounded at 30 s) ---"
            FCVM_DATA_DIR=$NESTED_DATA RUST_LOG=warn timeout 30 fcvm exec --pid "$inner_fcvm" --vm -- sh -c '
                echo "L2 loadavg: $(cat /proc/loadavg)"
                grep -E "^(MemTotal|MemAvailable|Cached|AnonPages|Dirty|Writeback):" /proc/meminfo
                ps -eo pid,stat,wchan:32,etime,comm
                for p in $(pgrep -x podman) $(pgrep -x conmon) $(ps -eo pid=,stat= | awk "\$2 ~ /^D/ {{print \$1}}"); do
                    echo "-- pid $p $(cat /proc/$p/comm)"
                    cat /proc/$p/stack
                done
                ss -tnpi'
            echo "fcvm exec into L2 exited $?"
        }}
        (while sleep 120; do stall_state; done) >"$stall_log" 2>&1 </dev/null &
        watcher=$!
        wait "$inner"
        rc=$?
        kill $(pgrep -P "$watcher") "$watcher" 2>/dev/null
        wait "$watcher" 2>/dev/null
        echo "INNER_FCVM_EXIT_CODE=$rc"
        # The health monitor's line every 3 s fills the tail of a stalled run.
        grep -v 'health check still failing' "$inner_log" | tail -c 131072
        rm -rf "$NESTED_DATA"
        if [ "$rc" -ne 0 ]; then
            echo "=== L1 dmesg tail ==="
            dmesg | tail -80
        fi
        # Last, so that the first lines the test prints stay the exit status and
        # the inner log; the test prints this section on its own.
        if [ -s "$stall_log" ]; then
            echo "=== INNER FCVM STALL STATE ==="
            tail -c 262144 "$stall_log"
            echo "=== END OF INNER FCVM STALL STATE ==="
        fi
        exit "$rc"
    "#
    );

    let exec = tokio::process::Command::new(&fcvm_path)
        .args([
            "exec",
            "--pid",
            &outer_pid.to_string(),
            "--vm",
            "--",
            "sh",
            "-c",
            inner_cmd.as_str(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();
    // While the inner run has not finished, the host's side of it every 120 s, the same
    // interval as L1's own capture in the script above (#2476).
    tokio::pin!(exec);
    let mut tick = tokio::time::interval_at(
        tokio::time::Instant::now() + std::time::Duration::from_secs(120),
        std::time::Duration::from_secs(120),
    );
    let output = loop {
        tokio::select! {
            output = &mut exec => break output.context("running fcvm inside outer VM")?,
            _ = tick.tick() => println!(
                "   === host state, inner run not finished ===\n{}",
                host_stall_state(outer_pid)
            ),
        }
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    println!("   Inner VM output:");
    for line in stdout.lines().take(20) {
        println!("     {}", line);
    }
    if let Some(start) = stdout.find("=== INNER FCVM STALL STATE ===") {
        let end = stdout[start..]
            .find("=== END OF INNER FCVM STALL STATE ===")
            .map_or(stdout.len(), |at| start + at);
        println!("{}", &stdout[start..end]);
    }
    if !stderr.is_empty() {
        println!("   Inner VM stderr (last 10 lines):");
        for line in stderr
            .lines()
            .rev()
            .take(10)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            println!("     {}", line);
        }
    }

    // 5. Cleanup
    println!("\n5. Cleaning up outer VM...");
    common::kill_process(outer_pid).await;

    // 6. Verify success
    //
    // Check both stdout and stderr since fcvm logs container output to its own stderr
    // with [ctr:stdout] prefix, so when running via exec, the output appears in stderr.
    //
    // The marker MUST NOT appear literally in the command we send. fcvm logs the whole
    // argv at INFO ("exec request acknowledged, command starting command=[...]") and that
    // log lands in the captured stderr — so a literal `echo NESTED_SUCCESS_INNER_VM_WORKS`
    // made this assertion match fcvm's echo of the command it was about to run, whether or
    // not the inner VM ever produced a byte. On 2026-08-08, run 31259262664 "passed" three
    // times that way in 9.7s/20.1s/6.7s (the three fastest of 94 recorded executions) while
    // the inner fcvm was dying with "ensuring rootfs free space: e2fsck found uncorrectable
    // errors". The guest therefore assembles the marker from two halves via printf, so the
    // joined string can only exist if the guest actually ran the command.
    assert!(
        !inner_cmd.contains(NESTED_MARKER),
        "the success marker `{NESTED_MARKER}` appears literally in the command sent to the \
         guest. fcvm echoes the argv into its own stderr, which this test captures, so the \
         assertion below would pass without the inner VM running at all. Build the marker \
         in the guest (e.g. printf '%s_%s') instead of inlining it."
    );

    // The marker alone is not a pass: the inner fcvm can print it and then never exit, and
    // its run ends only at `timeout 600` with 124 (#2476, CI job 149648361470). The L1
    // script prints the inner fcvm's status on a line of its own, in stdout, where fcvm's
    // echo of the argv (which holds `=$rc`, not a number) does not go.
    let inner_exit = stdout
        .lines()
        .find_map(|line| line.trim().strip_prefix("INNER_FCVM_EXIT_CODE="))
        .map(str::to_owned);
    if inner_exit.as_deref() != Some("0") {
        bail!(
            "the inner fcvm did not exit 0 (INNER_FCVM_EXIT_CODE={}); its log, L1's dmesg \
             and the stall capture are in the output above\n\
             Got stdout: {}\n\
             Got stderr: {}",
            inner_exit.as_deref().unwrap_or("<missing>"),
            stdout,
            stderr
        );
    }

    let combined = format!("{}\n{}", stdout, stderr);
    if combined.contains(NESTED_MARKER) {
        println!("\n✅ NESTED TEST PASSED!");
        println!("   Successfully ran fcvm inside fcvm (nested virtualization)");
        Ok(())
    } else {
        bail!(
            "Nested virtualization failed - inner VM did not produce expected output\n\
             Expected: {NESTED_MARKER}\n\
             Got stdout: {}\n\
             Got stderr: {}",
            stdout,
            stderr
        );
    }
}

/// `localhost/nested-test` as a docker-archive at
/// `/mnt/fcvm-btrfs/image-cache/{digest}.oci.tar`, the path the nested levels
/// `podman load` from. The tests used to find this file only when an earlier
/// launch of the image had left it in the image cache, and a fresh store has
/// none: every L3 and L4 test then failed in L1 with "stat
/// /mnt/image-cache/<digest>.oci.tar: no such file or directory" (#660). It is
/// exported by image ID, under a unique temporary name, and renamed into place.
async fn nested_test_archive(digest_stripped: &str) -> Result<String> {
    // The archive is named by digest and reused while it exists, so an empty digest
    // would name every build's image the same file and run a stale one.
    if digest_stripped.is_empty() {
        bail!("localhost/nested-test has no digest to name its archive by");
    }
    let path = format!("/mnt/fcvm-btrfs/image-cache/{digest_stripped}.oci.tar");
    if std::path::Path::new(&path).exists() {
        return Ok(path);
    }
    let id_output = tokio::process::Command::new("podman")
        .args(["inspect", "localhost/nested-test", "--format", "{{.Id}}"])
        .output()
        .await
        .context("getting the nested-test image ID")?;
    let image_id = String::from_utf8_lossy(&id_output.stdout)
        .trim()
        .to_string();
    if image_id.is_empty() {
        bail!(
            "no image ID for localhost/nested-test: {}",
            String::from_utf8_lossy(&id_output.stderr)
        );
    }
    tokio::fs::create_dir_all("/mnt/fcvm-btrfs/image-cache").await?;
    let temp = format!("{path}.tmp-{}", uuid::Uuid::new_v4());
    fcvm::commands::podman::export_image_archive(
        &image_id,
        "localhost/nested-test",
        std::path::Path::new(&temp),
        None,
    )
    .await
    .context("exporting localhost/nested-test for the nested levels")?;
    tokio::fs::rename(&temp, &path)
        .await
        .with_context(|| format!("publishing {path}"))?;
    Ok(path)
}

/// Run an nested chain test with configurable depth.
///
/// This function attempts to run VMs nested N levels deep:
/// Host → Level 1 → Level 2 → ... → Level N
///
/// Each nested level uses localhost/nested-test which has fcvm baked in.
///
/// REQUIRES: ARM64 with FEAT_NV2 + kvm-arm.mode=nested, or x86 with nested=1
#[allow(dead_code)] // Helper for future L3+ tests (currently L3 is too slow)
async fn run_nested_chain(total_levels: usize) -> Result<()> {
    let success_marker = format!("NESTED_CHAIN_{}_LEVELS_SUCCESS", total_levels);

    println!("\nNested Chain Test: {} levels of nested VMs", total_levels);
    println!("{}", "=".repeat(50));

    // Ensure prerequisites
    common::ensure_nested_image().await?;

    let fcvm_path = common::find_fcvm_binary()?;

    // Mount the active isolated config into the first nested level.
    let config_dir = common::active_fcvm_config_dir();
    let config_mount = format!("{}:/root/.config/fcvm:ro", config_dir.display());

    // Track PIDs for cleanup
    let mut level_pids: Vec<u32> = Vec::new();

    // Helper to cleanup all VMs (takes ownership to avoid lifetime issues)
    async fn cleanup_vms(pids: Vec<u32>) {
        for pid in pids.into_iter().rev() {
            common::kill_process(pid).await;
        }
    }

    // === Level 1: Start from host with localhost/nested-test ===
    // This image has fcvm baked in, fcvm handles export to cache automatically
    println!("\n[Level 1] Starting outer VM from host...");
    let (vm_name_1, _, _, _) = common::unique_names("nested-L1");

    // L1 uses 4GB RAM (needs to fit L2-L4 inside + overhead)
    let (mut _child1, pid1) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name_1,
        "--network",
        "bridged",
        "--kernel-profile",
        "nested",
        "--privileged",
        "--mem",
        "4096", // L1 gets 4GB, nested VMs get progressively less
        "--map",
        "/mnt/fcvm-btrfs:/mnt/fcvm-btrfs",
        "--map",
        &config_mount,
        "localhost/nested-test",
    ])
    .await
    .context("spawning Level 1 VM")?;

    level_pids.push(pid1);
    println!("[Level 1] Started (PID: {}), waiting for health...", pid1);

    if let Err(e) = common::poll_health_by_pid(pid1, 180).await {
        cleanup_vms(level_pids.clone()).await;
        return Err(e.context("Level 1 VM failed to become healthy"));
    }
    println!("[Level 1] ✓ Healthy!");

    // Check if nested KVM works before proceeding
    // Run in container (default) which has python3 and access to /dev/kvm (privileged)
    println!("\n[Level 1] Checking if nested KVM works...");
    let output = tokio::process::Command::new(&fcvm_path)
        .args([
            "exec",
            "--pid",
            &pid1.to_string(),
            // Default is container exec (no --vm flag needed)
            "--",
            "python3",
            "-c",
            r#"
import os, fcntl
try:
    fd = os.open("/dev/kvm", os.O_RDWR)
    vm_fd = fcntl.ioctl(fd, 0xAE01, 0)  # KVM_CREATE_VM
    os.close(vm_fd)
    os.close(fd)
    print("NESTED_KVM_OK")
except OSError as e:
    print(f"NESTED_KVM_FAIL: {e}")
"#,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    if !stdout.contains("NESTED_KVM_OK") {
        cleanup_vms(level_pids.clone()).await;
        println!("SKIPPED: Nested KVM not available");
        println!(
            "         Requires ARM64 with FEAT_NV2 + kvm-arm.mode=nested, or x86 with nested=1"
        );
        return Ok(());
    }
    println!("[Level 1] ✓ Nested KVM works!");

    // Build a nested script that chains all levels
    // Each level starts the next, innermost level echoes success
    // This creates a single deeply-nested command that runs through all levels

    // Get the exact image digest so we can pass the explicit cache path down the chain
    let nested_image = "localhost/nested-test";
    let digest_output = tokio::process::Command::new("podman")
        .args(["inspect", nested_image, "--format", "{{.Digest}}"])
        .output()
        .await
        .context("getting image digest")?;
    let image_digest = String::from_utf8_lossy(&digest_output.stdout)
        .trim()
        .to_string();
    if image_digest.is_empty() || !image_digest.starts_with("sha256:") {
        bail!(
            "Failed to get image digest: {:?}",
            String::from_utf8_lossy(&digest_output.stderr)
        );
    }
    // Strip sha256: prefix to match fcvm's cache path format
    let digest_stripped = image_digest.trim_start_matches("sha256:");
    let image_cache_path = nested_test_archive(digest_stripped).await?;
    println!("[Setup] Image digest: {}", image_digest);
    println!("[Setup] Cache path: {}", image_cache_path);

    // Get the nested kernel path for the nesting script
    let nested_kernel =
        fcvm::setup::get_kernel_path("nested").context("getting nested kernel path")?;
    let kernel_path_str = nested_kernel.to_string_lossy();

    // The nesting script is baked into the container at /usr/local/bin/nested
    // It takes: nested <current_level> <max_level> <kernel_path> <image_cache_path>
    // Starting from level 2 (L1 is already running), going to total_levels
    let nested_cmd = format!(
        "nested 2 {} {} {}",
        total_levels, kernel_path_str, image_cache_path
    );

    println!(
        "\n[Levels 2-{}] Starting nested nested chain from Level 1...",
        total_levels
    );
    println!("  This will boot {} VMs sequentially", total_levels - 1);

    // Run in container (default, no --vm) because the nesting script is in the container
    let output = tokio::process::Command::new(&fcvm_path)
        .args([
            "exec",
            "--pid",
            &pid1.to_string(),
            // Default is container exec (no --vm flag)
            "--",
            "sh",
            "-c",
            &nested_cmd,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .context("running nested nested chain")?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{}\n{}", stdout, stderr);

    println!("\n[Chain Output] (last 30 lines):");
    for line in combined
        .lines()
        .rev()
        .take(30)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        println!("  {}", line);
    }

    // Cleanup Level 1 (cascades to inner levels)
    println!("\nCleaning up all VMs...");
    cleanup_vms(level_pids.clone()).await;

    // Debug: Check what we're looking for
    println!("\n[Debug] Looking for marker: {}", success_marker);
    println!(
        "[Debug] Marker found in output: {}",
        combined.contains(&success_marker)
    );
    println!("[Debug] exec exit status: {:?}", output.status);

    // First check if the exec command itself failed
    if !output.status.success() {
        bail!(
            "Nested chain failed - exec command exited with status {:?}\n\
             Expected marker: {}\n\
             stdout (last 500 chars): {}\n\
             stderr (last 500 chars): {}",
            output.status,
            success_marker,
            stdout
                .chars()
                .rev()
                .take(500)
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>(),
            stderr
                .chars()
                .rev()
                .take(500)
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>()
        );
    }

    if combined.contains(&success_marker) {
        println!("\n✅ NESTED CHAIN TEST PASSED!");
        println!("   Successfully ran {} levels of nested VMs", total_levels);
        Ok(())
    } else {
        bail!(
            "Nested chain failed at {} levels\n\
             Expected marker: {}\n\
             stdout (last 1000 chars): {}\n\
             stderr (last 1000 chars): {}",
            total_levels,
            success_marker,
            stdout
                .chars()
                .rev()
                .take(1000)
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>(),
            stderr
                .chars()
                .rev()
                .take(1000)
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>()
        )
    }
}

/// Test L1→L2 nesting with image cache via FUSE (--map)
///
/// The container OCI archive is loaded via FUSE-over-vsock.
/// This is the original/default behavior.
#[tokio::test]
async fn test_nested_l2_fuse() -> Result<()> {
    run_nested_n_levels(
        2,
        "NESTED_2_LEVELS_FUSE_SUCCESS",
        BenchmarkMode::None,
        ImageCacheMount::Fuse,
    )
    .await?;
    Ok(())
}

/// Test L1→L2 nesting with image cache via NFS (--nfs)
///
/// The container OCI archive is loaded from an NFS share.
#[tokio::test]
async fn test_nested_l2_nfs() -> Result<()> {
    run_nested_n_levels(
        2,
        "NESTED_2_LEVELS_NFS_SUCCESS",
        BenchmarkMode::None,
        ImageCacheMount::Nfs,
    )
    .await?;
    Ok(())
}

/// Test L1→L2 nesting with standard benchmarks
///
/// IGNORED: This test runs extensive benchmarks at both L1 and L2 levels,
/// which exceeds the 10-minute test timeout. Use for manual performance analysis.
#[tokio::test]
#[ignore = "exceeds 10-minute timeout - use for manual benchmarking"]
async fn test_nested_l2_with_benchmarks() -> Result<()> {
    run_nested_n_levels(
        2,
        "NESTED_2_LEVELS_BENCH_SUCCESS",
        BenchmarkMode::Standard,
        ImageCacheMount::Fuse,
    )
    .await?;
    Ok(())
}

/// Test L1→L2 nesting with large file benchmarks (100MB copies)
///
/// Tests FUSE-over-vsock with 100MB file copies at each nesting level.
/// This validates the 32KB max_write limit that prevents vsock fragmentation
/// issues under nested virtualization.
#[tokio::test]
async fn test_nested_l2_with_large_files() -> Result<()> {
    run_nested_n_levels(
        2,
        "NESTED_2_LEVELS_LARGE_SUCCESS",
        BenchmarkMode::WithLargeFiles,
        ImageCacheMount::Fuse,
    )
    .await?;
    Ok(())
}

/// Test nested VMs with network throughput benchmarks
///
/// Measures egress/ingress throughput from VMs at each level to host using iperf3.
/// Tests various block sizes (128K, 1M) and parallelism (1, 4, 8 streams).
/// Network tests don't depend on FUSE for data path, but need image cache mount.
#[tokio::test]
async fn test_nested_l2_network_fuse() -> Result<()> {
    run_nested_n_levels(
        2,
        "NESTED_2_LEVELS_NETWORK_FUSE_SUCCESS",
        BenchmarkMode::WithNetwork,
        ImageCacheMount::Fuse,
    )
    .await?;
    Ok(())
}

/// Test L2 network benchmarks with image cache via NFS
#[tokio::test]
async fn test_nested_l2_network_nfs() -> Result<()> {
    run_nested_n_levels(
        2,
        "NESTED_2_LEVELS_NETWORK_NFS_SUCCESS",
        BenchmarkMode::WithNetwork,
        ImageCacheMount::Nfs,
    )
    .await?;
    Ok(())
}

/// Test L3 network: measures throughput degradation through triple NAT chain.
///
/// 225 s on a c8g.metal-24xl with host kernel 7.3.6 and guest kernel 7.3.8 (278 s
/// without nv-debug-ownership-needs-debug-enabled.vm.patch; 672 to 810 s with the
/// 6.18.60 kernels, #660). Not in CI: Makefile CI_ROOT_BASE runs only the kept nested tests. Every
/// transfer must complete (`network_script`), and the rate is reported, not judged: L3
/// moved 0 to 3 Mbit/s out and 24 to 107 Mbit/s in with one stream, and 0 with four, in
/// 2 s transfers, against 25 to 50 Gbit/s at L1 and 2 to 11 Gbit/s at L2.
#[tokio::test]
async fn test_nested_l3_network_fuse() -> Result<()> {
    run_nested_n_levels(
        3,
        "NESTED_3_LEVELS_NETWORK_FUSE_SUCCESS",
        BenchmarkMode::WithNetwork,
        ImageCacheMount::Fuse,
    )
    .await?;
    Ok(())
}

/// Test L3 network with the image cache over NFS.
///
/// 222 s on a c8g.metal-24xl with host kernel 7.3.6 and guest kernel 7.3.8 (272 s
/// without nv-debug-ownership-needs-debug-enabled.vm.patch; 695 to 741 s with the
/// 6.18.60 kernels, #660). Not in CI.
#[tokio::test]
async fn test_nested_l3_network_nfs() -> Result<()> {
    run_nested_n_levels(
        3,
        "NESTED_3_LEVELS_NETWORK_NFS_SUCCESS",
        BenchmarkMode::WithNetwork,
        ImageCacheMount::Nfs,
    )
    .await?;
    Ok(())
}

/// Test L1→L2→L3: 3 levels of nesting.
///
/// 97 s on a c8g.metal-24xl with host kernel 7.3.6 and guest kernel 7.3.8 (220 s
/// without nv-debug-ownership-needs-debug-enabled.vm.patch; 627 to 681 s with the
/// 6.18.60 kernels, #660). Not in CI.
#[tokio::test]
async fn test_nested_l3() -> Result<()> {
    run_nested_n_levels(
        3,
        "MARKER_L3_OK_12345",
        BenchmarkMode::None,
        ImageCacheMount::Fuse,
    )
    .await?;
    Ok(())
}

/// Test L1→L2→L3→L4: 4 levels of nesting.
///
/// 1227 and 1424 s in two runs on a c8g.metal-24xl with host kernel 7.3.6 and guest
/// kernel 7.3.8; L4's guest takes 930 to 1008 s of that to boot. Without
/// nv-debug-ownership-needs-debug-enabled.vm.patch, L4 had not come up 3255 s after L3
/// started it, and the run was stopped. The L1 lifetime cap and the nextest budget for
/// this test are about twice the longer run (`nested_l1_lifetime_s`). Not in CI.
#[tokio::test]
async fn test_nested_l4() -> Result<()> {
    run_nested_n_levels(
        4,
        "MARKER_L4_OK_12345",
        BenchmarkMode::None,
        ImageCacheMount::Fuse,
    )
    .await?;
    Ok(())
}

/// A guest's user space must read the counter its kernel keeps time with, at every
/// nesting level.
///
/// The vDSO computes a clock from CNTVCT_EL0 read at EL0 and the `cycle_last` the kernel
/// recorded from its own counter. Measured 2026-11-27 and 28 on a c8gd.metal-24xl, host
/// and guest kernels 7.3.3, while fcvm's guest patch made `arm64.nv2` set
/// ID_AA64MMFR4_EL1.NV_frac to 2 (NV2P1; 1 is NV2_ONLY): on the host and in L1
/// CNTVCT_EL0 was 0.4 to 15 ms past `cycle_last`, as it should be, and in L2 it was 9 to
/// 73 s behind it, L1's counter when it created L2. L1's boot log showed `FEAT_NV2p1`,
/// which the CPU has not. The vDSO's difference then wraps and overflows: in L2
/// `clock_gettime` through the vDSO was 2125 to 2190 s from the syscall's for
/// CLOCK_MONOTONIC_RAW, and CLOCK_MONOTONIC, REALTIME and BOOTTIME jumped by whole
/// multiples of 2^33 ns (8.59 s) as NTP moved the clocksource multiplier, 38 jumps in
/// 179 samples. Every tokio timer and `Instant` in L2 runs on that clock ("Firecracker
/// socket not ready after 5 seconds", #2246). A Firecracker that sets no counter
/// offset for L2 showed the same gap. With NV_frac = 1 the two agree in L1, L2 and L3
/// (kernel/patches-arm64/mmfr4-override.vm.patch has the numbers).
/// The kernel and the vDSO read different counters there only because the guest's device
/// tree lacked the EL2 virtual timer's interrupt:
/// `test_a_guest_with_el2_gets_the_hypervisor_virtual_timer_interrupt`.
///
/// `counter_check.py` runs in each level's container, and here on the host, and prints
/// one line. This asserts each level printed it, that it says ok, and that no guest's
/// kernel detected FEAT_NV2p1 when the host's did not. No L3: 17 to 110 s.
///
/// It also checks each level's drive topology (`drive_topology_failures`): L1's drives,
/// files on the host's local store, read ahead 128 KiB, and L2's, files on L1's
/// FUSE-mapped store, are offered no topology. CI runs this test on its nested arm64 lanes.
#[cfg(target_arch = "aarch64")]
#[tokio::test]
async fn test_nested_l2_user_space_reads_the_kernels_counter() -> Result<()> {
    let log = run_nested_n_levels(
        2,
        "MARKER_L2_OK_12345",
        BenchmarkMode::None,
        ImageCacheMount::Fuse,
    )
    .await?;
    // The same check on the host: its counters must agree too, and its kernel log says
    // whether this CPU has FEAT_NV2p1, which no guest may claim beyond. python3 reads the
    // script from its stdin: this test runs as root, and a script written to the shared
    // temp directory under a predictable name could be replaced before python3 opened it.
    let mut check = std::process::Command::new("python3")
        .args(["-", "0"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .context("starting python3 for counter_check.py on the host")?;
    {
        use std::io::Write;
        let mut stdin = check.stdin.take().context("python3 has no stdin pipe")?;
        stdin
            .write_all(include_str!("nested/counter_check.py").as_bytes())
            .context("sending counter_check.py to python3")?;
    }
    let host = check
        .wait_with_output()
        .context("running counter_check.py on the host")?;
    let host_line = String::from_utf8_lossy(&host.stdout).trim().to_string();
    println!("{host_line}");
    let host_has_nv2p1 = host_line.contains(" nv2p1=yes");

    let mut failures = Vec::new();
    if !host_line.starts_with("COUNTER_L0 ok ") {
        failures.push(format!("host: {host_line}"));
    }
    for level in 1..=2 {
        let tag = format!("COUNTER_L{level} ");
        // The level's script runs under `set -x` in places and the line can arrive
        // with a prefix: find the tag anywhere in a line, and take the last one.
        let Some(line) = log
            .lines()
            .rev()
            .find_map(|l| l.find(&tag).map(|at| &l[at..]))
        else {
            failures.push(format!("L{level} printed no COUNTER_L{level} line"));
            continue;
        };
        println!("{line}");
        if !line.starts_with(&format!("{tag}ok ")) {
            failures.push(line.to_string());
        }
        // The cause, where it starts: a guest kernel that believes in FEAT_NV2p1 on a
        // CPU without it. Its KVM then programs its guests' counter traps where the
        // host cannot see them. A guest whose boot log is no longer whole cannot be
        // vouched for, so that fails too.
        if !host_has_nv2p1 && !line.contains(" nv2p1=no") {
            failures.push(format!(
                "L{level}'s kernel log does not show a kernel without FEAT_NV2p1 on a host \
                 that has none (host: {}): {line}",
                host_line
                    .split_whitespace()
                    .find(|w| w.starts_with("nv2p1="))
                    .unwrap_or("nv2p1 not reported"),
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "user space does not read the kernel's counter at every level:\n{}",
        failures.join("\n")
    );
    let topology = drive_topology_failures(&log);
    assert!(
        topology.is_empty(),
        "a drive's I/O topology does not match where its backing file lives:\n{}",
        topology.join("\n")
    );
    Ok(())
}

/// The QUEUE_L<level> lines of a nested run's log (basic_script), checked against where
/// each level's drives live. L1's drives are files on the host's local store, which
/// Firecracker offers the default I/O topology: optimal_io_size 65536, and the guest reads
/// ahead twice that, 128 KiB. L2's drives are files on L1's store, which L1 sees through
/// the FUSE map of the host's: Firecracker offers no topology on a file on FUSE or NFS, so
/// optimal_io_size is 0 and the guest reads ahead twice its largest request
/// (read_ahead_kb = 2 x max_sectors_kb, 8 MiB with a 4 MiB maximum). Each read of an L2
/// drive is a request to a server, and with the 128 KiB readahead a three-level launch
/// took 98.9 s from L2 to L3 against 93.0 s (rootfs-config.toml, `[firecracker]`).
fn drive_topology_failures(log: &str) -> Vec<String> {
    let mut failures = Vec::new();
    for level in 1..=2 {
        let tag = format!("QUEUE_L{level} ");
        let mut drives = 0;
        for line in log.lines().filter_map(|l| l.find(&tag).map(|at| &l[at..])) {
            let f: Vec<&str> = line.split_whitespace().collect();
            let parsed = (f.len() == 5)
                .then(|| {
                    Some((
                        f[2].parse::<u64>().ok()?,
                        f[3].parse::<u64>().ok()?,
                        f[4].parse::<u64>().ok()?,
                    ))
                })
                .flatten();
            let Some((opt, ra, max)) = parsed else {
                failures.push(format!("L{level}: unexpected queue line {line:?}"));
                continue;
            };
            drives += 1;
            let ok = if level == 1 {
                opt == 65536 && ra == 128
            } else {
                opt == 0 && ra == 2 * max
            };
            if !ok {
                failures.push(format!(
                    "L{level} {}: optimal_io_size {opt}, read_ahead_kb {ra}, max_sectors_kb {max}; \
                     expected {}",
                    f[1],
                    if level == 1 {
                        "65536 and 128 (a file on the host's local store)".to_string()
                    } else {
                        format!("0 and {} (a file on L1's FUSE-mapped store)", 2 * max)
                    }
                ));
            }
        }
        if drives == 0 {
            failures.push(format!("L{level} printed no QUEUE_L{level} line"));
        }
    }
    failures
}

/// A clone of a nested-profile VM snapshotted while its inner VM's vCPUs run must leave the
/// inner VM taking interrupts (#2179).
///
/// L1 (nested profile, 4 vCPUs) runs L2 (2 vCPUs) whose container keeps both vCPUs busy
/// with `yes`, so at the pause each L2 vCPU is loaded on an L1 vCPU. The snapshot of L1 is
/// restored and the source stopped first; then L2's per-CPU `arch_timer` counts are read
/// through `fcvm exec`, from L1, twice, five seconds apart, in the source and in the
/// clone. In the clone every count must move.
///
/// It needs the host kernel's
/// `kernel/patches-arm64-host/nv-load-shadow-s2-for-a-vcpu-restored-in-nested-context.patch`.
/// Without it a clone vCPU restored inside L2 keeps the canonical stage-2 MMU it was created
/// with, runs L2 on L1's own stage-2, and L2 faults into its EL1 vector and answers no exec.
#[cfg(target_arch = "aarch64")]
#[tokio::test]
async fn test_nested_clone_of_l1_snapshotted_while_l2_runs_keeps_l2_interrupts() -> Result<()> {
    let fcvm_path = common::find_fcvm_binary()?;
    let fcvm_dir = fcvm_path
        .parent()
        .context("the fcvm binary has no parent directory")?;
    let (l1_name, clone_name, snapshot_name, _) = common::unique_names("nested-busy-l2");
    let fcvm_volume = format!("{}:/opt/fcvm", fcvm_dir.display());
    let config_dir = common::active_fcvm_config_dir();
    let config_mount = format!("{}:/root/.config/fcvm:ro", config_dir.display());
    // L2's data directory on the mapped store, made by the script that starts L2.
    let mut nested_data: Option<String> = None;
    let (mut l1_child, l1_pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &l1_name,
        "--network",
        "bridged",
        "--kernel-profile",
        "nested",
        "--privileged",
        "--cpu",
        "4",
        "--mem",
        "8192",
        "--map",
        "/mnt/fcvm-btrfs:/mnt/fcvm-btrfs",
        "--map",
        &fcvm_volume,
        "--map",
        &config_mount,
        common::TEST_IMAGE,
    ])
    .await
    .context("spawning L1")?;
    let mut clone: Option<(tokio::process::Child, u32)> = None;
    let mut snapshot_created = false;

    let result = async {
        common::poll_health_by_pid(l1_pid, 180)
            .await
            .context("L1 did not become healthy")?;
        let start_l2 = format!(
            r#"
            export PATH=/opt/fcvm:/mnt/fcvm-btrfs/bin:$PATH HOME=/root
            modprobe tun 2>/dev/null; mkdir -p /dev/net
            mknod /dev/net/tun c 10 200 2>/dev/null; chmod 666 /dev/net/tun
            NESTED_DATA=/mnt/fcvm-btrfs/nd/$(cut -c1-8 /proc/sys/kernel/random/uuid)
            mkdir -p $NESTED_DATA/state $NESTED_DATA/vm-disks
            cd /mnt/fcvm-btrfs
            FCVM_NO_SNAPSHOT=1 FCVM_DATA_DIR=$NESTED_DATA setsid nohup fcvm podman run \
                --name l2 --network bridged --cpu 2 \
                --cmd "sh -c 'yes >/dev/null & yes >/dev/null & exec nginx -g \"daemon off;\"'" \
                public.ecr.aws/nginx/nginx:alpine >/root/l2.log 2>&1 </dev/null &
            echo "L2_STARTED $NESTED_DATA"
            "#
        );
        let out = common::exec_in_vm(l1_pid, &[start_l2.as_str()]).await?;
        let data = out
            .lines()
            .find_map(|line| line.trim().strip_prefix("L2_STARTED /mnt/fcvm-btrfs/nd/"))
            .with_context(|| format!("starting L2 in L1: {out}"))?;
        let nested_data = nested_data
            .insert(format!("/mnt/fcvm-btrfs/nd/{data}"))
            .clone();

        // The source: L2 answers and its timer ticks on both CPUs.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
        let first = loop {
            match l2_timer_counts(l1_pid, &nested_data).await {
                Ok(counts) => break counts,
                Err(error) if std::time::Instant::now() < deadline => {
                    println!("   L2 not answering yet: {error:#}");
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                }
                Err(error) => return Err(error.context("L2 never answered in the source")),
            }
        };
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        let second = l2_timer_counts(l1_pid, &nested_data).await?;
        println!("   source L2 arch_timer: {first:?} -> {second:?}");
        anyhow::ensure!(
            first.len() == 2 && first.iter().zip(&second).all(|(a, b)| b > a),
            "L2's timer does not tick in the source: {first:?} -> {second:?}"
        );

        common::create_snapshot_by_pid(l1_pid, &snapshot_name).await?;
        snapshot_created = true;
        // The clone shares L2's disk on the mapped store with the source: stop the source.
        common::kill_process(l1_pid).await;
        let (clone_child, clone_pid) = common::spawn_fcvm(&[
            "snapshot",
            "run",
            "--snapshot",
            &snapshot_name,
            "--name",
            &clone_name,
        ])
        .await
        .context("restoring the clone of L1")?;
        clone = Some((clone_child, clone_pid));
        common::poll_health_by_pid(clone_pid, 180)
            .await
            .context("the clone of L1 did not become healthy")?;

        let first = l2_timer_counts(clone_pid, &nested_data)
            .await
            .context("L2 in the clone of L1 does not answer exec (#2179)")?;
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        let second = l2_timer_counts(clone_pid, &nested_data)
            .await
            .context("L2 in the clone of L1 does not answer exec (#2179)")?;
        println!("   clone L2 arch_timer: {first:?} -> {second:?}");
        anyhow::ensure!(
            first.len() == 2 && first.iter().zip(&second).all(|(a, b)| b > a),
            "L2's timer does not tick on every CPU in the clone (#2179): {first:?} -> {second:?}"
        );
        Ok(())
    }
    .await;

    if let Some((mut child, pid)) = clone {
        common::kill_process(pid).await;
        let _ = child.wait().await;
    }
    common::kill_process(l1_pid).await;
    let _ = l1_child.wait().await;
    if snapshot_created {
        let _ = tokio::process::Command::new(&fcvm_path)
            .args(["snapshots", "delete", "--force", &snapshot_name])
            .output()
            .await;
    }
    if let Some(nested_data) = nested_data {
        let _ = std::fs::remove_dir_all(&nested_data);
    }
    result
}

/// An L2 of the default size inside an L1 of the default size uses most of its memory and
/// is still running (#2490). L2's memory is anonymous memory in L1, so with both at 1024 MiB
/// (L1's `MemTotal` 982 MiB) a 512 MiB write in L2 had L1's kernel OOM-kill L2's Firecracker.
/// The nested profile's `default_mem_mib` gives L1 room for both.
#[tokio::test]
async fn test_nested_default_l2_fills_its_memory_in_a_default_l1() -> Result<()> {
    let fcvm_path = common::find_fcvm_binary()?;
    let fcvm_dir = fcvm_path
        .parent()
        .context("the fcvm binary has no parent directory")?;
    let (l1_name, _, _, _) = common::unique_names("nested-default-mem");
    let fcvm_volume = format!("{}:/opt/fcvm", fcvm_dir.display());
    let config_dir = common::active_fcvm_config_dir();
    let config_mount = format!("{}:/root/.config/fcvm:ro", config_dir.display());
    let mut nested_data: Option<String> = None;
    // No --cpu and no --mem at either level: the defaults are what is under test.
    let (mut l1_child, l1_pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &l1_name,
        "--network",
        "bridged",
        "--kernel-profile",
        "nested",
        "--privileged",
        "--map",
        "/mnt/fcvm-btrfs:/mnt/fcvm-btrfs",
        "--map",
        &fcvm_volume,
        "--map",
        &config_mount,
        common::TEST_IMAGE,
    ])
    .await
    .context("spawning L1")?;

    let result = async {
        common::poll_health_by_pid(l1_pid, 180)
            .await
            .context("L1 did not become healthy")?;
        let start_l2 = r#"
            export PATH=/opt/fcvm:/mnt/fcvm-btrfs/bin:$PATH HOME=/root
            modprobe tun 2>/dev/null; mkdir -p /dev/net
            mknod /dev/net/tun c 10 200 2>/dev/null; chmod 666 /dev/net/tun
            NESTED_DATA=/mnt/fcvm-btrfs/nd/$(cut -c1-8 /proc/sys/kernel/random/uuid)
            mkdir -p $NESTED_DATA/state $NESTED_DATA/vm-disks
            cd /mnt/fcvm-btrfs
            FCVM_NO_SNAPSHOT=1 FCVM_DATA_DIR=$NESTED_DATA setsid nohup fcvm podman run \
                --name l2 --network bridged --cmd "sleep 7200" \
                public.ecr.aws/nginx/nginx:alpine >/root/l2.log 2>&1 </dev/null &
            echo "L2_STARTED $NESTED_DATA"
            grep -E 'MemTotal|MemAvailable' /proc/meminfo
            "#;
        let out = common::exec_in_vm(l1_pid, &[start_l2]).await?;
        println!("   L1 before L2:\n{out}");
        let data = out
            .lines()
            .find_map(|line| line.trim().strip_prefix("L2_STARTED /mnt/fcvm-btrfs/nd/"))
            .with_context(|| format!("starting L2 in L1: {out}"))?;
        let nested_data = nested_data
            .insert(format!("/mnt/fcvm-btrfs/nd/{data}"))
            .clone();

        let in_l2 = |command: &str| {
            format!(
                r#"
                export PATH=/opt/fcvm:/mnt/fcvm-btrfs/bin:$PATH HOME=/root
                export FCVM_DATA_DIR={nested_data}
                P=$(fcvm ls --json | jq -r '.[] | select(.name == "l2") | .pid')
                [ -n "$P" ] || {{ echo "no L2 in $FCVM_DATA_DIR"; tail -20 /root/l2.log; exit 3; }}
                timeout 100 fcvm exec --pid "$P" --vm -- sh -c '{command}'
                "#
            )
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
        loop {
            match common::exec_in_vm(l1_pid, &[in_l2("echo L2_UP").as_str()]).await {
                Ok(out) if out.contains("L2_UP") => break,
                result if std::time::Instant::now() < deadline => {
                    println!("   L2 not answering yet: {result:?}");
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                }
                result => anyhow::bail!("L2 never answered: {result:?}"),
            }
        }

        // 768 MiB of page cache in a 1024 MiB L2: L2 uses most of its memory.
        let fill = common::exec_in_vm(
            l1_pid,
            &[in_l2("dd if=/dev/zero of=/fill bs=1M count=768 2>&1 && sync && echo FILLED").as_str()],
        )
        .await;
        let report = common::exec_in_vm(
            l1_pid,
            &[r#"grep -E 'MemTotal|MemAvailable' /proc/meminfo; ps -eo rss,comm --sort=-rss | head -8
                 dmesg | grep -E 'Out of memory|oom-kill' || echo NO_OOM"#],
        )
        .await?;
        println!("   fill in L2: {fill:?}\n   L1 after:\n{report}");
        anyhow::ensure!(
            report.contains("NO_OOM"),
            "L1's kernel OOM-killed a process while a default-size L2 filled its memory (#2490):\n{report}"
        );
        let fill = fill.context("filling L2's memory (#2490)")?;
        anyhow::ensure!(fill.contains("FILLED"), "the fill in L2 did not finish: {fill}");
        let after = common::exec_in_vm(l1_pid, &[in_l2("echo L2_UP").as_str()])
            .await
            .context("L2 does not answer after filling its memory (#2490)")?;
        anyhow::ensure!(after.contains("L2_UP"), "L2 did not answer after the fill: {after}");
        Ok(())
    }
    .await;

    common::kill_process(l1_pid).await;
    let _ = l1_child.wait().await;
    if let Some(nested_data) = nested_data {
        let _ = std::fs::remove_dir_all(&nested_data);
    }
    result
}

/// L2's per-CPU `arch_timer` interrupt counts, read from L1 (`vm_pid`) through the inner
/// fcvm's exec, bounded to 30 s.
#[cfg(target_arch = "aarch64")]
async fn l2_timer_counts(vm_pid: u32, nested_data: &str) -> Result<Vec<u64>> {
    let script = format!(
        r#"
        export PATH=/opt/fcvm:/mnt/fcvm-btrfs/bin:$PATH HOME=/root
        export FCVM_DATA_DIR={nested_data}
        P=$(fcvm ls --json | jq -r '.[] | select(.name == "l2") | .pid')
        [ -n "$P" ] || {{ echo "no L2 in $FCVM_DATA_DIR"; exit 3; }}
        timeout 30 fcvm exec --pid "$P" --vm -- cat /proc/interrupts
        "#
    );
    let out = common::exec_in_vm(vm_pid, &[script.as_str()]).await?;
    let line = out
        .lines()
        .find(|line| line.contains("arch_timer"))
        .with_context(|| format!("no arch_timer line in L2's /proc/interrupts:\n{out}"))?;
    Ok(line
        .split_whitespace()
        .skip(1)
        .map_while(|word| word.parse::<u64>().ok())
        .collect())
}

/// Benchmark mode for nested tests
#[derive(Debug, Clone, Copy, PartialEq)]
enum BenchmarkMode {
    /// No benchmarks - just verify nesting works
    None,
    /// Standard benchmarks (gateway reachability, disk I/O, FUSE latency, memory)
    Standard,
    /// Standard + large file tests (100MB copies)
    WithLargeFiles,
    /// Network throughput benchmarks (iperf3)
    WithNetwork,
}

/// Basic script that just echoes the success marker (no benchmarks)
fn basic_script() -> &'static str {
    r#"#!/bin/bash
set -e
LEVEL=${1:-unknown}
echo "=== L${LEVEL} BASIC CHECK ==="
echo "Kernel: $(uname -r)"
echo "Memory: $(grep MemAvailable /proc/meminfo | awk '{print $2/1024 " MB"}')"
# One QUEUE_L<level> line per virtio block device: its optimal_io_size, read_ahead_kb and
# max_sectors_kb. test_nested_l2_user_space_reads_the_kernels_counter asserts on them.
for q in /sys/block/vd*/queue; do
    [ -e "$q" ] && echo "QUEUE_L${LEVEL} ${q%/queue} $(cat $q/optimal_io_size) $(cat $q/read_ahead_kb) $(cat $q/max_sectors_kb)"
done
# One COUNTER_L<level> line: whether this level's user space reads the counter its
# kernel keeps time with (tests/nested/counter_check.py). It never fails the level;
# test_nested_l2_user_space_reads_the_kernels_counter asserts on the lines.
# Bounded: a guest with a broken clock can hang anything that waits on it, and a hang
# here would be reported as a missing marker 19 minutes later instead of as this line.
timeout 30 python3 "$(dirname "$0")/counter_check.py" "$LEVEL" ||
    echo "COUNTER_L${LEVEL} FAIL the check did not finish in 30 s (exit $?)"
echo "=== END L${LEVEL} ==="
echo "MARKER_L${LEVEL}_OK"
"#
}

/// Benchmark script that runs at each nesting level
///
/// Measures: gateway reachability, local disk I/O, FUSE disk I/O, FUSE latency, memory usage.
/// Outputs MARKER_L{level}_OK on success.
fn benchmark_script() -> &'static str {
    r#"#!/bin/bash
set -e
LEVEL=${1:-unknown}

echo "=== BENCHMARK L${LEVEL} ==="

# Test 1: Ping the default gateway the routing table names. Every level runs
# with --network bridged, so the gateway is not pasta's 10.0.2.2. No route or
# no answer fails the level.
echo "--- Gateway Reachability Test ---"
ROUTES=$(ip -4 route show default)
GATEWAY=$(printf '%s\n' "$ROUTES" | awk '$1 == "default" && $2 == "via" {print $3; exit}')
if [ -z "$GATEWAY" ]; then
    echo "GATEWAY_L${LEVEL}=FAIL no default gateway: $ROUTES" >&2
    exit 1
fi
if ping -c 1 -W 5 "$GATEWAY"; then
    echo "GATEWAY_L${LEVEL}=OK gateway=$GATEWAY"
else
    echo "GATEWAY_L${LEVEL}=FAIL gateway=$GATEWAY routes=$ROUTES" >&2
    exit 1
fi

# Test 2: Local disk performance (dd to /tmp which is on rootfs)
echo "--- Local Disk Test ---"
# Write 10MB
START=$(date +%s%N)
dd if=/dev/zero of=/tmp/bench.dat bs=1M count=10 conv=fsync 2>/dev/null
END=$(date +%s%N)
WRITE_MS=$(( (END - START) / 1000000 ))
echo "LOCAL_WRITE_L${LEVEL}=${WRITE_MS}ms (10MB)"

# Read back
START=$(date +%s%N)
dd if=/tmp/bench.dat of=/dev/null bs=1M 2>/dev/null
END=$(date +%s%N)
READ_MS=$(( (END - START) / 1000000 ))
echo "LOCAL_READ_L${LEVEL}=${READ_MS}ms (10MB)"
rm -f /tmp/bench.dat

# Test 3: FUSE disk performance (if /mnt/fcvm-btrfs is mounted)
if mountpoint -q /mnt/fcvm-btrfs 2>/dev/null; then
    echo "--- FUSE Disk Test ---"
    FUSE_DIR="/mnt/fcvm-btrfs/bench-${LEVEL}-$$"
    mkdir -p "$FUSE_DIR"

    # Write 10MB (with fsync)
    START=$(date +%s%N)
    dd if=/dev/zero of="${FUSE_DIR}/bench.dat" bs=1M count=10 conv=fsync 2>/dev/null
    END=$(date +%s%N)
    WRITE_MS=$(( (END - START) / 1000000 ))
    echo "FUSE_WRITE_L${LEVEL}=${WRITE_MS}ms (10MB)"

    # Write 10MB (no fsync - async)
    START=$(date +%s%N)
    dd if=/dev/zero of="${FUSE_DIR}/bench2.dat" bs=1M count=10 2>/dev/null
    END=$(date +%s%N)
    ASYNC_MS=$(( (END - START) / 1000000 ))
    echo "FUSE_ASYNC_L${LEVEL}=${ASYNC_MS}ms (10MB no-sync)"

    # Read back
    START=$(date +%s%N)
    dd if="${FUSE_DIR}/bench.dat" of=/dev/null bs=1M 2>/dev/null
    END=$(date +%s%N)
    READ_MS=$(( (END - START) / 1000000 ))
    echo "FUSE_READ_L${LEVEL}=${READ_MS}ms (10MB)"

    rm -rf "$FUSE_DIR"
else
    echo "FUSE_L${LEVEL}=NOT_MOUNTED"
fi

# Test 4: FUSE latency (small ops to measure per-op overhead)
if mountpoint -q /mnt/fcvm-btrfs 2>/dev/null; then
    echo "--- FUSE Latency Test ---"
    FUSE_DIR="/mnt/fcvm-btrfs/bench-lat-${LEVEL}-$$"
    mkdir -p "$FUSE_DIR"

    # Create test file
    echo "test" > "${FUSE_DIR}/lat.txt"

    # 100 stat operations
    START=$(date +%s%N)
    for i in $(seq 1 100); do stat "${FUSE_DIR}/lat.txt" > /dev/null; done
    END=$(date +%s%N)
    STAT_US=$(( (END - START) / 100000 ))
    echo "FUSE_STAT_L${LEVEL}=${STAT_US}us/op (100 ops)"

    # 100 small reads (4 bytes each)
    START=$(date +%s%N)
    for i in $(seq 1 100); do cat "${FUSE_DIR}/lat.txt" > /dev/null; done
    END=$(date +%s%N)
    READ_US=$(( (END - START) / (1000 * 100) ))
    echo "FUSE_SMALLREAD_L${LEVEL}=${READ_US}us/op (100 ops)"

    rm -rf "$FUSE_DIR"
fi

# Test 5: Large FUSE copy - DISABLED (too slow at L2 with FUSE-over-FUSE)
# if mountpoint -q /mnt/fcvm-btrfs 2>/dev/null; then
#     echo "--- Large Copy Test ---"
#     FUSE_DIR="/mnt/fcvm-btrfs/bench-copy-${LEVEL}-$$"
#     mkdir -p "$FUSE_DIR"
#     dd if=/dev/urandom of=/tmp/large.dat bs=1M count=100 2>/dev/null
#     START=$(date +%s%N)
#     cp /tmp/large.dat "${FUSE_DIR}/large.dat"
#     sync
#     END=$(date +%s%N)
#     COPY_TO_MS=$(( (END - START) / 1000000 ))
#     COPY_TO_MBS=$(( 100 * 1000 / (COPY_TO_MS + 1) ))
#     echo "FUSE_COPY_TO_L${LEVEL}=${COPY_TO_MS}ms (100MB, ${COPY_TO_MBS}MB/s)"
#     START=$(date +%s%N)
#     cp "${FUSE_DIR}/large.dat" /tmp/large2.dat
#     END=$(date +%s%N)
#     COPY_FROM_MS=$(( (END - START) / 1000000 ))
#     COPY_FROM_MBS=$(( 100 * 1000 / (COPY_FROM_MS + 1) ))
#     echo "FUSE_COPY_FROM_L${LEVEL}=${COPY_FROM_MS}ms (100MB, ${COPY_FROM_MBS}MB/s)"
#     rm -rf "$FUSE_DIR" /tmp/large.dat /tmp/large2.dat
# fi

# Test 6: Memory usage (RSS)
echo "--- Memory Test ---"
MEM_TOTAL=$(grep MemTotal /proc/meminfo | awk '{print $2}')
MEM_AVAIL=$(grep MemAvailable /proc/meminfo | awk '{print $2}')
MEM_USED=$((MEM_TOTAL - MEM_AVAIL))
MEM_USED_MB=$((MEM_USED / 1024))
MEM_TOTAL_MB=$((MEM_TOTAL / 1024))
echo "MEM_L${LEVEL}=${MEM_USED_MB}MB/${MEM_TOTAL_MB}MB"

echo "=== END BENCHMARK L${LEVEL} ==="
echo "MARKER_L${LEVEL}_OK"
"#
}

/// Large file benchmark script - tests 100MB copies over FUSE
///
/// WARNING: This can trigger FUSE stream corruption under high load (~8K requests).
/// See README.md "Known Issues (Nested)" for details.
fn large_file_script() -> &'static str {
    r#"#!/bin/bash
set -e
LEVEL=${1:-unknown}

echo "=== LARGE FILE BENCHMARK L${LEVEL} ==="

if mountpoint -q /mnt/fcvm-btrfs 2>/dev/null; then
    FUSE_DIR="/mnt/fcvm-btrfs/bench-large-${LEVEL}-$$"
    mkdir -p "$FUSE_DIR"

    # 32MB: well past the ~10MB mark where the historical NV2 FUSE-over-vsock
    # corruption appeared (fragmented max_write-sized writes), at a third of
    # the old 100MB runtime.
    echo "--- Generating 32MB random data ---"
    dd if=/dev/urandom of=/tmp/large.dat bs=1M count=32 2>/dev/null

    echo "--- Copy TO FUSE (32MB) ---"
    START=$(date +%s%N)
    cp /tmp/large.dat "${FUSE_DIR}/large.dat"
    sync
    END=$(date +%s%N)
    COPY_TO_MS=$(( (END - START) / 1000000 ))
    COPY_TO_MBS=$(( 32 * 1000 / (COPY_TO_MS + 1) ))
    echo "FUSE_COPY_TO_L${LEVEL}=${COPY_TO_MS}ms (32MB, ${COPY_TO_MBS}MB/s)"

    echo "--- Copy FROM FUSE (32MB) ---"
    START=$(date +%s%N)
    cp "${FUSE_DIR}/large.dat" /tmp/large2.dat
    END=$(date +%s%N)
    COPY_FROM_MS=$(( (END - START) / 1000000 ))
    COPY_FROM_MBS=$(( 32 * 1000 / (COPY_FROM_MS + 1) ))
    echo "FUSE_COPY_FROM_L${LEVEL}=${COPY_FROM_MS}ms (32MB, ${COPY_FROM_MBS}MB/s)"

    # Round-trip integrity: the corruption class this test exists for shows
    # up as zeroed/stale ranges in the data, not as I/O errors.
    cmp /tmp/large.dat /tmp/large2.dat || { echo "FUSE_LARGE_L${LEVEL}=CORRUPTED"; exit 1; }

    rm -rf "$FUSE_DIR" /tmp/large.dat /tmp/large2.dat
else
    echo "FUSE_LARGE_L${LEVEL}=NOT_MOUNTED"
fi

echo "=== END LARGE FILE L${LEVEL} ==="
echo "MARKER_LARGE_L${LEVEL}_OK"
"#
}

/// Per-hop network measurement for nested chains (#659). Each level that starts a
/// child serves iperf3 on its own address and samples its busiest threads while the
/// child transfers; each level below L1 measures to its parent. The L1 to host hop is
/// what `network_script` measures. Rates and CPU are reported, not judged.
///
/// `hop.sh serve N` (before L(N+1) starts) and `hop.sh measure N` (in L(N), N >= 2).
fn hop_script(dir: &str) -> String {
    format!(
        r#"#!/bin/bash
set -e
MODE=$1
LEVEL=$2
DIR="{dir}"
PORT_BASE=5300
busy() {{ awk '/^cpu /{{print $2+$3+$4+$7+$8, $2+$3+$4+$5+$6+$7+$8}}' /proc/stat; }}
# This level's KVM exit counters, summed over its VMs (the child), from debugfs.
kvm_stats() {{
    mountpoint -q /sys/kernel/debug || mount -t debugfs none /sys/kernel/debug 2>/dev/null || true
    for c in exits mmio_exit_user mmio_exit_kernel wfi_exit_stat hvc_exit_stat halt_wakeup; do
        printf '%s %s\n' "$c" "$(cat /sys/kernel/debug/kvm/$c 2>/dev/null || echo NA)"
    done
    date +%s.%N
    # Packet and drop counters of every interface, the child's namespaces included.
    ip -s -s -o link 2>/dev/null | awk '{{print "root", $0}}'
    for ns in $(ip netns list 2>/dev/null | awk '{{print $1}}'); do
        ip netns exec "$ns" ip -s -s -o link 2>/dev/null | awk -v ns="$ns" '{{print ns, $0}}'
    done
    nstat -az 2>/dev/null | grep -iE "drop|retrans|overflow|prune|collapse" | grep -v " 0 "
}}
case "$MODE" in
serve)
    ip -4 -o addr show eth0 | awk '{{print $4}}' | cut -d/ -f1 > "$DIR/ip-L$LEVEL"
    iperf3 -s -p $((PORT_BASE + LEVEL)) -D
    rm -f "$DIR"/go-L$LEVEL-* "$DIR"/kvm-L$LEVEL-* "$DIR"/top-L$LEVEL-*
    # Sample the busiest threads here while the child transfers. Not under set -e:
    # a sample that finds nothing must not end the sampler.
    (
        set +e
        while :; do
            for f in "$DIR"/go-L$LEVEL-*; do
                [ -e "$f" ] || continue
                tag=${{f##*/go-}}
                rm -f "$f"
                kvm_stats > "$DIR/kvm-$tag.before"
                top -b -H -d 1 -n 6 -w 200 -o %CPU \
                    | awk '/^top -/{{c=0}} {{c++; if (c <= 22) print}}' > "$DIR/top-$tag.txt"
                kvm_stats > "$DIR/kvm-$tag.after"
            done
            sleep 0.2
        done
    ) </dev/null >/dev/null 2>&1 &
    ;;
measure)
    PARENT=$((LEVEL - 1))
    IP=$(cat "$DIR/ip-L$PARENT")
    # egress-mss1200 caps the TCP segment size, so no GSO segment is larger than
    # the path MTU: if it moves data where plain egress does not, large segments
    # are lost on the way, rather than the hop being slow.
    # egress-tso2 puts tcp_min_tso_segs back to the kernel's default of 2 for one
    # run, against the 44 fc-agent sets in nested guests: a sender this slow sizes
    # its TSO segments by its pacing rate, so with 2 each one is a packet or two,
    # and each costs this level a virtio-net kick. It and egress-mss1200 are probes
    # and do not fail the run; egress and ingress do.
    FAILED=0
    for dirn in egress ingress egress-mss1200 egress-tso2; do
        flag=""
        [ "$dirn" = ingress ] && flag="-R"
        [ "$dirn" = egress-mss1200 ] && flag="-M 1200"
        tso=$(sysctl -n net.ipv4.tcp_min_tso_segs)
        [ "$dirn" = egress-tso2 ] && sysctl -qw net.ipv4.tcp_min_tso_segs=2
        touch "$DIR/go-L$PARENT-$LEVEL-$dirn"
        sleep 0.5
        read -r b0 t0 < <(busy)
        result=$(timeout 60 iperf3 -c "$IP" -p $((PORT_BASE + PARENT)) -t 5 -l 1M -P 1 $flag -J 2>/dev/null || echo '{{"error":"failed"}}')
        read -r b1 t1 < <(busy)
        sysctl -qw net.ipv4.tcp_min_tso_segs="$tso"
        rate=$(echo "$result" | python3 -c "
import sys, json
try:
    d = json.load(sys.stdin)
    e = d['end']
    s = e['sum_received'] if '$dirn' == 'ingress' else e['sum_sent']
    print(f\"retransmits={{e['sum_sent'].get('retransmits', 'NA')}}\", file=sys.stderr)
    print(f\"{{s['bits_per_second'] / 1e6:.0f}}\")
except Exception:
    print('FAIL')
")
        echo "NET_HOP_L${{PARENT}}_L${{LEVEL}}_$dirn=${{rate}}Mbps child_cpu_busy=$(( (b1 - b0) * 100 / (t1 - t0 + 1) ))%"
        case "$dirn" in egress|ingress) [ "$rate" = FAIL ] && FAILED=1 ;; esac
        sleep 6
        echo "--- L$PARENT threads during the L$PARENT-L$LEVEL $dirn transfer"
        cat "$DIR/top-L$PARENT-$LEVEL-$dirn.txt" 2>/dev/null || echo "(no sample)"
        echo "--- L$PARENT KVM exits during it (before, after)"
        paste "$DIR/kvm-L$PARENT-$LEVEL-$dirn.before" "$DIR/kvm-L$PARENT-$LEVEL-$dirn.after" 2>/dev/null || echo "(no counters)"
    done
    # A failed transfer is a broken hop, not a slow one.
    [ "$FAILED" = 0 ]
    ;;
esac
"#
    )
}

/// Network benchmark script using iperf3
/// Tests egress/ingress throughput at various block sizes and parallelism.
/// Each transfer lasts `FCVM_NET_BENCH_SECS` seconds, 2 by default: the tests gate on
/// connectivity, and PERFORMANCE.md's measurement runs set 10.
fn network_script(server_ip: &str, port: u16) -> String {
    let secs: u32 = match std::env::var("FCVM_NET_BENCH_SECS") {
        Ok(v) => v
            .parse()
            .ok()
            .filter(|s| (1..=30).contains(s))
            .expect("FCVM_NET_BENCH_SECS must be 1 to 30 seconds"),
        Err(_) => 2,
    };
    format!(
        r#"#!/bin/bash
set -e
LEVEL=${{1:-unknown}}
SERVER="{server_ip}"
# Per-level port: L1 and L2 hitting the same server port seconds apart through
# stacked NAT intermittently hung the second connection (conntrack reuse);
# the test spawns one iperf3 server per level.
PORT=$(({port} + LEVEL))

echo "=== NETWORK BENCHMARK L${{LEVEL}} ==="
echo "Server: $SERVER:$PORT"

# Check if iperf3 is available
if ! command -v iperf3 &> /dev/null; then
    echo "NETBENCH_L${{LEVEL}}=FAIL (iperf3 not installed)"
    exit 1
fi

# Check connectivity first
echo "--- Connectivity Test ---"
if ! timeout 5 bash -c "echo > /dev/tcp/$SERVER/$PORT" 2>/dev/null; then
    echo "NETBENCH_L${{LEVEL}}=FAIL (cannot reach $SERVER:$PORT)"
    exit 1
fi
FAILED=0
echo "Server reachable"

# One block size, two parallelism levels, short duration: the test gates
# "does networking work through the nested chain at sane throughput", not a
# performance survey (run the manual benchmark test for that).
BLOCK_SIZES="1M"
PARALLEL="1 4"
DURATION={secs}
echo "Transfer length: ${{DURATION}} s"

echo ""
echo "--- Egress Throughput (VM -> Host) ---"
for bs in $BLOCK_SIZES; do
    for p in $PARALLEL; do
        result=$(timeout 60 iperf3 -c $SERVER -p $PORT -t $DURATION -l $bs -P $p -J 2>/dev/null || echo '{{"error":"failed"}}')
        throughput=$(echo "$result" | python3 -c "
import sys, json
try:
    data = json.load(sys.stdin)
    if 'error' in data:
        print('FAIL')
    else:
        bps = data['end']['sum_sent']['bits_per_second']
        mbps = bps / 1000000
        print(f'{{mbps:.0f}}')
except:
    print('FAIL')
" 2>/dev/null || echo "FAIL")
        echo "NET_EGRESS_L${{LEVEL}}_${{bs}}_P${{p}}=${{throughput}}Mbps"
        [ "$throughput" = FAIL ] && FAILED=1
    done
done

echo ""
echo "--- Ingress Throughput (Host -> VM) ---"
for bs in $BLOCK_SIZES; do
    for p in $PARALLEL; do
        result=$(timeout 60 iperf3 -c $SERVER -p $PORT -t $DURATION -l $bs -P $p -R -J 2>/dev/null || echo '{{"error":"failed"}}')
        throughput=$(echo "$result" | python3 -c "
import sys, json
try:
    data = json.load(sys.stdin)
    if 'error' in data:
        print('FAIL')
    else:
        bps = data['end']['sum_received']['bits_per_second']
        mbps = bps / 1000000
        print(f'{{mbps:.0f}}')
except:
    print('FAIL')
" 2>/dev/null || echo "FAIL")
        echo "NET_INGRESS_L${{LEVEL}}_${{bs}}_P${{p}}=${{throughput}}Mbps"
        [ "$throughput" = FAIL ] && FAILED=1
    done
done

echo ""
echo "=== END NETWORK BENCHMARK L${{LEVEL}} ==="
# A transfer that failed is a broken network, not a slow one: no marker.
[ "$FAILED" = 0 ] || exit 1
echo "MARKER_NET_L${{LEVEL}}_OK"
"#
    )
}

/// Print a summary of benchmark results from log content
fn print_benchmark_summary(log_content: &str, include_large_files: bool, include_network: bool) {
    println!("\n=== BENCHMARK SUMMARY ===");
    for line in log_content.lines() {
        let is_standard = line.contains("GATEWAY_L")
            || line.contains("LOCAL_WRITE_L")
            || line.contains("LOCAL_READ_L")
            || line.contains("FUSE_WRITE_L")
            || line.contains("FUSE_ASYNC_L")
            || line.contains("FUSE_READ_L")
            || line.contains("FUSE_STAT_L")
            || line.contains("FUSE_SMALLREAD_L")
            || line.contains("MEM_L");
        let is_large_file = line.contains("FUSE_COPY_TO_L") || line.contains("FUSE_COPY_FROM_L");
        let is_network = line.contains("NET_EGRESS_L")
            || line.contains("NET_INGRESS_L")
            || line.contains("NET_HOP_L");

        if is_standard || (include_large_files && is_large_file) || (include_network && is_network)
        {
            // Strip ANSI codes and prefixes
            let clean = line.split("stdout]").last().unwrap_or(line).trim();
            println!("{}", clean);
        }
    }
    println!("=========================\n");
}

/// The L1 VM's lifetime cap in seconds, which stays under the nextest budget in
/// .config/nextest.toml so the VM dies, and cleans up, before nextest kills the test:
/// 1140 s under the nested group's 1200 s, and 2940 s under test_nested_l4's 3000 s.
/// The L3 tests took 627 to 810 s with the 6.18.60 kernels (#660), and an L3 run on a
/// host busy with other VM tests took 847 s against an earlier 840 s cap. L4 took 1227
/// and 1424 s with host kernel 7.3.6 and guest kernel 7.3.8.
fn nested_l1_lifetime_s(n: usize) -> u64 {
    if n >= 4 {
        2940
    } else {
        1140
    }
}

/// Run N levels of nesting with configurable benchmarks and image cache mount
///
/// Uses streaming output for real-time visibility.
/// The `image_cache_mount` parameter controls how the OCI archive is shared with L1:
/// - Fuse: Uses FUSE-over-vsock via --map (original behavior)
/// - Nfs: Shares the directory via NFS
async fn run_nested_n_levels(
    n: usize,
    marker: &str,
    mode: BenchmarkMode,
    image_cache_mount: ImageCacheMount,
) -> Result<String> {
    assert!(n >= 2, "Need at least 2 levels for nesting");

    println!(
        "Image cache mount method: {} ({})",
        image_cache_mount.name(),
        image_cache_mount.flag()
    );

    common::ensure_nested_image().await?;

    // Get the nested kernel path (with correct SHA computed on host)
    // This is needed because inside L1, the kernel build inputs don't exist
    // so the SHA computation would fail
    let nested_kernel =
        fcvm::setup::get_kernel_path("nested").context("getting nested kernel path")?;
    let nested_kernel_path = nested_kernel.to_string_lossy();

    // Get the digest of localhost/nested-test
    let digest_out = tokio::process::Command::new("podman")
        .args([
            "inspect",
            "localhost/nested-test",
            "--format",
            "{{.Digest}}",
        ])
        .output()
        .await?;
    let digest = String::from_utf8_lossy(&digest_out.stdout)
        .trim()
        .to_string();
    // Strip sha256: prefix for cache path (cache files don't have prefix)
    let digest_stripped = digest.trim_start_matches("sha256:");
    println!("Image digest: {}", digest);
    println!("Benchmark mode: {:?}", mode);

    // Create a dedicated directory with just this image for mounting
    // This avoids mounting the entire image-cache which could be large
    let image_dir = format!("/mnt/fcvm-btrfs/nested-test/{}", digest_stripped);
    let image_archive = format!("{}/{}.oci.tar", image_dir, digest_stripped);
    let src_archive = nested_test_archive(digest_stripped).await?;

    // Create directory and reflink-copy the archive (fast CoW copy on btrfs)
    tokio::fs::create_dir_all(&image_dir).await?;
    if !tokio::fs::try_exists(&image_archive).await.unwrap_or(false) {
        println!("Copying OCI archive to dedicated directory...");
        let copied = tokio::process::Command::new("cp")
            .args(["--reflink=auto", &src_archive, &image_archive])
            .status()
            .await
            .context("copying OCI archive")?;
        if !copied.success() {
            bail!("copying {src_archive} to {image_archive}: {copied}");
        }
    }

    // Both methods mount the same directory, just via different mechanisms
    // Guest always loads from /mnt/image-cache/{digest}.oci.tar
    let image_cache_mount_args = match image_cache_mount {
        ImageCacheMount::Fuse => vec![
            "--map".to_string(),
            format!("{}:/mnt/image-cache:ro", image_dir),
        ],
        ImageCacheMount::Nfs => vec![
            "--nfs".to_string(),
            format!("{}:/mnt/image-cache:ro", image_dir),
        ],
    };
    let image_cache_guest_path = "/mnt/image-cache".to_string();

    // Memory: every level gets 4 GiB, and a level with two or more levels below it
    // 2 GiB more per extra level, so each parent holds its child's guest RAM plus its
    // own. With 4 GiB everywhere a 4-level chain ran L1 out of memory: L1's kernel
    // OOM-killed L2's Firecracker (anon-rss 3.6 GB) while L3 loaded the image, 37 min
    // into the test (#660). Chains of 2 and 3 levels keep their sizes but L1 of an
    // L3 chain, which gets 6 GiB.
    let level_mem = |level: usize| (4096 + 2048 * n.saturating_sub(level + 1)).to_string();
    let intermediate_mem = level_mem(1);

    // Use unique scripts directory per test to avoid race conditions when tests run in parallel
    // Extract a short suffix from the marker (e.g., "NESTED_2_LEVELS_FUSE_SUCCESS" -> "fuse")
    let marker_suffix = marker
        .trim_start_matches("NESTED_")
        .trim_end_matches("_SUCCESS")
        .replace("_LEVELS_", "-")
        .to_lowercase();
    let scripts_dir = format!("/mnt/fcvm-btrfs/nested-scripts-{}", marker_suffix);
    tokio::fs::create_dir_all(&scripts_dir).await.ok();

    // Get host IP for network benchmarks (used by iperf3)
    let host_ip = if mode == BenchmarkMode::WithNetwork {
        // Get source IP for reaching the internet (this is what VMs can reach via NAT)
        let output = tokio::process::Command::new("ip")
            .args(["route", "get", "8.8.8.8"])
            .output()
            .await?;
        let route_output = String::from_utf8_lossy(&output.stdout);
        // Parse "8.8.8.8 via X.X.X.X dev eth0 src 192.0.2.10 ..."
        route_output
            .split_whitespace()
            .skip_while(|s| *s != "src")
            .nth(1)
            .unwrap_or("192.0.2.10")
            .to_string()
    } else {
        String::new()
    };

    // Start one iperf3 server PER NESTING LEVEL (the guest script uses
    // base_port + level) with a unique base port per test process. Sharing one
    // server port across levels through stacked NAT intermittently hung the
    // second level's connection for minutes (conntrack tuple reuse).
    let mut iperf_servers: Vec<tokio::process::Child> = Vec::new();
    let iperf_port: u16 = if mode == BenchmarkMode::WithNetwork {
        let base_port = 5201 + (std::process::id() % 1000) as u16;
        for level in 1..=n {
            let port = base_port + level as u16;
            println!("Starting iperf3 server on host ({}:{})...", host_ip, port);
            let mut server = tokio::process::Command::new("iperf3");
            server
                .args(["-s", "-p", &port.to_string()])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            iperf_servers
                .push(common::spawn_host_server(server).context("starting iperf3 server")?);
        }
        // Give servers time to start
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        base_port
    } else {
        5201 // Default, unused
    };

    // Write scripts based on benchmark mode
    let bench_path = format!("{}/bench.sh", scripts_dir);
    let basic_path = format!("{}/basic.sh", scripts_dir);
    let large_path = format!("{}/large.sh", scripts_dir);
    let net_path = format!("{}/net.sh", scripts_dir);

    tokio::fs::write(&bench_path, benchmark_script()).await?;
    tokio::fs::write(&basic_path, basic_script()).await?;
    tokio::fs::write(
        format!("{}/counter_check.py", scripts_dir),
        include_str!("nested/counter_check.py"),
    )
    .await?;
    tokio::fs::write(&large_path, large_file_script()).await?;
    let hop_path = format!("{}/hop.sh", scripts_dir);
    if mode == BenchmarkMode::WithNetwork {
        tokio::fs::write(&net_path, network_script(&host_ip, iperf_port)).await?;
        tokio::fs::write(&hop_path, hop_script(&scripts_dir)).await?;
    }

    // Chmod only files that were actually created
    for path in [&bench_path, &basic_path, &large_path] {
        tokio::process::Command::new("chmod")
            .args(["+x", path])
            .status()
            .await?;
    }
    // net.sh only exists for WithNetwork mode
    if mode == BenchmarkMode::WithNetwork {
        tokio::process::Command::new("chmod")
            .args(["+x", &net_path, &hop_path])
            .status()
            .await?;
    }

    // Determine which script to run at each level based on mode
    let level_script = match mode {
        BenchmarkMode::None => format!("{}/basic.sh", scripts_dir),
        BenchmarkMode::Standard => format!("{}/bench.sh", scripts_dir),
        BenchmarkMode::WithLargeFiles => format!("{}/bench.sh", scripts_dir),
        BenchmarkMode::WithNetwork => format!("{}/basic.sh", scripts_dir), // Just basic + network
    };

    // For WithLargeFiles, also run the large file script
    let large_script_call = if mode == BenchmarkMode::WithLargeFiles {
        format!("{}/large.sh", scripts_dir)
    } else {
        String::new()
    };

    // For WithNetwork, run network benchmark script
    let net_script_call = if mode == BenchmarkMode::WithNetwork {
        format!("{}/net.sh", scripts_dir)
    } else {
        String::new()
    };

    // Deepest level (Ln): run script(s) + echo marker
    let ln_script = match mode {
        BenchmarkMode::WithLargeFiles => format!(
            "#!/bin/bash\nset -ex\n{level_script} {n}\n{large_script_call} {n}\necho {marker}\n",
            level_script = level_script,
            large_script_call = large_script_call,
            n = n,
            marker = marker
        ),
        BenchmarkMode::WithNetwork => format!(
            "#!/bin/bash\nset -ex\n{level_script} {n}\n{hop} measure {n}\n{net_script_call} {n}\necho {marker}\n",
            level_script = level_script,
            net_script_call = net_script_call,
            hop = hop_path,
            n = n,
            marker = marker
        ),
        _ => format!(
            "#!/bin/bash\nset -ex\n{level_script} {n}\necho {marker}\n",
            level_script = level_script,
            n = n,
            marker = marker
        ),
    };
    let ln_path = format!("{}/l{}.sh", scripts_dir, n);
    tokio::fs::write(&ln_path, &ln_script).await?;
    tokio::process::Command::new("chmod")
        .args(["+x", &ln_path])
        .status()
        .await?;

    let mode_desc = match mode {
        BenchmarkMode::None => "basic check",
        BenchmarkMode::Standard => "standard benchmarks",
        BenchmarkMode::WithLargeFiles => "benchmarks + large files",
        BenchmarkMode::WithNetwork => "network benchmarks",
    };
    println!("L{}: {} + echo marker", n, mode_desc);

    // Get FCVM_FUSE_MAX_WRITE from environment, default to 0 (unbounded)
    let fuse_max_write = std::env::var("FCVM_FUSE_MAX_WRITE").unwrap_or_else(|_| "0".into());
    println!(
        "Using FCVM_FUSE_MAX_WRITE={} for nested VMs",
        fuse_max_write
    );

    // L1 reads the archive through the mount under test (FUSE or NFS). It starts
    // its L2 with only `--map /mnt/fcvm-btrfs:/mnt/fcvm-btrfs`, so L2 and deeper
    // read the same file through that map; /mnt/image-cache does not exist there
    // (#660: every L3 and L4 run failed in L2 with "stat /mnt/image-cache/...").
    let level_image_cache = |level: usize| {
        if level == 1 {
            image_cache_guest_path.clone()
        } else {
            image_dir.clone()
        }
    };

    // Build L(n-1) down to L1: each runs script, imports image, runs fcvm
    for level in (1..n).rev() {
        let next_script = format!("{}/l{}.sh", scripts_dir, level + 1);
        let mem_arg = format!("--mem {}", level_mem(level + 1));

        let script = match mode {
            BenchmarkMode::WithLargeFiles => format!(
                r#"#!/bin/bash
set -ex

# Run benchmarks for this level
{level_script} {level}
{large_script_call} {level}

echo "L{level}: Importing image from shared cache..."
podman load -i {image_cache}/{digest}.oci.tar
podman tag sha256:{digest} localhost/nested-test 2>/dev/null || true

echo "L{level}: Starting L{next_level} VM..."
# The data dir MUST live on the same filesystem as the base rootfs, or the
# VM disk cannot be a reflink of it. FICLONE is refused across superblocks
# (EXDEV) by the VFS before FUSE is ever consulted, so a data dir on the L1's
# local disk silently turns an O(1) clone into a full ~10GB copy pulled
# through fuse-pipe (src/storage/disk.rs falls back to cp). That is issue
# #810: under the parallel suite the copy blows the `timeout 600` below and
# the nested tests die at a near-constant 843s, passing on retry in 100-307s.
#
# This used to be a local dir because of "Unix socket issues on FUSE"
# (55ef6350, 2026-01-04). Measured 2026-08-16 on a real guest: AF_UNIX bind
# AND connect both succeed on the fuse-pipe mount, and fuse-pipe has had
# mknod for special files including sockets since 26c75963 (2025-11-28), five
# weeks BEFORE that workaround. The L1's own disk is ext4, which has no
# reflink at all, so this mount is the only place CoW can happen.
#
# A uuid, not $$: concurrent L1s share this host directory through the map,
# and separate PID namespaces reuse numbers (see AGENTS.md on the cross-VM
# cache race).
# Short on purpose. AF_UNIX sun_path is 108 bytes and the VM's sockets sit in its runtime
# directory, <data>/run/boot-<16 hex>/vm/<bucket>/<12 hex>/ when there is no tmpfs base, with names up
# to vsock.sock_inode_tables.
# A full uuid here produced a 128 byte path, bind() failed, and the L2's
# VolumeServer died with "channel closed". That is almost certainly what was
# misread in 55ef6350 as "FUSE doesn't support Unix sockets": the failure was
# path length, not the filesystem.
NESTED_DATA=/mnt/fcvm-btrfs/nd/$(cut -c1-8 /proc/sys/kernel/random/uuid)
mkdir -p $NESTED_DATA/state $NESTED_DATA/vm-disks
FCVM_DATA_DIR=$NESTED_DATA FCVM_FUSE_TRACE_RATE=100 FCVM_FUSE_MAX_WRITE={fuse_max_write} fcvm podman run \
    --no-snapshot \
    --name l{next_level} \
    --network bridged \
    --privileged \
    {mem_arg} \
    --kernel-profile nested \
    --kernel {kernel} \
    --map /mnt/fcvm-btrfs:/mnt/fcvm-btrfs \
    --cmd {next_script} \
    localhost/nested-test
"#,
                level_script = level_script,
                large_script_call = large_script_call,
                level = level,
                next_level = level + 1,
                digest = digest_stripped,
                image_cache = level_image_cache(level),
                mem_arg = mem_arg,
                kernel = nested_kernel_path,
                next_script = next_script,
                fuse_max_write = fuse_max_write
            ),
            BenchmarkMode::WithNetwork => format!(
                r#"#!/bin/bash
set -ex

# Run script for this level
{level_script} {level}
[ {level} -ge 2 ] && {hop} measure {level}
{net_script_call} {level}
{hop} serve {level}

echo "L{level}: Importing image from shared cache..."
podman load -i {image_cache}/{digest}.oci.tar
podman tag sha256:{digest} localhost/nested-test 2>/dev/null || true

echo "L{level}: Starting L{next_level} VM..."
# The data dir MUST live on the same filesystem as the base rootfs, or the
# VM disk cannot be a reflink of it. FICLONE is refused across superblocks
# (EXDEV) by the VFS before FUSE is ever consulted, so a data dir on the L1's
# local disk silently turns an O(1) clone into a full ~10GB copy pulled
# through fuse-pipe (src/storage/disk.rs falls back to cp). That is issue
# #810: under the parallel suite the copy blows the `timeout 600` below and
# the nested tests die at a near-constant 843s, passing on retry in 100-307s.
#
# This used to be a local dir because of "Unix socket issues on FUSE"
# (55ef6350, 2026-01-04). Measured 2026-08-16 on a real guest: AF_UNIX bind
# AND connect both succeed on the fuse-pipe mount, and fuse-pipe has had
# mknod for special files including sockets since 26c75963 (2025-11-28), five
# weeks BEFORE that workaround. The L1's own disk is ext4, which has no
# reflink at all, so this mount is the only place CoW can happen.
#
# A uuid, not $$: concurrent L1s share this host directory through the map,
# and separate PID namespaces reuse numbers (see AGENTS.md on the cross-VM
# cache race).
# Short on purpose. AF_UNIX sun_path is 108 bytes and the VM's sockets sit in its runtime
# directory, <data>/run/boot-<16 hex>/vm/<bucket>/<12 hex>/ when there is no tmpfs base, with names up
# to vsock.sock_inode_tables.
# A full uuid here produced a 128 byte path, bind() failed, and the L2's
# VolumeServer died with "channel closed". That is almost certainly what was
# misread in 55ef6350 as "FUSE doesn't support Unix sockets": the failure was
# path length, not the filesystem.
NESTED_DATA=/mnt/fcvm-btrfs/nd/$(cut -c1-8 /proc/sys/kernel/random/uuid)
mkdir -p $NESTED_DATA/state $NESTED_DATA/vm-disks
FCVM_DATA_DIR=$NESTED_DATA FCVM_FUSE_TRACE_RATE=100 FCVM_FUSE_MAX_WRITE={fuse_max_write} fcvm podman run \
    --no-snapshot \
    --name l{next_level} \
    --network bridged \
    --privileged \
    {mem_arg} \
    --kernel-profile nested \
    --kernel {kernel} \
    --map /mnt/fcvm-btrfs:/mnt/fcvm-btrfs \
    --cmd {next_script} \
    localhost/nested-test
"#,
                level_script = level_script,
                net_script_call = net_script_call,
                hop = hop_path,
                level = level,
                next_level = level + 1,
                digest = digest_stripped,
                image_cache = level_image_cache(level),
                mem_arg = mem_arg,
                kernel = nested_kernel_path,
                next_script = next_script,
                fuse_max_write = fuse_max_write
            ),
            _ => format!(
                r#"#!/bin/bash
set -ex

# Run script for this level
{level_script} {level}

echo "L{level}: Importing image from shared cache..."
podman load -i {image_cache}/{digest}.oci.tar
podman tag sha256:{digest} localhost/nested-test 2>/dev/null || true

echo "L{level}: Starting L{next_level} VM..."
# The data dir MUST live on the same filesystem as the base rootfs, or the
# VM disk cannot be a reflink of it. FICLONE is refused across superblocks
# (EXDEV) by the VFS before FUSE is ever consulted, so a data dir on the L1's
# local disk silently turns an O(1) clone into a full ~10GB copy pulled
# through fuse-pipe (src/storage/disk.rs falls back to cp). That is issue
# #810: under the parallel suite the copy blows the `timeout 600` below and
# the nested tests die at a near-constant 843s, passing on retry in 100-307s.
#
# This used to be a local dir because of "Unix socket issues on FUSE"
# (55ef6350, 2026-01-04). Measured 2026-08-16 on a real guest: AF_UNIX bind
# AND connect both succeed on the fuse-pipe mount, and fuse-pipe has had
# mknod for special files including sockets since 26c75963 (2025-11-28), five
# weeks BEFORE that workaround. The L1's own disk is ext4, which has no
# reflink at all, so this mount is the only place CoW can happen.
#
# A uuid, not $$: concurrent L1s share this host directory through the map,
# and separate PID namespaces reuse numbers (see AGENTS.md on the cross-VM
# cache race).
# Short on purpose. AF_UNIX sun_path is 108 bytes and the VM's sockets sit in its runtime
# directory, <data>/run/boot-<16 hex>/vm/<bucket>/<12 hex>/ when there is no tmpfs base, with names up
# to vsock.sock_inode_tables.
# A full uuid here produced a 128 byte path, bind() failed, and the L2's
# VolumeServer died with "channel closed". That is almost certainly what was
# misread in 55ef6350 as "FUSE doesn't support Unix sockets": the failure was
# path length, not the filesystem.
NESTED_DATA=/mnt/fcvm-btrfs/nd/$(cut -c1-8 /proc/sys/kernel/random/uuid)
mkdir -p $NESTED_DATA/state $NESTED_DATA/vm-disks
FCVM_DATA_DIR=$NESTED_DATA FCVM_FUSE_TRACE_RATE=100 FCVM_FUSE_MAX_WRITE={fuse_max_write} fcvm podman run \
    --no-snapshot \
    --name l{next_level} \
    --network bridged \
    --privileged \
    {mem_arg} \
    --kernel-profile nested \
    --kernel {kernel} \
    --map /mnt/fcvm-btrfs:/mnt/fcvm-btrfs \
    --cmd {next_script} \
    localhost/nested-test
"#,
                level_script = level_script,
                level = level,
                next_level = level + 1,
                digest = digest_stripped,
                image_cache = level_image_cache(level),
                mem_arg = mem_arg,
                kernel = nested_kernel_path,
                next_script = next_script,
                fuse_max_write = fuse_max_write
            ),
        };
        let script_path = format!("{}/l{}.sh", scripts_dir, level);
        tokio::fs::write(&script_path, &script).await?;
        tokio::process::Command::new("chmod")
            .args(["+x", &script_path])
            .status()
            .await?;
        println!(
            "L{}: {} + import + fcvm {} --cmd {}",
            level, mode_desc, mem_arg, next_script
        );
    }

    // Run L1 from host with nested kernel profile
    let l1_script = format!("{}/l1.sh", scripts_dir);
    println!(
        "\nStarting {} levels of nesting with 4GB per intermediate VM...",
        n
    );

    // Use sh -c with tee to stream output in real-time AND capture for marker check
    let mode_suffix = match mode {
        BenchmarkMode::None => "basic",
        BenchmarkMode::Standard => "bench",
        BenchmarkMode::WithLargeFiles => "large",
        BenchmarkMode::WithNetwork => "network",
    };
    // Unique per attempt: a fixed VM name collides with the previous attempt's
    // leftover VM/state when nextest retries after a timeout kill.
    let attempt_id = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            % 100_000
    );
    let log_file = format!(
        "/tmp/nested-l{}-{}-{}-{}.log",
        n,
        mode_suffix,
        image_cache_mount.name(),
        attempt_id
    );
    let image_cache_args = image_cache_mount_args.join(" ");
    // `timeout` bounds the L1 VM's lifetime: when nextest kills a timed-out
    // test, this spawned pipeline would otherwise survive as an orphan and
    // collide with the retry. See `nested_l1_lifetime_s`.
    // No sudo: the privileged runner already runs this test as root, and sudo
    // would reset the environment, dropping FCVM_NO_SNAPSHOT, FCVM_DATA_DIR and
    // FCVM_CONFIG_DIR before L1 starts.
    let fcvm_cmd = format!(
        "timeout -k 10 {} ./target/release/fcvm podman run \
         --name l1-nested-{}-{}-{}-{} \
         --network bridged \
         --privileged \
         --mem {} \
         --kernel-profile nested \
         --map /mnt/fcvm-btrfs:/mnt/fcvm-btrfs \
         {} \
         --cmd {} \
         localhost/nested-test 2>&1 | tee {}",
        nested_l1_lifetime_s(n),
        n,
        mode_suffix,
        image_cache_mount.name(),
        attempt_id,
        intermediate_mem,
        image_cache_args,
        l1_script,
        log_file
    );

    let status = tokio::process::Command::new("sh")
        .args(["-c", &fcvm_cmd])
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .status()
        .await?;

    // Read log file to check for marker
    let log_content = tokio::fs::read_to_string(&log_file)
        .await
        .unwrap_or_default();

    // The nested VM's disk must be a reflink of the base image, never a copy.
    // A cross-device fallback means the data dir drifted off the filesystem
    // that holds the base rootfs, which converts an O(1) clone into a full
    // ~10GB copy through fuse-pipe. That is invisible in a passing run on a
    // quiet box (it merely takes 327s instead of 30s) and fatal under the
    // parallel suite, where it blows the inner `timeout 600` and the test dies
    // at a near-constant 843s. Issue #810 went unattributed for seven months
    // because the degrade only warns. Assert on it instead.
    assert!(
        !log_content.contains("reflink failed (cross-device)"),
        "the nested VM disk fell back to a full copy instead of a reflink. The data dir is \
         not on the same filesystem as the base rootfs, so FICLONE was refused with EXDEV. \
         Check FCVM_DATA_DIR in this test's script."
    );

    // Verify all level markers present
    for level in 1..=n {
        let level_marker = format!("MARKER_L{}_OK", level);
        assert!(
            log_content.contains(&level_marker),
            "L{} should complete (missing {}). Exit status: {:?}. Check output above.",
            level,
            level_marker,
            status
        );
    }

    // For large file mode, also verify large file markers
    if mode == BenchmarkMode::WithLargeFiles {
        for level in 1..=n {
            let large_marker = format!("MARKER_LARGE_L{}_OK", level);
            assert!(
                log_content.contains(&large_marker),
                "L{} large file benchmark should complete (missing {}). Exit status: {:?}.",
                level,
                large_marker,
                status
            );
        }
    }

    // For network mode, verify network markers
    if mode == BenchmarkMode::WithNetwork {
        for level in 1..=n {
            let net_marker = format!("MARKER_NET_L{}_OK", level);
            assert!(
                log_content.contains(&net_marker),
                "L{} network benchmark should complete (missing {}). Exit status: {:?}.",
                level,
                net_marker,
                status
            );
        }
    }

    // Also verify the final marker
    assert!(
        log_content.contains(marker),
        "Final marker '{}' not found. Exit status: {:?}. Check output above.",
        marker,
        status
    );

    // Extract and display benchmark summary
    if mode != BenchmarkMode::None {
        print_benchmark_summary(
            &log_content,
            mode == BenchmarkMode::WithLargeFiles,
            mode == BenchmarkMode::WithNetwork,
        );
    }

    Ok(log_content)
}

/// Test podman load performance over FUSE (localhost/nested-test)
///
/// Measures how long it takes to import the nested container image
/// inside a VM when the image archive is accessed over FUSE-over-vsock.
///
/// It took 389 s in CI before the #630 fixes. On a c8g.metal-48xl with the
/// 6.18.60 host and guest kernels the whole test took 13 to 28 s in six runs
/// (#660). Not in CI.
#[tokio::test]
async fn test_podman_load_over_fuse() -> Result<()> {
    println!("\nPodman Load Over FUSE Performance Test");
    println!("======================================\n");

    // 1. Ensure localhost/nested-test exists and is cached
    println!("1. Ensuring localhost/nested-test exists...");
    common::ensure_nested_image().await?;
    println!("   ✓ Image ready");

    // 2. Get image digest and verify cache exists
    println!("2. Getting image digest...");
    let digest_output = tokio::process::Command::new("podman")
        .args([
            "inspect",
            "localhost/nested-test",
            "--format",
            "{{.Digest}}",
        ])
        .output()
        .await?;
    let digest = String::from_utf8_lossy(&digest_output.stdout)
        .trim()
        .to_string();

    if digest.is_empty() || !digest.starts_with("sha256:") {
        bail!("Invalid digest: {}", digest);
    }

    let digest_stripped = digest.trim_start_matches("sha256:");
    let archive_path = nested_test_archive(digest_stripped).await?;
    println!("   Digest: sha256:{}...", &digest_stripped[..12]);

    // Get archive size
    let metadata = std::fs::metadata(&archive_path)?;
    let size_mb = metadata.len() as f64 / (1024.0 * 1024.0);
    println!("   Archive size: {:.1} MB", size_mb);

    // 3. Start L1 VM with FUSE mount
    println!("3. Starting L1 VM with FUSE mount...");

    let (vm_name, _, _, _) = common::unique_names("podman-load");

    let (mut _child, vm_pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "bridged",
        "--kernel-profile",
        "nested",
        "--privileged",
        "--map",
        "/mnt/fcvm-btrfs:/mnt/fcvm-btrfs",
        common::TEST_IMAGE,
    ])
    .await
    .context("spawning VM")?;

    println!("   VM started (PID: {})", vm_pid);
    println!("   Waiting for VM to be healthy...");

    if let Err(e) = common::poll_health_by_pid(vm_pid, 120).await {
        common::kill_process(vm_pid).await;
        return Err(e.context("VM failed to become healthy"));
    }
    println!("   ✓ VM is healthy");

    // 4. Time the podman load inside the VM
    println!("\n4. Timing podman load inside VM...");
    println!("   Source: {}", archive_path);

    let fcvm_path = common::find_fcvm_binary()?;
    let start = std::time::Instant::now();

    let load_cmd = format!("time podman load -i {} 2>&1", archive_path);

    let load_output = tokio::process::Command::new(&fcvm_path)
        .args([
            "exec",
            "--pid",
            &vm_pid.to_string(),
            "--vm",
            "--",
            "sh",
            "-c",
            &load_cmd,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;

    let elapsed = start.elapsed();

    let stdout = String::from_utf8_lossy(&load_output.stdout);
    println!("\n   Output:\n   {}", stdout.trim().replace('\n', "\n   "));
    if !load_output.status.success() || !stdout.contains("Loaded image") {
        common::kill_process(vm_pid).await;
        bail!(
            "podman load in the VM failed ({}): {}{}",
            load_output.status,
            stdout,
            String::from_utf8_lossy(&load_output.stderr)
        );
    }

    // 5. Clean up
    println!("\n5. Cleaning up...");
    common::kill_process(vm_pid).await;

    // 6. Report results
    println!("\n==========================================");
    println!(
        "RESULT: {:.1} MB image load over FUSE took {:?}",
        size_mb, elapsed
    );
    println!("==========================================");

    if elapsed.as_secs_f64() > 0.0 {
        let throughput = size_mb / elapsed.as_secs_f64();
        println!("Throughput: {:.1} MB/s", throughput);
    }

    if elapsed.as_secs() > 300 {
        println!("\n⚠️  Load is VERY SLOW (>5min) - need optimization");
    } else if elapsed.as_secs() > 60 {
        println!("\n⚠️  Load is SLOW (>60s) - consider optimization");
    } else if elapsed.as_secs() > 10 {
        println!("\n⚠️  Load is MODERATE (10-60s)");
    } else {
        println!("\n✓ Load is FAST (<10s)");
    }

    Ok(())
}

/// NV2 kernel + high-throughput FUSE writes: 10 MiB written through a map of an L1 on the
/// nested kernel profile. This once reproduced stream corruption with the writeback cache
/// under NV2; on 6.18.60 it passes (#659), and it stays as a guard.
#[tokio::test]
async fn test_nv2_kernel_writeback_cache_vsock_corruption() -> Result<()> {
    let (vm_name, _, _, _) = common::unique_names("nv2-repro");
    let test_dir = format!("/tmp/nv2-test-{}", std::process::id());
    tokio::fs::create_dir_all(&test_dir).await?;

    let (mut _child, pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "bridged",
        "--kernel-profile",
        "nested",
        "--map",
        &format!("{}:/mnt/test", test_dir),
        "--privileged",
        common::TEST_IMAGE,
    ])
    .await?;

    common::poll_health_by_pid(pid, 180).await?;

    // Write 10 MiB of a known nonzero pattern and compare the host's copy byte for byte:
    // the corruption this guards showed up as zeroed or stale ranges, not as a failed write.
    const LEN: usize = 10 << 20;
    const LINE: &[u8] = b"fcvm-nv2-guard\n";
    let output = tokio::process::Command::new(common::find_fcvm_binary()?)
        .args([
            "exec",
            "--pid",
            &pid.to_string(),
            "--",
            "sh",
            "-c",
            "yes fcvm-nv2-guard | head -c 10485760 > /mnt/test/data && sync && echo OK",
        ])
        .output()
        .await?;

    let written = tokio::fs::read(format!("{}/data", test_dir)).await;
    common::kill_process(pid).await;
    let _ = tokio::fs::remove_dir_all(&test_dir).await;

    let out = String::from_utf8_lossy(&output.stdout);
    assert!(out.contains("OK"), "Write failed: {}", out);
    let written = written?;
    let expected: Vec<u8> = LINE.iter().copied().cycle().take(LEN).collect();
    assert_eq!(
        written.len(),
        LEN,
        "the host file holds {} bytes",
        written.len()
    );
    if let Some(at) = written.iter().zip(&expected).position(|(a, b)| a != b) {
        panic!("the host file differs from what the guest wrote at byte {at}");
    }
    Ok(())
}

/// The VMM process under an fcvm process: the first descendant whose command
/// name starts with `firecracker` (the NV2 build's name is longer, and `comm`
/// is cut at 15 bytes).
#[cfg(target_arch = "aarch64")]
fn firecracker_under(fcvm_pid: u32) -> Result<u32> {
    let mut parents = vec![fcvm_pid];
    while let Some(parent) = parents.pop() {
        for entry in std::fs::read_dir("/proc")? {
            let Ok(pid) = entry?.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                continue;
            };
            // The name sits in parentheses and may hold spaces; ppid is the
            // second field after it.
            let Some((name, rest)) = stat
                .split_once(" (")
                .and_then(|(_, rest)| rest.rsplit_once(") "))
            else {
                continue;
            };
            if rest.split_whitespace().nth(1) != Some(&parent.to_string()) {
                continue;
            }
            if name.starts_with("firecracker") {
                return Ok(pid);
            }
            parents.push(pid);
        }
    }
    bail!("no firecracker process under fcvm {fcvm_pid}")
}

/// Pages of a process's guest memory (its largest private anonymous mapping)
/// that are mapped to a page the process does not own exclusively. A private
/// anonymous page that is present and not exclusive is the kernel's shared
/// zero page (or huge zero page): a write to it is a copy-on-write.
#[cfg(target_arch = "aarch64")]
fn shared_guest_pages(vmm_pid: u32) -> Result<u64> {
    use std::os::unix::fs::FileExt;
    const PRESENT: u64 = 1 << 63;
    const EXCLUSIVE: u64 = 1 << 56;
    // SAFETY: sysconf has no preconditions.
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;

    let maps = std::fs::read_to_string(format!("/proc/{vmm_pid}/maps"))?;
    let (start, end) = maps
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            // An anonymous mapping has no sixth field (path).
            if fields.len() != 5 || fields[1] != "rw-p" {
                return None;
            }
            let (start, end) = fields[0].split_once('-')?;
            Some((
                u64::from_str_radix(start, 16).ok()?,
                u64::from_str_radix(end, 16).ok()?,
            ))
        })
        .max_by_key(|(start, end)| end - start)
        .context("no private anonymous mapping in the VMM")?;

    let pagemap = std::fs::File::open(format!("/proc/{vmm_pid}/pagemap"))?;
    let mut shared = 0;
    let mut entries = vec![0u8; 8 * 4096];
    let mut addr = start;
    while addr < end {
        let count = ((end - addr) / page_size).min(4096) as usize;
        let bytes = &mut entries[..count * 8];
        pagemap.read_exact_at(bytes, addr / page_size * 8)?;
        shared += bytes
            .chunks_exact(8)
            .map(|e| u64::from_ne_bytes(e.try_into().unwrap()))
            .filter(|e| e & PRESENT != 0 && e & EXCLUSIVE == 0)
            .count() as u64;
        addr += count as u64 * page_size;
    }
    Ok(shared)
}

/// `snapshot create` must not map the source's never-written guest pages to
/// the zero page (fcvm#1264). A Full snapshot's memory dump that reads them
/// does exactly that, and on an arm64 host each later first write by the
/// resumed guest is then a copy-on-write whose MMU notifier invalidation
/// unmaps every shadow stage-2 of an NV2 guest in full: ~600k exits/s, guest
/// soft lockups, the resumed source unresponsive for 40 s or more. Measured
/// on a 1 GiB NV2 guest: 0 zero-page pages before the snapshot, 144,696
/// after. The NV2 Firecracker build leaves those pages as holes in the memory
/// file instead.
#[cfg(target_arch = "aarch64")]
#[tokio::test]
async fn test_snapshot_create_leaves_nv2_source_pages_unmapped() -> Result<()> {
    let (vm_name, _, snap_tag, _) = common::unique_names("nv2zero");
    let (mut child, pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "bridged",
        "--kernel-profile",
        "nested",
        // A cold boot: guest memory is plain anonymous memory, not a restore
        // whose missing pages a page server fills.
        "--no-snapshot",
        common::TEST_IMAGE,
    ])
    .await
    .context("spawning an NV2 VM")?;

    // Captured, never `?`-propagated, so the VM and its snapshot are always
    // torn down.
    let outcome = async {
        common::poll_health(&mut child, 180).await?;
        let vmm = firecracker_under(pid)?;
        let before = shared_guest_pages(vmm)?;
        common::create_snapshot_by_pid(pid, &snap_tag).await?;
        let after = shared_guest_pages(vmm)?;
        anyhow::Ok((before, after))
    }
    .await;

    common::kill_process(pid).await;
    let _ = child.wait().await;
    let _ = common::delete_snapshot(&snap_tag).await;

    let (before, after) = outcome?;
    println!("zero-page guest pages: {before} before the snapshot, {after} after");
    assert!(
        after <= before,
        "snapshot create mapped {} never-written guest pages of the source to the \
         zero page ({before} before, {after} after); the resumed guest's first write \
         to each is a copy-on-write that unmaps every shadow stage-2 (fcvm#1264)",
        after - before
    );
    Ok(())
}
