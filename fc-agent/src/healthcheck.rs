//! The image's HEALTHCHECK, run by the agent with `crun exec` and pushed to the host.
//!
//! podman runs no check and no timer for the container ([`crate::container::PODMAN_NO_HEALTH_TIMER`]):
//! each check would start a podman process, and so would each time the host asked for the
//! result, and a restored clone pays for both in memory it has to write.
//!
//! One task runs the checks, so a check never overlaps the one before. The semantics are
//! podman's: a success is healthy; `retries` failures in a row after the start period are
//! unhealthy; until either, the container is starting.
//!
//! # Snapshot boundaries
//!
//! A check that was in flight when the VM was snapshotted says nothing: its timeout ran
//! through the pause and its connections were cut. The task notes
//! [`crate::payload_freeze::generation`] before a check and drops the result when a
//! boundary happened or is under way. A restored clone is told the state at once
//! ([`resend_after_restore`]) and checks again one interval later.

use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::time::Instant;

/// How much longer than the check's timeout the `crun exec` client is given to end after
/// the check's process was killed.
const KILL_GRACE: Duration = Duration::from_secs(10);

/// How often a task waiting for a snapshot boundary to end looks again. The boundary is
/// ended by another process (`fc-agent --resume-snapshot-network`).
const BOUNDARY_LOOK: Duration = Duration::from_millis(100);

/// An image's HEALTHCHECK, with podman's defaults for what the image leaves out.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HealthCheck {
    /// The command as the container runs it.
    pub args: Vec<String>,
    pub interval: Duration,
    pub timeout: Duration,
    pub start_period: Duration,
    /// The interval during the start period, until the first success. Zero: `interval`.
    pub start_interval: Duration,
    pub retries: u32,
}

impl HealthCheck {
    /// From the image inspect's `HealthCheck`; None when the image defines no check
    /// (`HEALTHCHECK NONE` is a test of `["NONE"]`). Durations are in nanoseconds.
    pub fn from_image(health: &serde_json::Value) -> Option<Self> {
        let test: Vec<&str> = health
            .get("Test")?
            .as_array()?
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect();
        let (kind, rest) = test.split_first()?;
        let owned = |args: &[&str]| args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        let args = match *kind {
            "" | "NONE" => return None,
            "CMD" => owned(rest),
            "CMD-SHELL" => vec!["/bin/sh".to_string(), "-c".to_string(), rest.join(" ")],
            _ => owned(&test),
        };
        if args.first().is_none_or(String::is_empty) {
            return None;
        }
        let number = |name: &str| {
            health
                .get(name)
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0)
        };
        let duration = |name: &str, default: Duration| match number(name) {
            0 => default,
            nanos => Duration::from_nanos(nanos),
        };
        Some(Self {
            args,
            interval: duration("Interval", Duration::from_secs(30)),
            timeout: duration("Timeout", Duration::from_secs(30)),
            start_period: duration("StartPeriod", Duration::ZERO),
            start_interval: duration("StartInterval", Duration::ZERO),
            retries: match number("Retries") {
                0 => 3,
                retries => u32::try_from(retries).unwrap_or(u32::MAX),
            },
        })
    }

    /// How long after a check the next one runs, `since_start` into the container's life.
    fn wait_after(&self, health: Health, since_start: Duration) -> Duration {
        if health == Health::Starting
            && since_start < self.start_period
            && !self.start_interval.is_zero()
        {
            self.start_interval
        } else {
            self.interval
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    Starting,
    Healthy,
    Unhealthy,
}

impl Health {
    /// The status message that tells the host.
    pub fn message(self) -> &'static str {
        match self {
            Self::Starting => exec_proto::HEALTH_STARTING,
            Self::Healthy => exec_proto::HEALTH_HEALTHY,
            Self::Unhealthy => exec_proto::HEALTH_UNHEALTHY,
        }
    }
}

/// The container's health as the checks so far say it.
#[derive(Debug)]
struct Tracker {
    health: Health,
    failures: u32,
}

impl Tracker {
    fn new() -> Self {
        Self {
            health: Health::Starting,
            failures: 0,
        }
    }

    /// Take one check's result; whether the health changed.
    fn record(&mut self, success: bool, in_start_period: bool, retries: u32) -> bool {
        let before = self.health;
        if success {
            self.failures = 0;
            self.health = Health::Healthy;
        } else if !in_start_period {
            self.failures = self.failures.saturating_add(1);
            if self.failures >= retries {
                self.health = Health::Unhealthy;
            }
        }
        self.health != before
    }
}

