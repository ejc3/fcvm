//! HTTP/WebSocket API server for ComputeSDK integration.
//!
//! `fcvm serve` acts as both the ComputeSDK gateway (sandbox CRUD) and sandbox daemon
//! (exec, files, terminal). The standard `computesdk` TypeScript package connects via
//! gateway mode — no custom TypeScript SDK needed.
//!
//! Gateway endpoints: `/v1/sandboxes/*`
//! Sandbox daemon endpoints: `/s/{id}/*`
//!
//! Each sandbox is one `fcvm podman run` child process, so a sandbox starts the way the
//! CLI starts a VM: it restores from the snapshot cache when the snapshot exists, and
//! boots cold and creates it otherwise. `--no-snapshot` passes `--no-snapshot` to every
//! child. A create returns once the child says its VM is healthy (the container is running),
//! over a pipe of its own (`crate::ready_notice`).

use crate::cli::ServeArgs;
use crate::commands::exec::{run_exec_in_vm_captured, ExecOutput};
use crate::ready_notice::Notice;
use crate::state::{HealthStatus, StateManager, VmState};
use anyhow::{Context, Result};
use axum::extract::{Path, Query, Request, State, WebSocketUpgrade};
use axum::http::{header, HeaderMap, HeaderName, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::future::IntoFuture;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tracing::{error, info, warn};

// ============================================================================
// Server state
// ============================================================================

/// How long a destroy waits for the child to finish its teardown after SIGTERM before
/// it sends SIGKILL.
const STOP_GRACE: Duration = Duration::from_secs(30);

struct SandboxEntry {
    sandbox: SandboxProcess,
    runtime: Option<String>,
    created_at: Timestamp,
    timeout_ms: Option<u64>,
}

struct AppState {
    sandboxes: RwLock<HashMap<String, SandboxEntry>>,
    port: u16,
    /// The fcvm binary every sandbox runs, resolved once at startup.
    fcvm_bin: PathBuf,
    no_snapshot: bool,
    /// How long a create waits for its sandbox to become healthy (`--create-timeout`).
    create_timeout: Duration,
    /// The name of the server's own namespace pool. Without one, a sandbox looks for the
    /// user's shared pool, as any clone does.
    pool: Option<String>,
    /// The pool's namespaces are built for it too.
    rootless_stack: crate::cli::RootlessStack,
    /// `--pull` of every sandbox's `podman run`.
    pull: crate::cli::PullSide,
    host_images: crate::commands::podman::HostImages,
    /// None with `--no-record-write-sets` or `--no-snapshot`.
    write_sets: Option<WriteSetRecordings>,
}

/// The write sets this server records (`storage::write_set`), one at a time and for each
/// snapshot generation once: a recording that failed is not tried again on the same generation.
///
/// A sandbox records its generation's set only when it lives
/// [`crate::storage::write_set::RECORD_AFTER`], and each one that tries starts without a set, so
/// a server of short-lived sandboxes would never have one.
struct WriteSetRecordings {
    seen: std::sync::Mutex<HashSet<(String, uuid::Uuid)>>,
    one_at_a_time: tokio::sync::Semaphore,
    cancel: tokio_util::sync::CancellationToken,
}

/// How much longer than its VM's budget to become healthy a recording may take: a hang guard.
const RECORDING_GUARD: Duration = Duration::from_secs(60);

impl WriteSetRecordings {
    fn new() -> Self {
        Self {
            seen: Default::default(),
            one_at_a_time: tokio::sync::Semaphore::new(1),
            cancel: Default::default(),
        }
    }

    /// Whether this is the first sandbox to start from the generation.
    fn first_seen(&self, name: &str, generation: uuid::Uuid) -> bool {
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        seen.insert((name.to_string(), generation))
    }

    /// Ends a recording that is running, and waits until it is gone.
    async fn stop(&self) {
        self.cancel.cancel();
        let _ = self.one_at_a_time.acquire().await;
    }
}

/// The write set of the installed generation of `name`.
fn write_set_of(name: &str) -> Result<crate::storage::write_set::Target> {
    crate::storage::write_set::Target::installed(&crate::paths::snapshot_dir().join(name))
}

/// The restore that records `snapshot`'s write set and stops.
fn record_write_set_command(state: &AppState, snapshot: &str) -> tokio::process::Command {
    let name = format!("write-set-{}", std::process::id());
    let mut command = super::podman::restore_probe_command(&state.fcvm_bin, snapshot, &name);
    if let Some(pool) = &state.pool {
        command.env(crate::netpool::proto::NAME_ENV, pool);
    }
    command
        .args(["--record-write-set", "--publish"])
        .arg(super::snapshot::PUBLISH_NONE)
        .args(["--rootless-stack", state.rootless_stack.name()]);
    command
}

/// Records the write set of the snapshot a new sandbox started from, in the background. The
/// sandbox is already answered for, and a failure changes nothing for later ones.
fn record_write_set(state: &SharedState, vm: &VmState) {
    let (Some(recordings), Some(name), Some(generation)) = (
        &state.write_sets,
        vm.config.snapshot_name.clone(),
        vm.config.snapshot_generation,
    ) else {
        return;
    };
    if !recordings.first_seen(&name, generation) {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        let Some(recordings) = &state.write_sets else {
            return;
        };
        let Ok(_turn) = recordings.one_at_a_time.acquire().await else {
            return;
        };
        if recordings.cancel.is_cancelled() {
            return;
        }
        let recorded = async {
            if !write_set_of(&name)?.unrecorded() {
                return Ok(());
            }
            let guard = state.create_timeout + RECORDING_GUARD;
            let mut command = record_write_set_command(&state, &name);
            super::podman::run_recording(&mut command, guard, &recordings.cancel).await?;
            let target = write_set_of(&name)?;
            anyhow::ensure!(!target.unrecorded(), "the recording restore left none");
            info!(snapshot = %name, recorded = target.recorded().is_some(),
                "Recorded the write set of the sandboxes' snapshot");
            Ok(())
        };
        match recorded.await {
            Err(e) if !recordings.cancel.is_cancelled() => {
                warn!(snapshot = %name, error = %format!("{e:#}"),
                    "Could not record the write set of the sandboxes' snapshot")
            }
            _ => {}
        }
    });
}

type SharedState = Arc<AppState>;

/// An `fcvm podman run` child process. Dropping it while the child is unreaped stops it
/// (SIGTERM, then SIGKILL after `STOP_GRACE`) on a task of its own, so a create abandoned by
/// its client, or a sandbox the server never stopped, does not leave a VM behind. If this
/// process dies, the kernel SIGKILLs the child (`sandbox_command`). The child's own children
/// (VMM, namespace holder, pasta) carry their own parent-death signals, so the VM goes with it.
struct ChildGuard {
    child: Option<tokio::process::Child>,
}

impl ChildGuard {
    fn new(child: tokio::process::Child) -> Self {
        Self { child: Some(child) }
    }

    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        match self.child.as_mut() {
            Some(child) => child.wait().await,
            None => Err(std::io::Error::other("sandbox child already stopped")),
        }
    }

    /// Whether the child has exited; reaps it if so.
    fn exited(&mut self) -> bool {
        match self.child.as_mut() {
            Some(child) => !matches!(child.try_wait(), Ok(None)),
            None => true,
        }
    }

    /// SIGTERM, then SIGKILL after `STOP_GRACE`, and reap.
    async fn stop(&mut self) -> Result<std::process::ExitStatus> {
        match self.child.as_mut() {
            Some(child) => stop_child(child).await,
            None => anyhow::bail!("sandbox child already stopped"),
        }
    }
}

/// SIGTERM, then SIGKILL after `STOP_GRACE`, and reap. The SIGKILL matters: a SIGTERM that
/// reaches `fcvm podman run` before a cache hit's restore has installed its own handlers is
/// not acted on.
async fn stop_child(child: &mut tokio::process::Child) -> Result<std::process::ExitStatus> {
    if let Some(pid) = child.id() {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid as i32),
            nix::sys::signal::Signal::SIGTERM,
        );
    }
    match tokio::time::timeout(STOP_GRACE, child.wait()).await {
        Ok(status) => Ok(status?),
        Err(_) => {
            warn!(pid = ?child.id(), "sandbox did not exit after SIGTERM; sending SIGKILL");
            child.start_kill()?;
            Ok(child.wait().await?)
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        if child.id().is_none() {
            return;
        }
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move {
                    let _ = stop_child(&mut child).await;
                });
            }
            Err(_) => {
                let _ = child.start_kill();
            }
        }
    }
}

/// A healthy sandbox: its child and what its state file recorded.
struct SandboxProcess {
    child: ChildGuard,
    vm_id: String,
    name: String,
    vsock_socket_path: PathBuf,
}

impl SandboxProcess {
    async fn state(&self) -> Result<VmState> {
        StateManager::new(crate::paths::state_dir())
            .load_state(&self.vm_id)
            .await
    }

    async fn stop(&mut self) -> Result<std::process::ExitStatus> {
        self.child.stop().await
    }
}

// ============================================================================
// Request/Response types
// ============================================================================

#[derive(Deserialize)]
struct CreateSandboxRequest {
    runtime: Option<String>,
    image: Option<String>,
    name: Option<String>,
    cpu: Option<u8>,
    #[serde(alias = "memoryMib")]
    memory_mib: Option<u32>,
    timeout_ms: Option<u64>,
    env: Option<HashMap<String, String>>,
    labels: Option<HashMap<String, String>>,
    /// What the container runs, in place of an idle loop. It is running, with what it has
    /// loaded in memory, in the startup snapshot later sandboxes are restored from.
    command: Option<String>,
    /// The URL that says the command is ready, as `podman run --health-check` takes it. The
    /// startup snapshot is taken once it answers.
    #[serde(alias = "healthCheck")]
    health_check: Option<String>,
}

