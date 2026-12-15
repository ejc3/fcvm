use anyhow::{Context, Result};
use std::path::PathBuf;
use std::time::Instant;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::paths;
use crate::state::{truncate_id, HealthStatus, StateManager};

/// Health check polling intervals.
/// During startup, the interval adapts to match how long each check takes
/// (minimum 100ms). Fast checks (reading the container-ready file) poll fast; slow
/// checks (an exec into the guest, a curl process) poll slower to avoid hammering.
const HEALTH_POLL_MIN_INTERVAL: Duration = Duration::from_millis(100);
const HEALTH_POLL_MAX_INTERVAL: Duration = Duration::from_secs(5);
const HEALTH_POLL_HEALTHY_INTERVAL: Duration = Duration::from_secs(10);

/// Spawn a background health monitoring task for a VM
///
/// The task polls the VM process health at adaptive intervals:
/// - Adaptive during startup (matches check duration, min 100ms)
/// - 10s after VM is healthy
///
/// With a health check URL the task probes it over HTTP, and `check_health_once` says
/// where each network mode connects. Without one, health is the container's running
/// state and its podman healthcheck.
///
/// Returns a JoinHandle that can be used to cancel the task.
/// The task runs until cancelled or until the tokio runtime shuts down.
pub fn spawn_health_monitor(vm_id: String, pid: Option<u32>) -> JoinHandle<()> {
    spawn_health_monitor_with_cancel(vm_id, pid, paths::state_dir(), None)
}

/// Spawn a health monitor with a cancellation token for graceful shutdown.
///
/// When the token is cancelled, the health monitor will stop after completing
/// its current iteration (no partial state updates).
pub fn spawn_health_monitor_with_cancel(
    vm_id: String,
    pid: Option<u32>,
    state_dir: PathBuf,
    cancel_token: Option<CancellationToken>,
) -> JoinHandle<()> {
    spawn_health_monitor_full(vm_id, pid, state_dir, cancel_token, None, None)
}

/// Ack sent by the startup-snapshot path once its pause/resume cycle is over
/// (snapshot created, skipped, or failed). Dropping it unblocks the monitor
/// too, so an aborted snapshot path can never wedge health reporting.
pub type StartupSnapshotAck = oneshot::Sender<()>;

/// Spawn a health monitor with full configuration options.
///
/// Parameters:
/// - `vm_id`: The VM identifier
/// - `pid`: Optional process ID for the VM
/// - `state_dir`: Directory for state files
/// - `cancel_token`: Optional token for graceful shutdown
/// - `container_started`: Optional wake-up the status listener fires when fc-agent reports
///   the container started. The state on disk is what the monitor checks; this only ends
///   its sleep early.
/// - `startup_healthy_tx`: Optional channel to signal when health first becomes Healthy.
///   This triggers startup snapshot creation, which PAUSES the VM (the memory dump can
///   take tens of seconds under I/O load). A paused VM cannot answer forwarded ports or
///   execs, so the monitor sends an ack channel along with the signal and defers
///   publishing Healthy to the state file until the snapshot path acks (or drops the
///   ack): once Healthy is externally visible, the data plane is actually live.
pub fn spawn_health_monitor_full(
    vm_id: String,
    pid: Option<u32>,
    state_dir: PathBuf,
    cancel_token: Option<CancellationToken>,
    container_started: Option<std::sync::Arc<tokio::sync::Notify>>,
    startup_healthy_tx: Option<oneshot::Sender<StartupSnapshotAck>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let state_manager = StateManager::new(state_dir);

        // Get VM name from state for logging
        let vm_name = if let Ok(state) = state_manager.load_state(&vm_id).await {
            state
                .name
                .clone()
                .unwrap_or_else(|| truncate_id(&vm_id, 8).to_string())
        } else {
            truncate_id(&vm_id, 8).to_string()
        };

        // vm_name is already in the hierarchical target, so don't duplicate
        let _ = (&vm_name, &vm_id); // suppress unused warning
        info!(target: "health-monitor", pid = ?pid, "starting health monitor");

        // Adaptive polling: during startup, wait as long as the check took
        // (min 100ms). Once healthy, switch to 10s.
        let mut poll_interval = HEALTH_POLL_MIN_INTERVAL;
        let mut is_healthy = false;

        // Oneshot channel for startup snapshot notification (can only fire once)
        let mut startup_tx = startup_healthy_tx;

        // Throttle health check failure logs to once per second (simple local variable)
        let mut last_failure_log: Option<Instant> = None;
        let mut first_check = true;
        // Track if container has no HEALTHCHECK - skip exec if so
        let mut skip_podman_healthcheck = false;
        // Track consecutive failures for escalated logging
        let mut consecutive_failures: u32 = 0;

        loop {
            // Check for cancellation before sleeping
            if let Some(ref token) = cancel_token {
                if token.is_cancelled() {
                    info!(target: "health-monitor", "cancellation requested, stopping");
                    break;
                }
            }

            // Skip initial sleep - check immediately on first iteration
            // This saves ~100ms on clone startup
            if first_check {
                first_check = false;
            } else {
                // Sleep with cancellation support. The container's start
                // notification ends the sleep, so the check that sees it runs as
                // soon as it arrives.
                let cancelled = async {
                    match &cancel_token {
                        Some(token) => token.cancelled().await,
                        None => std::future::pending().await,
                    }
                };
                let woken = async {
                    match &container_started {
                        Some(notify) => notify.notified().await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    _ = tokio::time::sleep(poll_interval) => {}
                    _ = woken => {
                        debug!(target: "health-monitor", "container start notification, checking now");
                    }
                    _ = cancelled => {
                        info!(target: "health-monitor", "cancellation requested during sleep, stopping");
                        break;
                    }
                }
            }

            let check_start = Instant::now();
            let checked = check_health_once(
                &state_manager,
                &vm_id,
                pid,
                &mut last_failure_log,
                &mut skip_podman_healthcheck,
                startup_tx.is_some(),
            )
            .await;
            let check_duration = check_start.elapsed();
            let (health_status, exit_code, check_ok) = match checked {
                Ok((status, exit_code)) => (status, exit_code, true),
                Err(e) => {
                    warn!(target: "health-monitor", error = %e, "health check iteration failed");
                    (HealthStatus::Unknown, None, false)
                }
            };

            // First healthy transition: the healthy signal triggers startup-snapshot
            // creation, which pauses the VM. Run that pause/resume cycle to completion
            // BEFORE persisting Healthy, so no client (port-forward curl, exec, `fcvm
            // ls` poller) can observe Healthy while the vCPUs are paused. The snapshot
            // path acks when done; a dropped ack (abort/shutdown) unblocks us too.
            if health_status == HealthStatus::Healthy && !is_healthy {
                if let Some(tx) = startup_tx.take() {
                    let (ack_tx, ack_rx) = oneshot::channel::<()>();
                    if tx.send(ack_tx).is_ok() {
                        info!(target: "health-monitor",
                            "signaling startup snapshot trigger; deferring Healthy until its pause is over");
                        let acked = if let Some(ref token) = cancel_token {
                            tokio::select! {
                                res = ack_rx => res.is_ok(),
                                _ = token.cancelled() => {
                                    info!(target: "health-monitor", "cancellation requested during startup snapshot, stopping");
                                    break;
                                }
                            }
                        } else {
                            ack_rx.await.is_ok()
                        };
                        if !acked {
                            // The ack sender was dropped without completing: the
                            // startup-snapshot path was abandoned (guest-reboot
                            // relaunch clears startup_rx; shutdown paths return
                            // early). This Healthy observation predates that pause
                            // or reboot — persisting it would publish Healthy for
                            // a VM that is mid-reboot. Discard the observation and
                            // re-check real state next tick. The spent trigger is
                            // intentionally not re-armed: the relaunched VM takes
                            // no startup snapshot, so from now on Healthy
                            // observations persist ungated.
                            warn!(target: "health-monitor",
                                "startup snapshot ack dropped; discarding pre-pause Healthy observation and re-checking");
                            continue;
                        }
                    }
                }
            }

            // failpoint: hold between the first-healthy ack gate above and the
            // state-file persist — makes "client races the externally-visible
            // Healthy transition" (exec/curl just before Healthy lands) deterministic.
            if check_ok && health_status == HealthStatus::Healthy {
                failpoint::hit_async("health.pre_persist_healthy").await;
            }

            // Persist after the gate above. A failed check persists nothing (same as
            // before the check/persist split): the next iteration retries.
            let mut persisted = false;
            if check_ok {
                match state_manager
                    .update_health_status(&vm_id, health_status, exit_code)
                    .await
                {
                    Ok(_) => persisted = true,
                    Err(e) => {
                        warn!(target: "health-monitor", error = %e, "persisting health status failed");
                    }
                }
            }

            // Track consecutive failures for escalated logging
            if health_status == HealthStatus::Healthy {
                if consecutive_failures > 0 {
                    info!(target: "health-monitor",
                        consecutive_failures,
                        "health check recovered after {} consecutive failures",
                        consecutive_failures
                    );
                }
                consecutive_failures = 0;
            } else {
                consecutive_failures += 1;
                // Log at WARN every 10 failures (~30-50s) so CI logs show something
                if consecutive_failures == 10 || consecutive_failures.is_multiple_of(30) {
                    warn!(target: "health-monitor",
                        consecutive_failures,
                        status = ?health_status,
                        check_ms = check_duration.as_millis() as u64,
                        "health check still failing"
                    );
                }
            }

            // Adaptive polling: once healthy use 10s. During startup, wait as
            // long as the check took (min 100ms) — fast checks poll fast, slow
            // checks poll slower to avoid hammering.
            if health_status == HealthStatus::Healthy {
                if !is_healthy {
                    is_healthy = true;
                    poll_interval = HEALTH_POLL_HEALTHY_INTERVAL;
                    info!(target: "health-monitor", "VM healthy, switching to {:?} polling", HEALTH_POLL_HEALTHY_INTERVAL);
                }
            } else if is_healthy {
                // VM was healthy but is no longer — revert to adaptive polling
                is_healthy = false;
                poll_interval =
                    check_duration.clamp(HEALTH_POLL_MIN_INTERVAL, HEALTH_POLL_MAX_INTERVAL);
                warn!(target: "health-monitor", "VM no longer healthy, reverting to {:?} polling", poll_interval);
            } else {
                // Still unhealthy — adapt interval to check duration
                poll_interval =
                    check_duration.clamp(HEALTH_POLL_MIN_INTERVAL, HEALTH_POLL_MAX_INTERVAL);
            }

            // Stop monitoring if container has stopped — but only once the Stopped
            // status actually reached the state file. If the persist failed, exiting
            // here would leave the state file stale (possibly Healthy) forever; keep
            // looping so the next tick retries the check and the write (mirrors the
            // pre-split behavior where a persist error yielded Unknown and the
            // monitor stayed alive).
            if health_status == HealthStatus::Stopped {
                if persisted {
                    info!(target: "health-monitor", "container stopped, ending health monitor");
                    break;
                }
                warn!(target: "health-monitor",
                    "container stopped but persisting Stopped failed; retrying next tick");
            }
        }
    })
}

/// Same as `spawn_health_monitor` but with an explicit state directory.
/// Useful for tests to avoid relying on global base directory state.
pub fn spawn_health_monitor_with_state_dir(
    vm_id: String,
    pid: Option<u32>,
    state_dir: PathBuf,
) -> JoinHandle<()> {
    spawn_health_monitor_with_cancel(vm_id, pid, state_dir, None)
}

/// Find the fcvm binary for exec commands.
///
/// The health monitor runs inside the fcvm process that manages the VM, so the
/// running executable is the binary that wrote the state files the exec
/// subcommand reads. Prefer it over install or build locations to avoid
/// exec'ing a different (possibly stale) fcvm binary.
fn find_fcvm_binary() -> Option<std::path::PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if exe.file_name().map(|n| n == "fcvm").unwrap_or(false) {
            return Some(exe);
        }
    }

    // Fallbacks for callers whose current_exe is not fcvm (e.g. test binaries):
    // repo build output first, then install locations.
    let candidates = [
        std::path::PathBuf::from("./target/release/fcvm"),
        std::path::PathBuf::from("/usr/local/bin/fcvm"),
        std::path::PathBuf::from("/usr/bin/fcvm"),
    ];

    candidates.into_iter().find(|path| path.exists())
}

/// Timeout for exec-based health checks (5 seconds)
const HEALTH_CHECK_EXEC_TIMEOUT: Duration = Duration::from_secs(5);

