//! Test that the guest serial console works after snapshot restore.
//!
//! Two ways the restored console used to die:
//! - systemd-journald crashes after restore (journal mid-write during the
//!   snapshot); fc-agent.service's journal+console stderr then went nowhere.
//!   Fix: fc-agent owns its console output directly (console::init() at startup
//!   routes fd 1/2 through a pipe drained by a dedicated writer thread that
//!   writes /dev/console non-blocking — see fc-agent/src/console.rs).
//! - The pre-start snapshot was captured with UART TX bytes in flight; the
//!   restored 8250 driver waits forever for a TX interrupt the re-created
//!   serial device never delivers, killing ALL restored serial output.
//!   Fix: fc-agent quiesces the console (flush + gate + TIOCOUTQ drain) BEFORE
//!   sending cache-ready, so the host's snapshot pause always captures an idle
//!   UART (container::notify_cache_ready_and_wait).
//!
//! Architecture:
//!   Guest eprintln!() → fd 2 (pipe) → console-writer thread → /dev/console
//!   → /dev/ttyS0 → Firecracker UART emulation → host stdout → tracing → log file
//!
//! A restore's progress lines do not take that path: the console-writer thread queues them
//! on the output vsock connection once the host has acknowledged the restore, fcvm logs
//! them under `fcvm::agent`, and one line on the console says so. When fc-agent logs a
//! warning or an error first, or the restore does not finish within fc-agent's window,
//! the lines go to the console instead. Either way an fc-agent line under `fcvm::console`
//! crossed the UART, and that is the proof here that the restored serial console works.

#![cfg(feature = "integration-fast")]

mod common;

use anyhow::{Context, Result};
use std::time::Duration;