#[derive(Serialize)]
struct GatewayResponse<T: Serialize> {
    success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl<T: Serialize> GatewayResponse<T> {
    fn ok(data: T) -> Json<Self> {
        Json(Self {
            success: true,
            data: Some(data),
            error: None,
        })
    }
}

fn gateway_error(status: StatusCode, msg: impl Into<String>) -> Response {
    let body = serde_json::json!({
        "success": false,
        "error": msg.into(),
    });
    (status, Json(body)).into_response()
}

#[derive(Serialize)]
struct SandboxInfo {
    #[serde(rename = "sandboxId")]
    sandbox_id: String,
    url: String,
    token: String,
    provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
}

#[derive(Deserialize)]
struct RunCodeRequest {
    code: String,
    language: Option<String>,
}

#[derive(Serialize)]
struct RunCodeResponse {
    data: RunCodeData,
}

#[derive(Serialize)]
struct RunCodeData {
    output: String,
    exit_code: i32,
    language: String,
}

#[derive(Deserialize)]
struct RunCommandRequest {
    command: String,
    cwd: Option<String>,
    env: Option<HashMap<String, String>>,
}

#[derive(Serialize)]
struct RunCommandResponse {
    message: String,
    data: RunCommandData,
}

#[derive(Serialize)]
struct RunCommandData {
    command: String,
    stdout: String,
    stderr: String,
    exit_code: i32,
    duration_ms: u64,
}

#[derive(Deserialize)]
struct FilesQuery {
    path: Option<String>,
}

#[derive(Serialize)]
struct FileInfo {
    name: String,
    #[serde(rename = "type")]
    file_type: String,
    is_dir: bool,
    size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    modified_at: Option<String>,
}

#[derive(Deserialize)]
struct CreateFileRequest {
    path: String,
    content: String,
    #[serde(default)]
    encoding: Option<String>,
}

#[derive(Deserialize)]
struct CreateTerminalRequest {
    #[allow(dead_code)]
    shell: Option<String>,
}

// ============================================================================
// Runtime mapping
// ============================================================================

fn runtime_to_image(runtime: &str) -> &str {
    match runtime {
        "python" | "python3" => "python:3.12-slim",
        "node" | "nodejs" => "node:22-slim",
        "ruby" => "ruby:3.3-slim",
        "go" | "golang" => "golang:1.23-alpine",
        other => other,
    }
}

fn runtime_to_language(runtime: &str) -> &str {
    match runtime {
        "python" | "python3" => "python",
        "node" | "nodejs" => "javascript",
        "ruby" => "ruby",
        "go" | "golang" => "go",
        other => other,
    }
}

fn build_go_run_command(code: &str) -> Vec<String> {
    let delimiter = format!("FCVM_GO_{}", uuid::Uuid::new_v4().simple());
    let script = format!(
        "tmp=$(mktemp /tmp/fcvm-go-XXXXXX.go) && cat > \"$tmp\" << '{}'\n{}\n{}\ngo run \"$tmp\"\nstatus=$?\nrm -f \"$tmp\"\nexit $status",
        delimiter, code, delimiter
    );
    vec!["sh".into(), "-c".into(), script]
}

fn language_to_run_command(language: &str, code: &str) -> Vec<String> {
    match language {
        "python" | "python3" => vec!["python3".into(), "-c".into(), code.into()],
        "javascript" | "node" | "nodejs" => vec!["node".into(), "-e".into(), code.into()],
        "ruby" => vec!["ruby".into(), "-e".into(), code.into()],
        "go" | "golang" => build_go_run_command(code),
        _ => vec!["sh".into(), "-c".into(), code.into()],
    }
}

fn ensure_exec_succeeded(operation: &str, output: &ExecOutput) -> std::result::Result<(), String> {
    if output.exit_code == 0 {
        return Ok(());
    }

    let detail = if !output.stderr.trim().is_empty() {
        output.stderr.trim()
    } else if !output.stdout.trim().is_empty() {
        output.stdout.trim()
    } else {
        "command failed without output"
    };

    Err(format!(
        "Failed to {}: {} (exit code {})",
        operation, detail, output.exit_code
    ))
}

// ============================================================================
// Helper: get sandbox exec target (vsock path + vm_id)
// ============================================================================

/// Resolve a sandbox id to its exec target: the vsock socket path plus the
/// vm_id whose persisted `vsock_epoch` guards exec sessions against the
/// snapshot-pause orphan mode (see `commands::exec::SnapshotOrphanGuard`).
async fn get_exec_target(
    state: &SharedState,
    id: &str,
) -> std::result::Result<(std::path::PathBuf, String), Response> {
    let sandboxes = state.sandboxes.read().await;
    let entry = sandboxes
        .get(id)
        .ok_or_else(|| gateway_error(StatusCode::NOT_FOUND, format!("Sandbox {} not found", id)))?;
    Ok((
        entry.sandbox.vsock_socket_path.clone(),
        entry.sandbox.vm_id.clone(),
    ))
}

fn sandbox_url(port: u16, id: &str) -> String {
    format!("http://localhost:{}/s/{}", port, id)
}

// ============================================================================
// Gateway handlers
// ============================================================================

/// `KEY=VALUE` strings sorted by key. The environment is part of the snapshot key, in the
/// order given, and a HashMap iterates in a different order for every request: unsorted,
/// two identical requests could miss each other's snapshot.
fn key_value_flags(map: HashMap<String, String>) -> Vec<String> {
    let mut pairs: Vec<(String, String)> = map.into_iter().collect();
    pairs.sort();
    pairs
        .into_iter()
        .map(|(k, v)| format!("{}={}", k, v))
        .collect()
}

/// What a sandbox runs when its request names no command: nothing, until it is used by exec.
const IDLE_COMMAND: &str = "sh -c 'while :; do sleep 3600; done'";

/// The `fcvm podman run` arguments for one sandbox.
#[allow(clippy::too_many_arguments)]
fn podman_run_args(
    name: &str,
    image: &str,
    cpu: u8,
    mem_mib: u32,
    env: &[String],
    labels: &[String],
    command: Option<&str>,
    health_check: Option<&str>,
    no_snapshot: bool,
    pull: crate::cli::PullSide,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "podman".into(),
        "run".into(),
        "--name".into(),
        name.into(),
        "--cpu".into(),
        cpu.to_string(),
        "--mem".into(),
        mem_mib.to_string(),
        "--network".into(),
        "rootless".into(),
        // Sandboxes of one image are identical by design, so a create restores the
        // container already running rather than starting it in the guest.
        "--startup-snapshot".into(),
        // A sandbox is used by exec.
        "--ready-exec".into(),
    ];
    if no_snapshot {
        args.push("--no-snapshot".into());
    }
    if pull == crate::cli::PullSide::Host {
        args.extend(["--pull".into(), "host".into()]);
    }
    for e in env {
        args.push("--env".into());
        args.push(e.clone());
    }
    for l in labels {
        args.push("--label".into());
        args.push(l.clone());
    }
    if let Some(url) = health_check {
        args.push("--health-check".into());
        args.push(url.into());
    }
    // One argument, so that a command that starts with a dash is not read as a flag.
    args.push(format!("--cmd={}", command.unwrap_or(IDLE_COMMAND)));
    args.push(image.into());
    args
}

/// The `fcvm podman run` of one sandbox. It has no `pre_exec` hook, so std starts it with
/// `posix_spawn`: a fork copies this server's page tables under a lock, and the forks of a
/// burst of creates ran one after another. The child arms its parent-death signal itself.
/// SIGKILL, because nothing is left to escalate after this process is gone, and a SIGTERM
/// that lands before a cache hit's restore installs its own handlers is not acted on. tokio
/// spawns from a runtime worker thread, which lives as long as the runtime, so the signal is
/// not sent early by a thread exiting.
fn sandbox_command(
    fcvm_bin: &std::path::Path,
    pool: Option<&str>,
    rootless_stack: crate::cli::RootlessStack,
    args: &[String],
    ready_notice: std::process::Stdio,
) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(fcvm_bin);
    if let Some(pool) = pool {
        command.env(crate::netpool::proto::NAME_ENV, pool);
    }
    command
        .args(args)
        .env(
            crate::utils::EXIT_WITH_PARENT_ENV,
            crate::utils::kill_with_parent(),
        )
        .env(crate::ready_notice::NOTICE_ENV, "1")
        .env("FCVM_ROOTLESS_STACK", rootless_stack.name())
        .stdin(ready_notice)
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit());
    command
}

/// Whether the state a child reported makes a sandbox. The child is looked at once more: it
/// can have written Healthy and exited since, and a create would then answer `ready` for a
/// sandbox the reaper drops at its next tick. It can still exit right after this.
fn accept_notice(vm: &VmState, child: &mut ChildGuard) -> Result<(), String> {
    if vm.health_status != HealthStatus::Healthy {
        return Err(format!(
            "the container stopped (exit code {:?})",
            vm.exit_code
        ));
    }
    if let Some(Ok(Some(status))) = child.child.as_mut().map(|child| child.try_wait()) {
        return Err(format!(
            "fcvm podman run exited before the sandbox was ready: {status}"
        ));
    }
    Ok(())
}