/// Build the env + runuser prefix for health check commands running as a user.
///
/// Must mirror fc-agent's `run_as_user_prefix()`: sets HOME and XDG_RUNTIME_DIR
/// so podman finds user-level config and runtime state.
fn user_cmd_prefix(name: &str, user_spec: Option<&str>) -> Vec<String> {
    // Extract UID from user spec (format: "UID:GID" or just "UID")
    // Extract UID from user spec. If missing, resolve from username via /etc/passwd.
    let uid = user_spec
        .and_then(|s| s.split(':').next())
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            // Fallback: look up UID from username
            nix::unistd::User::from_name(name)
                .ok()
                .flatten()
                .map(|u| u.uid.as_raw().to_string())
                .unwrap_or_else(|| "1000".to_string())
        });

    vec![
        "env".into(),
        format!("HOME=/home/{}", name),
        format!("XDG_RUNTIME_DIR=/run/user/{}", uid),
        "runuser".into(),
        "-u".into(),
        name.to_string(),
        "--".into(),
    ]
}

/// Whether a failed `fcvm exec ... podman inspect` means the container does
/// not exist yet, which is expected while the VM starts.
///
/// podman exits 125 for a missing container. `fcvm exec` exits 125 too when it
/// fails itself (no connection, a refused request), and that must stay a
/// warning, so the exit code alone does not decide it: podman's message does.
fn container_not_created_yet(code: i32, stderr: &str) -> bool {
    code == 125 && (stderr.contains("no such container") || stderr.contains("no such object"))
}

/// Check if the container is running now, via podman inspect over exec. Used only before
/// a startup snapshot (see `check_health_once`): the start notification says the
/// container started, not that it is still running.
///
/// Returns:
/// - `true` = container is running
/// - `false` = container not running yet (or inspect failed)
async fn check_container_running(
    pid: u32,
    username: Option<&str>,
    user_spec: Option<&str>,
) -> bool {
    let exe = match find_fcvm_binary() {
        Some(e) => e,
        None => return false, // Can't find fcvm binary
    };

    // Build the command to run inside the VM.
    // With --user, podman runs as the target user (rootless), so we need runuser.
    let mut cmd_args: Vec<String> = vec![
        "exec".into(),
        // Quiet: health-monitor subprocess. A benign "stream closed before exit" race
        // during teardown is downgraded to debug for quiet callers (#607); user-invoked
        // execs still surface a visible error.
        "--quiet".into(),
        "--pid".into(),
        pid.to_string(),
        "--vm".into(),
        "--".into(),
    ];
    if let Some(name) = username {
        cmd_args.extend(user_cmd_prefix(name, user_spec));
    }
    cmd_args.extend([
        "podman".into(),
        "inspect".into(),
        "--format".into(),
        "{{.State.Running}}".into(),
        "fcvm-container".into(),
    ]);

    let child = match health_exec_command(&exe)
        .args(&cmd_args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            debug!(target: "health-monitor", error = %e, "podman inspect spawn failed");
            return false;
        }
    };

    let output =
        match tokio::time::timeout(HEALTH_CHECK_EXEC_TIMEOUT, child.wait_with_output()).await {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => {
                debug!(target: "health-monitor", error = %e, "podman inspect exec failed");
                return false;
            }
            Err(_) => {
                debug!(target: "health-monitor", "podman inspect exec timed out");
                return false;
            }
        };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        // Exit code 125 = container not found (expected during startup).
        // Any other failure is unexpected and worth warning about.
        let code = output.status.code().unwrap_or(-1);
        if container_not_created_yet(code, &stderr) {
            debug!(target: "health-monitor", "waiting for container to be created");
        } else {
            warn!(target: "health-monitor", stderr = %stderr, code, "podman inspect failed");
        }
        return false;
    }

    let running = String::from_utf8_lossy(&output.stdout).trim().to_string();
    debug!(target: "health-monitor", running = %running, "container running status");

    running == "true"
}

/// The command the health monitor runs `fcvm exec` with: killed when its
/// handle drops (a timed-out check), and killed by the kernel when the thread
/// that spawned it exits (`PR_SET_PDEATHSIG`). A SIGKILLed fcvm drops nothing,
/// so without the second an exec in flight outlived its VM, reparented, and
/// spent its whole connect retry budget (about 54 s) on a socket that would
/// never answer (#1496). The monitor spawns from the runtime's worker threads,
/// which live as long as the fcvm process.
fn health_exec_command(exe: &std::path::Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(exe);
    command.kill_on_drop(true);
    // SAFETY: getpid() before the fork; in the child only async-signal-safe
    // calls (prctl, getppid) run before exec.
    let parent = unsafe { libc::getpid() };
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // The parent died between the fork and the prctl: no signal will
            // come, so leave now.
            if libc::getppid() != parent {
                libc::_exit(1);
            }
            Ok(())
        });
    }
    command
}

/// Check podman healthcheck status by exec'ing into VM.
///
/// Returns:
/// - `Some(true)` = healthcheck exists and is healthy
/// - `Some(false)` = healthcheck exists and is unhealthy/starting
/// - `None` = no healthcheck defined (caller should skip future calls)
async fn check_podman_healthcheck(
    pid: u32,
    username: Option<&str>,
    user_spec: Option<&str>,
) -> Option<bool> {
    // Use fcvm exec to run podman inspect inside the VM
    let exe = match find_fcvm_binary() {
        Some(e) => e,
        None => return None, // Can't find fcvm binary, can't determine health
    };

    let mut cmd_args: Vec<String> = vec![
        "exec".into(),
        // Quiet: health-monitor subprocess. A benign "stream closed before exit" race
        // during teardown is downgraded to debug for quiet callers (#607); user-invoked
        // execs still surface a visible error.
        "--quiet".into(),
        "--pid".into(),
        pid.to_string(),
        "--vm".into(),
        "--".into(),
    ];
    if let Some(name) = username {
        cmd_args.extend(user_cmd_prefix(name, user_spec));
    }
    cmd_args.extend([
        "podman".into(),
        "inspect".into(),
        "--format".into(),
        "{{.State.Health.Status}}".into(),
        "fcvm-container".into(),
    ]);

    let child = match health_exec_command(&exe)
        .args(&cmd_args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            debug!(target: "health-monitor", error = %e, "podman healthcheck spawn failed");
            return Some(false);
        }
    };

    // kill_on_drop ensures the child is killed if the timeout fires
    let output = match tokio::time::timeout(HEALTH_CHECK_EXEC_TIMEOUT, child.wait_with_output())
        .await
    {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            debug!(target: "health-monitor", error = %e, "podman healthcheck exec failed, will retry");
            return Some(false);
        }
        Err(_) => {
            debug!(target: "health-monitor", "podman healthcheck exec timed out, will retry");
            return Some(false);
        }
    };

    if !output.status.success() {
        // Container may not be running yet, don't assume healthy - keep checking
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let code = output.status.code().unwrap_or(-1);
        if container_not_created_yet(code, &stderr) {
            debug!(target: "health-monitor", "waiting for container to be created");
        } else {
            warn!(target: "health-monitor", stderr = %stderr, code, "podman healthcheck inspect failed");
        }
        return Some(false);
    }

    let status = String::from_utf8_lossy(&output.stdout).trim().to_string();
    debug!(target: "health-monitor", podman_health = %status, "podman healthcheck status");

    match status.as_str() {
        "healthy" => Some(true),
        "" => None, // No healthcheck defined - skip future checks
        "unhealthy" => Some(false),
        "starting" => {
            // Rootless podman without a systemd user session doesn't run the
            // periodic healthcheck timer. Trigger it manually.
            debug!(target: "health-monitor", "podman health is 'starting', triggering healthcheck run");
            run_podman_healthcheck(pid, username, user_spec).await;
            Some(false)
        }
        _ => Some(true), // Unknown status, assume healthy
    }
}

/// Trigger `podman healthcheck run` inside the VM.
/// Rootless podman without systemd doesn't auto-run healthchecks.
async fn run_podman_healthcheck(pid: u32, username: Option<&str>, user_spec: Option<&str>) {
    let exe = match find_fcvm_binary() {
        Some(e) => e,
        None => return,
    };

    let mut cmd_args: Vec<String> = vec![
        "exec".into(),
        // Quiet: health-monitor subprocess. A benign "stream closed before exit" race
        // during teardown is downgraded to debug for quiet callers (#607); user-invoked
        // execs still surface a visible error.
        "--quiet".into(),
        "--pid".into(),
        pid.to_string(),
        "--vm".into(),
        "--".into(),
    ];
    if let Some(name) = username {
        cmd_args.extend(user_cmd_prefix(name, user_spec));
    }
    cmd_args.extend([
        "podman".into(),
        "healthcheck".into(),
        "run".into(),
        "fcvm-container".into(),
    ]);

    let child = match health_exec_command(&exe)
        .args(&cmd_args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            debug!(target: "health-monitor", error = %e, "podman healthcheck run spawn failed");
            return;
        }
    };

    match tokio::time::timeout(HEALTH_CHECK_EXEC_TIMEOUT, child.wait_with_output()).await {
        Ok(Ok(o)) => {
            debug!(target: "health-monitor", exit = %o.status, "podman healthcheck run completed");
        }
        Ok(Err(e)) => {
            debug!(target: "health-monitor", error = %e, "podman healthcheck run exec failed");
        }
        Err(_) => {
            debug!(target: "health-monitor", "podman healthcheck run timed out");
        }
    }
}

/// The file the status listener writes when fc-agent reports the container running.
pub(crate) const CONTAINER_READY_FILE: &str = "container-ready";

/// What the container-ready file says about the container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContainerStart {
    /// No start notification yet.
    NotYet,
    /// podman started the container. `healthcheck`: its image defines a HEALTHCHECK.
    Running { healthcheck: bool },
}

impl ContainerStart {
    /// The start notification fc-agent sends on the status port, without its newline.
    pub(crate) fn from_message(msg: &str) -> Option<Self> {
        match msg {
            exec_proto::CONTAINER_STARTED => Some(Self::Running { healthcheck: false }),
            exec_proto::CONTAINER_STARTED_WITH_HEALTHCHECK => {
                Some(Self::Running { healthcheck: true })
            }
            _ => None,
        }
    }
}

/// Record a start notification in `runtime_dir`, in the words fc-agent sent it. Written to
/// a temporary name and renamed, so the health monitor never reads a half-written file.
pub(crate) fn write_container_start(
    runtime_dir: &std::path::Path,
    healthcheck: bool,
) -> Result<()> {
    let path = runtime_dir.join(CONTAINER_READY_FILE);
    let tmp = runtime_dir.join(format!("{CONTAINER_READY_FILE}.tmp"));
    let word = if healthcheck {
        exec_proto::CONTAINER_STARTED_WITH_HEALTHCHECK
    } else {
        exec_proto::CONTAINER_STARTED
    };
    std::fs::write(&tmp, format!("{word}\n")).with_context(|| format!("writing {tmp:?}"))?;
    std::fs::rename(&tmp, &path).with_context(|| format!("renaming {tmp:?} to {path:?}"))
}