/// Verify serial console works after warm start (snapshot restore to new Firecracker).
///
/// Phase 1: Boot VM to ensure snapshot is cached (cold start creates cache).
/// Phase 2: Boot second VM with same config → warm start from cache.
///          Write a marker to /dev/ttyS0 and verify it appears in host log.
#[tokio::test]
async fn test_serial_console_after_restore() -> Result<()> {
    // This test requires snapshot support for the warm start path.
    if std::env::var("FCVM_NO_SNAPSHOT")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        println!("Skipping test: FCVM_NO_SNAPSHOT is set");
        return Ok(());
    }

    println!("\nSerial console after restore test");
    println!("==================================");

    let marker = format!("UART-TEST-MARKER-{}", std::process::id());

    // Phase 1: Ensure a cached snapshot exists by running a VM to completion.
    // If the snapshot is already cached from a previous test run, this phase
    // still runs but completes faster (warm start). Either way, after this
    // phase there's a cached snapshot for Phase 2.
    println!("Phase 1: Ensuring cached snapshot exists...");
    let (vm_name_1, _, _, _) = common::unique_names("uart-p1");
    let (mut child1, pid1) =
        common::spawn_fcvm(&["podman", "run", "--name", &vm_name_1, common::TEST_IMAGE])
            .await
            .context("spawning phase 1 VM")?;

    common::poll_health_by_pid(pid1, 300).await?;
    println!("  Phase 1 VM healthy (PID: {})", pid1);

    common::kill_process(pid1).await;
    let _ = child1.wait().await;
    println!("  Phase 1 VM stopped, snapshot should be cached");

    // Brief pause to let the snapshot finalize
    tokio::time::sleep(Duration::from_secs(2)).await;

    // Phase 2: Start VM from cached snapshot → warm start (new Firecracker process).
    // Capture logs to verify serial console output.
    println!("Phase 2: Starting VM from cached snapshot...");
    let (vm_name_2, _, _, _) = common::unique_names("uart-p2");
    let (mut child2, pid2, log_path) = common::spawn_fcvm_with_log_path(
        &["podman", "run", "--name", &vm_name_2, common::TEST_IMAGE],
        &vm_name_2,
    )
    .await
    .context("spawning phase 2 VM")?;

    common::poll_health_by_pid(pid2, 120).await?;
    println!("  Phase 2 VM healthy (PID: {})", pid2);

    // Wait for restore to complete — poll the log until fc-agent's phase
    // summary line appears (renamed when the phases gained timings).
    // The restore path includes clock sync + chronyc + gateway ping which can take
    // several seconds, so poll rather than sleep a fixed duration.
    println!("  Waiting for restore to complete...");
    let restore_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        if tokio::time::Instant::now() > restore_deadline {
            anyhow::bail!(
                "timeout waiting for restore complete in log: {}",
                log_path.display()
            );
        }
        if let Ok(contents) = std::fs::read_to_string(&log_path) {
            if contents.contains("[fc-agent] restore phases complete") {
                println!("  Restore complete detected in log");
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // Write a unique marker to /dev/ttyS0 from inside the VM.
    // If UART works, the marker flows through:
    //   echo → /dev/ttyS0 → Firecracker UART → Firecracker stdout → host log
    println!("  Writing marker to /dev/ttyS0: {}", marker);
    common::exec_in_vm(pid2, &[&format!("echo '{}' > /dev/ttyS0", marker)])
        .await
        .context("writing marker to /dev/ttyS0")?;

    // Brief pause for serial output to flush through the pipeline
    tokio::time::sleep(Duration::from_secs(1)).await;

    // Stop the VM
    common::kill_process(pid2).await;
    let _ = child2.wait().await;

    // Wait for log consumers to flush
    tokio::time::sleep(Duration::from_secs(1)).await;

    // Analyze the log file
    let contents = std::fs::read_to_string(&log_path)
        .with_context(|| format!("reading log file: {}", log_path.display()))?;

    println!(
        "  Log file: {} ({} bytes)",
        log_path.display(),
        contents.len()
    );

    // Check if this was actually a warm start (restored from cached snapshot)
    let was_warm_start = contents.contains("Pre-start snapshot hit")
        || contents.contains("Startup snapshot hit")
        || contents.contains("Restoring from cached snapshot");
    println!(
        "  Was warm start (restored from snapshot): {}",
        was_warm_start
    );

    // Count fc-agent serial console lines — these come from eprintln!() in the
    // guest, flow through /dev/ttyS0, and appear in Firecracker's stdout.
    // After warm start, fc-agent prints restore messages (e.g. "handling restore").
    let fc_agent_serial_lines: Vec<&str> = contents
        .lines()
        .filter(|line| {
            // Lines from Firecracker's serial console containing fc-agent output
            is_console_line(line) && line.contains("[fc-agent]")
        })
        .collect();
    println!(
        "  fc-agent serial console lines: {}",
        fc_agent_serial_lines.len()
    );
    for line in &fc_agent_serial_lines {
        println!("    {}", line.trim());
    }

    // Check for our explicit marker
    let found_marker = contents.lines().any(|line| {
        line.contains(&marker)
            && !line.contains("args=")
            && !line.contains("\"cmd\"")
            && !line.contains("exec")
    });
    println!("  UART marker found in host log: {}", found_marker);

    // Where the restore's own lines went (only relevant on warm start)
    let restore_log = RestoreLog::read(&contents);
    println!("  restore log: {restore_log:?}");

    // Assertions
    if was_warm_start {
        // On warm start an fc-agent line crosses the console: the one line that says the
        // restore's progress was queued for the host, or that progress itself when the
        // restore fell back to the console. If UART works, it is in the host log.
        restore_log.assert_console_after_restore(&log_path);

        assert!(
            found_marker,
            "UART marker '{}' not found in host log after warm start — \
             serial console is broken after snapshot restore.\n\
             Log: {}",
            marker,
            log_path.display()
        );
    } else {
        // Cold start — UART should definitely work
        assert!(
            found_marker,
            "UART marker '{}' not found even on cold start — \
             serial console is fundamentally broken.\n\
             Log: {}",
            marker,
            log_path.display()
        );
        println!("  NOTE: This was a cold start. Run the test again to test the restore path.");
    }

    println!("✅ SERIAL CONSOLE TEST PASSED!");
    Ok(())
}

/// Poll `log` until a line satisfies `found`, or `limit` passes.
async fn wait_for_log_line(
    log: &std::path::Path,
    limit: Duration,
    found: impl Fn(&str) -> bool,
) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        if let Ok(contents) = std::fs::read_to_string(log) {
            if contents.lines().any(&found) {
                return true;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// The source snapshot boundary holds the agent's console quiet from the prepare to
/// the resume, and a clone of a snapshot taken under the hold has a live console.
///
/// A snapshot of a running VM (a startup snapshot, `fcvm snapshot create`) is paused
/// right after `--prepare-snapshot-network`, and the agent logs into that window: the
/// prepared gate refuses the restore watcher's metadata fetches and the first five
/// refusals are logged. Two startup snapshots taken with those lines on the console
/// restored with dead consoles (CI runs 41036024614 on arm64, seven restores of
/// one snapshot; 41018542774 on x64). The pre-start snapshot was already protected by
/// the cache handshake's quiesce (#708).
///
/// The test runs the boundary's one-shots by hand, without a pause, and writes a
/// line into the agent's own stderr pipe in between, so the line takes the path the
/// hold governs (the agent's console writer).
///
/// RED BEFORE THE FIX: the held line reached the console while the boundary was
/// prepared.
#[tokio::test]
async fn the_snapshot_boundary_holds_the_agent_console_until_the_resume() -> Result<()> {
    let (vm_name, clone_name, snap_tag, _) = common::unique_names("uart-hold");
    let held = format!("UART-HELD-{}", std::process::id());

    let (mut child, pid, log) = common::spawn_fcvm_with_log_path(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--network",
            "rootless",
            common::TEST_IMAGE,
        ],
        &vm_name,
    )
    .await
    .context("spawning the source VM")?;

    let on_console =
        |marker: String| move |line: &str| is_console_line(line) && line.contains(&marker);
    let outcome = async {
        common::poll_health_by_pid(pid, 300).await?;
        common::exec_in_vm(pid, &["/usr/local/bin/fc-agent --prepare-snapshot-network"])
            .await
            .context("preparing the snapshot boundary")?;
        let written = common::exec_in_vm(
            pid,
            &[&format!(
                "P=$(pgrep -o -x fc-agent) && echo {held} > /proc/$P/fd/2"
            )],
        )
        .await;
        let leaked = match written {
            Ok(_) => {
                wait_for_log_line(&log, Duration::from_secs(3), on_console(held.clone())).await
            }
            Err(e) => {
                let _ =
                    common::exec_in_vm(pid, &["/usr/local/bin/fc-agent --resume-snapshot-network"])
                        .await;
                return Err(e.context("writing into the agent's stderr"));
            }
        };
        common::exec_in_vm(pid, &["/usr/local/bin/fc-agent --resume-snapshot-network"])
            .await
            .context("resuming the snapshot boundary")?;
        let released =
            wait_for_log_line(&log, Duration::from_secs(10), on_console(held.clone())).await;

        // A clone inherits the hold its snapshot was taken under and must release it.
        common::create_snapshot_by_pid(pid, &snap_tag).await?;
        let (mut clone, clone_pid, clone_log) = common::spawn_fcvm_with_log_path(
            &[
                "snapshot",
                "run",
                "--snapshot",
                &snap_tag,
                "--name",
                &clone_name,
            ],
            &clone_name,
        )
        .await
        .context("restoring the clone")?;
        let clone_console = async {
            common::poll_health_by_pid(clone_pid, 120).await?;
            // Any fc-agent line that crossed the clone's console proves its UART.
            let on_console = wait_for_log_line(&clone_log, Duration::from_secs(30), |l| {
                l.contains(AGENT_CONSOLE_LINE)
            })
            .await;
            // The restore's last progress line, by either channel, so the log read
            // below holds the whole restore. The verdict is on that read, not here.
            let _ = wait_for_log_line(&clone_log, Duration::from_secs(10), |l| {
                l.contains(RESTORE_PROGRESS_LINES[3])
            })
            .await;
            anyhow::Ok(on_console)
        }
        .await;
        common::kill_process(clone_pid).await;
        let _ = clone.wait().await;
        anyhow::Ok((leaked, released, clone_console?, clone_log))
    }
    .await;

    common::kill_process(pid).await;
    let _ = child.wait().await;
    let _ = common::delete_snapshot(&snap_tag).await;

    let (leaked, released, clone_console, clone_log) = outcome?;
    assert!(
        !leaked,
        "a line the agent wrote while the boundary was prepared reached the console; a pause \
         there can capture the UART mid-transmit; log at {}",
        log.display()
    );
    assert!(
        released,
        "the held line never reached the console after the resume; log at {}",
        log.display()
    );
    assert!(
        clone_console,
        "no fc-agent line reached the clone's console; log at {}",
        clone_log.display()
    );
    let contents = std::fs::read_to_string(&clone_log)
        .with_context(|| format!("reading {}", clone_log.display()))?;
    // The clone's VMM restored and did nothing else, so with no fallback the hand-off
    // line is the first line of fc-agent's on its console: the restore wrote no other.
    RestoreLog::read(&contents).assert_console_after_restore(&clone_log);
    Ok(())
}

/// How long one wait on fcvm's log may take before the test says what it waited for. A
/// guard against a hang, not a budget: the lines arrive within a second of their cause.
/// Three of them fit under the runner's own limit for a test (120 s), so a wait that never
/// ends fails on its assertion, not on the runner's kill.
const CONSOLE_HANG_GUARD: Duration = Duration::from_secs(30);

/// A guest booted with the slow-console arguments still reports its kernel's failures.
///
/// An fcvm that runs in a virtual machine boots its guests with
/// [`fcvm::utils::SLOW_CONSOLE_BOOT_ARGS`]. Here the same arguments come through
/// `FCVM_BOOT_ARGS`, so the guest of a bare-metal host boots as a nested guest would. The
/// boot is cold (`FCVM_NO_SNAPSHOT`), so this fcvm's log holds the whole of it.
///
/// What is shown:
/// - the arguments were in effect: they are on the guest's command line, and the kernel's
///   version banner, a level 5 record every boot prints first, is not on the console;
/// - after boot the console level is 4, set by systemd-sysctl, with or without the
///   arguments: a level 4 record written then is dropped, as it is in every guest;
/// - a `WARNING: CPU:` record reaches the console while its level is the one the
///   argument sets (5), and fcvm logs it at WARN under `fcvm::guest`. The guest kernel
///   has no fault injection module, so the record is written through /dev/kmsg at
///   level 4, the level a WARN prints its headline at: the console's level filter and
///   fcvm's classifier see what they see for a WARN_ON. A level 5 record written just
///   before it does not reach the console;
/// - an OOM kill reaches the console and fcvm logs it at WARN under `fcvm::guest`: a
///   process in a 32 MiB memory cgroup allocates until the kernel kills it.
///
/// The kernel prints a record to the console from a thread of its own, and applies the
/// console level when that thread reaches the record, not when the record is written. So
/// the level is changed only after a later record has come out: records are printed in
/// the order they were written, and one that is on the console proves every earlier one
/// was decided at the level in force until then.
#[tokio::test]
async fn a_guest_with_the_slow_console_arguments_still_reports_kernel_failures() -> Result<()> {
    let (vm_name, _, _, _) = common::unique_names("slow-console");
    let id = std::process::id();
    let dropped = format!("kmsg-dropped-{id}");
    let passed = format!("kmsg-passed-{id}");
    let notice = format!("kmsg-notice-{id}");
    let shown = format!("kmsg-shown-{id}");

    let (mut child, pid, log) = common::spawn_fcvm_with_env_and_log_path(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--network",
            "rootless",
            common::TEST_IMAGE,
        ],
        &[
            ("FCVM_BOOT_ARGS", fcvm::utils::SLOW_CONSOLE_BOOT_ARGS),
            ("FCVM_NO_SNAPSHOT", "1"),
        ],
    )
    .await
    .context("spawning the VM")?;

    let guest_warning = |needle: String| {
        move |line: &str| line.contains("WARN fcvm::guest: guest kernel:") && line.contains(&needle)
    };
    let outcome = async {
        common::poll_health_by_pid(pid, 300).await?;
        let cmdline = common::exec_in_vm(pid, &["cat /proc/cmdline"]).await?;
        let level_after_boot = common::exec_in_vm(pid, &["cat /proc/sys/kernel/printk"]).await?;
        let controllers =
            common::exec_in_vm(pid, &["cat /sys/fs/cgroup/cgroup.controllers"]).await?;

        // At the level every guest runs at after boot (4): a level 4 record with a WARN's
        // headline, then a level 3 record. The second on the console proves the first
        // was decided at level 4.
        common::exec_in_vm(
            pid,
            &[&format!(
                "echo '<4>WARNING: CPU: 0 PID: 1 at fcvm-test/{dropped}.c:1' > /dev/kmsg && \
                 echo '<3>fcvm-test {passed}' > /dev/kmsg"
            )],
        )
        .await
        .context("writing the records at console level 4")?;
        let passed_at_4 = wait_for_log_line(&log, CONSOLE_HANG_GUARD, {
            let passed = passed.clone();
            move |line: &str| is_console_line(line) && line.contains(&passed)
        })
        .await;

        // At the level the argument gives the console until systemd-sysctl runs (5): a
        // level 5 record, then a level 4 one with a WARN's headline. The level goes back
        // to 4 only once the second has come out.
        common::exec_in_vm(
            pid,
            &[&format!(
                "echo 5 > /proc/sys/kernel/printk && \
                 echo '<5>fcvm-test {notice}' > /dev/kmsg && \
                 echo '<4>WARNING: CPU: 0 PID: 1 at fcvm-test/{shown}.c:1' > /dev/kmsg"
            )],
        )
        .await
        .context("writing the records at console level 5")?;
        let warned =
            wait_for_log_line(&log, CONSOLE_HANG_GUARD, guest_warning(shown.clone())).await;
        common::exec_in_vm(pid, &["echo 4 > /proc/sys/kernel/printk"])
            .await
            .context("putting the console level back")?;

        // A real OOM kill, kept to a cgroup of its own.
        let hog = common::exec_in_vm(
            pid,
            &[
                "systemd-run --scope --quiet -p MemoryMax=32M -p MemorySwapMax=0 \
               tail /dev/zero; echo hog-exit=$?",
            ],
        )
        .await
        .context("running the memory hog")?;
        let killed = wait_for_log_line(
            &log,
            CONSOLE_HANG_GUARD,
            guest_warning("out of memory: Killed process".to_string()),
        )
        .await;
        anyhow::Ok((
            cmdline,
            level_after_boot,
            controllers,
            passed_at_4,
            warned,
            hog,
            killed,
        ))
    }
    .await;

    common::kill_process(pid).await;
    let _ = child.wait().await;
    let (cmdline, level_after_boot, controllers, passed_at_4, warned, hog, killed) = outcome?;
    let contents =
        std::fs::read_to_string(&log).with_context(|| format!("reading {}", log.display()))?;
    let at = log.display();

    for argument in fcvm::utils::SLOW_CONSOLE_BOOT_ARGS.split_whitespace() {
        assert!(
            cmdline.split_whitespace().any(|token| token == argument),
            "the guest's command line has no `{argument}`: {cmdline}"
        );
    }
    assert!(
        contents.contains(AGENT_CONSOLE_LINE),
        "no fc-agent line crossed the console, so the log does not hold the boot; log at {at}"
    );
    assert!(
        !contents.contains("] Linux version "),
        "the kernel's version banner, a level 5 record, is on the console of a guest booted \
         with loglevel=5; log at {at}"
    );
    assert_eq!(
        level_after_boot.split_whitespace().next(),
        Some("4"),
        "the guest's console level after boot is not the 4 systemd-sysctl sets: \
         {level_after_boot}"
    );
    assert!(
        passed_at_4,
        "a level 3 record written at console level 4 never reached the console within \
         {CONSOLE_HANG_GUARD:?}, so nothing shows what the level 4 record before it met; \
         log at {at}"
    );
    assert!(
        !contents.contains(&dropped),
        "a level 4 record reached the console at console level 4; log at {at}"
    );
    assert!(
        warned,
        "a level 4 `WARNING: CPU:` record written at console level 5 never came out at WARN \
         under fcvm::guest within {CONSOLE_HANG_GUARD:?}; log at {at}"
    );
    assert!(
        !contents.contains(&notice),
        "a level 5 record reached the console at console level 5; log at {at}"
    );
    assert!(
        controllers.split_whitespace().any(|c| c == "memory"),
        "the guest has no memory cgroup controller, so the hog was not confined: {controllers}"
    );
    assert!(
        killed,
        "no `out of memory: Killed process` line came out at WARN under fcvm::guest within \
         {CONSOLE_HANG_GUARD:?} (the hog ended with {hog:?}); log at {at}"
    );
    Ok(())
}

/// What fc-agent writes to the serial console when it queues a restore's progress lines on
/// the output connection: `[fc-agent] restore: N progress lines queued for the host over vsock`.
const RESTORE_HAND_OFF_LINE: &str = "progress lines queued for the host over vsock";

/// How fcvm logs a line of fc-agent's that crossed the serial console.
const AGENT_CONSOLE_LINE: &str = "fcvm::console: [fc-agent]";

/// Lines every restore logs on its way to readiness, each from
/// `restore::handle_clone_restore`. How the watcher announces the epoch is not among
/// them: a guest's first restore logs `detected restore-epoch`, and a restore of a
/// snapshot of a restored VM logs `restore-epoch changed`, as the clone below does
/// whenever its source VM started from a cached pre-start snapshot.
const RESTORE_PROGRESS_LINES: [&str; 4] = [
    "[fc-agent] handling restore",
    "[fc-agent] restore phase=tcp-cleanup",
    "[fc-agent] exec re-registered after restore",
    "[fc-agent] restore phases complete",
];

/// Lines that are not fc-agent's own which its console writer carries, and which end a
/// restore's hand-off as an urgent line does: a panic's message and a failpoint's line.
/// Kernel messages and systemd's status lines reach the console another way and end
/// nothing, so no other console line counts as a cause.
const FALLBACK_CAUSES: [&str; 2] = ["panicked at", "FAILPOINT "];

/// fc-agent's line when the output connection's reconnect fails, which ends the hand-off
/// (`output_writer` in fc-agent/src/output.rs).
const RECONNECT_FAILED: &str = "output vsock reconnect failed";

/// fc-agent's restore log window in milliseconds (`RESTORE_LOG_WINDOW` in
/// fc-agent/src/console.rs; the reader's test pins the two together).
const RESTORE_LOG_WINDOW_MS: f64 = 10_000.0;

/// A line held this long was held until the window ran out, or as good as: fc-agent's
/// writer notices the end of the window up to a tick late, so those lines say the
/// window's length or a little more, and nothing that ends a window early on a test
/// host comes within half a second of it.
const HELD_FOR_THE_WINDOW_MS: f64 = RESTORE_LOG_WINDOW_MS - 500.0;

/// How far apart fcvm may stamp the last held line and the line that made fc-agent
/// write the held lines out. fc-agent writes them to the console back to back.
const CAUSE_WITH_THE_SPILL: Duration = Duration::from_secs(2);

/// What a line of fc-agent's starts with, after `[fc-agent] `, when fc-agent's console
/// writer puts it on the console at once and ends the restore's hand-off (`URGENT_WORDS`
/// in fc-agent/src/console.rs; the reader's test below pins the two lists together).
const URGENT_WORDS: [&str; 5] = ["FATAL", "ERROR", "Error: ", "WARNING", "VITALS"];

/// Where a restored VM's log has the restore's own lines.
#[derive(Debug)]
struct RestoreLog {
    /// fc-agent's lines on the serial console.
    console_agent_lines: usize,
    /// fc-agent's lines on the serial console ahead of its hand-off line (all of them when
    /// there is none).
    console_lines_before_hand_off: Vec<String>,
    /// The hand-off lines on the serial console.
    console_hand_off_lines: usize,
    /// The restore progress lines on the serial console.
    progress_on_console: Vec<String>,
    /// The entries of [`RESTORE_PROGRESS_LINES`] with no line from the output connection
    /// (under `fcvm::agent`, saying when the guest logged it).
    progress_missing_from_agent: Vec<&'static str>,
    /// The console line, ahead of any hand-off line, that made fc-agent put the
    /// restore's lines on the console: an urgent line of its own, a line that is not its
    /// own which its writer carries (a panic, a failpoint), or the failure of the output
    /// connection's reconnect. When the console has held lines, only the line fc-agent
    /// wrote directly after the last of them counts, stamped by fcvm within
    /// [`CAUSE_WITH_THE_SPILL`] of it: fc-agent writes the held lines and their cause
    /// back to back. A failed reconnect is the exception: it counts anywhere after the
    /// last held line within that time, because the output task ends the hand-off and
    /// then logs the failure, and a line another task logs between the two is on the
    /// console between them. When the console has no held line, only a cause ahead of
    /// the first progress line counts: fc-agent holds a restore's progress lines until a
    /// cause comes, so progress on the console with no `held_ms=` and a cause after it
    /// was never held. A warning later in the VM's life explains nothing.
    fallback_cause: Option<String>,
    /// The first console line with `held_ms=` ahead of any hand-off line: a line the
    /// restore held for the host and then wrote to the console.
    held_on_console: Option<String>,
    /// The first such line held for [`HELD_FOR_THE_WINDOW_MS`] or longer.
    held_for_the_window: Option<String>,
}

impl RestoreLog {
    fn read(log: &str) -> Self {
        let is_progress = |line: &str| RESTORE_PROGRESS_LINES.iter().any(|p| line.contains(p));
        let is_urgent = |line: &str| {
            line.split_once(&format!("{AGENT_CONSOLE_LINE} "))
                .is_some_and(|(_, message)| URGENT_WORDS.iter().any(|w| message.starts_with(w)))
        };
        // What ends the hand-off without being an urgent line of fc-agent's: a line its
        // writer carries that is not its own, or its output connection failing.
        let is_failed_reconnect =
            |line: &str| line.contains("[fc-agent]") && line.contains(RECONNECT_FAILED);
        let is_other_cause = |line: &str| {
            (!line.contains("[fc-agent]")
                && FALLBACK_CAUSES.iter().any(|cause| line.contains(cause)))
                || is_failed_reconnect(line)
        };
        let held_ms =
            |line: &str| -> Option<f64> { line.rsplit_once(" held_ms=")?.1.trim().parse().ok() };
        // When fcvm logged the line: the first token of it that is a timestamp.
        let stamp = |line: &str| -> Option<jiff::Timestamp> {
            line.split_whitespace().find_map(|token| token.parse().ok())
        };
        let agent_console_lines: Vec<&str> = log
            .lines()
            .filter(|line| {
                is_console_line(line)
                    && line.contains("[fc-agent]")
                    && !line.contains("[fcvm-vitals]")
            })
            .collect();
        let console_lines_before_hand_off: Vec<String> = agent_console_lines
            .iter()
            .take_while(|line| !line.contains(RESTORE_HAND_OFF_LINE))
            .map(|line| line.to_string())
            .collect();
        // What fc-agent's console writer wrote ahead of any hand-off line, as far as the
        // log can tell: fc-agent's own lines and the lines that can be a cause. Kernel
        // messages and systemd's status lines share the console and are left out.
        let writer_lines: Vec<&str> = log
            .lines()
            .filter(|line| is_console_line(line) && !line.contains("[fcvm-vitals]"))
            .take_while(|line| !line.contains(RESTORE_HAND_OFF_LINE))
            .filter(|line| line.contains("[fc-agent]") || is_other_cause(line))
            .collect();
        let is_cause = |line: &str| is_urgent(line) || is_other_cause(line);
        let last_held = writer_lines
            .iter()
            .rposition(|line| held_ms(line).is_some());
        let fallback_cause = match last_held {
            // Nothing was held when the cause came, so no progress line is ahead of it.
            None => writer_lines
                .iter()
                .copied()
                .take_while(|line| !is_progress(line))
                .find(|line| is_cause(line)),
            Some(last) => {
                let with_the_spill = |line: &str| match (stamp(writer_lines[last]), stamp(line)) {
                    (Some(held), Some(cause)) => {
                        cause.duration_since(held).unsigned_abs() <= CAUSE_WITH_THE_SPILL
                    }
                    // A time the reader cannot read explains nothing.
                    _ => false,
                };
                // The line written directly after the held lines, and with them.
                writer_lines
                    .get(last + 1)
                    .copied()
                    .filter(|next| is_cause(next) && with_the_spill(next))
                    // Or a failed reconnect with them, other lines between or not.
                    .or_else(|| {
                        writer_lines[last + 1..]
                            .iter()
                            .copied()
                            .find(|line| is_failed_reconnect(line) && with_the_spill(line))
                    })
            }
        };
        Self {
            console_agent_lines: agent_console_lines.len(),
            fallback_cause: fallback_cause.map(str::to_string),
            held_on_console: console_lines_before_hand_off
                .iter()
                .find(|line| held_ms(line).is_some())
                .cloned(),
            held_for_the_window: console_lines_before_hand_off
                .iter()
                .find(|line| held_ms(line).is_some_and(|ms| ms >= HELD_FOR_THE_WINDOW_MS))
                .cloned(),
            console_lines_before_hand_off,
            console_hand_off_lines: agent_console_lines
                .iter()
                .filter(|line| line.contains(RESTORE_HAND_OFF_LINE))
                .count(),
            progress_on_console: agent_console_lines
                .iter()
                .filter(|line| is_progress(line))
                .map(|line| line.to_string())
                .collect(),
            progress_missing_from_agent: RESTORE_PROGRESS_LINES
                .into_iter()
                .filter(|marker| {
                    !log.lines().any(|line| {
                        line.contains("fcvm::agent:")
                            && line.contains(" logged=")
                            && line.contains(marker)
                    })
                })
                .collect(),
        }
    }

    /// What a restored VM's log must show about its console.
    ///
    /// Always: an fc-agent line crossed the serial console. None means the restored UART
    /// is dead.
    ///
    /// When the log shows why the restore put its lines on the console
    /// (`fallback_cause`): only that. fc-agent does so when it logs a warning or an
    /// error, when a line that is not its own passes through its writer, and when the
    /// output connection's reconnect fails, and those lines crossing the console are
    /// themselves the proof of the UART. 6 of 3,000 clones in a 128-way ramp logged
    /// `WARNING: chronyd pid N survived SIGKILL for 2s` during their restore, so a test
    /// that demanded the hand-off there would fail about once in 500 runs on a loaded
    /// runner, and would blame the UART.
    ///
    /// With no such line, the restore must have handed its lines to the host: no
    /// progress line on the console, one hand-off line, nothing of fc-agent's ahead of
    /// it, and every one of the progress lines in the log from the output connection.
    /// Held lines on the console with nothing to explain them (`held_ms=` and no cause
    /// written with them) fail: the hand-off never happened. fc-agent's window ran out,
    /// which one clone on a test host has no reason to do, or the output connection
    /// refused the lines.
    ///
    /// Lines held for the whole window fail whatever follows them. That is what a
    /// restore that never tells the console it was acknowledged looks like, and a
    /// warning the VM logs afterwards does not explain it.
    fn assert_console_after_restore(&self, log: &std::path::Path) {
        assert!(
            self.console_agent_lines > 0,
            "no fc-agent line crossed the serial console after the restore: the serial \
             console (UART) is broken after snapshot restore. fc-agent IS running (the VM \
             is healthy, vsock works), but its output to /dev/ttyS0 never reaches \
             Firecracker's stdout. {self:#?}\nlog at {}",
            log.display()
        );
        if let Some(held) = &self.held_for_the_window {
            panic!(
                "the restore held its progress lines for fc-agent's whole window \
                 ({RESTORE_LOG_WINDOW_MS} ms) and then wrote them to the console: the \
                 hand-off to the host never happened, whatever the VM logged afterwards. \
                 The UART works. First such line: {}\n{self:#?}\nlog at {}",
                held.trim(),
                log.display()
            );
        }
        if let Some(cause) = &self.fallback_cause {
            println!(
                "  the restore put its lines on the console, not the output connection, \
                 because of this line: {}",
                cause.trim()
            );
            return;
        }
        if let Some(held) = &self.held_on_console {
            panic!(
                "the restore held its progress lines and then wrote them to the console \
                 with `held_ms=`, and no warning, error, panic, failpoint or failed \
                 reconnect written with them explains it: the hand-off to \
                 the host never happened (fc-agent's window ran out, or the output \
                 connection refused the lines). The UART works. First held line: \
                 {}\n{self:#?}\nlog at {}",
                held.trim(),
                log.display()
            );
        }
        self.assert_progress_stayed_off_the_console(log);
    }

    /// A restore writes one fc-agent line to the serial console, the hand-off line, and
    /// its progress lines reach fcvm's log over the output connection. Each byte on the
    /// 8250 is an exit to the VMM, and the progress lines were about 2.7 KB of them per
    /// restore.
    ///
    /// RED WITHOUT THE RESTORE LOG WINDOW (fc-agent/src/console.rs): every progress line
    /// was on the console and none came over the output connection.
    fn assert_progress_stayed_off_the_console(&self, log: &std::path::Path) {
        assert!(
            self.progress_on_console.is_empty(),
            "a restore wrote its progress to the serial console, with no warning, error \
             or held line ahead of it that would explain it: {self:#?}\nlog at {}",
            log.display()
        );
        assert_eq!(
            self.console_hand_off_lines,
            1,
            "a restore's one console line is missing or repeated: {self:#?}\nlog at {}",
            log.display()
        );
        assert!(
            self.console_lines_before_hand_off.is_empty(),
            "the console has fc-agent lines ahead of the restore's one: {self:#?}\nlog at {}",
            log.display()
        );
        assert!(
            self.progress_missing_from_agent.is_empty(),
            "these progress lines of the restore did not reach fcvm's log over the output \
             connection: {:?}\n{self:#?}\nlog at {}",
            self.progress_missing_from_agent,
            log.display()
        );
    }
}

/// The reader and its verdict on a log of each kind, without a VM.
///
/// The VM tests above cannot show that `assert_progress_stayed_off_the_console` fails on
/// a restore that wrote its progress to the console, or that a restore which fell back
/// to the console passes without it. This does.
///
/// RED BEFORE THE FALLBACK WAS READ: the log that fell back on a warning failed the
/// verdict, as a VM test whose clone logged one during its restore did.
/// RED WHEN `held_ms=` ALONE COUNTED AS A FALLBACK: held lines with no cause passed, so
/// the VM tests passed with the hand-off gone.
/// RED WHEN A CAUSE ANYWHERE AFTER THE HELD LINES COUNTED: lines held for the whole
/// window passed on a warning the VM logged later, so one unrelated warning hid a restore
/// whose hand-off never happens.
/// RED WHEN FOUR MATCHING LINES COUNTED AS THE PROGRESS: four copies of one marker passed.
/// RED WHEN ANY CAUSE COUNTED WITH NOTHING HELD: unheld progress passed on a warning after
/// it, so a restore whose window never opens passed if the VM logged one warning.
/// RED WHEN A FAILED RECONNECT HAD TO COME DIRECTLY AFTER THE HELD LINES: one line of
/// another task's between the two failed a restore whose output connection did fail.
#[test]
fn the_restore_log_reader_tells_the_console_from_the_output_connection() {
    // fcvm's stamp on a line, `ms` after the first.
    let at = |ms: u32| {
        format!(
            "2026-01-01T00:00:{:02}.{:03}000Z  INFO",
            10 + ms / 1000,
            ms % 1000
        )
    };
    let progress = [
        "[fc-agent] handling restore (epoch=e)",
        "[fc-agent] restore phase=tcp-cleanup epoch=e begin",
        "[fc-agent] exec re-registered after restore",
        "[fc-agent] restore phases complete (epoch=e): exec + egress ready elapsed_ms=9.8",
    ];
    let hand_off = format!(
        "{} fcvm::console: [fc-agent] restore: 4 {RESTORE_HAND_OFF_LINE}\n\
         {} firecracker: [fcvm-vitals] MemAvailable: 1 kB thread [fc-agent]\n",
        at(0),
        at(0)
    );
    // fc-agent's lines on the console, stamped `ms` after the first.
    let on_console = |ms: u32, lines: &[&str], suffix: &str| -> String {
        lines
            .iter()
            .map(|line| format!("{} fcvm::console: {line}{suffix}\n", at(ms)))
            .collect()
    };
    let from_agent = |lines: &[&str]| -> String {
        lines
            .iter()
            .map(|line| {
                format!(
                    "{} fcvm::agent: {line} logged=2026-01-01T00:00:10.100000Z\n",
                    at(1)
                )
            })
            .collect()
    };
    let fails = |log: &RestoreLog| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            log.assert_console_after_restore(std::path::Path::new("canned"))
        }))
        .is_err()
    };
    let none: Option<String> = None;

    // Every line on the console and nothing that explains it, as before the restore log.
    let log = RestoreLog::read(&on_console(0, &progress, ""));
    assert_eq!(log.progress_on_console.len(), 4, "{log:#?}");
    assert_eq!(log.console_hand_off_lines, 0);
    assert_eq!(log.progress_missing_from_agent, RESTORE_PROGRESS_LINES);
    assert_eq!((&log.fallback_cause, &log.held_on_console), (&none, &none));
    assert!(fails(&log), "progress on the console passed: {log:#?}");

    // Queued for the host: one console line, the rest under fcvm::agent with logged=.
    let log = RestoreLog::read(&(hand_off.clone() + &from_agent(&progress)));
    assert!(log.progress_on_console.is_empty(), "{log:#?}");
    assert!(log.console_lines_before_hand_off.is_empty(), "{log:#?}");
    assert_eq!(
        (log.console_hand_off_lines, log.console_agent_lines),
        (1, 1)
    );
    assert!(log.progress_missing_from_agent.is_empty(), "{log:#?}");
    assert_eq!((&log.fallback_cause, &log.held_on_console), (&none, &none));
    assert!(!fails(&log), "a handed-over restore failed: {log:#?}");

    // The same whichever way the watcher announced the epoch: a first restore's line, or
    // the line of a restore of a snapshot of a restored VM.
    for announced in [
        "[fc-agent] detected restore-epoch: e",
        "[fc-agent] restore-epoch changed: d -> e",
    ] {
        let log = RestoreLog::read(
            &(hand_off.clone() + &from_agent(&[announced]) + &from_agent(&progress)),
        );
        assert!(!fails(&log), "{announced:?}: {log:#?}");
    }

    // The hand-off line alone: nothing proves the progress lines reached the log.
    let log = RestoreLog::read(&hand_off);
    assert!(fails(&log), "a log with no progress lines passed: {log:#?}");

    // Four lines from the output connection that are all one marker: three are missing.
    let log = RestoreLog::read(&(hand_off.clone() + &from_agent(&[progress[0]; 4])));
    assert_eq!(
        log.progress_missing_from_agent,
        RESTORE_PROGRESS_LINES[1..],
        "{log:#?}"
    );
    assert!(
        fails(&log),
        "four copies of one progress line passed for all four: {log:#?}"
    );
    // A marker on the console's target, or with no `logged=`, did not come that way.
    let log = RestoreLog::read(
        &(hand_off.clone()
            + &from_agent(&progress[..3])
            + &format!("{} fcvm::agent: {}\n", at(1), progress[3])),
    );
    assert_eq!(log.progress_missing_from_agent, RESTORE_PROGRESS_LINES[3..]);
    assert!(fails(&log), "{log:#?}");

    // An fc-agent line ahead of the hand-off line that is neither held nor urgent.
    let log =
        RestoreLog::read(&(on_console(0, &progress[..1], "") + &hand_off + &from_agent(&progress)));
    assert!(
        fails(&log),
        "a progress line ahead of the hand-off passed: {log:#?}"
    );

    // No fc-agent line on the console at all: the UART is dead, whatever came over vsock.
    let log = RestoreLog::read(&from_agent(&progress));
    assert_eq!(log.console_agent_lines, 0);
    assert!(fails(&log), "a dead console passed: {log:#?}");

    // Held lines on the console and no cause: the hand-off never happened. Fails,
    // whatever else the console has: systemd's status lines and the kernel's messages
    // are not causes.
    let held = on_console(0, &progress, " held_ms=412.5");
    let log = RestoreLog::read(&held);
    assert_eq!(log.progress_on_console.len(), 4, "{log:#?}");
    assert!(log.held_on_console.is_some() && log.fallback_cause.is_none());
    assert_eq!(log.held_for_the_window, None);
    assert!(fails(&log), "held lines with no cause passed: {log:#?}");
    let other_console = format!(
        "{} firecracker: [  OK  ] Started systemd-journald.service - Journal Service.\n\
         {} firecracker: [   12.345678] random: crng reseeded due to virtual machine fork\n",
        at(0),
        at(0)
    );
    let log = RestoreLog::read(&(held.clone() + &other_console));
    assert_eq!(log.fallback_cause, None, "{log:#?}");
    assert!(
        fails(&log),
        "held lines passed on a systemd or kernel line: {log:#?}"
    );

    // Fell back on a warning: two held lines, the warning with them, the rest as they
    // were logged.
    let warning = "[fc-agent] WARNING: chronyd pid 327 survived SIGKILL for 2s";
    let log = RestoreLog::read(
        &(on_console(0, &progress[..2], " held_ms=2427.9")
            + &on_console(17, &[warning], "")
            + &on_console(400, &progress[2..], "")),
    );
    assert_eq!(
        log.fallback_cause.as_deref().map(str::trim),
        Some(format!("{} fcvm::console: {warning}", at(17)).as_str())
    );
    assert!(
        !fails(&log),
        "a restore that logged a warning failed: {log:#?}"
    );
    // A kernel line between the held lines and the warning changes nothing.
    let log = RestoreLog::read(
        &(on_console(0, &progress[..2], " held_ms=2427.9")
            + &other_console
            + &on_console(17, &[warning], "")),
    );
    assert!(log.fallback_cause.is_some() && !fails(&log), "{log:#?}");
    // And on a warning with nothing held yet.
    let log = RestoreLog::read(&(on_console(0, &[warning], "") + &on_console(5, &progress, "")));
    assert!(log.fallback_cause.is_some() && log.held_on_console.is_none());
    assert!(!fails(&log), "{log:#?}");
    // Progress that was never held, then a warning: fc-agent's window never opened, and
    // the warning did not put those lines on the console.
    let log = RestoreLog::read(&(on_console(0, &progress, "") + &on_console(5, &[warning], "")));
    assert_eq!(
        (&log.fallback_cause, &log.held_on_console),
        (&none, &none),
        "{log:#?}"
    );
    assert!(
        fails(&log),
        "unheld progress passed on a warning after it: {log:#?}"
    );
    // A warning after the hand-off is no fallback: the restore's lines were handed over.
    let log = RestoreLog::read(
        &(hand_off.clone() + &from_agent(&progress) + &on_console(900, &[warning], "")),
    );
    assert_eq!(log.fallback_cause, None);
    assert!(!fails(&log), "{log:#?}");

    // Lines held for the whole window, then a warning: the window ran out, so the
    // hand-off never happened, and the warning explains nothing. Refused whether the
    // warning comes directly after them, stamped with them, or later.
    let window = on_console(0, &progress, " held_ms=10000.2");
    for (what, log) in [
        ("with them", window.clone() + &on_console(0, &[warning], "")),
        (
            "later",
            window.clone() + &on_console(45_000, &[warning], ""),
        ),
    ] {
        let log = RestoreLog::read(&log);
        assert!(log.held_for_the_window.is_some(), "{log:#?}");
        assert!(
            fails(&log),
            "lines held for the whole window passed on a warning {what}: {log:#?}"
        );
    }
    // Lines held for less (a refused hand-off, a shutdown) and then a warning that did
    // not come with them: not directly after them, or directly after and much later.
    let log = RestoreLog::read(
        &(on_console(0, &progress[..2], " held_ms=412.5")
            + &on_console(1, &progress[2..], "")
            + &on_console(2, &[warning], "")),
    );
    assert_eq!(log.fallback_cause, None, "{log:#?}");
    assert!(
        fails(&log),
        "a warning after later lines passed as the cause: {log:#?}"
    );
    let log = RestoreLog::read(
        &(on_console(0, &progress, " held_ms=412.5") + &on_console(45_000, &[warning], "")),
    );
    assert_eq!(log.fallback_cause, None, "{log:#?}");
    assert!(
        fails(&log),
        "a warning 45 s after the held lines passed as the cause: {log:#?}"
    );
    // A failed reconnect is the cause with a line between it and the held lines: the
    // output task ends the hand-off and logs the failure in two steps, and another
    // task's line can land between them. Not one that came much later.
    let reconnect_failed = "[fc-agent] output vsock reconnect failed, retrying";
    let log = RestoreLog::read(
        &(on_console(0, &progress[..2], " held_ms=412.5")
            + &on_console(1, &progress[2..3], "")
            + &on_console(2, &[reconnect_failed], "")
            + &on_console(3, &progress[3..], "")),
    );
    assert_eq!(
        log.fallback_cause.as_deref().map(str::trim),
        Some(format!("{} fcvm::console: {reconnect_failed}", at(2)).as_str())
    );
    assert!(
        !fails(&log),
        "a failed reconnect one line after the held lines failed: {log:#?}"
    );
    let log = RestoreLog::read(
        &(on_console(0, &progress[..2], " held_ms=412.5")
            + &on_console(1, &progress[2..], "")
            + &on_console(45_000, &[reconnect_failed], "")),
    );
    assert_eq!(log.fallback_cause, None, "{log:#?}");
    assert!(
        fails(&log),
        "a failed reconnect 45 s after the held lines passed as the cause: {log:#?}"
    );
    // Lines with no time the reader can read explain nothing either.
    let log = RestoreLog::read(&format!(
        "fcvm::console: {} held_ms=412.5\nfcvm::console: {warning}\n",
        progress[0]
    ));
    assert_eq!(log.fallback_cause, None, "{log:#?}");
    assert!(fails(&log), "{log:#?}");

    // Each urgent word is a cause, and so are a panic, a failpoint and a failed reconnect.
    for word in URGENT_WORDS {
        let line = format!("[fc-agent] {word} x");
        let log = RestoreLog::read(&(held.clone() + &on_console(3, &[&line], "")));
        assert!(
            log.fallback_cause.is_some(),
            "{word:?} is not read as urgent"
        );
        assert!(!fails(&log), "{log:#?}");
    }
    for cause in [
        format!(
            "{} firecracker: thread 'main' panicked at fc-agent/src/restore.rs:1:1:\n",
            at(3)
        ),
        format!(
            "{} firecracker: FAILPOINT restore.post_epoch_read reached action=sleep\n",
            at(3)
        ),
        on_console(
            3,
            &["[fc-agent] output vsock reconnect failed, retrying"],
            "",
        ),
    ] {
        let log = RestoreLog::read(&(held.clone() + &cause));
        assert!(
            log.fallback_cause.is_some(),
            "{cause:?} is not read as a cause"
        );
        assert!(!fails(&log), "{log:#?}");
    }
    // Every marker is a line `handle_clone_restore` logs, so every restore has it.
    let restore = include_str!("../fc-agent/src/restore.rs");
    let handler = &restore[restore
        .find("pub async fn handle_clone_restore(")
        .expect("handle_clone_restore is in restore.rs")..];
    let handler = &handler[..handler.find("\n}\n").expect("the function ends")];
    for marker in RESTORE_PROGRESS_LINES {
        assert!(
            handler.contains(marker),
            "{marker:?} is not a line of handle_clone_restore"
        );
    }
    // The words and the window are fc-agent's own.
    let agent = include_str!("../fc-agent/src/console.rs");
    assert!(
        agent.contains(&format!(
            "const URGENT_WORDS: [&str; 5] = {URGENT_WORDS:?};"
        )),
        "fc-agent's urgent words are no longer {URGENT_WORDS:?}"
    );
    assert!(
        agent.contains(&format!(
            "const RESTORE_LOG_WINDOW: Duration = Duration::from_secs({});",
            RESTORE_LOG_WINDOW_MS / 1000.0
        )),
        "fc-agent's restore log window is no longer {RESTORE_LOG_WINDOW_MS} ms"
    );
}

/// Whether a line of fcvm's log is a guest console line: fc-agent's lines are logged under
/// `fcvm::console` (#1104), every other console line under the VMM's own `firecracker` target.
/// fc-agent's lines that came over the output connection are under `fcvm::agent` and are not
/// console lines.
fn is_console_line(line: &str) -> bool {
    line.contains("fcvm::console:") || line.contains("firecracker:")
}