async fn create_sandbox(
    State(state): State<SharedState>,
    Json(req): Json<CreateSandboxRequest>,
) -> Response {
    let image = match (&req.runtime, &req.image) {
        (Some(runtime), _) => runtime_to_image(runtime).to_string(),
        (_, Some(image)) => image.clone(),
        (None, None) => "python:3.12-slim".to_string(), // default to python
    };

    let runtime = req.runtime.clone().or_else(|| Some("python".to_string()));
    let name = req
        .name
        .unwrap_or_else(|| format!("csdk-{}", &uuid::Uuid::new_v4().to_string()[..8]));

    // Each of these goes to `fcvm podman run` as an argument of its own. The parser reads one
    // that starts with a dash as a flag, and the create would answer only the exit status.
    if let Err(e) = crate::state::validate_vm_name(&name) {
        return gateway_error(StatusCode::BAD_REQUEST, format!("Invalid name: {e}"));
    }
    if image.starts_with('-') {
        return gateway_error(StatusCode::BAD_REQUEST, "Invalid image: starts with a dash");
    }
    if req.labels.iter().flatten().any(|(k, _)| k.starts_with('-')) {
        return gateway_error(
            StatusCode::BAD_REQUEST,
            "Invalid label key: starts with a dash",
        );
    }

    let env_map = req.env.unwrap_or_default();
    for k in env_map.keys() {
        if !is_valid_env_key(k) {
            return gateway_error(
                StatusCode::BAD_REQUEST,
                format!(
                    "Invalid environment variable name: '{}'. \
                     Keys must match [a-zA-Z_][a-zA-Z0-9_]*.",
                    k
                ),
            );
        }
    }
    if let Some(url) = &req.health_check {
        if let Err(e) = crate::health::parse_health_check_url(url) {
            return gateway_error(StatusCode::BAD_REQUEST, format!("{e:#}"));
        }
    }
    if let Some(command) = &req.command {
        if let Err(e) = crate::commands::podman::split_cmd(command) {
            return gateway_error(StatusCode::BAD_REQUEST, format!("Invalid command: {e}"));
        }
    }
    let env = key_value_flags(env_map);
    let labels = key_value_flags(req.labels.unwrap_or_default());
    let args = podman_run_args(
        &name,
        &image,
        req.cpu.unwrap_or(2),
        req.memory_mib.unwrap_or(2048),
        &env,
        &labels,
        req.command.as_deref(),
        req.health_check.as_deref(),
        state.no_snapshot,
        state.pull,
    );

    info!(name = %name, no_snapshot = state.no_snapshot, "Creating sandbox");

    // One deadline for the lookup and the VM.
    let deadline = tokio::time::Instant::now() + state.create_timeout;
    let host_image = if crate::commands::podman::image_comes_from_host(&image, state.pull) {
        match tokio::time::timeout_at(deadline, state.host_images.find(&image)).await {
            Ok(found) => found,
            Err(_) => {
                warn!(name = %name, image = %image, "the host's podman did not answer");
                return gateway_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!(
                        "Failed to create sandbox: the host's podman did not answer within {}s",
                        state.create_timeout.as_secs()
                    ),
                );
            }
        }
    } else {
        None
    };
    let started = crate::ready_notice::channel().and_then(|(notice, stdin)| {
        let mut command = sandbox_command(
            &state.fcvm_bin,
            state.pool.as_deref(),
            state.rootless_stack,
            &args,
            stdin,
        );
        if let Some(found) = &host_image {
            command.env(
                crate::commands::podman::HOST_IMAGE_ENV,
                crate::commands::podman::host_image_env(&image, found)?,
            );
        }
        let child = command.spawn().context("starting fcvm podman run")?;
        Ok((ChildGuard::new(child), notice))
    });
    let (mut child, notice) = match started {
        Ok(started) => started,
        Err(e) => {
            let e = format!("{e:#}");
            error!(error = %e, "Failed to start fcvm podman run");
            return gateway_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to create sandbox: {}", e),
            );
        }
    };

    // A child that goes without a state has exited, or is about to: its status says more, and
    // the failure it sent says why. If this future is dropped (the client went away), the
    // child guard drops with it and the child gets SIGTERM. `biased`: a child that reported
    // and then exited has reported.
    let mut heard = std::pin::pin!(notice.received());
    let (mut said, status) = tokio::select! {
        biased;
        said = &mut heard => (Some(said), None),
        status = child.wait() => {
            // The child has exited, so what it wrote is all there.
            let said = tokio::time::timeout(std::time::Duration::from_secs(1), heard).await;
            (said.ok(), Some(status))
        }
        _ = tokio::time::sleep_until(deadline) => (None, None),
    };
    if let Some(Err(e)) = &said {
        warn!(name = %name, error = %format!("{e:#}"), "waiting for the sandbox");
    }
    let (vm, failure) = match said.take() {
        Some(Ok(Some(Notice::State(vm)))) => (Some(*vm), None),
        Some(Ok(Some(Notice::Failed(failure)))) => (None, Some(failure)),
        _ => (None, None),
    };
    let Some(vm) = vm else {
        let status = match status {
            Some(status) => Some(status),
            None => tokio::time::timeout_at(deadline, child.wait()).await.ok(),
        };
        if let Some(status) = status {
            let mut detail = match status {
                Ok(status) => {
                    format!("fcvm podman run exited before the sandbox was ready: {status}")
                }
                Err(e) => format!("waiting for fcvm podman run: {e}"),
            };
            if let Some(failure) = failure {
                detail = format!("{detail}: {failure}");
            }
            error!(name = %name, "{}", detail);
            return gateway_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to create sandbox: {detail}"),
            );
        }
        warn!(name = %name, "Sandbox did not become healthy within {:?}", state.create_timeout);
        let _ = child.stop().await;
        let mut detail = format!("not healthy within {}s", state.create_timeout.as_secs());
        if let Some(failure) = failure {
            detail = format!("{detail}: {failure}");
        }
        return gateway_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to create sandbox: {detail}"),
        );
    };
    if let Err(detail) = accept_notice(&vm, &mut child) {
        let _ = child.stop().await;
        return gateway_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to create sandbox: {detail}"),
        );
    }
    let Some(vsock_socket_path) = vm.config.vsock_socket_path.clone() else {
        let _ = child.stop().await;
        return gateway_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to create sandbox: its state records no vsock socket",
        );
    };

    let sandbox_id = vm.vm_id.clone();
    let url = sandbox_url(state.port, &sandbox_id);

    let entry = SandboxEntry {
        sandbox: SandboxProcess {
            child,
            vm_id: sandbox_id.clone(),
            name: name.clone(),
            vsock_socket_path,
        },
        runtime,
        created_at: Timestamp::now(),
        timeout_ms: req.timeout_ms,
    };

    state
        .sandboxes
        .write()
        .await
        .insert(sandbox_id.clone(), entry);

    info!(
        sandbox_id = %sandbox_id,
        snapshot = ?vm.config.snapshot_name,
        "Sandbox created"
    );
    record_write_set(&state, &vm);

    let info = SandboxInfo {
        sandbox_id,
        url,
        token: "local".to_string(),
        provider: "fcvm".to_string(),
        status: Some("ready".to_string()),
        name: Some(name),
    };

    GatewayResponse::ok(info).into_response()
}

async fn list_sandboxes(State(state): State<SharedState>) -> Response {
    let sandboxes = state.sandboxes.read().await;
    let list: Vec<SandboxInfo> = sandboxes
        .iter()
        .map(|(id, entry)| SandboxInfo {
            sandbox_id: id.clone(),
            url: sandbox_url(state.port, id),
            token: "local".to_string(),
            provider: "fcvm".to_string(),
            status: None,
            name: Some(entry.sandbox.name.clone()),
        })
        .collect();
    GatewayResponse::ok(list).into_response()
}

async fn get_sandbox(State(state): State<SharedState>, Path(id): Path<String>) -> Response {
    let sandboxes = state.sandboxes.read().await;
    let entry = match sandboxes.get(&id) {
        Some(e) => e,
        None => return gateway_error(StatusCode::NOT_FOUND, format!("Sandbox {} not found", id)),
    };

    let status = match entry.sandbox.state().await {
        Ok(s) => format!("{:?}", s.health_status).to_lowercase(),
        Err(_) => "unknown".to_string(),
    };

    let info = SandboxInfo {
        sandbox_id: id.clone(),
        url: sandbox_url(state.port, &id),
        token: "local".to_string(),
        provider: "fcvm".to_string(),
        status: Some(status),
        name: Some(entry.sandbox.name.clone()),
    };

    GatewayResponse::ok(info).into_response()
}

async fn destroy_sandbox(State(state): State<SharedState>, Path(id): Path<String>) -> Response {
    let mut entry = match state.sandboxes.write().await.remove(&id) {
        Some(e) => e,
        None => return gateway_error(StatusCode::NOT_FOUND, format!("Sandbox {} not found", id)),
    };

    info!(sandbox_id = %id, "Destroying sandbox");

    if let Err(e) = entry.sandbox.stop().await {
        warn!(sandbox_id = %id, error = %e, "Error stopping sandbox");
    }

    let body = serde_json::json!({ "success": true });
    Json(body).into_response()
}

// ============================================================================
// Sandbox daemon handlers
// ============================================================================

async fn health(State(state): State<SharedState>, Path(id): Path<String>) -> Response {
    let sandboxes = state.sandboxes.read().await;
    if !sandboxes.contains_key(&id) {
        return gateway_error(StatusCode::NOT_FOUND, format!("Sandbox {} not found", id));
    }

    let body = serde_json::json!({
        "status": "ok",
        "timestamp": Timestamp::now().to_string(),
    });
    Json(body).into_response()
}

async fn ready(State(state): State<SharedState>, Path(id): Path<String>) -> Response {
    let sandboxes = state.sandboxes.read().await;
    let entry = match sandboxes.get(&id) {
        Some(e) => e,
        None => return gateway_error(StatusCode::NOT_FOUND, format!("Sandbox {} not found", id)),
    };

    let healthy = match entry.sandbox.state().await {
        Ok(s) => s.health_status == HealthStatus::Healthy,
        Err(_) => false,
    };

    let body = serde_json::json!({
        "ready": healthy,
        "healthy": healthy,
        "servers": [],
        "overlays": [],
    });
    Json(body).into_response()
}

async fn run_code(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(req): Json<RunCodeRequest>,
) -> Response {
    let (vsock_path, vm_id, language) = {
        let sandboxes = state.sandboxes.read().await;
        let entry = match sandboxes.get(&id) {
            Some(e) => e,
            None => {
                return gateway_error(StatusCode::NOT_FOUND, format!("Sandbox {} not found", id))
            }
        };
        let lang = req.language.clone().unwrap_or_else(|| {
            entry
                .runtime
                .as_deref()
                .map(runtime_to_language)
                .unwrap_or("python")
                .to_string()
        });
        (
            entry.sandbox.vsock_socket_path.clone(),
            entry.sandbox.vm_id.clone(),
            lang,
        )
    };

    let cmd = language_to_run_command(&language, &req.code);

    let output = match run_exec_in_vm_captured(&vsock_path, &cmd, true, &vm_id).await {
        Ok(o) => o,
        Err(e) => {
            return gateway_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Exec failed: {}", e),
            );
        }
    };

    let combined = if output.stderr.is_empty() {
        output.stdout.clone()
    } else if output.stdout.is_empty() {
        output.stderr.clone()
    } else {
        format!("{}{}", output.stdout, output.stderr)
    };

    let resp = RunCodeResponse {
        data: RunCodeData {
            output: combined,
            exit_code: output.exit_code,
            language,
        },
    };
    Json(resp).into_response()
}

async fn run_command(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(req): Json<RunCommandRequest>,
) -> Response {
    let (vsock_path, vm_id) = match get_exec_target(&state, &id).await {
        Ok(target) => target,
        Err(e) => return e,
    };

    let shell_cmd = match build_shell_command(&req.command, req.cwd.as_deref(), req.env.as_ref()) {
        Ok(cmd) => cmd,
        Err(msg) => return gateway_error(StatusCode::BAD_REQUEST, msg),
    };
    let start = std::time::Instant::now();

    let output = match run_exec_in_vm_captured(&vsock_path, &shell_cmd, true, &vm_id).await {
        Ok(o) => o,
        Err(e) => {
            return gateway_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Exec failed: {}", e),
            );
        }
    };

    let duration_ms = start.elapsed().as_millis() as u64;

    let resp = RunCommandResponse {
        message: "Command executed".to_string(),
        data: RunCommandData {
            command: req.command,
            stdout: output.stdout,
            stderr: output.stderr,
            exit_code: output.exit_code,
            duration_ms,
        },
    };
    Json(resp).into_response()
}

/// Validate that an environment variable key contains only safe characters
/// (`[a-zA-Z_][a-zA-Z0-9_]*`), preventing shell injection via crafted keys.
fn is_valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn build_shell_command(
    command: &str,
    cwd: Option<&str>,
    env: Option<&HashMap<String, String>>,
) -> std::result::Result<Vec<String>, String> {
    let mut parts = String::new();
    if let Some(dir) = cwd {
        parts.push_str(&format!("cd '{}' && ", dir.replace('\'', "'\\''")));
    }
    if let Some(vars) = env {
        for (k, v) in vars {
            if !is_valid_env_key(k) {
                return Err(format!(
                    "Invalid environment variable name: '{}'. \
                     Keys must match [a-zA-Z_][a-zA-Z0-9_]*.",
                    k
                ));
            }
            parts.push_str(&format!("export {}='{}'; ", k, v.replace('\'', "'\\''")));
        }
    }
    parts.push_str(command);
    Ok(vec!["sh".into(), "-c".into(), parts])
}

// ============================================================================
// File operation handlers
// ============================================================================