/// The health the task last found, for a push: [`NO_CHECK`] until a check task runs.
static CURRENT: AtomicU8 = AtomicU8::new(NO_CHECK);
const NO_CHECK: u8 = 0;

fn set_current(health: Health) {
    CURRENT.store(health as u8 + 1, Ordering::Release);
}

fn current() -> Option<Health> {
    [Health::Starting, Health::Healthy, Health::Unhealthy]
        .into_iter()
        .find(|health| *health as u8 + 1 == CURRENT.load(Ordering::Acquire))
}

/// Woken by a restore: the next check is one interval from now.
static RESTORED: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Tell the host the current state. One at a time, and the state is read under the lock,
/// so an older state never arrives after a newer one.
async fn push() {
    static SENDING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _sending = SENDING.lock().await;
    let Some(health) = current() else {
        return;
    };
    if let Err(e) =
        tokio::task::spawn_blocking(move || crate::vsock::notify_health(health.message())).await
    {
        eprintln!("[fc-agent] WARNING: the health notification task failed: {e}");
    }
}

/// After a restore: the clone's host process has never heard the health, and the check's
/// interval starts again.
pub async fn resend_after_restore() {
    push().await;
    RESTORED.notify_one();
}

/// Whether a snapshot boundary is under way: the container is frozen or about to be, or a
/// restore has not published yet.
fn boundary_under_way() -> bool {
    crate::snapshot_network::boundary_in_progress()
        || crate::payload_freeze::frozen_for_a_boundary()
}

/// Wait `wait` for the next check. A restore starts an interval again. So does, once, a
/// snapshot of this VM, after which the state is sent again in case the boundary cut the
/// push off.
async fn until_next_check(wait: Duration, interval: Duration) {
    let mut wait = wait;
    let mut generation = crate::payload_freeze::generation();
    let mut put_off = false;
    loop {
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = RESTORED.notified() => {
                wait = interval;
                generation = crate::payload_freeze::generation();
                put_off = false;
                continue;
            }
        }
        while boundary_under_way() {
            tokio::time::sleep(BOUNDARY_LOOK).await;
        }
        let now = crate::payload_freeze::generation();
        if now == generation {
            return;
        }
        push().await;
        if put_off {
            return;
        }
        put_off = true;
        generation = now;
        wait = interval;
    }
}

/// Run `check` for as long as the container runs: the caller aborts the task when it
/// exits.
pub async fn run(check: HealthCheck) {
    set_current(Health::Starting);
    let started = Instant::now();
    let mut tracker = Tracker::new();
    let mut process = None;
    let mut wait = Duration::ZERO;
    loop {
        until_next_check(wait, check.interval).await;
        let generation = crate::payload_freeze::generation();
        let result = check_once(&check, &mut process).await;
        if boundary_under_way() || crate::payload_freeze::generation() != generation {
            eprintln!("[fc-agent] dropped a health check that a snapshot interrupted");
            push().await;
            wait = check.interval;
            continue;
        }
        let success = result.unwrap_or_else(|e| {
            eprintln!("[fc-agent] WARNING: running the health check failed: {e:#}");
            false
        });
        let in_start_period = started.elapsed() < check.start_period;
        if tracker.record(success, in_start_period, check.retries) {
            eprintln!("[fc-agent] container health: {:?}", tracker.health);
            set_current(tracker.health);
            push().await;
        }
        wait = check.wait_after(tracker.health, started.elapsed());
    }
}

/// One `crun exec` of the check: whether it succeeded. A check still running at its
/// timeout is killed and failed. `process` keeps the OCI process file between checks.
async fn check_once(check: &HealthCheck, process: &mut Option<std::path::PathBuf>) -> Result<bool> {
    let runtime = crate::container::container_runtime().context("no container was launched")?;
    let id = match crate::container::captured_container_id() {
        Some(id) => id.to_string(),
        None => {
            let id = crate::snapshot_network::read_container_file(&runtime.id_file, 256)
                .await?
                .context("the container has no id file")?;
            String::from_utf8_lossy(&id).trim().to_string()
        }
    };
    anyhow::ensure!(
        crate::container::is_container_id(&id),
        "{id:?} is not a container id"
    );
    if process.is_none() {
        *process = Some(
            crate::snapshot_network::write_exec_process(
                runtime,
                &id,
                &check.args,
                "healthcheck.json",
            )
            .await?,
        );
    }
    // In the directory the id file is in, which the user crun runs as can write.
    let pid_file = runtime.id_file.with_file_name("fcvm-healthcheck.pid");
    let _ = std::fs::remove_file(&pid_file);
    let argv = crate::snapshot_network::exec_argv(
        runtime,
        &id,
        process.as_deref().expect("written above"),
        Some(&pid_file),
    );
    let run = crate::snapshot_network::run_bounded(&argv, check.timeout + KILL_GRACE);
    tokio::pin!(run);
    match tokio::time::timeout(check.timeout, &mut run).await {
        Ok(output) => Ok(output?.status.success()),
        Err(_) => {
            eprintln!(
                "[fc-agent] health check did not finish within {:?}; killing it",
                check.timeout
            );
            if let Err(e) = kill_check(&pid_file, &id).await {
                eprintln!("[fc-agent] WARNING: killing the health check failed: {e:#}");
            }
            let _ = run.await;
            Ok(false)
        }
    }
}

