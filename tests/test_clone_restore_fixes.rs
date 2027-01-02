//! Integration tests for clone restore fixes:
//! - Clock sync after snapshot restore (chronyd + MMDS time sync), to well under a second
//! - A cold-booted VM agrees with the host's clock once healthy
//! - A snapshot's source agrees with the host's clock once `snapshot create` returns
//! - A clone agrees with the host's clock after a restore that stalls in the guest
//! - exact restore cleanup re-establishes gateway and container connectivity
//! - --no-dirty-tracking passes track_dirty_pages=false

#![cfg(feature = "integration-slow")]
#![cfg_attr(not(feature = "privileged-tests"), allow(unused_imports))]

mod common;

use anyhow::{Context, Result};
use std::time::Duration;

/// After snapshot restore, the VM clock should be within a few seconds of host
/// time (not stuck at snapshot time). This verifies the host-time clock step
/// in fc-agent/src/restore.rs.
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_clock_synced_after_clone_restore() -> Result<()> {
    let fixture = common::SnapshotFixture::new("clocksync", "bridged").await?;

    // Wait 3 seconds so snapshot time drifts from real time
    println!("  Waiting 3s for clock drift...");
    tokio::time::sleep(Duration::from_secs(3)).await;

    // Clone
    let (_, clone_name, _, _) = common::unique_names("clocksync-c");
    let (_clone_child, clone_pid) = common::spawn_fcvm_with_logs(
        &[
            "snapshot",
            "run",
            "--pid",
            &fixture.serve_pid.to_string(),
            "--name",
            &clone_name,
        ],
        &clone_name,
    )
    .await?;
    common::poll_health_by_pid(clone_pid, 120).await?;
    println!("  ✓ Clone healthy (PID: {})", clone_pid);

    // Check clock inside clone VM — should be within 5s of host time
    let host_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();

    let vm_time = common::exec_in_vm(clone_pid, &["date", "+%s"]).await?;
    let vm_epoch: u64 = vm_time.trim().parse().context("parsing VM epoch")?;
    let drift = (host_epoch as i64 - vm_epoch as i64).unsigned_abs();

    println!(
        "  Host epoch: {}, VM epoch: {}, drift: {}s",
        host_epoch, vm_epoch, drift
    );
    assert!(
        drift < 5,
        "VM clock drifted {}s from host after restore — clock sync failed",
        drift
    );
    println!("  ✓ Clock synced (drift={}s)", drift);

    // Cleanup
    common::kill_process(clone_pid).await;
    fixture.cleanup().await;
    Ok(())
}

/// A restored clone's clock agrees with the host's to well under a second from
/// the moment it is healthy (issue 1194). Each sample brackets one guest read of
/// CLOCK_REALTIME between two host reads, so the exec's own latency cannot be
/// mistaken for an offset: the guest's value has to fall inside the bracket,
/// widened by `CLOCK_TOLERANCE` on both sides.
///
/// `CLOCK_TOLERANCE` covers what the step cannot compensate: the host stamps its clock
/// when the guest connects to the restore document's listener, and the guest
/// adds the time from its read of that document to its step, so only the
/// document's transfer over vsock is uncounted. That is milliseconds; 100 ms
/// leaves room for a busy host. The defect was the host sending whole seconds,
/// which left the guest behind by the second's fraction at the stamp, uniformly
/// between 0 and 1 s, so a run that restores at a fraction above 0.1 s fails
/// here. The deterministic pins are `the_clock_lands_on_the_hosts_instant_to_the_nanosecond`
/// (fc-agent) and the boot-plan listener tests.
#[tokio::test]
async fn test_clone_clock_matches_the_host_to_a_tenth_of_a_second() -> Result<()> {
    let fixture = common::SnapshotFixture::new("clockoffset", "rootless").await?;
    // The snapshot's clock falls behind while it waits, so the restore has to step it.
    tokio::time::sleep(Duration::from_secs(3)).await;

    let (_, clone_name, _, _) = common::unique_names("clockoffset-c");
    let (_clone_child, clone_pid) = common::spawn_fcvm_with_logs(
        &[
            "snapshot",
            "run",
            "--pid",
            &fixture.serve_pid.to_string(),
            "--name",
            &clone_name,
        ],
        &clone_name,
    )
    .await?;
    let measured: Result<f64> = async {
        common::poll_health_by_pid(clone_pid, 120).await?;
        worst_clock_offset(clone_pid).await
    }
    .await;
    common::kill_process(clone_pid).await;
    fixture.cleanup().await;

    let worst = measured?;
    assert!(
        worst <= CLOCK_TOLERANCE.as_secs_f64(),
        "the restored clone's clock was {:.1} ms off the host's (tolerance {} ms)",
        worst * 1000.0,
        CLOCK_TOLERANCE.as_millis()
    );
    Ok(())
}