async fn list_files(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Query(query): Query<FilesQuery>,
) -> Response {
    let (vsock_path, vm_id) = match get_exec_target(&state, &id).await {
        Ok(target) => target,
        Err(e) => return e,
    };

    let path = query.path.as_deref().unwrap_or("/");

    // Use stat to get file info in a parseable format
    // Use printf to produce real tab characters (stat --format doesn't interpret \t)
    let cmd = vec![
        "sh".into(),
        "-c".into(),
        format!(
            "for f in '{}'/*; do [ -e \"$f\" ] && stat --printf='%n\\t%F\\t%s\\t%Y\\n' \"$f\" 2>/dev/null; done",
            path.replace('\'', "'\\''")
        ),
    ];

    let output = match run_exec_in_vm_captured(&vsock_path, &cmd, true, &vm_id).await {
        Ok(o) => o,
        Err(e) => {
            return gateway_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to list files: {}", e),
            );
        }
    };

    let files: Vec<FileInfo> = output
        .stdout
        .lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() >= 4 {
                let name = std::path::Path::new(parts[0])
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| parts[0].to_string());
                let is_dir = parts[1].contains("directory");
                let file_type = if is_dir { "directory" } else { "file" }.to_string();
                let size = parts[2].parse().unwrap_or(0);
                let modified_at = parts[3]
                    .parse::<i64>()
                    .ok()
                    .and_then(|ts| jiff::Timestamp::from_second(ts).ok())
                    .map(|dt| dt.to_string());
                Some(FileInfo {
                    name,
                    file_type,
                    is_dir,
                    size,
                    modified_at,
                })
            } else {
                None
            }
        })
        .collect();

    let body = serde_json::json!({
        "message": "Files listed",
        "data": {
            "files": files,
            "path": path,
        }
    });
    Json(body).into_response()
}

async fn create_file(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(req): Json<CreateFileRequest>,
) -> Response {
    let (vsock_path, vm_id) = match get_exec_target(&state, &id).await {
        Ok(target) => target,
        Err(e) => return e,
    };

    // Create parent directory and write file
    let dir = std::path::Path::new(&req.path)
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| "/".to_string());

    let is_base64 = req.encoding.as_deref() == Some("base64");

    let write_cmd = if is_base64 {
        format!(
            "mkdir -p '{}' && echo '{}' | base64 -d > '{}'",
            dir.replace('\'', "'\\''"),
            req.content.replace('\'', "'\\''"),
            req.path.replace('\'', "'\\''"),
        )
    } else {
        // Use a randomized heredoc delimiter to prevent content injection
        let delimiter = format!("FCVM_EOF_{}", uuid::Uuid::new_v4().simple());
        format!(
            "mkdir -p '{}' && cat > '{}' << '{}'\n{}\n{}",
            dir.replace('\'', "'\\''"),
            req.path.replace('\'', "'\\''"),
            delimiter,
            req.content,
            delimiter,
        )
    };

    let cmd = vec!["sh".into(), "-c".into(), write_cmd];

    let output = match run_exec_in_vm_captured(&vsock_path, &cmd, true, &vm_id).await {
        Ok(o) => o,
        Err(e) => {
            return gateway_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to write file: {}", e),
            );
        }
    };
    if let Err(message) = ensure_exec_succeeded("write file", &output) {
        return gateway_error(StatusCode::INTERNAL_SERVER_ERROR, message);
    }

    let body = serde_json::json!({
        "message": "File created",
        "data": {
            "file": {
                "name": std::path::Path::new(&req.path).file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default(),
                "type": "file",
                "path": req.path,
            }
        }
    });
    (StatusCode::CREATED, Json(body)).into_response()
}

async fn read_file(
    State(state): State<SharedState>,
    Path((id, file_path)): Path<(String, String)>,
) -> Response {
    let (vsock_path, vm_id) = match get_exec_target(&state, &id).await {
        Ok(target) => target,
        Err(e) => return e,
    };

    let decoded_path = percent_encoding::percent_decode_str(&file_path).decode_utf8_lossy();
    let abs_path = if decoded_path.starts_with('/') {
        decoded_path.to_string()
    } else {
        format!("/{}", decoded_path)
    };

    let cmd = vec![
        "sh".into(),
        "-c".into(),
        format!("cat '{}'", abs_path.replace('\'', "'\\''")),
    ];

    let output = match run_exec_in_vm_captured(&vsock_path, &cmd, true, &vm_id).await {
        Ok(o) => o,
        Err(e) => {
            return gateway_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to read file: {}", e),
            );
        }
    };

    if output.exit_code != 0 {
        return gateway_error(
            StatusCode::NOT_FOUND,
            format!("File not found: {}", abs_path),
        );
    }

    let body = serde_json::json!({
        "message": "File read",
        "data": {
            "content": output.stdout,
            "path": abs_path,
            "encoding": "utf-8",
        }
    });
    Json(body).into_response()
}