/// Read what the status listener recorded. A file that says something else than a start
/// notification counts as a start of an image with a HEALTHCHECK: podman is then asked,
/// as it was for every container before fc-agent sent whether there is one.
pub(crate) fn read_container_start(runtime_dir: &std::path::Path) -> ContainerStart {
    let path = runtime_dir.join(CONTAINER_READY_FILE);
    match std::fs::read_to_string(&path) {
        Ok(text) => ContainerStart::from_message(text.trim()).unwrap_or_else(|| {
            warn!(target: "health-monitor", path = %path.display(), content = %text.trim(),
                "unexpected container-ready content; asking podman for the healthcheck");
            ContainerStart::Running { healthcheck: true }
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => ContainerStart::NotYet,
        Err(e) => {
            warn!(target: "health-monitor", path = %path.display(), error = %e,
                "reading container-ready failed; treating the container as not started");
            ContainerStart::NotYet
        }
    }
}

/// The health of a running container whose image defines a HEALTHCHECK, from podman.
async fn podman_healthcheck_status(
    pid: u32,
    username: Option<&str>,
    user_spec: Option<&str>,
    skip_podman_healthcheck: &mut bool,
) -> HealthStatus {
    if *skip_podman_healthcheck {
        return HealthStatus::Healthy;
    }
    match check_podman_healthcheck(pid, username, user_spec).await {
        Some(true) => {
            debug!(target: "health-monitor", "podman healthcheck healthy");
            HealthStatus::Healthy
        }
        Some(false) => {
            debug!(target: "health-monitor", "podman healthcheck not healthy");
            HealthStatus::Unhealthy
        }
        None => {
            debug!(target: "health-monitor", "no podman healthcheck defined, skipping future checks");
            *skip_podman_healthcheck = true;
            HealthStatus::Healthy
        }
    }
}

/// Perform a single health check iteration WITHOUT persisting the result.
///
/// The monitor loop persists separately so the first Healthy can be gated on
/// the startup-snapshot pause finishing (see `spawn_health_monitor_full`).
async fn check_health_once(
    state_manager: &StateManager,
    vm_id: &str,
    pid: Option<u32>,
    last_failure_log: &mut Option<Instant>,
    skip_podman_healthcheck: &mut bool,
    confirm_running: bool,
) -> Result<(HealthStatus, Option<i32>)> {
    let (health_status, exit_code) = if let Some(pid) = pid {
        // First check if Firecracker process is still running
        if std::fs::metadata(format!("/proc/{}", pid)).is_err() {
            debug!(target: "health-monitor", pid = pid, "process not found");
            // Process exited - check for container-exit file to get exit code, in the
            // runtime directory the VM's state recorded.
            let runtime_dir = match state_manager.load_state(vm_id).await {
                Ok(state) => state.vm_runtime_dir(),
                Err(_) => paths::vm_runtime_dir(vm_id),
            };
            let exit_file = runtime_dir.join("container-exit");
            if exit_file.exists() {
                let exit_code = std::fs::read_to_string(&exit_file)
                    .ok()
                    .and_then(|s| s.trim().parse::<i32>().ok());
                info!(target: "health-monitor", exit_code = ?exit_code, "container stopped");
                (HealthStatus::Stopped, exit_code)
            } else {
                // Process gone but no exit file - VM crashed or was killed
                (HealthStatus::Unreachable, None)
            }
        } else {
            let state = state_manager
                .load_state(vm_id)
                .await
                .context("loading state for health check")?;

            // Process exists - first check if container has already exited (e.g., failed to load)
            // This catches cases where the container fails early (exit 125 = image load error)
            // but the Firecracker VM is still running
            let exit_file = state.vm_runtime_dir().join("container-exit");
            if exit_file.exists() {
                let exit_code = std::fs::read_to_string(&exit_file)
                    .ok()
                    .and_then(|s| s.trim().parse::<i32>().ok());
                info!(target: "health-monitor", exit_code = ?exit_code, "container exited while VM still running");
                return Ok((HealthStatus::Stopped, exit_code));
            }

            // Process exists and container hasn't exited, now check application health

            // A raw guest (no fc-agent) is healthy when its RDP stack answers a
            // connection request. Nothing writes a container-ready or container-exit
            // file for it, and there is no podman to ask.
            if !state.config.guest.runs_fc_agent() {
                let status = rdp_health(&state, last_failure_log).await;
                return Ok((status, None));
            }

            // Two modes:
            // 1. health_check_url = Some(url) -> HTTP check (app responds to HTTP)
            // 2. health_check_url = None -> the container start notification (and the
            //    podman healthcheck, for an image that defines one)
            let status = match &state.config.health_check_url {
                None => {
                    // No HTTP check: the container is running once fc-agent says podman
                    // started it (the status listener writes the container-ready file).
                    // Nothing is spawned for that, so checks cost nothing under load
                    // and the monitor learns of the start when it happens.
                    match read_container_start(&state.vm_runtime_dir()) {
                        ContainerStart::NotYet => {
                            debug!(target: "health-monitor", "waiting for the container start notification");
                            HealthStatus::Unknown
                        }
                        // A Healthy that triggers a startup snapshot (`podman prepare`)
                        // also needs the container running now. A container that exits
                        // right after it starts is reported started before its exit
                        // reaches the host, and must not be snapshotted as healthy.
                        ContainerStart::Running { .. }
                            if confirm_running
                                && !check_container_running(
                                    pid,
                                    state.config.username.as_deref(),
                                    state.config.user.as_deref(),
                                )
                                .await =>
                        {
                            debug!(target: "health-monitor", "container started but is not running now");
                            HealthStatus::Unknown
                        }
                        ContainerStart::Running { healthcheck: false } => {
                            debug!(target: "health-monitor", "container is running (no HEALTHCHECK)");
                            *last_failure_log = None;
                            HealthStatus::Healthy
                        }
                        ContainerStart::Running { healthcheck: true } => {
                            // The image defines a HEALTHCHECK: its result is podman's,
                            // asked over exec.
                            *last_failure_log = None;
                            podman_healthcheck_status(
                                pid,
                                state.config.username.as_deref(),
                                state.config.user.as_deref(),
                                skip_podman_healthcheck,
                            )
                            .await
                        }
                    }
                }
                Some(url_str) => {
                    // HTTP health check
                    // A snapshot made before the scheme was checked at parse time can
                    // still carry an https URL; it fails here with the same message.
                    let url = parse_health_check_url(url_str)?;
                    let (port, health_path) = probe_port_and_path(&url);
                    let net = &state.config.network;

                    // The URL's hostname is the virtual host the server routes by, and it
                    // only travels as the Host header. Where the probe connects depends
                    // on the network mode:
                    // - Rootless: the guest address, from inside the holder's namespaces.
                    // - Routed: the guest address, from inside the VM's named namespace.
                    // - Bridged: the VM's own veth address, from the host
                    //   (`bridged::host_reachable_ip`).
                    let url_host = url.host_str();
                    let health_timeout = state.config.health_check_timeout.max(1);

                    // Rootless mode with holder_pid: connect to the guest directly, from a
                    // socket the holder made in its namespace. This bypasses pasta's port
                    // forwarding.
                    if let Some(holder_pid) = state.holder_pid {
                        // Extract guest IP without CIDR suffix
                        let guest_ip = net
                            .guest_ip
                            .as_ref()
                            .map(|ip| ip.split('/').next().unwrap_or(ip))
                            .unwrap_or("192.168.1.2");
                        debug!(target: "health-monitor", holder_pid, guest_ip = %guest_ip, port, host = ?url_host, "HTTP health check through the namespace holder");

                        match check_http_health_holder(
                            holder_pid,
                            guest_ip,
                            port,
                            health_path,
                            url_host,
                            health_timeout,
                        )
                        .await
                        {
                            Ok(()) => {
                                debug!(target: "health-monitor", "health check passed");
                                *last_failure_log = None;
                                HealthStatus::Healthy
                            }
                            Err(e) => {
                                let should_log = match last_failure_log {
                                    None => true,
                                    Some(last_time) => {
                                        last_time.elapsed() >= Duration::from_secs(1)
                                    }
                                };
                                if should_log {
                                    warn!(target: "health-monitor", error = %format!("{e:#}"), "HTTP health check failed (holder)");
                                    *last_failure_log = Some(Instant::now());
                                }
                                HealthStatus::Unhealthy
                            }
                        }
                    } else if let Some(ref ns_name) = net.namespace_name {
                        // Routed mode with named namespace: use `ip netns exec` to curl guest
                        let guest_ip = net
                            .guest_ip
                            .as_ref()
                            .map(|ip| ip.split('/').next().unwrap_or(ip))
                            .unwrap_or("10.0.2.100");
                        debug!(target: "health-monitor", ns_name = ns_name, guest_ip = %guest_ip, port = port, host = ?url_host, "HTTP health check via ip netns exec");

                        match check_http_health_netns(
                            ns_name,
                            guest_ip,
                            port,
                            health_path,
                            url_host,
                            health_timeout,
                        )
                        .await
                        {
                            Ok(true) => {
                                debug!(target: "health-monitor", "health check passed (netns)");
                                *last_failure_log = None;
                                HealthStatus::Healthy
                            }
                            Ok(false) => {
                                warn!(target: "health-monitor", "health check returned false (netns)");
                                HealthStatus::Unhealthy
                            }
                            Err(e) => {
                                let should_log = match last_failure_log {
                                    None => true,
                                    Some(last_time) => {
                                        last_time.elapsed() >= Duration::from_secs(1)
                                    }
                                };
                                if should_log {
                                    warn!(target: "health-monitor", error = %e, "HTTP health check failed (netns)");
                                    *last_failure_log = Some(Instant::now());
                                }
                                HealthStatus::Unhealthy
                            }
                        }
                    } else {
                        // Bridged mode: probe the VM's reachable address
                        // (`bridged::host_reachable_ip`) through its own veth. Not
                        // `guest_ip` over the host's route to it: every VM restored from
                        // one snapshot has the same one, and that route belongs to
                        // whichever of them set up last (#948).
                        let veth_device = net.host_veth.as_deref();
                        // A state that names no probe target fails the check the way an
                        // unanswered probe does: it reads unhealthy and is persisted, so
                        // a status an earlier check wrote cannot outlive it.
                        let probed = async {
                            let effective_url = bridged_probe_url(net, &url)?;
                            debug!(target: "health-monitor", original_url = %url_str, effective_url = %effective_url, veth = ?veth_device, "HTTP health check via veth");
                            check_http_health_bridged(
                                &effective_url,
                                veth_device,
                                url_host,
                                health_timeout,
                            )
                            .await
                        }
                        .await;

                        match probed {
                            Ok(true) => {
                                debug!(target: "health-monitor", "health check passed");
                                *last_failure_log = None;
                                HealthStatus::Healthy
                            }
                            Ok(false) => {
                                debug!(target: "health-monitor", "health check returned false");
                                HealthStatus::Unhealthy
                            }
                            Err(e) => {
                                let should_log = match last_failure_log {
                                    None => true,
                                    Some(last_time) => {
                                        last_time.elapsed() >= Duration::from_secs(1)
                                    }
                                };
                                if should_log {
                                    warn!(target: "health-monitor", error = %e, "HTTP health check failed");
                                    *last_failure_log = Some(Instant::now());
                                }
                                HealthStatus::Unhealthy
                            }
                        }
                    }
                }
            };

            (status, None)
        }
    } else {
        (HealthStatus::Unknown, None)
    };

    Ok((health_status, exit_code))
}

/// A raw guest (no fc-agent) is healthy when two things hold: its agent has acknowledged the
/// VM's current generation with a clock within [`CLOCK_ACK_MAX_SKEW_MS`] of the host's, and
/// Remote Desktop confirms a connection request through the VM's `rdp.sock`. A restored clone
/// therefore turns healthy only once its clock is the host's, not the snapshot's.
///
/// [`CLOCK_ACK_MAX_SKEW_MS`]: crate::commands::vm::CLOCK_ACK_MAX_SKEW_MS
async fn rdp_health(
    state: &crate::state::VmState,
    last_failure_log: &mut Option<Instant>,
) -> HealthStatus {
    let timeout = Duration::from_secs(state.config.health_check_timeout.max(1));
    let data_dir = state.vm_runtime_dir();
    match raw_guest_health(&data_dir, timeout).await {
        Ok(()) => {
            debug!(target: "health-monitor", "clock acknowledged and RDP connection confirmed");
            *last_failure_log = None;
            HealthStatus::Healthy
        }
        Err(e) => {
            if last_failure_log.is_none_or(|last| last.elapsed() >= Duration::from_secs(1)) {
                debug!(target: "health-monitor", error = %format!("{e:#}"), "raw VM not healthy yet");
                *last_failure_log = Some(Instant::now());
            }
            HealthStatus::Unhealthy
        }
    }
}

/// The health of the raw VM whose data directory is `data_dir`: Ok when the guest has
/// acknowledged the current generation (the generation file, one per boot) and RDP confirms.
pub async fn raw_guest_health(data_dir: &std::path::Path, timeout: Duration) -> Result<()> {
    let generation = crate::commands::vm::read_generation(data_dir)?;
    let generation = generation.as_str();
    let ack_path = crate::commands::vm::clock_ack_path(data_dir);
    let ack = match std::fs::read_to_string(&ack_path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("reading {}", ack_path.display())),
    };
    check_clock_ack(ack.as_deref(), generation)?;
    let socket = crate::commands::vm::rdp_socket_path(data_dir);
    let exchange = async {
        let mut stream = tokio::net::UnixStream::connect(&socket)
            .await
            .with_context(|| format!("connecting to {}", socket.display()))?;
        rdp_connection_confirmed(&mut stream)
            .await
            .context("RDP exchange through rdp.sock")
    };
    match tokio::time::timeout(timeout, exchange).await {
        Ok(Ok(true)) => Ok(()),
        Ok(Ok(false)) => {
            anyhow::bail!("the guest answered with something other than an RDP connection confirm")
        }
        Ok(Err(e)) => Err(e),
        Err(_) => anyhow::bail!(
            "no RDP connection confirm within {} ms",
            timeout.as_millis()
        ),
    }
}

/// Whether the acknowledgement file's record (`<generation> <guest ms> <host ms>`, None when
/// there is no file) acknowledges `generation` with a guest clock within
/// [`crate::commands::vm::CLOCK_ACK_MAX_SKEW_MS`] of the host's.
pub fn check_clock_ack(record: Option<&str>, generation: &str) -> Result<()> {
    let record = record.context("the guest has not acknowledged the clock")?;
    let fields: Vec<&str> = record.split_whitespace().collect();
    let [acked, guest_ms, host_ms] = fields.as_slice() else {
        anyhow::bail!("malformed clock acknowledgement {record:?}");
    };
    anyhow::ensure!(
        *acked == generation,
        "the guest acknowledged generation {acked}, not {generation}"
    );
    let (guest_ms, host_ms): (u64, u64) = (
        guest_ms
            .parse()
            .context("the acknowledgement's guest time")?,
        host_ms.parse().context("the acknowledgement's host time")?,
    );
    let skew = guest_ms.abs_diff(host_ms);
    anyhow::ensure!(
        skew <= crate::commands::vm::CLOCK_ACK_MAX_SKEW_MS,
        "the guest's clock was {skew} ms from the host's when it acknowledged"
    );
    Ok(())
}

/// An RDP client's first message ([MS-RDPBCGR] 2.2.1.1): a TPKT header (version 3, 19
/// bytes), an X.224 Connection Request with no cookie, and an RDP Negotiation Request
/// asking for TLS.
pub const RDP_CONNECTION_REQUEST: [u8; 19] = [
    0x03, 0x00, 0x00, 0x13, // TPKT: version 3, length 19
    0x0e, 0xe0, 0x00, 0x00, 0x00, 0x00,
    0x00, // X.224 CR: LI 14, CR CDT, DST/SRC-REF 0, class 0
    0x01, 0x00, 0x08, 0x00, 0x01, 0x00, 0x00, 0x00, // RDP_NEG_REQ: PROTOCOL_SSL
];

/// The longest reply the RDP probe reads. Windows' connection confirm is 19 bytes; the length
/// field allows 65535, which a probe has no reason to buffer.
pub const RDP_REPLY_MAX: usize = 512;

/// Whether `reply`, one whole TPKT, is a well-formed X.224 Connection Confirm
/// ([MS-RDPBCGR] 2.2.1.2): TPKT version 3 whose length is the reply's, an X.224 length
/// indicator that covers the rest of the TPDU, the CC code 0xD0, and either no negotiation
/// block or an RDP_NEG_RSP (type 0x02, length 8). An RDP_NEG_FAILURE (type 0x03) is a refusal.
pub fn is_rdp_connection_confirm(reply: &[u8]) -> bool {
    let [0x03, 0x00, len_hi, len_lo, tpdu @ ..] = reply else {
        return false;
    };
    if usize::from(u16::from_be_bytes([*len_hi, *len_lo])) != reply.len() {
        return false;
    }
    // LI, code, DST-REF (2), SRC-REF (2), class option, then the variable part.
    let [li, code, _, _, _, _, _, negotiation @ ..] = tpdu else {
        return false;
    };
    if usize::from(*li) + 1 != tpdu.len() || *code != 0xd0 {
        return false;
    }
    matches!(negotiation, [] | [0x02, _, 0x08, 0x00, _, _, _, _])
}

/// Send the RDP connection request on `stream` and read the whole reply TPKT (its length
/// field, at most [`RDP_REPLY_MAX`] bytes). Ok(true) only for a well-formed connection
/// confirm; a connection closed before the TPKT is complete, or any other reply, is
/// Ok(false). No deadline of its own: the caller bounds it.
pub async fn rdp_connection_confirmed<S>(stream: &mut S) -> std::io::Result<bool>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    stream.write_all(&RDP_CONNECTION_REQUEST).await?;
    stream.flush().await?;
    let mut reply = vec![0u8; 4];
    let read = async {
        stream.read_exact(&mut reply).await?;
        if reply[0] != 0x03 || reply[1] != 0x00 {
            return Ok(false);
        }
        let len = usize::from(u16::from_be_bytes([reply[2], reply[3]]));
        if !(11..=RDP_REPLY_MAX).contains(&len) {
            return Ok(false);
        }
        reply.resize(len, 0);
        stream.read_exact(&mut reply[4..]).await?;
        Ok::<_, std::io::Error>(is_rdp_connection_confirm(&reply))
    };
    match read.await {
        Ok(verdict) => Ok(verdict),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(e),
    }
}