/// A restored clone whose guest stalls after reading the restore document still
/// agrees with the host's clock once healthy (issue 1375). The restore used to step
/// to the host time in that document plus the time since the restore sequence
/// started, so a stall between the two left the clone behind by the stall: about
/// 130 ms on staging after a 26 s cold restore, and here the guest failpoint holds
/// fc-agent for `STALL` at that spot. The step now reads the host's clock right
/// before it.
///
/// The golden cold-boots with the failpoint armed (`FCVM_NO_SNAPSHOT=1`, so no
/// pre-start snapshot keyed by the failpoint is restored or left in the cache), its
/// snapshot carries the armed fc-agent, and only the clone's restore hits the point.
#[tokio::test]
async fn test_clone_clock_matches_the_host_after_a_stalled_restore() -> Result<()> {
    const STALL: Duration = Duration::from_secs(3);
    let (golden_name, clone_name, snapshot_name, _) = common::unique_names("stallclock");
    let stall = format!("restore.post_epoch_read:sleep:{}", STALL.as_millis());

    let (mut golden_child, golden_pid, _golden_log) = common::spawn_fcvm_with_env_and_log_path(
        &[
            "podman",
            "run",
            "--name",
            &golden_name,
            "--network",
            "rootless",
            common::TEST_IMAGE,
        ],
        &[
            ("FCVM_GUEST_FAILPOINT", stall.as_str()),
            ("FCVM_NO_SNAPSHOT", "1"),
        ],
    )
    .await
    .context("spawning the golden VM with the restore stall armed")?;
    let created: Result<()> = async {
        common::poll_health_by_pid(golden_pid, 180).await?;
        let output = tokio::process::Command::new(common::find_fcvm_binary()?)
            .args([
                "snapshot",
                "create",
                "--pid",
                &golden_pid.to_string(),
                "--tag",
                &snapshot_name,
            ])
            .kill_on_drop(true)
            .output()
            .await?;
        anyhow::ensure!(
            output.status.success(),
            "snapshot create failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }
    .await;
    common::kill_process(golden_pid).await;
    let _ = golden_child.wait().await;
    if let Err(error) = created {
        let _ = common::delete_snapshot(&snapshot_name).await;
        return Err(error);
    }

    let spawned = common::spawn_fcvm_with_env_and_log_path(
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
    .context("spawning the restored clone");
    let (mut clone_child, clone_pid, clone_log) = match spawned {
        Ok(spawned) => spawned,
        Err(error) => {
            let _ = common::delete_snapshot(&snapshot_name).await;
            return Err(error);
        }
    };
    let measured: Result<f64> = async {
        common::poll_health_by_pid(clone_pid, 120).await?;
        worst_clock_offset(clone_pid).await
    }
    .await;
    common::kill_process(clone_pid).await;
    let _ = clone_child.wait().await;
    let deleted = common::delete_snapshot(&snapshot_name).await;

    let worst = measured?;
    deleted?;
    let log = std::fs::read_to_string(&clone_log).unwrap_or_default();
    assert!(
        log.contains("FAILPOINT restore.post_epoch_read reached"),
        "the clone's restore never hit the stall, so nothing was tested ({})",
        clone_log.display()
    );
    assert!(
        worst <= CLOCK_TOLERANCE.as_secs_f64(),
        "after a restore stalled {} ms past its read of the restore document, the clone's \
         clock was {:.1} ms off the host's (tolerance {} ms)",
        STALL.as_millis(),
        worst * 1000.0,
        CLOCK_TOLERANCE.as_millis()
    );
    Ok(())
}

/// How far a guest's clock may sit outside the host bracket of a sample
/// (`worst_clock_offset`).
const CLOCK_TOLERANCE: Duration = Duration::from_millis(100);

/// How far a guest's CLOCK_REALTIME is ahead of the host's, in seconds, as far as one sample
/// can tell. The guest read its clock at some moment between the host's two reads, so the
/// offset is anywhere from `low` to `high`, and a slow exec makes that range wide.
#[derive(Clone, Copy)]
struct Offset {
    low: f64,
    high: f64,
}

impl Offset {
    fn of(before: f64, guest: f64, after: f64) -> Self {
        Self {
            low: guest - after,
            high: guest - before,
        }
    }

    /// The offset nearest to zero that the sample allows.
    fn nearest(self) -> f64 {
        if self.low > 0.0 {
            self.low
        } else if self.high < 0.0 {
            self.high
        } else {
            0.0
        }
    }

    fn width(self) -> f64 {
        self.high - self.low
    }
}

/// Whether a held clock can have stayed put: `later` allows an offset within
/// `CLOCK_TOLERANCE` of one that `first` allows, and `after_snapshot` allows one that is no
/// more than that ahead of `later` (a snapshot's pause may leave it further behind).
fn stayed_held(first: Offset, later: Offset, after_snapshot: Offset) -> bool {
    let tolerance = CLOCK_TOLERANCE.as_secs_f64();
    // What `later` can have been, given `first`. The last comparison is with that.
    let low = later.low.max(first.low - tolerance);
    let high = later.high.min(first.high + tolerance);
    low <= high && after_snapshot.low - high <= tolerance
}

#[test]
fn a_held_clock_is_judged_by_every_offset_a_sample_allows() {
    // A clock `behind` seconds behind, read `read` seconds into an exec of `exec` seconds.
    let sample = |behind: f64, exec: f64, read: f64| {
        let before = 1000.0;
        Offset::of(before, before + read - behind, before + exec)
    };
    let quick = sample(10.0, 0.010, 0.005);
    // One exec of 300 ms, its clock read at either end of it.
    for slow in [sample(10.0, 0.300, 0.290), sample(10.0, 0.300, 0.010)] {
        assert!(stayed_held(slow, quick, quick));
        assert!(stayed_held(quick, slow, quick));
        assert!(stayed_held(quick, quick, slow));
    }
    // Further behind after a snapshot is allowed, ahead is not.
    assert!(stayed_held(quick, quick, sample(11.0, 0.010, 0.005)));
    assert!(!stayed_held(quick, quick, sample(9.0, 0.010, 0.005)));
    // The middle sample is wide enough for both steps on their own, but no one offset in it
    // is within the tolerance of the first and of the last.
    let wide = sample(10.0, 0.300, 0.290);
    assert!(!stayed_held(quick, wide, sample(9.65, 0.010, 0.005)));
    // A clock that was set, and one that moved by less than a second.
    for behind in [0.0, 9.5, 10.5] {
        assert!(!stayed_held(quick, sample(behind, 0.010, 0.005), quick));
        assert!(!stayed_held(
            sample(10.0, 0.300, 0.150),
            sample(behind, 0.010, 0.005),
            quick
        ));
    }
}

/// Sample the guest's CLOCK_REALTIME 20 times, 100 ms apart, each read bracketed
/// between two host reads, and return the largest distance in seconds by which the
/// guest's value fell outside its bracket (zero inside it). The bracket keeps the
/// exec's own latency from being mistaken for an offset.
async fn worst_clock_offset(pid: u32) -> Result<f64> {
    const SAMPLES: usize = 20;
    let mut samples = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        samples.push(clock_offset(pid).await?);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    for (index, offset) in samples.iter().enumerate() {
        println!(
            "  sample {index:2}: guest outside the host bracket by {:+8.1} ms (bracket {:.1} ms)",
            offset.nearest() * 1000.0,
            offset.width() * 1000.0
        );
    }
    Ok(samples
        .iter()
        .map(|offset| offset.nearest().abs())
        .fold(0.0, f64::max))
}

/// One read of the guest's CLOCK_REALTIME between two of the host's.
async fn clock_offset(pid: u32) -> Result<Offset> {
    let before = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
    let guest = common::exec_in_vm(pid, &["date", "+%s.%N"]).await?;
    let after = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
    let guest: f64 = guest.trim().parse().context("parsing the guest's clock")?;
    Ok(Offset::of(before.as_secs_f64(), guest, after.as_secs_f64()))
}

/// A cold-booted Firecracker VM agrees with the host's clock from the moment it is
/// healthy (issue 1354). The guest used to step its clock to the host time stamped
/// into MMDS while the boot plan was built, before the VM booted, so it came up
/// 0.86 to 1.14 s behind the host and stayed there until chronyd corrected it, about
/// 12 s later. The guest now reads the host's clock over vsock, stamped when it
/// connects. Sampling starts right after healthy, while chronyd has not yet
/// corrected anything.
#[tokio::test]
async fn test_cold_boot_clock_matches_the_host() -> Result<()> {
    let (vm_name, _, _, _) = common::unique_names("bootclock");
    let (_child, pid) = common::spawn_fcvm_with_logs(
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
        &vm_name,
    )
    .await?;
    let measured: Result<f64> = async {
        common::poll_health_by_pid(pid, 180).await?;
        worst_clock_offset(pid).await
    }
    .await;
    common::kill_process(pid).await;

    let worst = measured?;
    assert!(
        worst <= CLOCK_TOLERANCE.as_secs_f64(),
        "the cold-booted VM's clock was {:.1} ms off the host's after healthy \
         (tolerance {} ms)",
        worst * 1000.0,
        CLOCK_TOLERANCE.as_millis()
    );
    Ok(())
}

/// The source of a snapshot agrees with the host's clock as soon as `snapshot
/// create` returns. On the arm64 `nested` (NV2) profile the Firecracker fork freezes
/// the guest's counters while the snapshot pauses the VM, so a source resumed without
/// a step is behind by the pause until chronyd corrects it: without the step the first
/// sample was 1561 ms behind after a 1.6 s pause. The host failpoint lengthens the
/// pause by 300 ms, so the lag is over the tolerance however fast the save is.
///
/// The baseline cold-boots (`--no-snapshot`). The sampling starts right after the
/// create returns.
#[tokio::test]
async fn test_source_clock_matches_the_host_after_snapshot_create() -> Result<()> {
    let (baseline_name, _, snapshot_name, _) = common::unique_names("srcclock");
    let (_child, baseline_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline_name,
            "--network",
            "rootless",
            "--kernel-profile",
            "nested",
            "--no-snapshot",
            common::TEST_IMAGE,
        ],
        &baseline_name,
    )
    .await?;
    let measured: Result<f64> = async {
        common::poll_health_by_pid(baseline_pid, 180).await?;
        let output = tokio::process::Command::new(common::find_fcvm_binary()?)
            .args([
                "snapshot",
                "create",
                "--pid",
                &baseline_pid.to_string(),
                "--tag",
                &snapshot_name,
            ])
            .env("FCVM_FAILPOINT", "snapshot.post_save_pre_resume:sleep:300")
            .kill_on_drop(true)
            .output()
            .await?;
        anyhow::ensure!(
            output.status.success(),
            "snapshot create failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        worst_clock_offset(baseline_pid).await
    }
    .await;
    common::kill_process(baseline_pid).await;
    // Nothing restores this snapshot; a create that never ran leaves nothing to delete.
    let deleted = common::delete_snapshot(&snapshot_name).await;

    let worst = measured?;
    deleted?;
    assert!(
        worst <= CLOCK_TOLERANCE.as_secs_f64(),
        "the snapshot's source was {:.1} ms off the host's clock after `snapshot create` \
         returned (tolerance {} ms)",
        worst * 1000.0,
        CLOCK_TOLERANCE.as_millis()
    );
    Ok(())
}

/// A restored clone keeps the snapshot's chronyd and none of the correction it was making.
///
/// The restore steps the clock behind chronyd's back, and chronyd misses a forward step under
/// 10 s, so a daemon that is told nothing goes on correcting the stepped clock: a clone of a
/// source whose chronyd was still correcting a snapshot pause came up 0.42 to 2.19 s off the
/// host. The source here is given `LEFTOVER` seconds to correct right before its snapshot,
/// which chronyd slews at its 83333 ppm limit for over 20 s, so the snapshot always holds a
/// daemon in the middle of it.
///
/// Killing the daemon and starting another also ends the correction, and writes 3 MiB of
/// every clone's memory, so the test wants the snapshot's process.
#[tokio::test]
async fn test_clone_keeps_chronyd_and_none_of_its_correction() -> Result<()> {
    const LEFTOVER: &str = "2";
    let (golden_name, clone_name, snapshot_name, _) = common::unique_names("chronydkept");
    // Every chronyd PID in the guest, from /proc/<pid>/comm. Not pidof: exec's
    // PATH is minimal and the probe must not depend on a tool being on it. The
    // helper already runs its words as one `sh -c` script.
    let chronyd_pid = |pid: u32| async move {
        let out =
            common::exec_in_vm(pid, &["/usr/bin/grep -lx chronyd /proc/[0-9]*/comm; true"]).await?;
        let pids: Vec<&str> = out
            .split_whitespace()
            .filter_map(|path| path.strip_prefix("/proc/")?.strip_suffix("/comm"))
            .collect();
        Ok::<_, anyhow::Error>(pids.join(" "))
    };

    let (_golden_child, golden_pid, golden_log) = common::spawn_fcvm_with_log_path(
        &[
            "podman",
            "run",
            "--name",
            &golden_name,
            "--network",
            "rootless",
            common::TEST_IMAGE,
        ],
        &golden_name,
    )
    .await?;
    let created: Result<String> = async {
        common::poll_health_by_pid(golden_pid, 180).await?;
        // A daemon fc-agent is still starting is not one a restore can keep. The golden may
        // itself be restored from a cached pre-start snapshot.
        log_line_with(
            &golden_log,
            &[
                "chronyd started with",
                "chronyd kept across",
                "chronyd restarted after",
            ],
        )
        .await?;
        let daemon = chronyd_pid(golden_pid).await?;
        common::exec_in_vm(golden_pid, &["/usr/bin/chronyc", "doffset", LEFTOVER]).await?;
        common::create_snapshot_by_pid(golden_pid, &snapshot_name).await?;
        Ok(daemon)
    }
    .await;
    common::kill_process(golden_pid).await;

    let cloned: Result<(String, f64, String)> = async {
        created.as_ref().map_err(|e| anyhow::anyhow!("{e:#}"))?;
        let (_clone_child, clone_pid, clone_log) = common::spawn_fcvm_with_log_path(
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
        let measured = async {
            common::poll_health_by_pid(clone_pid, 120).await?;
            let line = log_line_with(
                &clone_log,
                &[
                    "chronyd kept across",
                    "chronyd restarted after",
                    "chronyd is not usable",
                ],
            )
            .await?;
            let worst = worst_clock_offset(clone_pid).await?;
            Ok((chronyd_pid(clone_pid).await?, worst, line))
        }
        .await;
        common::kill_process(clone_pid).await;
        measured
    }
    .await;
    let _ = common::delete_snapshot(&snapshot_name).await;

    let snapshot_daemon = created?;
    let (clone_daemon, worst, line) = cloned?;
    println!("  snapshot's chronyd: {snapshot_daemon:?}, clone's: {clone_daemon:?}; {line}");
    assert!(
        worst <= CLOCK_TOLERANCE.as_secs_f64(),
        "the clone's clock was {:.1} ms off the host's (tolerance {} ms): it went on with the \
         correction in its snapshot",
        worst * 1000.0,
        CLOCK_TOLERANCE.as_millis()
    );
    assert!(
        !snapshot_daemon.is_empty() && !snapshot_daemon.contains(' '),
        "the source should run exactly one chronyd, got {snapshot_daemon:?}"
    );
    assert_eq!(
        clone_daemon, snapshot_daemon,
        "the clone does not run the snapshot's chronyd, and that one alone"
    );
    Ok(())
}

/// A clone run with `--hold-wall-clock` is behind the host by the age of its snapshot, and
/// stays so: nothing steps or slews its clock at the restore, in the time a chronyd takes to
/// step it, or when a snapshot of the clone is taken. A clone of that snapshot without the
/// option has the host's time and a chronyd.
///
/// RED BEFORE THE FIX: with an fc-agent that ignores what the restore sends, the clone's clock
/// is the host's.
#[tokio::test]
async fn test_clone_holds_its_wall_clock() -> Result<()> {
    const AGE: Duration = Duration::from_secs(5);
    let (golden_name, held_name, snapshot_name, _) = common::unique_names("heldclock");
    let (again_name, _, second_snapshot, _) = common::unique_names("heldclock-2");
    let chronyds = |pid: u32| async move {
        common::exec_in_vm(pid, &["/usr/bin/grep -lx chronyd /proc/[0-9]*/comm; true"]).await
    };
    let (_golden_child, golden_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &golden_name,
            "--network",
            "rootless",
            common::TEST_IMAGE,
        ],
        &golden_name,
    )
    .await?;
    let created: Result<()> = async {
        common::poll_health_by_pid(golden_pid, 180).await?;
        common::create_snapshot_by_pid(golden_pid, &snapshot_name).await
    }
    .await;
    common::kill_process(golden_pid).await;
    // The age of the snapshot is what the test measures.
    tokio::time::sleep(AGE).await;

    let held: Result<()> = async {
        created?;
        let (_child, pid) = common::spawn_fcvm_with_logs(
            &[
                "snapshot",
                "run",
                "--snapshot",
                &snapshot_name,
                "--name",
                &held_name,
                "--hold-wall-clock",
            ],
            &held_name,
        )
        .await?;
        let measured = async {
            common::poll_health_by_pid(pid, 120).await?;
            let first = clock_offset(pid).await?;
            // A chronyd that measures steps an offset like this one within about 12 s.
            tokio::time::sleep(Duration::from_secs(20)).await;
            let later = clock_offset(pid).await?;
            common::create_snapshot_by_pid(pid, &second_snapshot).await?;
            let after_snapshot = clock_offset(pid).await?;
            let held = stayed_held(first, later, after_snapshot);
            let [first, later, after_snapshot] =
                [first, later, after_snapshot].map(Offset::nearest);
            println!("  behind the host by {first:+.3}, {later:+.3}, {after_snapshot:+.3} s");
            anyhow::ensure!(
                -first >= AGE.as_secs_f64(),
                "the clone's clock is {first:+.3} s off the host's, and its snapshot is over \
                 {AGE:?} old"
            );
            anyhow::ensure!(
                held,
                "the held clock moved: {first:+.3} s at first, {later:+.3} s after 20 s, \
                 {after_snapshot:+.3} s after a snapshot"
            );
            let chronyds = chronyds(pid).await?;
            anyhow::ensure!(chronyds.trim().is_empty(), "chronyd runs: {chronyds}");
            Ok(())
        }
        .await;
        common::kill_process(pid).await;
        measured
    }
    .await;

    let again: Result<()> = async {
        held?;
        let (_child, pid) = common::spawn_fcvm_with_logs(
            &[
                "snapshot",
                "run",
                "--snapshot",
                &second_snapshot,
                "--name",
                &again_name,
            ],
            &again_name,
        )
        .await?;
        let measured = async {
            common::poll_health_by_pid(pid, 120).await?;
            let worst = worst_clock_offset(pid).await?;
            anyhow::ensure!(
                worst <= CLOCK_TOLERANCE.as_secs_f64(),
                "a clone that holds nothing is {worst:.3} s off the host's clock"
            );
            let chronyds = chronyds(pid).await?;
            anyhow::ensure!(!chronyds.trim().is_empty(), "no chronyd runs");
            Ok(())
        }
        .await;
        common::kill_process(pid).await;
        measured
    }
    .await;
    let _ = common::delete_snapshot(&second_snapshot).await;
    let _ = common::delete_snapshot(&snapshot_name).await;
    again
}

/// Wait for a line of the VM's log at `path` that holds one of `needles`, and return it.
async fn log_line_with(path: &std::path::Path, needles: &[&str]) -> Result<String> {
    // fc-agent gives up on a new daemon's sources after 30 s (CHRONYD_READY_TIMEOUT).
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    loop {
        let log =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        if let Some(line) = log
            .lines()
            .rev()
            .find(|line| needles.iter().any(|needle| line.contains(needle)))
        {
            return Ok(line.to_string());
        }
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "none of {needles:?} in {} within 120 s",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// After snapshot restore, cookie-bound stale-socket cleanup must leave the
/// clone with a usable gateway and loopback service. Every non-loopback socket,
/// including a gateway peer, belongs to the snapshot generation and is removed;
/// this verifies the post-cleanup network is re-established successfully.
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_restore_network_cleanup_reestablishes_gateway() -> Result<()> {
    let fixture = common::SnapshotFixture::new("ssfilter", "bridged").await?;

    let (_, clone_name, _, _) = common::unique_names("ssfilter-c");
    let (_clone_child, clone_pid) = common::spawn_fcvm_with_logs(
        &[
            "snapshot",
            "run",
            "--pid",
            &fixture.serve_pid.to_string(),
            "--name",
            &clone_name,
        ],
        &clone_name,
    )
    .await?;
    common::poll_health_by_pid(clone_pid, 120).await?;
    println!("  ✓ Clone healthy (PID: {})", clone_pid);

    // Verify gateway route exists after restore
    let route_out = common::exec_in_vm(clone_pid, &["ip", "route", "show"]).await?;
    println!("  Routes: {}", route_out.trim());
    assert!(
        route_out.contains("10.0.2.1") || route_out.contains("default"),
        "gateway route should exist after restore"
    );

    // Verify container networking works — nginx must respond on localhost
    let container_out = common::exec_in_container(
        clone_pid,
        &common::direct_wget(&["-q", "-O", "-", "--timeout=5", "http://127.0.0.1:80/"]),
    )
    .await
    .context("nginx should be reachable after exact restore cleanup")?;
    assert!(
        container_out.contains("nginx") || container_out.contains("Welcome"),
        "nginx should respond after restore"
    );
    println!("  ✓ Container nginx responding after restore");

    // Cleanup
    common::kill_process(clone_pid).await;
    fixture.cleanup().await;
    Ok(())
}

/// --no-dirty-tracking should disable KVM dirty page tracking. Verify by
/// checking that the Firecracker log shows track_dirty_pages=false.
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_no_dirty_tracking_clone() -> Result<()> {
    let fixture = common::SnapshotFixture::new("nodirty", "bridged").await?;

    // Clone WITH --no-dirty-tracking
    let (_, clone_name, _, _) = common::unique_names("nodirty-c");
    println!("  Spawning clone with --no-dirty-tracking...");
    let (_clone_child, clone_pid, log_path) = common::spawn_fcvm_with_log_path(
        &[
            "snapshot",
            "run",
            "--pid",
            &fixture.serve_pid.to_string(),
            "--name",
            &clone_name,
            "--no-dirty-tracking",
        ],
        &clone_name,
    )
    .await?;
    common::poll_health_by_pid(clone_pid, 120).await?;
    println!(
        "  ✓ Clone healthy with --no-dirty-tracking (PID: {})",
        clone_pid
    );

    // Verify the clone actually works (exec something)
    let out = common::exec_in_container(clone_pid, &["echo", "no-dirty-works"]).await?;
    assert!(
        out.contains("no-dirty-works"),
        "exec should work on no-dirty-tracking clone"
    );
    println!("  ✓ Container exec works");

    // Verify track_dirty_pages=false in the fcvm debug log.
    // The snapshot load info line includes: track_dirty_pages=false
    let log_content = tokio::fs::read_to_string(&log_path)
        .await
        .unwrap_or_default();
    assert!(
        log_content.contains("track_dirty_pages=false"),
        "log should show track_dirty_pages=false in snapshot load line. Relevant lines: {}",
        log_content
            .lines()
            .filter(|l| l.contains("snapshot load"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    println!("  ✓ track_dirty_pages=false confirmed in log");

    // Cleanup
    common::kill_process(clone_pid).await;
    fixture.cleanup().await;
    Ok(())
}

/// #806: the restore's gate repair runs in a real guest. A clone whose inherited snapshot
/// gate is not the one the snapshot closed (here a rule inserted ahead of the gate's own
/// in `FCVM_SNAPSHOT_IN` while the restore is held at `restore.pre_gate_verify`) must not
/// trust it: the restore reinstalls the gate (`tcp_verified=false` in its ACK telemetry),
/// still publishes, and leaves no gate chain behind.
///
/// The golden cold-boots with the hold armed and without a pre-start snapshot, so only the
/// clone's restore reaches it.
#[tokio::test]
async fn test_restore_reinstalls_a_tampered_snapshot_gate() -> Result<()> {
    let (golden_name, clone_name, snapshot_name, _) = common::unique_names("tampergate");
    let (mut golden_child, golden_pid, _golden_log) = common::spawn_fcvm_with_env_and_log_path(
        &[
            "podman",
            "run",
            "--name",
            &golden_name,
            "--network",
            "rootless",
            common::TEST_IMAGE,
        ],
        &[
            (
                "FCVM_GUEST_FAILPOINT",
                "restore.pre_gate_verify:sleep:15000",
            ),
            ("FCVM_NO_SNAPSHOT", "1"),
        ],
    )
    .await
    .context("spawning the golden VM with the gate hold armed")?;
    let created: Result<()> = async {
        common::poll_health_by_pid(golden_pid, 180).await?;
        common::create_snapshot_by_pid(golden_pid, &snapshot_name).await
    }
    .await;
    common::kill_process(golden_pid).await;
    let _ = golden_child.wait().await;
    if let Err(error) = created {
        let _ = common::delete_snapshot(&snapshot_name).await;
        return Err(error);
    }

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
    .context("spawning the restored clone")?;
    let checked: Result<()> = async {
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        while !std::fs::read_to_string(&clone_log)
            .unwrap_or_default()
            .contains("FAILPOINT restore.pre_gate_verify reached")
        {
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "the clone's restore never reached the gate hold ({})",
                clone_log.display()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // The exec server comes back early in the restore; retry until it answers.
        let tamper = "/usr/sbin/iptables -w -I FCVM_SNAPSHOT_IN 1 -p tcp -j RETURN";
        let deadline = std::time::Instant::now() + Duration::from_secs(12);
        loop {
            if common::exec_in_vm(clone_pid, &[tamper]).await.is_ok() {
                break;
            }
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "could not reach the restoring clone to change its gate"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let log = std::fs::read_to_string(&clone_log).unwrap_or_default();
        anyhow::ensure!(
            !log.contains("FAILPOINT restore.pre_gate_verify released"),
            "the gate was read before the test changed it, so nothing was tested"
        );
        common::poll_health_by_pid(clone_pid, 120).await?;
        let log = std::fs::read_to_string(&clone_log).unwrap_or_default();
        // The restore's ACK record, one JSON object on its own line.
        let record: serde_json::Value = log
            .lines()
            .filter_map(|line| line.find('{').map(|at| &line[at..]))
            .filter_map(|json| serde_json::from_str::<serde_json::Value>(json).ok())
            .find(|record| record.get("ack_ms").is_some())
            .with_context(|| format!("no restore ACK record in {}", clone_log.display()))?;
        anyhow::ensure!(
            record["guest_phases"]["tcp_verified"] == serde_json::Value::Bool(false),
            "the restore trusted a gate that was not the snapshot's: {record} ({})",
            clone_log.display()
        );
        let rules = common::exec_in_vm(clone_pid, &["/usr/sbin/iptables -w -S"]).await?;
        anyhow::ensure!(
            !rules.contains("FCVM_SNAPSHOT"),
            "the published clone kept a gate chain:\n{rules}"
        );
        Ok(())
    }
    .await;
    common::kill_process(clone_pid).await;
    let _ = clone_child.wait().await;
    let deleted = common::delete_snapshot(&snapshot_name).await;
    checked?;
    deleted
}