async fn file_exists(
    State(state): State<SharedState>,
    Path((id, file_path)): Path<(String, String)>,
) -> Response {
    let (vsock_path, vm_id) = match get_exec_target(&state, &id).await {
        Ok(target) => target,
        Err(e) => return e,
    };

    let decoded_path = percent_encoding::percent_decode_str(&file_path).decode_utf8_lossy();
    let abs_path = if decoded_path.starts_with('/') {
        decoded_path.to_string()
    } else {
        format!("/{}", decoded_path)
    };

    let cmd = vec![
        "sh".into(),
        "-c".into(),
        format!("test -e '{}'", abs_path.replace('\'', "'\\''")),
    ];

    let output = match run_exec_in_vm_captured(&vsock_path, &cmd, true, &vm_id).await {
        Ok(o) => o,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };

    if output.exit_code == 0 {
        StatusCode::OK.into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

async fn delete_file(
    State(state): State<SharedState>,
    Path((id, file_path)): Path<(String, String)>,
) -> Response {
    let (vsock_path, vm_id) = match get_exec_target(&state, &id).await {
        Ok(target) => target,
        Err(e) => return e,
    };

    let decoded_path = percent_encoding::percent_decode_str(&file_path).decode_utf8_lossy();
    let abs_path = if decoded_path.starts_with('/') {
        decoded_path.to_string()
    } else {
        format!("/{}", decoded_path)
    };

    let cmd = vec![
        "sh".into(),
        "-c".into(),
        format!("rm -rf '{}'", abs_path.replace('\'', "'\\''")),
    ];

    if let Err(e) = run_exec_in_vm_captured(&vsock_path, &cmd, true, &vm_id).await {
        return gateway_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to delete file: {}", e),
        );
    }

    StatusCode::NO_CONTENT.into_response()
}

// ============================================================================
// Terminal handlers
// ============================================================================

async fn create_terminal(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(_req): Json<CreateTerminalRequest>,
) -> Response {
    let sandboxes = state.sandboxes.read().await;
    if !sandboxes.contains_key(&id) {
        return gateway_error(StatusCode::NOT_FOUND, format!("Sandbox {} not found", id));
    }

    let terminal_id = uuid::Uuid::new_v4().to_string();

    let body = serde_json::json!({
        "message": "Terminal created",
        "data": {
            "id": terminal_id,
            "pty": true,
            "status": "running",
        }
    });
    (StatusCode::CREATED, Json(body)).into_response()
}

async fn ws_terminal(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    ws: WebSocketUpgrade,
) -> Response {
    let (vsock_path, vm_id) = {
        let sandboxes = state.sandboxes.read().await;
        match sandboxes.get(&id) {
            Some(entry) => (
                entry.sandbox.vsock_socket_path.clone(),
                entry.sandbox.vm_id.clone(),
            ),
            None => {
                return gateway_error(StatusCode::NOT_FOUND, format!("Sandbox {} not found", id));
            }
        }
    };

    ws.on_upgrade(move |socket| ws_terminal_handler(socket, vsock_path, vm_id))
}

async fn ws_terminal_handler(
    mut ws: axum::extract::ws::WebSocket,
    vsock_path: std::path::PathBuf,
    vm_id: String,
) {
    use axum::extract::ws::{CloseFrame, Message as WsMessage};
    use tokio::io::AsyncWriteExt;

    // Exec request for interactive bash
    let exec_req = crate::commands::exec::ExecRequest {
        command: vec!["/bin/bash".into()],
        in_container: true,
        interactive: true,
        tty: true,
        ..Default::default()
    };

    // Connect and complete the exec handshake (request → ACK → GO); the
    // returned stream carries only post-GO TTY frames.
    let (stream, guard) = match crate::commands::exec::start_exec_session_async(
        &vsock_path,
        exec_req,
        &vm_id,
    )
    .await
    {
        Ok(session) => session,
        Err(e) => {
            error!(error = %e, "Failed to start exec session for terminal");
            let _ = ws
                .send(WsMessage::Close(Some(CloseFrame {
                    code: 1011,
                    reason: format!("Failed to connect: {}", e).into(),
                })))
                .await;
            return;
        }
    };

    let (mut vsock_read, mut vsock_write) = stream.into_split();

    // Bridge WS ↔ vsock
    // Use a channel for vsock→WS since we can't hold &mut to both ws and vsock in select!
    //
    // The guest speaks the framed exec protocol (see exec-proto): terminal output
    // arrives as Data frames and the session ends with an Exit (or Error) frame.
    // Decode frames here and forward only payload bytes to the WebSocket client,
    // so frame headers and control messages never reach the terminal stream.
    let (vsock_tx, mut vsock_rx) = tokio::sync::mpsc::channel::<exec_proto::Message>(32);

    // Spawn task to decode exec-proto frames from the vsock and send them to the
    // channel. The terminal deliberately has NO overall inactivity timeout — an
    // idle shell stays open for hours. The only bounded case is the
    // snapshot-pause orphan: whenever the vsock has been idle for the epoch
    // poll interval, the session's SnapshotOrphanGuard is consulted, and an
    // epoch change ends the session loudly (same watcher as the blocking exec
    // paths, adapted to async).
    let reader_task = tokio::spawn(async move {
        loop {
            // select! on the PINNED read future: a poll tick does NOT cancel
            // the in-progress frame read, so partial frame bytes are never
            // lost (Message::read_from_async is not cancel-safe mid-frame).
            let result = {
                let read_fut = exec_proto::Message::read_from_async(&mut vsock_read);
                tokio::pin!(read_fut);
                loop {
                    tokio::select! {
                        res = &mut read_fut => break res,
                        // Fresh sleep each iteration: ticks only while the read
                        // stays pending, i.e. while the vsock is idle.
                        () = tokio::time::sleep(
                            crate::commands::exec::EXEC_EPOCH_POLL_INTERVAL
                        ) => {
                            // One tiny synchronous state-file read every ~2s of
                            // idle time (see SnapshotOrphanGuard::check) — not
                            // worth a spawn_blocking round-trip.
                            if let Err(orphan) = guard.check() {
                                break Err(std::io::Error::other(orphan));
                            }
                        }
                    }
                }
            };
            match result {
                Ok(msg) => {
                    let session_ended = matches!(
                        msg,
                        exec_proto::Message::Exit(_) | exec_proto::Message::Error(_)
                    );
                    if vsock_tx.send(msg).await.is_err() || session_ended {
                        break;
                    }
                }
                Err(e) => {
                    let is_orphan = e.get_ref().is_some_and(|inner| {
                        inner.is::<crate::commands::exec::ExecOrphanedBySnapshotPause>()
                    });
                    if is_orphan {
                        // Forward the orphan as a terminal Error frame so the
                        // main loop closes the WebSocket with the loud,
                        // snapshot-pause-naming reason instead of a generic
                        // "closed before exit status".
                        error!(error = %e, "terminal session orphaned by a VM snapshot pause");
                        let _ = vsock_tx
                            .send(exec_proto::Message::Error(e.to_string()))
                            .await;
                    } else if e.kind() != std::io::ErrorKind::UnexpectedEof {
                        warn!(error = %e, "terminal vsock protocol error");
                    }
                    break;
                }
            }
        }
    });

    let mut input = TerminalInput::default();

    // Main loop: read from WS and from vsock channel
    loop {
        // Send as much of the waiting input as the guest's window allows.
        while let Some(chunk) = input.next_chunk() {
            if vsock_write
                .write_all(&exec_proto::Message::Stdin(chunk).encode())
                .await
                .is_err()
            {
                reader_task.abort();
                return;
            }
        }

        tokio::select! {
            msg = vsock_rx.recv() => {
                match msg {
                    Some(exec_proto::Message::Data(data)) => {
                        if ws.send(WsMessage::Binary(data.into())).await.is_err() {
                            break;
                        }
                    }
                    Some(exec_proto::Message::Exit(code)) => {
                        let _ = ws
                            .send(WsMessage::Close(Some(CloseFrame {
                                code: 1000,
                                reason: format!("exit code {}", code).into(),
                            })))
                            .await;
                        break;
                    }
                    Some(exec_proto::Message::Error(msg)) => {
                        let _ = ws
                            .send(WsMessage::Close(Some(CloseFrame {
                                code: 1011,
                                reason: format!("terminal error: {}", msg).into(),
                            })))
                            .await;
                        break;
                    }
                    // A PTY session has one output stream, so Stderr does not
                    // occur; forward it rather than lose it if that changes.
                    Some(exec_proto::Message::Stderr(data)) => {
                        if ws.send(WsMessage::Binary(data.into())).await.is_err() {
                            break;
                        }
                    }
                    Some(exec_proto::Message::StdinWindow(bytes)) => input.grant(bytes),
                    // Host-to-guest frames; the guest never sends them.
                    Some(exec_proto::Message::Stdin(_))
                    | Some(exec_proto::Message::StdinEof)
                    | Some(exec_proto::Message::Resize(_)) => {}
                    // vsock closed without an Exit frame
                    None => {
                        let _ = ws
                            .send(WsMessage::Close(Some(CloseFrame {
                                code: 1011,
                                reason: "terminal closed before exit status".to_string().into(),
                            })))
                            .await;
                        break;
                    }
                }
            }
            // Read while input waits for the window too: a closed tab must be
            // seen, or the session and its command would outlive it. Reading
            // stops only while a full buffer waits on a program that is not
            // reading, which pushes back on the browser instead of growing.
            result = ws.recv(), if input.wants_more() => {
                match result {
                    // Binary and text frames alike are the terminal's input.
                    Some(Ok(WsMessage::Binary(data))) => input.offer(&data),
                    Some(Ok(WsMessage::Text(text))) => input.offer(text.as_bytes()),
                    Some(Ok(WsMessage::Close(_))) | None => break,
                    _ => {}
                }
            }
        }
    }

    // Cancel the reader task so it doesn't leak if vsock_read is blocked
    reader_task.abort();
}

/// Browser input on its way to the terminal, forwarded only within the stdin
/// window the guest has granted (see exec-proto). Sending ahead of the window
/// would end the session.
#[derive(Default)]
struct TerminalInput {
    waiting: std::collections::VecDeque<u8>,
    window: usize,
}

impl TerminalInput {
    /// A program that does not read leaves input waiting here. Once this much
    /// waits, the bridge takes no more from the browser until some has gone.
    const LIMIT: usize = 1 << 20;

    fn grant(&mut self, bytes: u32) {
        self.window += bytes as usize;
    }

    /// Whether to read more from the browser. One message is always taken
    /// whole, so a paste larger than the limit still arrives.
    fn wants_more(&self) -> bool {
        self.waiting.len() < Self::LIMIT
    }

    fn offer(&mut self, data: &[u8]) {
        self.waiting.extend(data);
    }

    /// The next piece that fits the window, at most one frame's worth.
    fn next_chunk(&mut self) -> Option<Vec<u8>> {
        let n = self
            .window
            .min(self.waiting.len())
            .min(exec_proto::IO_CHUNK);
        if n == 0 {
            return None;
        }
        self.window -= n;
        Some(self.waiting.drain(..n).collect())
    }
}

#[cfg(test)]
mod terminal_input_tests {
    use super::TerminalInput;

    #[test]
    fn input_goes_out_only_within_the_window_and_in_order() {
        let mut input = TerminalInput::default();
        input.offer(b"hello world");
        assert_eq!(input.next_chunk(), None, "nothing before the first grant");

        input.grant(5);
        assert_eq!(input.next_chunk().as_deref(), Some(&b"hello"[..]));
        assert_eq!(input.next_chunk(), None);

        input.grant(100);
        assert_eq!(input.next_chunk().as_deref(), Some(&b" world"[..]));
        assert_eq!(input.next_chunk(), None);
        // The unused window stays open for what comes next.
        input.offer(b"!");
        assert_eq!(input.next_chunk().as_deref(), Some(&b"!"[..]));
    }

    #[test]
    fn a_large_paste_goes_out_in_frame_sized_pieces() {
        let mut input = TerminalInput::default();
        input.grant(200_000);
        input.offer(&vec![b'p'; 150_000]);
        let sizes: Vec<usize> =
            std::iter::from_fn(|| input.next_chunk().map(|c| c.len())).collect();
        assert_eq!(sizes, [65_536, 65_536, 18_928]);
    }

    #[test]
    fn a_paste_larger_than_the_limit_is_delivered_whole() {
        // The program is reading normally; the paste is simply large.
        let paste: Vec<u8> = (0..(TerminalInput::LIMIT + (512 << 10)))
            .map(|i| (i % 251) as u8)
            .collect();
        let mut input = TerminalInput::default();
        input.offer(&paste);
        let mut delivered = Vec::new();
        loop {
            input.grant(256 * 1024);
            let mut progressed = false;
            while let Some(chunk) = input.next_chunk() {
                delivered.extend(chunk);
                progressed = true;
            }
            if !progressed {
                break;
            }
        }
        assert_eq!(delivered.len(), paste.len());
        assert!(delivered == paste, "the paste arrived changed");
    }

    #[test]
    fn reading_pauses_while_the_limit_waits_and_resumes_when_some_has_gone() {
        let mut input = TerminalInput::default();
        assert!(input.wants_more());
        input.offer(&vec![0u8; TerminalInput::LIMIT]);
        assert!(!input.wants_more(), "a full buffer must stop the reading");
        input.grant(10);
        input.next_chunk().unwrap();
        assert!(input.wants_more());
    }
}

// ============================================================================
// Cleanup
// ============================================================================

/// Stop every sandbox at once and wait for all of them: each stop can take up to
/// `STOP_GRACE`, so one after another would take that long per sandbox.
async fn stop_all(entries: Vec<(String, SandboxEntry)>, message: &'static str) {
    let mut stops = tokio::task::JoinSet::new();
    for (id, mut entry) in entries {
        stops.spawn(async move {
            info!(sandbox_id = %id, "{}", message);
            let _ = entry.sandbox.stop().await;
        });
    }
    while stops.join_next().await.is_some() {}
}

async fn reaper_task(state: SharedState) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(10));
    loop {
        interval.tick().await;
        let now = Timestamp::now();
        let mut expired = Vec::new();

        {
            let sandboxes = state.sandboxes.read().await;
            for (id, entry) in sandboxes.iter() {
                if let Some(timeout_ms) = entry.timeout_ms {
                    let elapsed = now.duration_since(entry.created_at).as_millis().max(0) as u64;
                    if elapsed > timeout_ms {
                        expired.push(id.clone());
                    }
                }
            }
        }

        // Drain all expired entries in a single write lock, then stop
        // outside the lock so API handlers aren't blocked.
        let expired_entries: Vec<_> = if !expired.is_empty() {
            let mut sandboxes = state.sandboxes.write().await;
            expired
                .iter()
                .filter_map(|id| sandboxes.remove(id).map(|e| (id.clone(), e)))
                .collect()
        } else {
            Vec::new()
        };
        stop_all(expired_entries, "Sandbox expired, destroying").await;

        // A sandbox whose `fcvm podman run` exited on its own (its container stopped, its
        // VM died) is reaped here, so it does not stay a zombie, and dropped from the map.
        let mut sandboxes = state.sandboxes.write().await;
        sandboxes.retain(|id, entry| {
            let exited = entry.sandbox.child.exited();
            if exited {
                info!(sandbox_id = %id, "Sandbox process exited, removing it");
            }
            !exited
        });
    }
}

// ============================================================================
// Routes
// ============================================================================

/// Why a request is refused, or `None` to let it through.
///
/// The server checks no credentials, and a web page open in a browser on this host can reach
/// 127.0.0.1. A browser sends `Origin` on a page's WebSocket upgrades and on its cross-origin
/// requests that could change something or read the answer. The programs that call this API
/// send none. So an `Origin` other than the server's own is refused. A page whose own name
/// resolves to 127.0.0.1 (DNS rebinding) is same-origin to the browser, but its `Host` is that
/// name, so a `Host` that is not loopback is refused too.
fn refusal(headers: &HeaderMap) -> Option<&'static str> {
    // The one value of a header, if there is exactly one and it is text.
    let only = |name: HeaderName| {
        let mut values = headers.get_all(name).iter();
        match (values.next(), values.next()) {
            (Some(value), None) => value.to_str().ok(),
            _ => None,
        }
    };
    let Some((host, port)) = only(header::HOST)
        .and_then(host_and_port)
        .filter(|(host, _)| is_loopback(host))
    else {
        return Some("the Host header does not name a loopback address");
    };
    if !headers.contains_key(header::ORIGIN) {
        return None;
    }
    let own = only(header::ORIGIN)
        .and_then(|origin| origin.strip_prefix("http://"))
        .and_then(host_and_port)
        .is_some_and(|(h, p)| h.eq_ignore_ascii_case(host) && p == port);
    (!own).then_some("requests from another web origin are refused")
}

/// Splits `host[:port]`; no port means 80. An IPv6 host keeps its brackets.
fn host_and_port(authority: &str) -> Option<(&str, u16)> {
    let end = match authority.strip_prefix('[') {
        Some(rest) => rest.find(']')? + 2,
        None => authority.find(':').unwrap_or(authority.len()),
    };
    let (host, port) = authority.split_at(end);
    if port.is_empty() {
        return Some((host, 80));
    }
    let digits = port.strip_prefix(':')?;
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((host, digits.parse().ok()?))
}

fn is_loopback(host: &str) -> bool {
    match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        Some(v6) => v6.parse::<Ipv6Addr>().is_ok_and(|ip| ip.is_loopback()),
        None => {
            host.eq_ignore_ascii_case("localhost")
                || host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
        }
    }
}

async fn refuse_web_pages(request: Request, next: Next) -> Response {
    match refusal(request.headers()) {
        Some(why) => gateway_error(StatusCode::FORBIDDEN, why),
        None => next.run(request).await,
    }
}