/// Run a single health check iteration and persist the result (exposed for tests).
pub async fn run_health_check_once(
    vm_id: &str,
    pid: Option<u32>,
    state_dir: PathBuf,
) -> Result<HealthStatus> {
    let state_manager = StateManager::new(state_dir);
    let mut last_failure_log = None;
    let mut skip_podman_healthcheck = false;
    let (status, exit_code) = check_health_once(
        &state_manager,
        vm_id,
        pid,
        &mut last_failure_log,
        &mut skip_podman_healthcheck,
        false,
    )
    .await?;
    // Update state file atomically (lock held across read-modify-write)
    state_manager
        .update_health_status(vm_id, status, exit_code)
        .await
        .context("updating health state atomically")?;
    Ok(status)
}

/// Check that the guest's HTTP service answers, from inside a rootless VM's namespace.
///
/// The connection starts from a TCP socket the namespace holder made
/// ([`crate::network::netns_agent`]), so it reaches the guest's address over the namespace's
/// bridge with no process started. `holder_pid` names the holder this process started.
pub async fn check_http_health_holder(
    holder_pid: u32,
    guest_ip: &str,
    port: u16,
    health_path: &str,
    host_header: Option<&str>,
    timeout_secs: u64,
) -> Result<()> {
    let agent = crate::network::netns_agent::client(holder_pid).with_context(|| {
        format!(
            "this process holds no channel to the namespace holder (PID {holder_pid}); only \
             the fcvm that started a rootless VM can probe it"
        )
    })?;
    check_http_health_agent(
        &agent,
        guest_ip,
        port,
        health_path,
        host_header,
        timeout_secs,
    )
    .await
}

/// [`check_http_health_holder`] with the holder's channel in hand. Public for the
/// start-pieces bench (bench/start-rate/pieces), which runs it alone.
///
/// Healthy is a 2xx or 3xx status with the whole response read inside `timeout_secs`, the
/// same rule the routed and bridged probes get from `curl --max-time`. A redirect is not
/// followed.
pub async fn check_http_health_agent(
    agent: &crate::network::netns_agent::Client,
    guest_ip: &str,
    port: u16,
    health_path: &str,
    host_header: Option<&str>,
    timeout_secs: u64,
) -> Result<()> {
    let address: std::net::IpAddr = guest_ip
        .parse()
        .with_context(|| format!("the guest address {guest_ip} is not an IP address"))?;
    let target = std::net::SocketAddr::new(address, port).to_string();
    let default_host = default_host_header(address, port);
    let start = Instant::now();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
    let stream = match tokio::time::timeout_at(deadline, async {
        let socket = agent.tcp_socket(&address).await?;
        socket
            .connect(std::net::SocketAddr::new(address, port))
            .await
            .context("connecting")
    })
    .await
    {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => {
            anyhow::bail!("Health check of {target} from the namespace failed: {error:#}")
        }
        Err(_) => anyhow::bail!(
            "Health check of {target} from the namespace timed out after {timeout_secs}s"
        ),
    };
    let status = match http_get_status_with_deadline(
        stream,
        &default_host,
        health_path,
        host_header,
        deadline,
    )
    .await
    {
        Ok(Ok(status)) => status,
        Ok(Err(error)) => {
            anyhow::bail!("Health check of {target} from the namespace failed: {error:#}")
        }
        Err(_) => anyhow::bail!(
            "Health check of {target} from the namespace timed out after {timeout_secs}s"
        ),
    };
    let elapsed = start.elapsed();
    if status.is_success() || status.is_redirection() {
        debug!(
            target: "health-monitor",
            guest_ip = guest_ip,
            port = port,
            status = status.as_u16(),
            elapsed_ms = elapsed.as_millis(),
            "health check succeeded (holder)"
        );
        Ok(())
    } else {
        anyhow::bail!(
            "Health check failed with status {} from the namespace to {target} ({}ms)",
            status.as_u16(),
            elapsed.as_millis()
        )
    }
}

/// The Host header for a request to `address` on `port` when the health check URL names no
/// host: the address, in brackets if it is IPv6, and the port unless it is HTTP's own. It
/// is what `curl http://ADDRESS:PORT/` sends, which this probe replaced; a server that
/// matches Host exactly sees no change.
fn default_host_header(address: std::net::IpAddr, port: u16) -> String {
    let host = match address {
        std::net::IpAddr::V4(v4) => v4.to_string(),
        std::net::IpAddr::V6(v6) => format!("[{v6}]"),
    };
    if port == 80 {
        host
    } else {
        format!("{host}:{port}")
    }
}

/// Bounded wait for a server's `FIN` after a `Connection: close` response completes, so the
/// client socket in the VM's network namespace performs a passive close instead of entering
/// `TIME_WAIT`.
const PASSIVE_CLOSE_WAIT: Duration = Duration::from_millis(25);

/// Whether the HTTP response commits the server to closing the TCP connection after the body
/// (RFC 9112 section 9.3 and 9.6).
fn response_promises_close(version: hyper::Version, headers: &hyper::HeaderMap) -> bool {
    let mut has_close = false;
    let mut has_keep_alive = false;
    for value in headers.get_all(hyper::header::CONNECTION) {
        let Ok(text) = value.to_str() else {
            continue;
        };
        for token in text.split(',').map(str::trim) {
            if token.eq_ignore_ascii_case("close") {
                has_close = true;
            } else if token.eq_ignore_ascii_case("keep-alive") {
                has_keep_alive = true;
            }
        }
    }
    if version == hyper::Version::HTTP_10 {
        has_close || !has_keep_alive
    } else {
        has_close
    }
}

/// Wrapper around a transport passed to `hyper` that suppresses `hyper`'s automatic
/// `poll_shutdown` (`shutdown(SHUT_WR)`) when tearing down a `Connection: close` response.
/// Suppressing active half-close lets `http_get_status` wait briefly for the server's `FIN`
/// first so the client socket performs a passive close instead of entering `TIME_WAIT`.
struct DeferShutdown<S> {
    inner: S,
}

impl<S> DeferShutdown<S> {
    fn new(inner: S) -> Self {
        Self { inner }
    }

    fn into_inner(self) -> S {
        self.inner
    }
}

impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for DeferShutdown<S> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for DeferShutdown<S> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// Wait up to `budget` for the server's `FIN` so this side performs a passive close
/// (`CLOSE_WAIT -> LAST_ACK -> CLOSED`) instead of entering `TIME_WAIT` inside the VM's
/// network namespace. A leftover `TIME_WAIT` socket forces netns reset to scan the kernel TCP
/// hash table via `SOCK_DIAG` instead of skipping the empty namespace.
async fn drain_peer_fin<S>(mut stream: S, budget: Duration)
where
    S: tokio::io::AsyncRead + Unpin,
{
    if budget.is_zero() {
        return;
    }
    let mut discard = [0u8; 64];
    let mut drained = 0usize;
    let _ = tokio::time::timeout(budget, async {
        loop {
            match tokio::io::AsyncReadExt::read(&mut stream, &mut discard).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    drained += n;
                    if drained >= 256 {
                        break;
                    }
                }
            }
        }
    })
    .await;
}