/// Kill the process group of the check `pid_file` names, if it is in container `id`.
/// Killing the `crun exec` client alone would leave the check running in the container.
async fn kill_check(pid_file: &Path, id: &str) -> Result<()> {
    let pid = crate::snapshot_network::read_container_file(pid_file, 32)
        .await?
        .context("crun wrote no pid file")?;
    let pid: i32 = String::from_utf8_lossy(&pid).trim().parse()?;
    anyhow::ensure!(pid > 1, "crun's pid file says {pid}");
    let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
    anyhow::ensure!(cgroup.contains(id), "pid {pid} is not in the container");
    // SAFETY: kill takes no pointers. crun's exec process leads its own session.
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
        libc::kill(pid, libc::SIGKILL);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> Option<HealthCheck> {
        HealthCheck::from_image(&serde_json::from_str(json).unwrap())
    }

    #[test]
    fn an_image_healthcheck_is_read_with_podmans_defaults() {
        for none in [
            "null",
            "{}",
            r#"{"Test":[]}"#,
            r#"{"Test":["NONE"]}"#,
            r#"{"Test":["CMD"]}"#,
        ] {
            assert_eq!(parse(none), None, "{none}");
        }
        let defaulted = parse(r#"{"Test":["CMD-SHELL","a || b"],"Interval":0,"Retries":0}"#);
        assert_eq!(
            defaulted,
            Some(HealthCheck {
                args: vec!["/bin/sh".into(), "-c".into(), "a || b".into()],
                interval: Duration::from_secs(30),
                timeout: Duration::from_secs(30),
                start_period: Duration::ZERO,
                start_interval: Duration::ZERO,
                retries: 3,
            })
        );
        let given = parse(
            r#"{"Test":["CMD","true","x"],"Interval":1000000000,"Timeout":2000000000,
                "StartPeriod":3000000000,"StartInterval":500000000,"Retries":7}"#,
        );
        assert_eq!(
            given,
            Some(HealthCheck {
                args: vec!["true".into(), "x".into()],
                interval: Duration::from_secs(1),
                timeout: Duration::from_secs(2),
                start_period: Duration::from_secs(3),
                start_interval: Duration::from_millis(500),
                retries: 7,
            })
        );
    }

    #[test]
    fn health_follows_the_checks() {
        let mut tracker = Tracker::new();
        // Failures in the start period do not count.
        for _ in 0..5 {
            assert!(!tracker.record(false, true, 2));
        }
        assert_eq!(tracker.health, Health::Starting);
        assert!(!tracker.record(false, false, 2));
        assert!(tracker.record(false, false, 2));
        assert_eq!(tracker.health, Health::Unhealthy);
        assert!(tracker.record(true, false, 2));
        assert_eq!(tracker.health, Health::Healthy);
        // One failure of two leaves it healthy, and a success starts the count again.
        assert!(!tracker.record(false, false, 2));
        assert!(!tracker.record(true, false, 2));
        assert!(!tracker.record(false, false, 2));
        assert!(tracker.record(false, false, 2));
        assert_eq!(tracker.health, Health::Unhealthy);
        // A success in the start period is healthy at once.
        let mut tracker = Tracker::new();
        assert!(tracker.record(true, true, 2));
        assert_eq!(tracker.health, Health::Healthy);
    }

    #[test]
    fn the_start_interval_is_used_only_while_starting() {
        let check = parse(
            r#"{"Test":["CMD","true"],"Interval":10000000000,"StartPeriod":5000000000,
                "StartInterval":1000000000}"#,
        )
        .unwrap();
        let early = Duration::from_secs(1);
        assert_eq!(
            check.wait_after(Health::Starting, early),
            Duration::from_secs(1)
        );
        assert_eq!(check.wait_after(Health::Healthy, early), check.interval);
        assert_eq!(
            check.wait_after(Health::Starting, Duration::from_secs(6)),
            check.interval
        );
    }
}