fn router(state: SharedState) -> Router {
    Router::new()
        // Gateway endpoints
        .route("/v1/sandboxes", post(create_sandbox).get(list_sandboxes))
        .route(
            "/v1/sandboxes/{id}",
            get(get_sandbox).delete(destroy_sandbox),
        )
        // Sandbox daemon endpoints
        .route("/s/{id}/health", get(health))
        .route("/s/{id}/ready", get(ready))
        .route("/s/{id}/run/code", post(run_code))
        .route("/s/{id}/run/command", post(run_command))
        .route("/s/{id}/files", get(list_files).post(create_file))
        .route(
            "/s/{id}/files/{*path}",
            get(read_file).head(file_exists).delete(delete_file),
        )
        .route("/s/{id}/terminals", post(create_terminal))
        .route("/s/{id}", get(ws_terminal))
        .layer(middleware::from_fn(refuse_web_pages))
        .with_state(state)
}

// ============================================================================
// Main entry point
// ============================================================================

fn create_timeout(args: &ServeArgs) -> Duration {
    Duration::from_secs(args.create_timeout)
}

/// Namespaces the server's pool has in all: more sandboxes than this build their own.
const POOL_SLOTS: usize = 4096;

/// How long the server's pool takes to destroy its namespaces once the sandboxes are gone.
const POOL_STOP_SECS: u64 = 2;

/// The namespace pool of a server on a host with `cpus`, or none. `env_no_snapshot` is
/// `FCVM_NO_SNAPSHOT` set non-empty: the sandboxes inherit it, and one that boots takes no
/// namespace from a pool.
fn pool_size(
    args: &ServeArgs,
    cpus: usize,
    env_no_snapshot: bool,
) -> Option<crate::netpool::server::Size> {
    let ready = args.ready_networks.unwrap_or((2 * cpus).min(128));
    (ready > 0 && !args.no_snapshot && !env_no_snapshot).then_some(crate::netpool::server::Size {
        slots: POOL_SLOTS.max(ready),
        ready,
    })
}

/// The server's own namespace pool, which lends to its sandboxes only. They run in its
/// namespaces, so it is stopped after them. If this process dies it gets SIGTERM.
struct NetworkPool(tokio::process::Child);

/// The name of the pool of the server on `port`. A port has one server, so the pool that a new
/// one finds under this name is the last one's, which is stopping. The name is short because it
/// is in the path of the pool's sockets, which Linux limits to 107 bytes.
fn pool_name(port: u16) -> String {
    format!("s{port}")
}

impl NetworkPool {
    fn start(
        fcvm_bin: &std::path::Path,
        port: u16,
        size: crate::netpool::server::Size,
        rootless_stack: crate::cli::RootlessStack,
    ) -> Result<Self> {
        let mut command = crate::netpool::command(fcvm_bin, size);
        command
            .args(["--stop-budget-secs", &POOL_STOP_SECS.to_string()])
            .args(["--rootless-stack", rootless_stack.name()])
            .env(crate::netpool::proto::NAME_ENV, pool_name(port))
            .env(
                crate::utils::EXIT_WITH_PARENT_ENV,
                std::process::id().to_string(),
            );
        // Not in this process's group: Ctrl-C reaches the sandboxes first, and a pool that
        // ended before them would end them with an error.
        command.process_group(0);
        Ok(Self(
            command.spawn().context("starting fcvm netpool serve")?,
        ))
    }

    async fn stop(mut self) {
        if let Some(pid) = self.0.id() {
            // SAFETY: kill takes no pointers. The child is not reaped yet, so the PID is its own.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        }
        let _ = self.0.wait().await;
    }
}

pub async fn cmd_serve(args: ServeArgs) -> Result<()> {
    info!(
        port = args.port,
        no_snapshot = args.no_snapshot,
        create_timeout_secs = args.create_timeout,
        "Starting fcvm serve"
    );

    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], args.port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .context("Failed to bind to port")?;
    // The bound address, so `--port 0` (a port the kernel picks) can be read back.
    let bound = listener.local_addr().context("reading the bound address")?;
    info!(addr = %bound, "Listening");
    if let Some(warning) =
        crate::runtime_dir::slow_starts(&crate::paths::data_dir(), &crate::paths::runtime())
    {
        warn!("{warning}");
    }

    // Every sandbox is a child running this same binary.
    let fcvm_bin = std::env::current_exe().context("resolving the fcvm binary")?;
    // Nothing waits for it: until a namespace is free, a sandbox builds its own.
    let cpus = std::thread::available_parallelism().map_or(1, |cpus| cpus.get());
    let env_no_snapshot = std::env::var_os("FCVM_NO_SNAPSHOT").is_some_and(|v| !v.is_empty());
    let mut pool = pool_size(&args, cpus, env_no_snapshot).and_then(|size| {
        NetworkPool::start(&fcvm_bin, bound.port(), size, args.rootless_stack)
            .inspect_err(|e| warn!(error = %format!("{e:#}"), "sandboxes build their own networks"))
            .ok()
    });
    let state = Arc::new(AppState {
        sandboxes: RwLock::new(HashMap::new()),
        port: bound.port(),
        fcvm_bin,
        no_snapshot: args.no_snapshot,
        create_timeout: create_timeout(&args),
        pool: pool.is_some().then(|| pool_name(bound.port())),
        rootless_stack: args.rootless_stack,
        pull: args.pull,
        host_images: crate::commands::podman::HostImages::new("podman"),
        write_sets: (!args.no_record_write_sets && !args.no_snapshot && !env_no_snapshot)
            .then(WriteSetRecordings::new),
    });

    // Spawn idle timeout reaper
    tokio::spawn(reaper_task(state.clone()));

    let app = router(state.clone());

    // Graceful shutdown on SIGTERM/SIGINT
    let shutdown_state = state.clone();
    let server = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let ctrl_c = tokio::signal::ctrl_c();
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("install SIGTERM handler");

            tokio::select! {
                _ = ctrl_c => info!("Received SIGINT"),
                _ = sigterm.recv() => info!("Received SIGTERM"),
            }