/// Perform one HTTP `GET` over `stream` and read the full response body. Returns the status
/// and, when the response committed the server to closing the connection, the underlying
/// stream so the caller can wait briefly for the server's `FIN`.
async fn http_exchange_status<S>(
    stream: S,
    default_host: &str,
    path: &str,
    host_header: Option<&str>,
) -> Result<(hyper::StatusCode, Option<S>)>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use http_body_util::BodyExt;

    let (mut sender, mut connection) = hyper::client::conn::http1::handshake(
        hyper_util::rt::TokioIo::new(DeferShutdown::new(stream)),
    )
    .await
    .context("starting HTTP")?;
    let request = hyper::Request::get(path)
        .header(hyper::header::HOST, host_header.unwrap_or(default_host))
        .header(
            hyper::header::USER_AGENT,
            concat!("fcvm/", env!("CARGO_PKG_VERSION")),
        )
        .header(hyper::header::ACCEPT, "*/*")
        .header(hyper::header::CONNECTION, "close")
        .body(http_body_util::Empty::<hyper::body::Bytes>::new())
        .context("building the request")?;
    let (status, peer_will_close) = {
        let exchange = async move {
            let response = sender
                .send_request(request)
                .await
                .context("sending the request")?;
            let status = response.status();
            let peer_will_close = response_promises_close(response.version(), response.headers());
            // To the end, as curl reads it: a response that breaks off is not a healthy one.
            let mut body = response.into_body();
            while let Some(frame) = body.frame().await {
                frame.context("reading the response")?;
            }
            Ok::<_, anyhow::Error>((status, peer_will_close))
        };
        // The connection is what moves bytes; it runs beside the exchange.
        tokio::pin!(exchange);
        tokio::select! {
            result = &mut exchange => result?,
            closed = &mut connection => {
                closed.context("the connection failed")?;
                // The connection ended cleanly: the exchange has everything it will get.
                exchange.await?
            }
        }
    };
    let close_stream =
        peer_will_close.then(|| connection.into_parts().io.into_inner().into_inner());
    Ok((status, close_stream))
}

/// One `GET` of `path` over `stream` bounded by `deadline`, capping the optional
/// passive-close `FIN` wait to `max_close_wait` (and never past `deadline`).
async fn http_get_status_with_close_wait<S>(
    stream: S,
    default_host: &str,
    path: &str,
    host_header: Option<&str>,
    deadline: tokio::time::Instant,
    max_close_wait: Duration,
) -> std::result::Result<Result<hyper::StatusCode>, tokio::time::error::Elapsed>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let exchange = tokio::time::timeout_at(
        deadline,
        http_exchange_status(stream, default_host, path, host_header),
    )
    .await?;
    let (status, close_stream) = match exchange {
        Ok(done) => done,
        Err(error) => return Ok(Err(error)),
    };
    if let Some(stream) = close_stream {
        let budget = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .min(max_close_wait);
        drain_peer_fin(stream, budget).await;
    }
    Ok(Ok(status))
}

/// One `GET` of `path` over `stream` bounded by `deadline`. An incomplete response times out
/// (`Err(Elapsed)`); a completed response preserves its status and limits any optional
/// passive-close `FIN` wait to the remaining budget before `deadline` (capped at
/// [`PASSIVE_CLOSE_WAIT`]).
async fn http_get_status_with_deadline<S>(
    stream: S,
    default_host: &str,
    path: &str,
    host_header: Option<&str>,
    deadline: tokio::time::Instant,
) -> std::result::Result<Result<hyper::StatusCode>, tokio::time::error::Elapsed>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    http_get_status_with_close_wait(
        stream,
        default_host,
        path,
        host_header,
        deadline,
        PASSIVE_CLOSE_WAIT,
    )
    .await
}

/// One `GET` of `path` over `stream`, with the response read to its end, and its status.
/// `default_host` is sent as the Host header unless the health check URL named a virtual
/// host ([`default_host_header`]).
#[cfg(test)]
async fn http_get_status<S>(
    stream: S,
    default_host: &str,
    path: &str,
    host_header: Option<&str>,
) -> Result<hyper::StatusCode>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (status, close_stream) =
        http_exchange_status(stream, default_host, path, host_header).await?;
    if let Some(stream) = close_stream {
        drain_peer_fin(stream, PASSIVE_CLOSE_WAIT).await;
    }
    Ok(status)
}

/// Check if HTTP service is responding via `ip netns exec` (routed mode)
///
/// For routed VMs, the guest IP is only reachable from inside the named
/// network namespace. We use `ip netns exec <name> curl ...` to reach it.
async fn check_http_health_netns(
    ns_name: &str,
    guest_ip: &str,
    port: u16,
    health_path: &str,
    host_header: Option<&str>,
    timeout_secs: u64,
) -> Result<bool> {
    let url = format!("http://{}:{}{}", guest_ip, port, health_path);
    let start = Instant::now();
    let args = build_netns_curl_args(ns_name, &url, host_header, timeout_secs);

    // ip netns exec requires root (or CAP_SYS_ADMIN).
    // Skip sudo when already running as root (routed mode always runs as root).
    let output = if nix::unistd::getuid().is_root() {
        tokio::process::Command::new(&args[0])
            .args(&args[1..])
            .output()
            .await
            .context("failed to run ip netns exec curl")?
    } else {
        tokio::process::Command::new("sudo")
            .args(&args)
            .output()
            .await
            .context("failed to run sudo ip netns exec curl")?
    };

    let elapsed = start.elapsed();

    if output.status.success() {
        let status_code = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if status_code.starts_with('2') || status_code.starts_with('3') {
            debug!(
                target: "health-monitor",
                ns_name = ns_name,
                guest_ip = guest_ip,
                port = port,
                status = %status_code,
                elapsed_ms = elapsed.as_millis(),
                "health check succeeded (netns)"
            );
            Ok(true)
        } else {
            anyhow::bail!(
                "Health check failed with status {} via netns {} to {}:{} ({}ms)",
                status_code,
                ns_name,
                guest_ip,
                port,
                elapsed.as_millis()
            )
        }
    } else {
        anyhow::bail!(
            "{}",
            curl_probe_failure(
                &format!("{}:{}", guest_ip, port),
                &format!("netns {}", ns_name),
                output.status.code(),
                &String::from_utf8_lossy(&output.stderr),
            )
        )
    }
}

/// Check if HTTP service is responding using reqwest with optional interface binding (bridged mode)
///
/// `url` names the VM's reachable address (`bridged_probe_url`), which sits on the /30 of
/// the VM's veth. When a veth device is given the client binds to it (SO_BINDTODEVICE
/// through reqwest's `.interface()`), so the request leaves through that VM's veth whatever
/// else the host's routing table holds. A baseline depends on that: its reachable address
/// is its guest address, which the host routes to the newest VM restored from its snapshot.
async fn check_http_health_bridged(
    url: &str,
    veth_device: Option<&str>,
    host_header: Option<&str>,
    timeout_secs: u64,
) -> Result<bool> {
    // Build a reqwest client, optionally bound to the veth device
    // `no_proxy`: reqwest would otherwise take `http_proxy` from the environment and
    // send the guest's health check to it.
    let mut builder = crate::tls_provider::client_builder()
        .no_proxy()
        .timeout(Duration::from_secs(timeout_secs));

    if let Some(veth) = veth_device {
        builder = builder.interface(veth);
    }

    let client = builder.build().context("building reqwest client")?;

    let start = Instant::now();
    let iface_str = veth_device.unwrap_or("default");

    let mut request = client.get(url);
    if let Some(host) = host_header {
        request = request.header("Host", host);
    }

    match request.send().await {
        Ok(response) => {
            let elapsed = start.elapsed();
            if response.status().is_success() {
                debug!(
                    target: "health-monitor",
                    interface = iface_str,
                    url = url,
                    status = %response.status(),
                    elapsed_ms = elapsed.as_millis(),
                    "health check succeeded"
                );
                Ok(true)
            } else {
                anyhow::bail!(
                    "Health check failed with status {} via {} ({}ms)",
                    response.status(),
                    iface_str,
                    elapsed.as_millis()
                )
            }
        }
        Err(e) => {
            // reqwest's own message stops at "error sending request". What the operating
            // system said (refused, unreachable, no such device) is further down the chain.
            let cause = error_chain(&e);
            if e.is_timeout() {
                anyhow::bail!(
                    "Health check timed out after {}s via {}: {}",
                    timeout_secs,
                    iface_str,
                    cause
                )
            } else {
                anyhow::bail!(
                    "Health check request to {} via {} failed: {}",
                    url,
                    iface_str,
                    cause
                )
            }
        }
    }
}

/// An error's message followed by the message of every cause under it.
fn error_chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        // Some errors already quote their cause in their own message.
        if !text.ends_with(&cause_text) {
            text.push_str(": ");
            text.push_str(&cause_text);
        }
        source = cause.source();
    }
    text
}

/// Parse a `--health-check` URL. The probe is plain HTTP in every network mode, so a URL with
/// any other scheme is refused: `https://host/health` was probed as plain HTTP on port 443,
/// which a TLS server answers with an error, and the VM read unhealthy with nothing naming the
/// cause (#958).
pub fn parse_health_check_url(text: &str) -> Result<url::Url> {
    let url = url::Url::parse(text).with_context(|| format!("parsing health check URL: {text}"))?;
    anyhow::ensure!(
        url.scheme() == "http",
        "health check URL {text}: the probe is plain HTTP, so the URL must start with http://, \
         not {}://",
        url.scheme()
    );
    Ok(url)
}

/// The port and the path, query included, that a health check URL asks for: the URL's port,
/// or HTTP's 80. A fragment is not part of a request.
fn probe_port_and_path(url: &url::Url) -> (u16, &str) {
    (
        url.port().unwrap_or(80),
        &url[url::Position::BeforePath..url::Position::AfterQuery],
    )
}

/// The URL the bridged probe requests: the health check's port, path and query on the
/// VM's reachable address (`bridged::host_reachable_ip`).
///
/// The probe is plain HTTP in every mode and connects to an address of the VM's own, never
/// to the health check URL's host. That host is only the `Host` header, which is what
/// `--health-check` documents.
fn bridged_probe_url(net: &crate::network::NetworkConfig, url: &url::Url) -> Result<String> {
    let ip = crate::network::bridged::host_reachable_ip(net).with_context(|| {
        format!(
            "bridged VM state has no usable host veth address ({:?}), so its health probe has no target",
            net.host_ip
        )
    })?;
    let (port, path) = probe_port_and_path(url);
    Ok(format!("http://{}:{}{}", ip, port, path))
}

/// What a failed curl probe reports: what the probe command printed, and its exit status,
/// which still says something when nothing was printed.
///
/// The status belongs to the outermost command (`ip netns exec` or `sudo`). It
/// is curl's when curl ran, and the wrapper's own when the wrapper could not start curl, so
/// the message does not call it curl's.
fn curl_probe_failure(target: &str, via: &str, exit_code: Option<i32>, stderr: &str) -> String {
    let status = match exit_code {
        Some(code) => format!("probe command exit {}", code),
        None => "probe command was killed by a signal".to_string(),
    };
    match stderr.trim() {
        "" => format!(
            "Health check of {} via {} failed: {}, and it printed nothing",
            target, via, status
        ),
        said => format!(
            "Health check of {} via {} failed: {}: {}",
            target, via, status, said
        ),
    }
}

/// The curl that the rootless and routed probes run inside the VM's namespace.
fn curl_probe_args(url: &str, host_header: Option<&str>, timeout_secs: u64) -> Vec<String> {
    let mut args = vec![
        "curl".to_string(),
        // `-s` alone silences curl's error message along with its progress meter, and a
        // failed probe then has nothing to report. `-S` keeps the message.
        "-sS".to_string(),
        "-o".to_string(),
        "/dev/null".to_string(),
        "-w".to_string(),
        "%{http_code}".to_string(),
        "--max-time".to_string(),
        timeout_secs.to_string(),
        // This curl inherits fcvm's environment. A guest address is never behind a proxy:
        // with `http_proxy` set curl would ask the proxy for an address that only this
        // namespace can reach, and the VM would never read healthy.
        "--noproxy".to_string(),
        "*".to_string(),
    ];
    // Servers that route by virtual host need the health check URL's hostname.
    if let Some(host) = host_header {
        args.push("-H".to_string());
        args.push(format!("Host: {}", host));
    }
    args.push(url.to_string());
    args
}

/// The routed probe's command line: `ip netns exec <namespace>` in front of the shared curl.
fn build_netns_curl_args(
    ns_name: &str,
    url: &str,
    host_header: Option<&str>,
    timeout_secs: u64,
) -> Vec<String> {
    let mut args: Vec<String> = ["ip", "netns", "exec", ns_name]
        .iter()
        .map(|arg| arg.to_string())
        .collect();
    args.extend(curl_probe_args(url, host_header, timeout_secs));
    args
}

#[cfg(test)]
mod tests {

