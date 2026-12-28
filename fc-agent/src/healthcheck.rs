//! The image's HEALTHCHECK, run by the agent with `crun exec` and pushed to the host.
//!
//! podman is given no check for the container (`--no-healthcheck`) and runs no timer
//! ([`crate::container::PODMAN_NO_HEALTH_TIMER`]):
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
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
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

    /// Take one check's result; whether the health changed. A failure in the start period
    /// does not count until a check has succeeded.
    fn record(&mut self, success: bool, in_start_period: bool, retries: u32) -> bool {
        let before = self.health;
        if success {
            self.failures = 0;
            self.health = Health::Healthy;
        } else if !(in_start_period && self.health == Health::Starting) {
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

/// Whether the host has not been told the current health: the last push of it failed.
static UNDELIVERED: AtomicBool = AtomicBool::new(false);

/// Woken by a restore: the next check is one interval from now.
static RESTORED: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Tell the host the current state. One at a time, and the state is read under the lock,
/// so an older state never arrives after a newer one.
async fn push() {
    push_by(crate::vsock::notify_health).await;
}

/// [`push`] by `send`, which says whether it reached the host. What did not is sent again
/// after the next check ([`report`]).
async fn push_by(send: fn(&str) -> bool) {
    static SENDING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _sending = SENDING.lock().await;
    let Some(health) = current() else {
        return;
    };
    let sent = tokio::task::spawn_blocking(move || send(health.message()))
        .await
        .unwrap_or_else(|e| {
            eprintln!("[fc-agent] WARNING: the health notification task failed: {e}");
            false
        });
    UNDELIVERED.store(!sent, Ordering::Release);
}

/// After a check: tell the host the health if it `changed`, or if the host has not heard it.
async fn report(changed: bool, send: fn(&str) -> bool) {
    if changed || UNDELIVERED.load(Ordering::Acquire) {
        push_by(send).await;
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
///
/// The agent before this one may have died in a check, which then runs on with nothing to
/// end it at its timeout, and the host has the health that agent last found. So the first
/// steps are to end that check and to tell the host that the health is not known yet.
pub async fn run(check: HealthCheck) {
    set_current(Health::Starting);
    push().await;
    if let Err(e) = end_inherited_check().await {
        eprintln!("[fc-agent] WARNING: ending the last agent's health check failed: {e:#}");
    }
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
        let changed = tracker.record(success, in_start_period, check.retries);
        if changed {
            eprintln!("[fc-agent] container health: {:?}", tracker.health);
            set_current(tracker.health);
        }
        report(changed, crate::vsock::notify_health).await;
        wait = check.wait_after(tracker.health, started.elapsed());
    }
}

/// The container this agent launched: where its runtime keeps it, and its id.
pub(crate) async fn container_id() -> Result<(&'static crate::container::ContainerRuntime, String)>
{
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
    Ok((runtime, id))
}

/// The container the checks run in, and the file crun writes a check's pid to: in the
/// directory the id file is in, which the user crun runs as can write. The file is there
/// only while a check runs, or when the agent died in one.
async fn container() -> Result<(
    &'static crate::container::ContainerRuntime,
    String,
    std::path::PathBuf,
)> {
    let (runtime, id) = container_id().await?;
    let pid_file = runtime.id_file.with_file_name("fcvm-healthcheck.pid");
    Ok((runtime, id, pid_file))
}

/// Kill the check that an agent which died left running, if there is one.
async fn end_inherited_check() -> Result<()> {
    let (_, id, pid_file) = container().await?;
    if !pid_file.exists() {
        return Ok(());
    }
    let killed = kill_check(&pid_file, &id).await;
    let _ = std::fs::remove_file(&pid_file);
    killed
}

/// One `crun exec` of the check: whether it succeeded. A check still running at its
/// timeout is killed and failed. `process` keeps the OCI process file between checks.
async fn check_once(check: &HealthCheck, process: &mut Option<std::path::PathBuf>) -> Result<bool> {
    let (runtime, id, pid_file) = container().await?;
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
    let argv = crate::snapshot_network::exec_argv(
        runtime,
        &id,
        process.as_deref().expect("written above"),
        Some(&pid_file),
    );
    let run = crate::snapshot_network::run_bounded(&argv, check.timeout + KILL_GRACE);
    tokio::pin!(run);
    let result = match tokio::time::timeout(check.timeout, &mut run).await {
        Ok(output) => output.map(|output| output.status.success()),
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
    };
    let _ = std::fs::remove_file(&pid_file);
    result
}

/// Kill the process group of the check `pid_file` names, if it is in container `id`.
/// Killing the `crun exec` client alone would leave the check running in the container.
/// A check that has ended is no error.
async fn kill_check(pid_file: &Path, id: &str) -> Result<()> {
    let pid = crate::snapshot_network::read_container_file(pid_file, 32)
        .await?
        .context("crun wrote no pid file")?;
    let pid: i32 = String::from_utf8_lossy(&pid).trim().parse()?;
    anyhow::ensure!(pid > 1, "crun's pid file says {pid}");
    let cgroup = match std::fs::read_to_string(format!("/proc/{pid}/cgroup")) {
        Ok(cgroup) => cgroup,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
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
        // A success in the start period is healthy at once, and failures count from then on.
        let mut tracker = Tracker::new();
        assert!(tracker.record(true, true, 2));
        assert_eq!(tracker.health, Health::Healthy);
        assert!(!tracker.record(false, true, 2));
        assert!(tracker.record(false, true, 2));
        assert_eq!(tracker.health, Health::Unhealthy);
    }

    #[tokio::test]
    async fn a_health_the_host_did_not_get_is_sent_again_after_the_next_check() {
        static SENT: AtomicU8 = AtomicU8::new(0);
        fn lost(_: &str) -> bool {
            false
        }
        fn delivered(message: &str) -> bool {
            assert_eq!(message, exec_proto::HEALTH_HEALTHY);
            SENT.fetch_add(1, Ordering::Relaxed);
            true
        }
        set_current(Health::Healthy);
        report(true, lost).await;
        report(false, delivered).await;
        assert_eq!(SENT.load(Ordering::Relaxed), 1);
        // The host has it now.
        report(false, delivered).await;
        assert_eq!(SENT.load(Ordering::Relaxed), 1);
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