            info!("Shutting down — stopping all sandboxes");
            // First, so that no recording resumes a container while the sandboxes stop.
            if let Some(recordings) = &shutdown_state.write_sets {
                recordings.cancel.cancel();
            }
            // Drain the map first to release the write lock, then stop handles
            // outside the lock so in-flight API requests aren't blocked.
            let entries: Vec<_> = shutdown_state.sandboxes.write().await.drain().collect();
            stop_all(entries, "Stopping sandbox").await;
        })
        .into_future();
    tokio::pin!(server);
    let pool_exited = async {
        match pool.as_mut() {
            Some(NetworkPool(child)) => child.wait().await,
            None => std::future::pending().await,
        }
    };
    let served = tokio::select! {
        served = &mut server => served,
        status = pool_exited => {
            warn!(?status, "the network pool exited; sandboxes build their own networks");
            pool = None;
            server.await
        }
    };
    if let Some(recordings) = &state.write_sets {
        recordings.stop().await;
    }
    if let Some(pool) = pool {
        pool.stop().await;
    }
    served.context("Server error")?;

    info!("Server stopped");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A shutdown ends the recordings before it waits for the sandboxes to stop.
    #[test]
    fn a_shutdown_cancels_the_recordings_first() {
        let source = include_str!("serve.rs");
        let shutdown = &source[source.find("info!(\"Shutting down").unwrap()..];
        let cancel = shutdown.find("recordings.cancel.cancel();");
        let stop = shutdown.find("stop_all(entries, \"Stopping sandbox\")");
        assert!(cancel.is_some() && cancel < stop, "{cancel:?} {stop:?}");
    }

    /// Each snapshot generation is recorded once, failed or not, and `--no-record-write-sets`
    /// turns it off.
    #[test]
    fn a_generation_is_recorded_once() {
        let recordings = WriteSetRecordings::new();
        let (one, two) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        assert!(recordings.first_seen("example-startup", one));
        assert!(!recordings.first_seen("example-startup", one));
        assert!(recordings.first_seen("example-startup", two));
        assert!(!parse_serve(&[]).unwrap().no_record_write_sets);
        let off = parse_serve(&["--no-record-write-sets"]).unwrap();
        assert!(off.no_record_write_sets);
    }

    fn parse_serve(extra: &[&str]) -> Result<ServeArgs, clap::Error> {
        use clap::Parser;
        let mut argv = vec!["fcvm", "serve"];
        argv.extend_from_slice(extra);
        match crate::cli::Cli::try_parse_from(argv)?.cmd {
            crate::cli::Commands::Serve(args) => Ok(args),
            _ => panic!("expected `serve` command"),
        }
    }

    /// A server's sandboxes run without pasta unless it is asked for; `podman run` keeps it.
    #[test]
    fn a_servers_sandboxes_use_the_tun_stack() {
        use crate::cli::RootlessStack;
        // Without the variable that sets it, which the environment of a test run may hold.
        let stack = |extra: &[&str]| {
            let serve = <ServeArgs as clap::Args>::augment_args(clap::Command::new("serve"))
                .mut_arg("rootless_stack", |arg| arg.env(None::<&str>));
            let matches = serve.get_matches_from([&["serve"], extra].concat());
            *matches.get_one::<RootlessStack>("rootless_stack").unwrap()
        };
        assert_eq!(stack(&[]), RootlessStack::Tun);
        assert_eq!(stack(&["--rootless-stack", "pasta"]), RootlessStack::Pasta);
    }

    /// A child that wrote Healthy and has exited since is no sandbox (#3109).
    #[tokio::test]
    async fn a_child_gone_after_its_notice_is_not_a_sandbox() {
        let mut vm = VmState::new("vm-gone".into(), "alpine".into(), 1, 256);
        vm.health_status = HealthStatus::Healthy;
        let spawn = |program: &str, args: &[&str]| {
            let child = tokio::process::Command::new(program).args(args).spawn();
            ChildGuard::new(child.unwrap())
        };

        let mut running = spawn("sleep", &["600"]);
        assert_eq!(accept_notice(&vm, &mut running), Ok(()));
        running.stop().await.unwrap();

        let mut gone = spawn("true", &[]);
        gone.wait().await.unwrap();
        let refused = accept_notice(&vm, &mut gone).unwrap_err();
        assert!(refused.contains("exited before"), "{refused}");

        // A container that stopped keeps its own answer, with its exit code.
        vm.health_status = HealthStatus::Stopped;
        vm.exit_code = Some(3);
        let refused = accept_notice(&vm, &mut gone).unwrap_err();
        assert!(refused.contains("exit code Some(3)"), "{refused}");
    }

    /// A run that fails answers the create with the line it sent, after its exit status.
    #[tokio::test]
    async fn a_failed_create_says_why_the_run_failed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fcvm_bin = dir.path().join("fcvm");
        let script = "#!/bin/sh\necho 'a line of the log' >/dev/null\n\
                      printf '%s' '{\"failed\":\"Error: the registry refused\"}' >&0\nexit 1\n";
        std::fs::write(&fcvm_bin, script).unwrap();
        std::fs::set_permissions(&fcvm_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let state: SharedState = Arc::new(AppState {
            sandboxes: RwLock::new(HashMap::new()),
            port: 1,
            fcvm_bin,
            no_snapshot: true,
            // A hang guard: the script exits at once.
            create_timeout: Duration::from_secs(120),
            pool: None,
            rootless_stack: crate::cli::RootlessStack::Tun,
            pull: crate::cli::PullSide::Guest,
            host_images: crate::commands::podman::HostImages::new("/nonexistent/podman"),
            write_sets: None,
        });
        let request = serde_json::from_str(r#"{"image": "python:3.12-slim"}"#).unwrap();
        let response = create_sandbox(State(state), Json(request)).await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            body["error"],
            "Failed to create sandbox: fcvm podman run exited before the sandbox was ready: \
             exit status: 1: Error: the registry refused"
        );
    }

    /// A run that reported its failure and has not exited by the deadline keeps its line.
    #[tokio::test]
    async fn a_failure_is_kept_when_the_run_outlives_the_deadline() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fcvm_bin = dir.path().join("fcvm");
        let script = "#!/bin/sh\nprintf '%s' '{\"failed\":\"Error: the registry refused\"}' >&0\n\
                      exec 0<&-\nexec sleep 300\n";
        std::fs::write(&fcvm_bin, script).unwrap();
        std::fs::set_permissions(&fcvm_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let state: SharedState = Arc::new(AppState {
            sandboxes: RwLock::new(HashMap::new()),
            port: 1,
            fcvm_bin,
            no_snapshot: true,
            create_timeout: Duration::from_secs(2),
            pool: None,
            rootless_stack: crate::cli::RootlessStack::Tun,
            pull: crate::cli::PullSide::Guest,
            host_images: crate::commands::podman::HostImages::new("/nonexistent/podman"),
            write_sets: None,
        });
        let request = serde_json::from_str(r#"{"image": "python:3.12-slim"}"#).unwrap();
        let response = create_sandbox(State(state), Json(request)).await;
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            body["error"],
            "Failed to create sandbox: not healthy within 2s: Error: the registry refused"
        );
    }

    /// A value the run's parser would read as a flag is refused before anything is started.
    #[tokio::test]
    async fn a_value_the_parser_would_read_as_a_flag_is_refused() {
        use clap::Parser;
        let state: SharedState = Arc::new(AppState {
            sandboxes: RwLock::new(HashMap::new()),
            port: 1,
            fcvm_bin: "/nonexistent/fcvm".into(),
            no_snapshot: true,
            create_timeout: Duration::from_secs(120),
            pool: None,
            rootless_stack: crate::cli::RootlessStack::Tun,
            pull: crate::cli::PullSide::Guest,
            host_images: crate::commands::podman::HostImages::new("/nonexistent/podman"),
            write_sets: None,
        });
        for (body, field) in [
            (r#"{"name": "-x"}"#, "name"),
            (r#"{"image": "--privileged"}"#, "image"),
            (r#"{"labels": {"-x": "y"}}"#, "label"),
        ] {
            let request: CreateSandboxRequest = serde_json::from_str(body).unwrap();
            let args = podman_run_args(
                request.name.as_deref().unwrap_or("a"),
                request.image.as_deref().unwrap_or("alpine"),
                2,
                2048,
                &[],
                &key_value_flags(request.labels.clone().unwrap_or_default()),
                None,
                None,
                true,
                crate::cli::PullSide::Guest,
            );
            let line = std::iter::once("fcvm".to_string()).chain(args);
            assert!(crate::cli::Cli::try_parse_from(line).is_err(), "{body}");

            let response = create_sandbox(State(state.clone()), Json(request)).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
            let answer = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let answer: serde_json::Value = serde_json::from_slice(&answer).unwrap();
            let error = answer["error"].as_str().unwrap();
            assert!(error.to_lowercase().contains(field), "{body}: {error}");
        }
    }

    /// A podman that hangs ends the create at its deadline: no sandbox is started after it, and
    /// the podman process is gone.
    #[tokio::test]
    async fn a_podman_that_hangs_ends_the_create_at_its_deadline() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = |name: &str, body: &str| {
            let path = dir.path().join(name);
            let text = format!("#!/bin/sh\necho $$ > \"$0.pid\"\n{body}\n");
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        // Bounded, because a run that fails here leaves what it started behind.
        let podman = script("podman", "exec sleep 300");
        let fcvm_bin = script("fcvm", "exec sleep 300");
        let state: SharedState = Arc::new(AppState {
            sandboxes: RwLock::new(HashMap::new()),
            port: 1,
            fcvm_bin,
            no_snapshot: true,
            create_timeout: Duration::from_secs(2),
            pool: None,
            rootless_stack: crate::cli::RootlessStack::Tun,
            pull: crate::cli::PullSide::Host,
            host_images: crate::commands::podman::HostImages::new(podman.to_str().unwrap()),
            write_sets: None,
        });
        let request = serde_json::from_str(r#"{"image": "python:3.12-slim"}"#).unwrap();
        let response = create_sandbox(State(state), Json(request)).await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            !dir.path().join("fcvm.pid").exists(),
            "a sandbox was started after the create's deadline"
        );
        let pid = std::fs::read_to_string(dir.path().join("podman.pid")).unwrap();
        let gone = async {
            // Killed, and then reaped by the runtime.
            while std::path::Path::new("/proc").join(pid.trim()).exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(60), gone)
            .await
            .expect("the podman that hung is still running");
    }

    /// A `command` that `podman run --cmd` could not split is the client's error, answered
    /// before any child is started. The server here has no fcvm to start.
    #[tokio::test]
    async fn a_command_that_cannot_be_split_is_refused_before_a_vm_is_started() {
        let state: SharedState = Arc::new(AppState {
            sandboxes: RwLock::new(HashMap::new()),
            port: 1,
            fcvm_bin: PathBuf::from("/nonexistent/fcvm"),
            no_snapshot: true,
            create_timeout: Duration::from_secs(1),
            pool: None,
            rootless_stack: crate::cli::RootlessStack::Tun,
            pull: Default::default(),
            host_images: crate::commands::podman::HostImages::new("/nonexistent/podman"),
            write_sets: None,
        });
        let request = serde_json::from_str(r#"{"command": "echo 'unterminated"}"#).unwrap();
        let response = create_sandbox(State(state), Json(request)).await;
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&body);
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("missing closing quote"), "{body}");
    }

    /// `--create-timeout` reaches the duration a create waits; without it the wait stays 120 s.
    #[test]
    fn create_timeout_flag_sets_the_ready_wait() {
        let default = parse_serve(&[]).unwrap();
        assert_eq!(create_timeout(&default), Duration::from_secs(120));

        let custom = parse_serve(&["--create-timeout", "300"]).unwrap();
        assert_eq!(create_timeout(&custom), Duration::from_secs(300));

        assert!(parse_serve(&["--create-timeout", "0"]).is_err());
        assert!(parse_serve(&["--create-timeout", "soon"]).is_err());
    }

    #[test]
    fn the_network_pool_is_sized_by_the_host_and_off_when_nothing_would_use_it() {
        let ready = |extra: &[&str], cpus| {
            pool_size(&parse_serve(extra).unwrap(), cpus, false).map(|size| size.ready)
        };
        assert_eq!(ready(&[], 4), Some(8));
        assert_eq!(ready(&[], 96), Some(128));
        assert_eq!(ready(&["--ready-networks", "5"], 96), Some(5));
        assert_eq!(ready(&["--ready-networks", "0"], 96), None);
        assert_eq!(ready(&["--no-snapshot"], 96), None);
        let size = pool_size(
            &parse_serve(&["--ready-networks", "9000"]).unwrap(),
            1,
            false,
        )
        .unwrap();
        // FCVM_NO_SNAPSHOT reaches the sandboxes, which then boot and never ask the pool.
        assert!(pool_size(&parse_serve(&[]).unwrap(), 4, true).is_none());
        assert_eq!((size.slots, size.ready), (9000, 9000));
    }

    /// With a `pre_exec` hook std forks the server for every create instead of using
    /// `posix_spawn`.
    #[test]
    fn a_sandbox_is_started_without_copying_the_server() {
        let source = include_str!("serve.rs");
        let hook = concat!(".pre_", "exec(");
        assert!(!source.contains(hook), "a hook makes std fork");
        let command = sandbox_command(
            std::path::Path::new("/bin/true"),
            Some("s1"),
            crate::cli::RootlessStack::Tun,
            &["podman".to_string()],
            std::process::Stdio::null(),
        );
        let env: HashMap<_, _> = command
            .as_std()
            .get_envs()
            .map(|(k, v)| (k.to_str().unwrap(), v.unwrap().to_str().unwrap()))
            .collect();
        assert_eq!(
            env[crate::utils::EXIT_WITH_PARENT_ENV],
            format!("{}:kill", std::process::id())
        );
        assert_eq!(env[crate::ready_notice::NOTICE_ENV], "1");
        assert_eq!(env["FCVM_ROOTLESS_STACK"], "tun");
        assert_eq!(env[crate::netpool::proto::NAME_ENV], "s1");
    }

    /// The create handler waits on the state's timeout, not a constant.
    /// The runtime directory of a container run is the deepest fcvm makes by itself, and the
    /// largest pool of the server on any port still binds its sockets there.
    #[test]
    fn the_network_pool_fits_the_runtime_directory_of_a_container() {
        let id = "0".repeat(16);
        let dir = format!("/mnt/fcvm-btrfs/crt/{id}/boot-{id}/netpool/0-host1000");
        let dir = std::path::Path::new(&dir).join(pool_name(u16::MAX));
        crate::netpool::server::check_socket_budget(&dir, 4096).unwrap();
    }

    #[test]
    fn create_handler_waits_on_the_configured_timeout() {
        let src = include_str!("serve.rs");
        let handler = src.split("mod tests {").next().unwrap();
        assert!(
            handler.contains("let deadline = tokio::time::Instant::now() + state.create_timeout;")
        );
        assert!(handler.contains("tokio::time::sleep_until(deadline)"));
        assert!(!handler.contains("CREATE_READY_TIMEOUT"));
    }

    /// `fcvm serve --pull host` reaches every sandbox's `podman run`; without it the
    /// arguments name no `--pull`, and the run takes its own default.
    #[test]
    fn pull_reaches_every_sandbox_run() {
        use crate::cli::PullSide;
        use clap::Parser;
        assert_eq!(parse_serve(&[]).unwrap().pull, PullSide::Guest);
        assert_eq!(
            parse_serve(&["--pull", "host"]).unwrap().pull,
            PullSide::Host
        );
        for pull in [PullSide::Guest, PullSide::Host] {
            let args = podman_run_args(
                "sb",
                "node:22-slim",
                2,
                2048,
                &[],
                &[],
                None,
                None,
                false,
                pull,
            );
            let cli = crate::cli::Cli::try_parse_from(
                std::iter::once("fcvm".to_string()).chain(args.iter().cloned()),
            )
            .unwrap();
            let crate::cli::Commands::Podman(podman) = cli.cmd else {
                panic!("not a podman command: {args:?}");
            };
            let crate::cli::PodmanCommands::Run(run) = podman.cmd else {
                panic!("not podman run: {args:?}");
            };
            assert_eq!(run.pull, pull, "{args:?}");
            assert_eq!(
                args.iter().any(|a| a == "--pull"),
                pull == PullSide::Host,
                "{args:?}"
            );
        }
    }

    /// A sandbox create asks for the startup snapshot: sandboxes of one image are identical
    /// by design, while a plain `podman run` takes none unless asked.
    #[test]
    fn sandboxes_take_the_startup_snapshot() {
        use clap::Parser;
        let args = podman_run_args(
            "sb",
            "node:22-slim",
            2,
            2048,
            &[],
            &[],
            None,
            None,
            false,
            Default::default(),
        );
        let cli = crate::cli::Cli::try_parse_from(
            std::iter::once("fcvm".to_string()).chain(args.iter().cloned()),
        )
        .unwrap();
        let crate::cli::Commands::Podman(podman) = cli.cmd else {
            panic!("not a podman command: {args:?}");
        };
        let crate::cli::PodmanCommands::Run(run) = podman.cmd else {
            panic!("not podman run: {args:?}");
        };
        assert!(run.startup_snapshot, "{args:?}");
        assert!(run.ready_exec, "{args:?}");
        assert!(run.health_check.is_none(), "{args:?}");
    }

    #[test]
    fn key_value_flags_are_sorted_whatever_the_map_order() {
        let keys: Vec<String> = (0..16).map(|i| format!("K{i:02}")).collect();
        let map: HashMap<String, String> = keys
            .iter()
            .rev()
            .map(|k| (k.clone(), format!("v-{k}")))
            .collect();
        let expected: Vec<String> = keys.iter().map(|k| format!("{k}=v-{k}")).collect();
        assert_eq!(key_value_flags(map), expected);
    }

    #[test]
    fn test_language_to_run_command_go_uses_go_toolchain() {
        let cmd = language_to_run_command("go", "package main\nfunc main() {}");
        assert_eq!(cmd[0], "sh");
        assert_eq!(cmd[1], "-c");
        assert!(cmd[2].contains("go run \"$tmp\""));
        assert!(cmd[2].contains("mktemp /tmp/fcvm-go-"));
    }

    #[test]
    fn test_ensure_exec_succeeded_accepts_zero_exit() {
        let output = ExecOutput {
            stdout: String::new(),
            stderr: String::new(),
            exit_code: 0,
        };
        assert!(ensure_exec_succeeded("write file", &output).is_ok());
    }

    #[test]
    fn test_ensure_exec_succeeded_rejects_nonzero_exit() {
        let output = ExecOutput {
            stdout: String::new(),
            stderr: "permission denied".to_string(),
            exit_code: 1,
        };
        let err = ensure_exec_succeeded("write file", &output).unwrap_err();
        assert!(err.contains("Failed to write file"));
        assert!(err.contains("permission denied"));
        assert!(err.contains("exit code 1"));
    }

    #[test]
    fn test_is_valid_env_key_accepts_valid_keys() {
        assert!(is_valid_env_key("HOME"));
        assert!(is_valid_env_key("MY_VAR"));
        assert!(is_valid_env_key("_private"));
        assert!(is_valid_env_key("a"));
        assert!(is_valid_env_key("PATH_2"));
    }

    #[test]
    fn test_is_valid_env_key_rejects_invalid_keys() {
        assert!(!is_valid_env_key(""));
        assert!(!is_valid_env_key("1BAD"));
        assert!(!is_valid_env_key("FOO$(whoami)"));
        assert!(!is_valid_env_key("FOO;rm -rf /"));
        assert!(!is_valid_env_key("FOO BAR"));
        assert!(!is_valid_env_key("FOO=BAR"));
    }

    #[test]
    fn test_build_shell_command_rejects_invalid_env_key() {
        let mut env = HashMap::new();
        env.insert("GOOD_KEY".to_string(), "value".to_string());
        env.insert("BAD$(KEY)".to_string(), "value".to_string());
        let result = build_shell_command("echo hi", None, Some(&env));
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .contains("Invalid environment variable name"));
    }

    #[test]
    fn test_build_shell_command_accepts_valid_env() {
        let mut env = HashMap::new();
        env.insert("MY_VAR".to_string(), "hello".to_string());
        let result = build_shell_command("echo $MY_VAR", None, Some(&env));
        assert!(result.is_ok());
        let cmd = result.unwrap();
        assert_eq!(cmd[0], "sh");
        assert!(cmd[2].contains("export MY_VAR='hello'"));
    }

    fn headers(hosts: &[&str], origins: &[&str]) -> HeaderMap {
        use axum::http::HeaderValue;
        let mut headers = HeaderMap::new();
        for (name, values) in [(header::HOST, hosts), (header::ORIGIN, origins)] {
            for value in values {
                headers.append(&name, HeaderValue::from_str(value).unwrap());
            }
        }
        headers
    }

    #[test]
    fn only_the_servers_own_origin_and_a_loopback_host_pass() {
        let allowed: &[(&str, &[&str])] = &[
            ("localhost:8090", &[]),
            ("LocalHost:8090", &[]),
            ("localhost", &[]),
            ("127.0.0.1:8090", &[]),
            ("127.200.3.4:1", &[]),
            ("[::1]:8090", &[]),
            ("[::1]", &[]),
            ("localhost:8090", &["http://localhost:8090"]),
            ("127.0.0.1:8090", &["http://127.0.0.1:8090"]),
            ("[::1]:8090", &["http://[::1]:8090"]),
            ("localhost:80", &["http://localhost"]),
        ];
        let refused: &[(&[&str], &[&str])] = &[
            (&[], &[]),
            (&[""], &[]),
            (&["example.com"], &[]),
            (&["example.com:8090"], &[]),
            (&["localhost.example.com:8090"], &[]),
            (&["127.0.0.1.example.com"], &[]),
            (&["192.0.2.1:8090"], &[]),
            (&["0.0.0.0:8090"], &[]),
            (&["[::]:8090"], &[]),
            (&["[2001:db8::1]:8090"], &[]),
            (&["::1"], &[]),
            (&["[::1"], &[]),
            (&["[::1]8090"], &[]),
            (&["127.1:8090"], &[]),
            (&["localhost:"], &[]),
            (&["localhost:+80"], &[]),
            (&["localhost:65536"], &[]),
            (&["user@localhost:8090"], &[]),
            (&["localhost/x"], &[]),
            (&["localhost:8090", "example.com"], &[]),
            (&["localhost:8090"], &["http://example.com"]),
            (&["localhost:8090"], &["http://localhost:3000"]),
            (&["localhost:8090"], &["https://localhost:8090"]),
            (&["localhost:8090"], &["http://127.0.0.1:8090"]),
            (&["localhost:8090"], &["http://localhost:8090/"]),
            (&["localhost:8090"], &["localhost:8090"]),
            (&["localhost:8090"], &["null"]),
            (&["localhost:8090"], &[""]),
            (
                &["localhost:8090"],
                &["http://localhost:8090", "http://example.com"],
            ),
            (&["example.com"], &["http://example.com"]),
        ];
        let mut wrong = Vec::new();
        for (host, origins) in allowed {
            if refusal(&headers(&[host], origins)).is_some() {
                wrong.push(format!("refused Host {host:?} Origin {origins:?}"));
            }
        }
        for (hosts, origins) in refused {
            if refusal(&headers(hosts, origins)).is_none() {
                wrong.push(format!("allowed Host {hosts:?} Origin {origins:?}"));
            }
        }
        let mut opaque = headers(&["localhost:8090"], &[]);
        opaque.insert(
            axum::http::header::ORIGIN,
            axum::http::HeaderValue::from_bytes(b"http://\xff").unwrap(),
        );
        if refusal(&opaque).is_none() {
            wrong.push("allowed an Origin that is not text".into());
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// One request on a connection of its own: the status and the body.
    async fn send(addr: std::net::SocketAddr, request: String) -> (u16, String) {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
        let exchange = async {
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut reader = tokio::io::BufReader::new(stream);
            let (mut head, mut length) = (Vec::new(), 0);
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).await.unwrap() > 0, "{head:?}");
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                head.push(line);
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).await.unwrap();
            let status = head[0].split(' ').nth(1).unwrap().parse().unwrap();
            (status, String::from_utf8(body).unwrap())
        };
        tokio::time::timeout(Duration::from_secs(120), exchange)
            .await
            .expect("no response from the router")
    }

    #[tokio::test]
    async fn a_web_page_cannot_use_the_api() {
        // A sandbox with no VM behind it, so that the terminal route would upgrade.
        let entry = SandboxEntry {
            sandbox: SandboxProcess {
                child: ChildGuard { child: None },
                vm_id: "vm-test".into(),
                name: "example".into(),
                vsock_socket_path: "/nonexistent/vsock".into(),
            },
            runtime: None,
            created_at: Timestamp::now(),
            timeout_ms: None,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(AppState {
            sandboxes: RwLock::new(HashMap::from([("vm-test".to_string(), entry)])),
            port: addr.port(),
            // A create that got through fails here instead of starting a VM.
            fcvm_bin: "/nonexistent/fcvm".into(),
            no_snapshot: true,
            create_timeout: Duration::from_secs(1),
            pool: None,
            rootless_stack: crate::cli::RootlessStack::Tun,
            pull: Default::default(),
            host_images: crate::commands::podman::HostImages::new("/nonexistent/podman"),
            write_sets: None,
        });
        let server = tokio::spawn(axum::serve(listener, router(state)).into_future());

        let request = |line: &str, host: &str, extra: &str| {
            format!("{line} HTTP/1.1\r\nHost: {host}\r\n{extra}\r\n")
        };
        let own = format!("127.0.0.1:{}", addr.port());
        let page = "Origin: http://example.com\r\n";
        let cross_post = request(
            "POST /v1/sandboxes",
            &own,
            &format!("{page}Content-Type: application/json\r\nContent-Length: 2\r\n"),
        ) + "{}";
        let upgrade = "Connection: Upgrade\r\nUpgrade: websocket\r\n\
                       Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";
        let requests = [
            ("cross-origin POST", cross_post),
            ("cross-origin GET", request("GET /v1/sandboxes", &own, page)),
            (
                "cross-origin WebSocket",
                request("GET /s/vm-test", &own, &format!("{page}{upgrade}")),
            ),
            (
                "foreign Host",
                request("GET /v1/sandboxes", "example.com", ""),
            ),
            ("unknown path", request("GET /nothing", &own, page)),
            ("plain GET", request("GET /v1/sandboxes", &own, "")),
            (
                "own-origin WebSocket",
                request(
                    "GET /s/unknown",
                    &own,
                    &format!("Origin: http://{own}\r\n{upgrade}"),
                ),
            ),
        ];
        let mut answers = Vec::new();
        for (what, request) in requests {
            let (status, body) = send(addr, request).await;
            if status == 403 {
                let body: serde_json::Value = serde_json::from_str(&body).unwrap();
                assert_eq!(body["success"], false, "{what}: {body}");
                assert!(body["error"].is_string(), "{what}: {body}");
            }
            answers.push((what, status));
        }
        server.abort();
        assert_eq!(
            answers,
            [
                ("cross-origin POST", 403),
                ("cross-origin GET", 403),
                ("cross-origin WebSocket", 403),
                ("foreign Host", 403),
                ("unknown path", 403),
                ("plain GET", 200),
                ("own-origin WebSocket", 404),
            ]
        );
    }
}