    /// A health-check exec dies with the thread that spawned it, without its
    /// handle being dropped, as when fcvm is SIGKILLed. The handle is leaked so
    /// `kill_on_drop` cannot be what ends it.
    ///
    /// RED BEFORE THE FIX (#1496): the child outlived the thread and was still
    /// running after 5 s.
    #[test]
    fn a_health_exec_child_dies_with_the_thread_that_spawned_it() {
        let pid = std::thread::spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let child = health_exec_command(std::path::Path::new("/bin/sleep"))
                    .arg("30")
                    .spawn()
                    .unwrap();
                let pid = child.id().unwrap() as libc::pid_t;
                std::mem::forget(child);
                pid
            })
        })
        .join()
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut status = 0;
        let reaped = loop {
            // SAFETY: waitpid on our own child with a valid out-pointer.
            let waited = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
            if waited == pid {
                break true;
            }
            if std::time::Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        if !reaped {
            // SAFETY: kill and reap the child this test started.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, &mut status, 0);
            }
        }
        assert!(
            reaped,
            "the health exec child outlived the thread that spawned it"
        );
        assert!(
            libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGKILL,
            "status {status:#x}"
        );
    }

    use super::*;

    /// What a fake RDP server does with the connection request it reads.
    #[derive(Clone, Copy)]
    enum FakeRdp {
        /// Reply with Windows' connection confirm (X.224 CC + RDP_NEG_RSP, TLS).
        Confirm,
        /// Accept and close without a reply.
        Close,
        /// Reply with bytes that are not a TPKT.
        Garbage,
        /// Reply with a TPKT whose X.224 code is a Disconnect Request (0x80), not CC.
        Disconnect,
        /// Read the request and never answer.
        Silent,
        /// Send the first six bytes of a connection confirm, then close.
        Prefix,
        /// Reply with a well-formed X.224 CC carrying RDP_NEG_FAILURE (0x03).
        NegotiationFailure,
        /// Reply with an X.224 CC that carries no negotiation block.
        ConfirmWithoutNegotiation,
    }

    /// Serve one connection on `<dir>/rdp.sock` as `fake` does; the task returns the request.
    fn fake_rdp_sock(dir: &std::path::Path, fake: FakeRdp) -> tokio::task::JoinHandle<Vec<u8>> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener =
            crate::commands::vm::bind_private_unix(&crate::commands::vm::rdp_socket_path(dir))
                .unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0u8; RDP_CONNECTION_REQUEST.len()];
            socket.read_exact(&mut request).await.unwrap();
            match fake {
                FakeRdp::Confirm => socket
                    .write_all(&[
                        0x03, 0x00, 0x00, 0x13, 0x0e, 0xd0, 0x00, 0x00, 0x12, 0x34, 0x00, 0x02,
                        0x1f, 0x08, 0x00, 0x01, 0x00, 0x00, 0x00,
                    ])
                    .await
                    .unwrap(),
                FakeRdp::Close => {}
                FakeRdp::Garbage => socket.write_all(b"HTTP/1.1 400 Bad\r\n").await.unwrap(),
                FakeRdp::Disconnect => socket
                    .write_all(&[
                        0x03, 0x00, 0x00, 0x0b, 0x06, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00,
                    ])
                    .await
                    .unwrap(),
                FakeRdp::Silent => tokio::time::sleep(Duration::from_secs(30)).await,
                FakeRdp::Prefix => socket
                    .write_all(&[0x03, 0x00, 0x00, 0x13, 0x0e, 0xd0])
                    .await
                    .unwrap(),
                FakeRdp::NegotiationFailure => socket
                    .write_all(&[
                        0x03, 0x00, 0x00, 0x13, 0x0e, 0xd0, 0x00, 0x00, 0x12, 0x34, 0x00, 0x03,
                        0x00, 0x08, 0x00, 0x02, 0x00, 0x00, 0x00,
                    ])
                    .await
                    .unwrap(),
                FakeRdp::ConfirmWithoutNegotiation => socket
                    .write_all(&[
                        0x03, 0x00, 0x00, 0x0b, 0x06, 0xd0, 0x00, 0x00, 0x12, 0x34, 0x00,
                    ])
                    .await
                    .unwrap(),
            }
            request
        })
    }

    fn write_ack(dir: &std::path::Path, record: &str) {
        std::fs::write(crate::commands::vm::clock_ack_path(dir), record).unwrap();
    }

    /// The health of the raw VM in `dir` whose current generation is `generation`.
    async fn health_with(dir: &std::path::Path, generation: &str, timeout: Duration) -> Result<()> {
        std::fs::write(
            crate::commands::vm::generation_path(dir),
            format!("{generation}\n"),
        )
        .unwrap();
        raw_guest_health(dir, timeout).await
    }

    /// With the clock acknowledged, a raw VM is healthy only when Remote Desktop confirms
    /// the connection request through rdp.sock: a peer that accepts and closes, one that
    /// answers with anything else, one that never answers within the deadline and a socket
    /// nobody listens on are not healthy. The request is the 19-byte X.224 Connection
    /// Request asking for TLS.
    #[tokio::test]
    async fn only_an_rdp_connection_confirm_is_healthy() {
        let timeout = Duration::from_millis(500);
        let dir = tempfile::tempdir().unwrap();
        write_ack(dir.path(), "vm-raw 1700000000000 1700000000300\n");
        let server = fake_rdp_sock(dir.path(), FakeRdp::Confirm);
        health_with(dir.path(), "vm-raw", timeout)
            .await
            .expect("an acknowledged clock and a connection confirm are healthy");
        assert_eq!(
            server.await.unwrap(),
            [
                0x03, 0x00, 0x00, 0x13, 0x0e, 0xe0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x08,
                0x00, 0x01, 0x00, 0x00, 0x00
            ]
        );
        for (fake, name) in [
            (FakeRdp::Close, "accept and close"),
            (FakeRdp::Garbage, "garbage"),
            (FakeRdp::Disconnect, "a disconnect request"),
            (FakeRdp::Silent, "no answer"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            write_ack(dir.path(), "vm-raw 1700000000000 1700000000300\n");
            let server = fake_rdp_sock(dir.path(), fake);
            assert!(
                health_with(dir.path(), "vm-raw", timeout).await.is_err(),
                "{name} was reported healthy"
            );
            server.abort();
        }
        let dir = tempfile::tempdir().unwrap();
        write_ack(dir.path(), "vm-raw 1700000000000 1700000000300\n");
        assert!(health_with(dir.path(), "vm-raw", timeout).await.is_err());
    }

    /// Only a whole, well-formed X.224 Connection Confirm is healthy: the reply's full TPKT is
    /// read, so the first six bytes of a confirm followed by a close are not healthy, and a
    /// confirm whose negotiation block is RDP_NEG_FAILURE is a refusal, not a confirm. A
    /// confirm with no negotiation block (an RDP server that negotiates nothing) is healthy.
    #[tokio::test]
    async fn only_a_whole_rdp_connection_confirm_is_healthy() {
        let timeout = Duration::from_millis(500);
        for (fake, healthy, name) in [
            (FakeRdp::Prefix, false, "a six-byte prefix then close"),
            (FakeRdp::NegotiationFailure, false, "a negotiation failure"),
            (
                FakeRdp::ConfirmWithoutNegotiation,
                true,
                "a confirm without negotiation",
            ),
            (FakeRdp::Confirm, true, "a full confirm"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            write_ack(dir.path(), "vm-raw 1700000000000 1700000000300\n");
            let server = fake_rdp_sock(dir.path(), fake);
            let verdict = health_with(dir.path(), "vm-raw", timeout).await;
            assert_eq!(verdict.is_ok(), healthy, "{name}: {verdict:?}");
            server.abort();
        }
    }

    /// A Remote Desktop that confirms is not enough: the guest agent must have acknowledged
    /// this VM's own generation (a clone's id, not its snapshot's) with a clock within 1 s
    /// of the host's. No acknowledgement, a stale generation and a skew over 1 s in either
    /// direction keep the VM unhealthy.
    #[tokio::test]
    async fn a_raw_vm_is_healthy_only_with_its_clock_acknowledged() {
        let timeout = Duration::from_millis(500);
        for (record, why) in [
            (None, "a confirm without an ack"),
            (
                Some("vm-source 1700000000000 1700000000100\n"),
                "a stale generation",
            ),
            (
                Some("vm-clone 1700000000000 1700000001001\n"),
                "a guest 1001 ms behind",
            ),
            (
                Some("vm-clone 1700000001001 1700000000000\n"),
                "a guest 1001 ms ahead",
            ),
            (Some("vm-clone 1700000000000\n"), "a malformed record"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            if let Some(record) = record {
                write_ack(dir.path(), record);
            }
            let server = fake_rdp_sock(dir.path(), FakeRdp::Confirm);
            let verdict = health_with(dir.path(), "vm-clone", timeout).await;
            assert!(verdict.is_err(), "{why} was reported healthy");
            server.abort();
        }
        for skew_ms in [0u64, 1000] {
            let dir = tempfile::tempdir().unwrap();
            write_ack(
                dir.path(),
                &format!("vm-clone 1700000000000 {}\n", 1_700_000_000_000 + skew_ms),
            );
            let server = fake_rdp_sock(dir.path(), FakeRdp::Confirm);
            health_with(dir.path(), "vm-clone", timeout)
                .await
                .unwrap_or_else(|e| panic!("an ack {skew_ms} ms off and a confirm: {e:#}"));
            server.await.unwrap();
        }
    }

    /// The container-ready file round-trips both start notifications, a missing file
    /// is no start yet, and anything else is treated as a start whose healthcheck
    /// podman has to be asked about.
    #[test]
    fn container_start_is_read_back_as_written() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_container_start(dir.path()), ContainerStart::NotYet);
        for healthcheck in [false, true] {
            write_container_start(dir.path(), healthcheck).unwrap();
            assert_eq!(
                read_container_start(dir.path()),
                ContainerStart::Running { healthcheck }
            );
        }
        assert!(!dir.path().join("container-ready.tmp").exists());
        std::fs::write(dir.path().join(CONTAINER_READY_FILE), "something else\n").unwrap();
        assert_eq!(
            read_container_start(dir.path()),
            ContainerStart::Running { healthcheck: true }
        );
        assert_eq!(ContainerStart::from_message("exit:0"), None);
    }

    /// podman exits 125 when the container is missing, and `fcvm exec` exits
    /// 125 when fcvm itself fails. Only the first is an expected startup state;
    /// the second must stay loud, or a VM whose exec can never work looks like
    /// one that is still starting.
    #[test]
    fn only_podmans_missing_container_counts_as_not_created_yet() {
        for stderr in [
            "Error: no such container fcvm-container",
            "Error: no such object: \"fcvm-container\"",
        ] {
            assert!(container_not_created_yet(125, stderr), "{stderr}");
        }
        for stderr in [
            "ERROR fcvm::commands::exec: Error: fc-agent rejected the exec request: this VM's fc-agent speaks an older exec protocol",
            "ERROR fcvm::commands::exec: Error: exec request was never acknowledged after 3 attempts",
            "ERROR fcvm::commands::exec: Error: connecting to exec socket: No such file or directory (os error 2)",
            "",
        ] {
            assert!(!container_not_created_yet(125, stderr), "{stderr}");
        }
        assert!(!container_not_created_yet(
            1,
            "Error: no such container fcvm-container"
        ));
    }

    /// The curl that the rootless and routed probes run.
    ///
    /// - `-sS` is quiet and still prints curl's error, which is what a failed probe reports.
    ///   A bare `-s` silences the error along with the progress meter.
    /// - `--max-time` carries the health check timeout.
    /// - `--noproxy '*'`: fcvm's environment reaches this curl, and a host that needs
    ///   `http_proxy` to pull images has it set. Without the flag curl asks that proxy for
    ///   the guest's address from inside the VM's namespace, and a `--health-check` VM never
    ///   reads healthy. Measured on one command: never healthy in 240 s with `http_proxy`
    ///   exported, healthy in 4 s once the guest address was in `no_proxy`.
    /// - The `Host` header is sent only when there is one to send, and the URL comes last.
    #[test]
    fn curl_probe_args_are_quiet_bounded_and_ask_no_proxy() {
        assert_eq!(
            curl_probe_args("http://10.0.2.100:80/health", Some("myapp.local"), 7),
            [
                "curl",
                "-sS",
                "-o",
                "/dev/null",
                "-w",
                "%{http_code}",
                "--max-time",
                "7",
                "--noproxy",
                "*",
                "-H",
                "Host: myapp.local",
                "http://10.0.2.100:80/health",
            ]
        );
        assert_eq!(
            curl_probe_args("http://10.0.2.100:80/health", None, 5),
            [
                "curl",
                "-sS",
                "-o",
                "/dev/null",
                "-w",
                "%{http_code}",
                "--max-time",
                "5",
                "--noproxy",
                "*",
                "http://10.0.2.100:80/health",
            ]
        );
    }

    /// A namespace agent's serve loop on a thread, in this process's own namespaces, and a
    /// one-connection HTTP server that answers with `response` and returns what it was sent.
    async fn probe_fixture(
        response: &'static [u8],
    ) -> (
        crate::network::netns_agent::Client,
        std::net::SocketAddr,
        tokio::task::JoinHandle<String>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (owner, agent) = crate::network::netns_agent::channel().unwrap();
        std::thread::spawn(move || crate::network::netns_agent::serve(&agent));
        let client = crate::network::netns_agent::Client::new(owner).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                if stream.read(&mut byte).await.unwrap() == 0 {
                    break;
                }
                request.push(byte[0]);
            }
            stream.write_all(response).await.unwrap();
            String::from_utf8(request).unwrap()
        });
        (client, address, server)
    }

    async fn probe(
        client: &crate::network::netns_agent::Client,
        address: std::net::SocketAddr,
        host: Option<&str>,
    ) -> Result<()> {
        check_http_health_agent(
            client,
            "127.0.0.1",
            address.port(),
            "/health?deep=1",
            host,
            2,
        )
        .await
    }

    /// The rootless probe is one GET from a socket the namespace agent made: the path and
    /// query as given, the guest's own address as Host, and a 2xx answer is healthy.
    #[tokio::test]
    async fn the_holder_probe_gets_the_path_from_the_guest_address() {
        let (client, address, server) =
            probe_fixture(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
        probe(&client, address, None).await.unwrap();
        let request = server.await.unwrap().to_ascii_lowercase();
        assert!(
            request.starts_with("get /health?deep=1 http/1.1\r\n"),
            "{request}"
        );
        assert!(
            request.contains(&format!("\r\nhost: 127.0.0.1:{}\r\n", address.port())),
            "{request}"
        );
    }

    /// The Host header is curl's for the same URL: no port when it is 80, an IPv6 address
    /// in brackets.
    #[test]
    fn the_default_host_header_is_curls() {
        let host = |address: &str, port| default_host_header(address.parse().unwrap(), port);
        assert_eq!(host("10.0.2.100", 80), "10.0.2.100");
        assert_eq!(host("10.0.2.100", 8080), "10.0.2.100:8080");
        assert_eq!(host("fd00::100", 80), "[fd00::100]");
        assert_eq!(host("fd00::100", 8080), "[fd00::100]:8080");
    }

    /// A health check URL with a hostname sends it as the Host header, for servers that
    /// route by virtual host.
    #[tokio::test]
    async fn the_holder_probe_sends_the_urls_host() {
        let (client, address, server) = probe_fixture(b"HTTP/1.1 204 No Content\r\n\r\n").await;
        probe(&client, address, Some("myapp.local")).await.unwrap();
        let request = server.await.unwrap().to_ascii_lowercase();
        assert!(request.contains("\r\nhost: myapp.local\r\n"), "{request}");
    }

    /// A redirect is healthy and is not followed; a 5xx is not healthy and the error names
    /// the status.
    #[tokio::test]
    async fn the_holder_probe_judges_by_status() {
        let (client, address, _server) = probe_fixture(
            b"HTTP/1.1 301 Moved Permanently\r\nLocation: http://192.0.2.1/\r\nContent-Length: 0\r\n\r\n",
        )
        .await;
        probe(&client, address, None).await.unwrap();

        let (client, address, _server) =
            probe_fixture(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n").await;
        let error = probe(&client, address, None).await.unwrap_err();
        assert!(format!("{error:#}").contains("status 503"), "{error:#}");
    }

    /// A response that ends before its declared length is a failed probe, as it is for
    /// curl (`--max-time` aside, exit 18).
    #[tokio::test]
    async fn the_holder_probe_fails_on_a_response_cut_short() {
        let (client, address, _server) =
            probe_fixture(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nshort").await;
        let error = probe(&client, address, None).await.unwrap_err();
        assert!(
            format!("{error:#}").contains("reading the response"),
            "{error:#}"
        );
    }

    /// Nothing listening is a refused connection, reported with the target.
    #[tokio::test]
    async fn the_holder_probe_reports_a_refused_connection() {
        let (client, address, server) = probe_fixture(b"").await;
        server.abort();
        let _ = server.await;
        let error = probe(&client, address, None).await.unwrap_err();
        let said = format!("{error:#}");
        assert!(
            said.contains(&format!("127.0.0.1:{}", address.port())) && said.contains("connecting"),
            "{said}"
        );
    }

    /// A server that accepts and never answers runs into the probe's own deadline.
    #[tokio::test]
    async fn the_holder_probe_times_out_on_a_silent_server() {
        let (owner, agent) = crate::network::netns_agent::channel().unwrap();
        std::thread::spawn(move || crate::network::netns_agent::serve(&agent));
        let client = crate::network::netns_agent::Client::new(owner).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let error = check_http_health_agent(&client, "127.0.0.1", port, "/", None, 1)
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("timed out after 1s"),
            "{error:#}"
        );
        drop(listener);
    }

    /// A probe of a holder this process did not start says so; it does not fall back to
    /// another way in.
    #[tokio::test]
    async fn a_holder_this_process_did_not_start_cannot_be_probed() {
        let error = check_http_health_holder(u32::MAX, "10.0.2.100", 80, "/", None, 1)
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("holds no channel"),
            "{error:#}"
        );
    }

    /// The routed probe runs the shared curl behind `ip netns exec <namespace>`.
    #[test]
    fn netns_probe_wraps_the_shared_curl() {
        let args = build_netns_curl_args("fcvm-vm-abc12", "http://10.0.2.100:80/health", None, 7);
        let (wrapper, curl) = args.split_at(4);
        assert_eq!(wrapper, ["ip", "netns", "exec", "fcvm-vm-abc12"]);
        assert_eq!(
            curl,
            curl_probe_args("http://10.0.2.100:80/health", None, 7)
        );
    }

    /// A failed bridged probe reports the error the operating system gave. A probe with no
    /// route to its target, or whose veth is gone, must not read as a guest that refused
    /// (#948). Binding to a device that does not exist is a connect error that is not a
    /// refusal, and needs no privilege to provoke.
    #[tokio::test]
    async fn bridged_probe_reports_the_connect_error_it_got() {
        let error =
            check_http_health_bridged("http://127.0.0.1:9/", Some("fcvm-no-such0"), None, 2)
                .await
                .expect_err("a probe bound to a missing device cannot succeed");
        let text = format!("{error:#}");
        assert!(
            !text.contains("Connection refused"),
            "nothing refused this connection: {text}"
        );
        assert!(
            text.contains("No such device"),
            "the operating system's error is missing: {text}"
        );
    }

    /// A failed curl probe reports what the probe command printed and its exit status, so
    /// the message never ends at a colon. The status is the outermost command's
    /// (`curl_probe_failure`): the message does not call it curl's, and a wrapper that could
    /// not start curl reads the same way.
    #[test]
    fn a_failed_curl_probe_reports_the_commands_output_and_exit_status() {
        let said = curl_probe_failure(
            "10.0.2.100:80",
            "netns fcvm-vm-abc12",
            Some(7),
            "curl: (7) Failed to connect to 10.0.2.100 port 80 after 0 ms: Couldn't connect to server\n",
        );
        assert_eq!(
            said,
            "Health check of 10.0.2.100:80 via netns fcvm-vm-abc12 failed: probe command exit 7: \
             curl: (7) Failed to connect to 10.0.2.100 port 80 after 0 ms: Couldn't connect to \
             server"
        );

        let wrapper = curl_probe_failure(
            "10.0.2.100:80",
            "netns fcvm-vm-abc12",
            Some(1),
            "Cannot open network namespace \"fcvm-vm-abc12\": No such file or directory\n",
        );
        assert_eq!(
            wrapper,
            "Health check of 10.0.2.100:80 via netns fcvm-vm-abc12 failed: probe command exit \
             1: Cannot open network namespace \"fcvm-vm-abc12\": No such file or directory"
        );

        let silent = curl_probe_failure("10.0.2.100:80", "netns fcvm-vm-abc12", Some(28), " \n");
        assert_eq!(
            silent,
            "Health check of 10.0.2.100:80 via netns fcvm-vm-abc12 failed: probe command exit \
             28, and it printed nothing"
        );

        let killed = curl_probe_failure("10.0.2.100:80", "netns fcvm-vm-abc12", None, "");
        assert!(killed.contains("killed by a signal"), "{killed}");
    }

    /// Where the bridged probe connects. The guest address is no VM's own once two VMs are
    /// restored from one snapshot (#948), and the URL's host is only ever a `Host` header.
    #[test]
    fn bridged_probe_url_names_the_vms_own_address() {
        let net = |host_ip: Option<&str>| crate::network::NetworkConfig {
            guest_ip: Some("172.30.135.98".to_string()),
            host_ip: host_ip.map(str::to_string),
            ..Default::default()
        };
        let url = |text: &str| url::Url::parse(text).unwrap();

        // Two restored VMs with one guest address get two different probe targets.
        assert_eq!(
            bridged_probe_url(
                &net(Some("10.73.23.93")),
                &url("http://localhost:8080/ready")
            )
            .unwrap(),
            "http://10.73.23.94:8080/ready"
        );
        assert_eq!(
            bridged_probe_url(
                &net(Some("10.147.11.45")),
                &url("http://localhost:8080/ready")
            )
            .unwrap(),
            "http://10.147.11.46:8080/ready"
        );
        // A named host does not move the connection, and the port defaults to 80.
        assert_eq!(
            bridged_probe_url(
                &net(Some("172.30.0.5")),
                &url("http://myapp.example.com/status")
            )
            .unwrap(),
            "http://172.30.0.6:80/status"
        );
        // No fallback to the shared guest address when the state cannot say.
        let error = bridged_probe_url(&net(None), &url("http://localhost/")).unwrap_err();
        assert!(
            error.to_string().contains("no usable host veth address"),
            "{error}"
        );
    }

    /// The probe asks for what the health check URL asks for: its port, or HTTP's 80 when it
    /// names none, and its path with the query. A fragment never reaches a server.
    #[test]
    fn bridged_probe_url_keeps_the_query_and_the_default_port() {
        let net = crate::network::NetworkConfig {
            host_ip: Some("10.73.23.93".to_string()),
            ..Default::default()
        };
        let probed: Vec<String> = [
            "http://localhost:8080/ready?full=1&source=fcvm",
            "http://myapp.example.com/status",
            "http://localhost/health?x=1#top",
        ]
        .iter()
        .map(|text| bridged_probe_url(&net, &parse_health_check_url(text).unwrap()).unwrap())
        .collect();
        assert_eq!(
            probed,
            [
                "http://10.73.23.94:8080/ready?full=1&source=fcvm",
                "http://10.73.23.94:80/status",
                "http://10.73.23.94:80/health?x=1",
            ]
        );
    }

    /// A URL the plain-HTTP probe cannot honour is refused with a message that says so, also
    /// when it reaches the monitor from a snapshot made before the check at parse time.
    #[test]
    fn a_health_check_url_that_is_not_http_is_refused() {
        for text in ["https://myapp.example.com/status", "ftp://host/x"] {
            let message = format!("{:#}", parse_health_check_url(text).unwrap_err());
            assert!(
                message.contains("plain HTTP") && message.contains(text),
                "{message}"
            );
        }
        assert!(parse_health_check_url("http://localhost:8080/").is_ok());
    }

    const PROXY_PROBE_CHILD: &str = "FCVM_TEST_HEALTH_PROXY_PROBE_CHILD";

    /// The bridged probe is a reqwest client, and reqwest takes `http_proxy` from the
    /// environment unless told not to. A guest address is never behind a proxy, so a
    /// host that exports one for image pulls would send every health check to it.
    ///
    /// The variable is set on a re-executed child, per `crate::test_env`. The parent
    /// plays a guest that answers 200 and a proxy that answers 502, and counts who
    /// was asked.
    #[test]
    fn bridged_probe_never_asks_a_proxy_for_the_guest() {
        use std::io::{Read, Write};
        if let Some(target) = std::env::var_os(PROXY_PROBE_CHILD) {
            let target = target.to_string_lossy().to_string();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("child runtime");
            let healthy = runtime.block_on(check_http_health_bridged(&target, None, None, 5));
            assert!(
                matches!(healthy, Ok(true)),
                "probe of {target} returned {healthy:?}"
            );
            return;
        }

        let guest = std::net::TcpListener::bind("127.0.0.1:0").expect("guest listener");
        let proxy = std::net::TcpListener::bind("127.0.0.1:0").expect("proxy listener");
        guest.set_nonblocking(true).expect("nonblocking guest");
        proxy.set_nonblocking(true).expect("nonblocking proxy");
        let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
        let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "health::tests::bridged_probe_never_asks_a_proxy_for_the_guest",
                "--nocapture",
            ])
            .env(
                PROXY_PROBE_CHILD,
                format!("http://{}/", guest.local_addr().unwrap()),
            )
            .env("http_proxy", &proxy_url)
            .env("HTTP_PROXY", &proxy_url)
            .env_remove("no_proxy")
            .env_remove("NO_PROXY")
            .spawn()
            .expect("spawning the probe child");

        let answer = |mut stream: std::net::TcpStream, status: &str| {
            stream.set_nonblocking(false).expect("blocking stream");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .expect("read timeout");
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request);
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        };
        let (mut guest_hits, mut proxy_hits) = (0, 0);
        let deadline = Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Ok((stream, _)) = guest.accept() {
                guest_hits += 1;
                answer(stream, "200 OK");
            }
            if let Ok((stream, _)) = proxy.accept() {
                proxy_hits += 1;
                answer(stream, "502 Bad Gateway");
            }
            if let Some(status) = child.try_wait().expect("polling the probe child") {
                break status;
            }
            assert!(Instant::now() < deadline, "the probe child never exited");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(
            proxy_hits, 0,
            "the health probe asked http_proxy for the guest ({guest_hits} direct requests)"
        );
        assert!(status.success(), "the probe child failed: {status}");
        assert_eq!(guest_hits, 1);
    }

    /// Return the hex TCP state (`st` column in `/proc/self/net/tcp`) for the exact four-tuple
    /// `local -> remote`, or `None` if no kernel socket entry remains.
    fn tcp_tuple_state(
        local: std::net::SocketAddrV4,
        remote: std::net::SocketAddrV4,
    ) -> Option<String> {
        let fmt_addr = |addr: std::net::SocketAddrV4| -> String {
            let ip = u32::from_ne_bytes(addr.ip().octets());
            format!("{ip:08X}:{:04X}", addr.port())
        };
        let want_local = fmt_addr(local);
        let want_remote = fmt_addr(remote);
        let table = std::fs::read_to_string("/proc/self/net/tcp").expect("read /proc/self/net/tcp");
        table.lines().skip(1).find_map(|line| {
            let mut cols = line.split_whitespace();
            let _slot = cols.next();
            let loc = cols.next();
            let rem = cols.next();
            let st = cols.next();
            if loc == Some(want_local.as_str()) && rem == Some(want_remote.as_str()) {
                st.map(str::to_string)
            } else {
                None
            }
        })
    }

    /// Transport wrapper that records whether `poll_shutdown` was called and signals once the
    /// reader parks waiting for peer EOF after receiving at least `response_len` bytes.
    struct ObserveClose<S> {
        inner: S,
        response_len: usize,
        bytes_read: usize,
        waiting_for_fin: Option<tokio::sync::oneshot::Sender<()>>,
        saw_shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for ObserveClose<S> {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let before = buf.filled().len();
            let poll = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
            let added = buf.filled().len() - before;
            self.bytes_read += added;
            if matches!(poll, std::task::Poll::Pending) && self.bytes_read >= self.response_len {
                if let Some(tx) = self.waiting_for_fin.take() {
                    let _ = tx.send(());
                }
            }
            poll
        }
    }

    impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for ObserveClose<S> {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            self.saw_shutdown
                .store(true, std::sync::atomic::Ordering::SeqCst);
            std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    /// When a guest HTTP server honors `Connection: close` and closes right after writing the
    /// response body, `http_get_status_with_close_wait` must not send a client `SHUT_WR` and
    /// must wait for the server's `FIN` before closing so the client socket performs a passive
    /// close instead of entering `TIME_WAIT` in the VM network namespace.
    ///
    /// Coordinated via `ObserveClose` (no timing sleeps): the server drops its socket only
    /// after the client enters its post-body EOF read, or immediately if the client drops the
    /// stream early.
    #[tokio::test]
    async fn http_get_status_passive_closes_without_client_time_wait() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        const RESPONSE: &[u8] =
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK";

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let server_addr = match listener.local_addr().expect("listener addr") {
            std::net::SocketAddr::V4(v4) => v4,
            other => panic!("expected v4 addr, got {other}"),
        };

        let (fin_wait_tx, fin_wait_rx) = tokio::sync::oneshot::channel::<()>();
        let saw_shutdown = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut req = [0u8; 1024];
            let _ = sock.read(&mut req).await;
            sock.write_all(RESPONSE).await.expect("write response");
            // Wait until the client explicitly parks on the post-body EOF read (or drops the
            // connection early, which cancels the sender). No fixed wall-clock sleep.
            let waited_for_fin = fin_wait_rx.await.is_ok();
            drop(sock);
            waited_for_fin
        });

        let stream = tokio::net::TcpStream::connect(server_addr)
            .await
            .expect("connect to loopback server");
        let client_addr = match stream.local_addr().expect("client addr") {
            std::net::SocketAddr::V4(v4) => v4,
            other => panic!("expected v4 addr, got {other}"),
        };
        let observed = ObserveClose {
            inner: stream,
            response_len: RESPONSE.len(),
            bytes_read: 0,
            waiting_for_fin: Some(fin_wait_tx),
            saw_shutdown: std::sync::Arc::clone(&saw_shutdown),
        };

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let status = http_get_status_with_close_wait(
            observed,
            &server_addr.to_string(),
            "/",
            None,
            deadline,
            Duration::from_secs(5),
        )
        .await
        .expect("probe within 5s deadline")
        .expect("http_get_status_with_close_wait");
        assert_eq!(status, hyper::StatusCode::OK);
        let waited_for_fin = server.await.expect("server task");
        assert!(
            !saw_shutdown.load(std::sync::atomic::Ordering::SeqCst),
            "client must not actively half-close (poll_shutdown) before receiving server FIN"
        );
        assert!(
            waited_for_fin,
            "client closed stream before waiting for server FIN"
        );

        // Wait until the loopback FIN/ACK teardown leaves transitional states (01 ESTABLISHED,
        // 04 FIN_WAIT1, 05 FIN_WAIT2, 08 CLOSE_WAIT, 09 LAST_ACK).
        let settle_deadline = Instant::now() + Duration::from_secs(2);
        let final_state = loop {
            let st = tcp_tuple_state(client_addr, server_addr);
            if !matches!(st.as_deref(), Some("01" | "04" | "05" | "08" | "09"))
                || Instant::now() >= settle_deadline
            {
                break st;
            }
            tokio::task::yield_now().await;
        };
        assert_ne!(
            final_state.as_deref(),
            Some("06"),
            "client socket {client_addr} -> {server_addr} entered TIME_WAIT instead of passive close"
        );
    }

    /// If a server ignores `Connection: close` and advertises keep-alive, `http_get_status`
    /// must return immediately without arming `PASSIVE_CLOSE_WAIT`. Uses an in-memory duplex
    /// transport under paused Tokio time so virtual time advances by 0 only if no timeout ran.
    #[tokio::test(start_paused = true)]
    async fn http_get_status_does_not_delay_on_keep_alive_server() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (client, mut server_io) = tokio::io::duplex(1024);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let mut req = [0u8; 1024];
            let _ = server_io.read(&mut req).await;
            server_io
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nOK",
                )
                .await
                .expect("write response");
            let _ = done_rx.await;
            drop(server_io);
        });

        let before = tokio::time::Instant::now();
        let status = http_get_status(client, "127.0.0.1", "/", None)
            .await
            .expect("http_get_status");
        let elapsed = before.elapsed();
        assert_eq!(status, hyper::StatusCode::OK);
        let _ = done_tx.send(());
        server.await.expect("server task");
        assert_eq!(
            elapsed,
            Duration::ZERO,
            "keep-alive response must not enter PASSIVE_CLOSE_WAIT (advanced virtual time by {elapsed:?})"
        );
    }

    /// If a server sends `Connection: close` but never closes the stream, `http_get_status`
    /// bounds the wait to `PASSIVE_CLOSE_WAIT` and still returns the healthy status.
    #[tokio::test(start_paused = true)]
    async fn http_get_status_bounds_passive_close_wait_when_peer_stalls() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (client, mut server_io) = tokio::io::duplex(1024);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let mut req = [0u8; 1024];
            let _ = server_io.read(&mut req).await;
            server_io
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK")
                .await
                .expect("write response");
            let _ = done_rx.await;
            drop(server_io);
        });

        let before = tokio::time::Instant::now();
        let status = http_get_status(client, "127.0.0.1", "/", None)
            .await
            .expect("http_get_status");
        let elapsed = before.elapsed();
        assert_eq!(status, hyper::StatusCode::OK);
        let _ = done_tx.send(());
        server.await.expect("server task");
        assert_eq!(
            elapsed, PASSIVE_CLOSE_WAIT,
            "stalled Connection: close peer should bound wait to PASSIVE_CLOSE_WAIT"
        );
    }

    /// A response that finishes just before the probe deadline must still succeed even if the
    /// server's TCP FIN arrives after the deadline; the optional passive-close wait must not
    /// convert a completed 200 response into a timeout or exceed the deadline.
    #[tokio::test(start_paused = true)]
    async fn completed_probe_near_deadline_is_not_turned_into_timeout() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (client, mut server_io) = tokio::io::duplex(1024);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let mut req = [0u8; 1024];
            let _ = server_io.read(&mut req).await;
            tokio::time::sleep(Duration::from_millis(990)).await;
            server_io
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK")
                .await
                .expect("write response");
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = done_rx.await;
            drop(server_io);
        });

        let started = tokio::time::Instant::now();
        let deadline = started + Duration::from_secs(1);
        let outcome = http_get_status_with_deadline(client, "127.0.0.1", "/", None, deadline).await;
        let elapsed = started.elapsed();
        let _ = done_tx.send(());
        server.await.expect("server task");

        let status = outcome
            .expect("completed 200 response at 990ms must not time out during optional FIN wait")
            .expect("http_get_status_with_deadline");
        assert_eq!(status, hyper::StatusCode::OK);
        assert!(
            elapsed <= Duration::from_secs(1),
            "optional FIN wait exceeded the 1s probe budget ({elapsed:?})"
        );

        // Control: an incomplete response that stalls past the deadline still times out.
        let (client2, mut server_io2) = tokio::io::duplex(1024);
        let (done2_tx, done2_rx) = tokio::sync::oneshot::channel::<()>();
        let server2 = tokio::spawn(async move {
            let mut req = [0u8; 1024];
            let _ = server_io2.read(&mut req).await;
            server_io2
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nO")
                .await
                .expect("write partial response");
            let _ = done2_rx.await;
            drop(server_io2);
        });
        let deadline2 = tokio::time::Instant::now() + Duration::from_secs(1);
        let outcome2 =
            http_get_status_with_deadline(client2, "127.0.0.1", "/", None, deadline2).await;
        let _ = done2_tx.send(());
        server2.await.expect("server2 task");
        assert!(
            outcome2.is_err(),
            "incomplete response past deadline must still time out"
        );
    }

    #[test]
    fn response_promises_close_follows_http_connection_rules() {
        let headers = |vals: &[&str]| {
            let mut map = hyper::HeaderMap::new();
            for v in vals {
                map.append(hyper::header::CONNECTION, v.parse().unwrap());
            }
            map
        };
        assert!(response_promises_close(
            hyper::Version::HTTP_11,
            &headers(&["close"])
        ));
        assert!(response_promises_close(
            hyper::Version::HTTP_11,
            &headers(&["keep-alive, Close"])
        ));
        assert!(!response_promises_close(
            hyper::Version::HTTP_11,
            &headers(&["keep-alive"])
        ));
        assert!(!response_promises_close(
            hyper::Version::HTTP_11,
            &headers(&[])
        ));
        assert!(response_promises_close(
            hyper::Version::HTTP_10,
            &headers(&[])
        ));
        assert!(!response_promises_close(
            hyper::Version::HTTP_10,
            &headers(&["keep-alive"])
        ));
        assert!(response_promises_close(
            hyper::Version::HTTP_10,
            &headers(&["keep-alive", "close"])
        ));
    }
}
