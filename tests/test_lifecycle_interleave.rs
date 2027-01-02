//! TIER 1: deterministic lifecycle interleaving matrix.
//!
//! Each test pins ONE named interleaving of a lifecycle transition (snapshot
//! pause, restore, first-healthy persist) against in-flight client work (exec
//! handshake, port-forward curl, serial output), made deterministic with the
//! `failpoint` crate (host: `FCVM_FAILPOINT`, guest: `FCVM_GUEST_FAILPOINT` →
//! `fcvm_failpoint=` kernel cmdline). Every case is replayable: the failpoint
//! spec plus the marker-line sequencing in the test IS the interleaving.
//!
//! The cases guard the three merged fix branches:
//! - `exec-ready-ack` — three-phase exec handshake (request → ACK → GO): a
//!   request that never got ACKed provably never executed, so resending on a
//!   fresh connection cannot double-execute.
//! - `healthy-after-startup-snapshot` — the health monitor defers persisting
//!   the first Healthy until the startup-snapshot pause/resume completed, so
//!   an observer of Healthy always sees a live dataplane.
//! - `serial-safe-snapshots` — the guest quiesces its console before the
//!   cache-ready notification, so the pre-start snapshot can never capture the
//!   UART mid-transmit (which would poison every restore's serial console).
//! - `cache-verdict-re-ask` — a resumed source's severed cache handshake is
//!   re-asked instead of read as "I was restored": the snapshot save queues a
//!   vsock TRANSPORT_RESET the source processes at resume exactly like a
//!   restored clone would, so the host's verdict — not the transport event —
//!   classifies the VM. Without the re-ask the source never launches its
//!   container (4/4 forced misses hung, ack sent into the dead session).
//!
//! All VMs run rootless (no sudo needed beyond what `make test-root` does for
//! the runner). Test names contain `lifecycle_interleave` so
//! `make test-root FILTER=lifecycle_interleave STREAM=1` runs exactly this file.

#![cfg(feature = "integration-fast")]

mod common;

use anyhow::{Context, Result};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Local helpers (marker sequencing, process tracking, oracles)
// ---------------------------------------------------------------------------

/// Search a log file for `needle` at/after byte offset `from`.
/// Returns the byte offset just past the match (a monotone cursor for
/// "this marker, then that marker" sequencing), or None if absent.
fn search_log_from(log: &Path, needle: &str, from: u64) -> Option<u64> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(log).ok()?;
    let len = f.metadata().ok()?.len();
    let from = from.min(len);
    f.seek(SeekFrom::Start(from)).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let nb = needle.as_bytes();
    buf.windows(nb.len())
        .position(|w| w == nb)
        .map(|i| from + (i + nb.len()) as u64)
}

/// Whole-file substring check.
fn log_contains(log: &Path, needle: &str) -> bool {
    search_log_from(log, needle, 0).is_some()
}

/// Current length of the log file (a cursor for "only look at what comes next").
fn log_len(log: &Path) -> u64 {
    std::fs::metadata(log).map(|m| m.len()).unwrap_or(0)
}

/// Last `n` lines of a log, for failure messages.
fn log_tail(log: &Path, n: usize) -> String {
    let content = std::fs::read_to_string(log).unwrap_or_default();
    let lines: Vec<&str> = content.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

/// Poll (25ms) until `needle` appears in `log` at/after `from`; returns the
/// cursor past the match. Fails loudly with the log tail on timeout.
async fn wait_for_marker(log: &Path, needle: &str, from: u64, timeout: Duration) -> Result<u64> {
    let start = Instant::now();
    loop {
        if let Some(pos) = search_log_from(log, needle, from) {
            return Ok(pos);
        }
        if start.elapsed() > timeout {
            anyhow::bail!(
                "marker {:?} not found in {} within {:?}\n--- log tail ---\n{}",
                needle,
                log.display(),
                timeout,
                log_tail(log, 40)
            );
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Wait for a child to exit within `timeout` (definitive: a hang FAILS, it is
/// never masked by a SIGKILL fallback).
async fn wait_exit(
    child: &mut tokio::process::Child,
    timeout: Duration,
) -> Result<std::process::ExitStatus> {
    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(res) => res.context("waiting for child"),
        Err(_) => anyhow::bail!("process did not exit within {:?}", timeout),
    }
}

/// Send SIGTERM (graceful shutdown request) to a pid.
async fn sigterm(pid: u32) {
    let _ = tokio::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .output()
        .await;
}

/// `fcvm ls --json --pid` → our VM's state (None while the state file does not
/// exist yet).
async fn ls_vm_by_pid(pid: u32) -> Result<Option<fcvm::state::VmState>> {
    #[derive(serde::Deserialize)]
    struct VmDisplay {
        #[serde(flatten)]
        vm: fcvm::state::VmState,
        #[allow(dead_code)]
        stale: bool,
    }

    let fcvm_path = common::find_fcvm_binary()?;
    let output = tokio::process::Command::new(&fcvm_path)
        .args(["ls", "--json", "--pid", &pid.to_string()])
        .output()
        .await
        .context("running fcvm ls")?;
    if !output.status.success() {
        return Ok(None);
    }
    let vms: Vec<VmDisplay> = match serde_json::from_str(&String::from_utf8_lossy(&output.stdout)) {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };
    Ok(vms.into_iter().next().map(|d| d.vm))
}

/// Parse `/proc/<pid>/stat` → (comm, state, ppid, start_time). `comm` may
/// contain spaces/parens, so split on the LAST `)`.
fn proc_stat(pid: u32) -> Option<(String, char, u32, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    let comm = stat.get(open + 1..close)?.to_string();
    let rest: Vec<&str> = stat.get(close + 1..)?.split_whitespace().collect();
    let state = rest.first()?.chars().next()?;
    let ppid: u32 = rest.get(1)?.parse().ok()?;
    // start_time is field 22 overall = index 19 after "pid (comm) "
    let start: u64 = rest.get(19)?.parse().ok()?;
    Some((comm, state, ppid, start))
}

/// Walk the parent chain (bounded) to test ancestry.
fn is_descendant_of(pid: u32, ancestor: u32) -> bool {
    let mut cur = pid;
    for _ in 0..15 {
        if cur == ancestor {
            return true;
        }
        if cur <= 1 {
            return false;
        }
        match proc_stat(cur) {
            Some((_, _, ppid, _)) => cur = ppid,
            None => return false,
        }
    }
    false
}

/// A process pinned by (pid, start_time): immune to PID reuse and to the
/// post-kill zombie window (Z/X states count as gone).
struct TrackedProc {
    pid: u32,
    start: u64,
    comm: String,
}

impl TrackedProc {
    fn alive(&self) -> bool {
        matches!(
            proc_stat(self.pid),
            Some((_, state, _, start)) if start == self.start && !matches!(state, 'Z' | 'X' | 'x')
        )
    }
}

/// All live descendants of `ancestor` whose comm starts with `prefix`
/// (comm is truncated to 15 chars, so match by prefix — e.g. the firecracker
/// binary `firecracker-default-<sha>.bin` shows as `firecracker-def`).
fn find_descendants_with_comm_prefix(ancestor: u32, prefix: &str) -> Vec<TrackedProc> {
    let mut found = Vec::new();
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return found;
    };
    for e in rd.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Some((comm, state, _, start)) = proc_stat(pid) else {
            continue;
        };
        if comm.starts_with(prefix)
            && !matches!(state, 'Z' | 'X' | 'x')
            && is_descendant_of(pid, ancestor)
        {
            found.push(TrackedProc { pid, start, comm });
        }
    }
    found
}

/// Does any state file in the state dir belong to `vm_name`?
fn state_file_for_name_exists(vm_name: &str) -> bool {
    for p in fcvm::state::StateManager::new(fcvm::paths::state_dir())
        .state_files()
        .expect("listing the state files")
    {
        let Ok(content) = std::fs::read_to_string(&p) else {
            continue;
        };
        if let Ok(state) = serde_json::from_str::<fcvm::state::VmState>(&content) {
            if state.name.as_deref() == Some(vm_name) {
                return true;
            }
        }
    }
    false
}

#[derive(Debug, Clone)]
struct VmArtifacts {
    vm_id: String,
    state: fcvm::state::VmState,
    state_path: PathBuf,
    lock_path: PathBuf,
    /// The VM's runtime directory (sockets), on tmpfs.
    data_dir: PathBuf,
    /// The VM's disk directory (disks, log), in vm-disks.
    disk_dir: PathBuf,
}

impl VmArtifacts {
    /// Both of the VM's directories.
    fn dirs(&self) -> [PathBuf; 2] {
        [self.data_dir.clone(), self.disk_dir.clone()]
    }
}

/// Whether none of `dirs` exists.
fn all_gone(dirs: &[PathBuf]) -> bool {
    dirs.iter().all(|dir| !dir.exists())
}

/// An exact process identity captured immediately after spawn. Signals go
/// through the pidfd, so a recycled numeric PID can never target a stranger.
#[derive(Debug)]
struct PinnedProcess {
    pid: u32,
    start: u64,
    pidfd: OwnedFd,
}

impl PinnedProcess {
    fn capture(pid: u32) -> Result<Self> {
        let before = proc_stat(pid)
            .map(|(_, _, _, start)| start)
            .with_context(|| format!("PID {pid} exited before its identity could be captured"))?;

        // SAFETY: pidfd_open(2) has no memory effects. The returned fd is
        // checked and immediately transferred into OwnedFd.
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
        if raw < 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("pidfd_open on spawned PID {pid}"));
        }
        // SAFETY: `raw` is a fresh fd returned above and has not been shared.
        let pidfd = unsafe { OwnedFd::from_raw_fd(raw as i32) };

        let after = proc_stat(pid).map(|(_, _, _, start)| start);
        anyhow::ensure!(
            after == Some(before),
            "PID {pid} exited or was recycled while its identity was being captured"
        );
        Ok(Self {
            pid,
            start: before,
            pidfd,
        })
    }

    fn signal(&self, signal: libc::c_int) -> Result<()> {
        // SAFETY: this fd is owned by `self`; a NULL siginfo asks the kernel to
        // synthesize it, and flags must be zero for pidfd_send_signal(2).
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.pidfd.as_raw_fd() as libc::c_long,
                signal as libc::c_long,
                std::ptr::null::<libc::siginfo_t>(),
                0 as libc::c_long,
            )
        };
        if rc < 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| {
                format!(
                    "sending signal {signal} through pidfd for PID {} (start time {})",
                    self.pid, self.start
                )
            });
        }
        Ok(())
    }
}

fn remove_file_if_exists(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
    }
}

/// Find the one state file belonging to `vm_name` and derive its exact lock
/// and runtime-data paths from the deserialized VM ID. State files are keyed by
/// VM ID, not name or PID; in particular, a rootless clone parked at either
/// restore failpoint (`restore.pre_resume`, `restore.post_network_pre_resume`)
/// is still `Starting`: the restore publishes `Running` only after the VMM
/// resumes.
fn artifacts_for_name(vm_name: &str) -> Result<Option<VmArtifacts>> {
    let state_dir = fcvm::paths::state_dir();
    let mut found = None;

    // The states are in buckets under the state directory.
    for path in fcvm::state::StateManager::new(state_dir.clone()).state_files()? {
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(e).with_context(|| format!("reading state file {}", path.display()))
            }
        };
        let state: fcvm::state::VmState = serde_json::from_str(&text)
            .with_context(|| format!("deserializing state file {}", path.display()))?;
        if state.name.as_deref() != Some(vm_name) {
            continue;
        }

        anyhow::ensure!(
            found.is_none(),
            "multiple state files claim unique VM name {vm_name}"
        );
        anyhow::ensure!(
            !state.vm_id.is_empty(),
            "state file {} for {vm_name} has an empty vm_id",
            path.display()
        );
        anyhow::ensure!(
            path == fcvm::state::StateManager::new(state_dir.clone()).state_file(&state.vm_id),
            "state file {} does not match its recorded vm_id {}",
            path.display(),
            state.vm_id
        );

        let lock_path = path.with_extension("json.lock");
        let data_dir = state.vm_runtime_dir();
        let disk_dir = state.vm_disk_dir();
        let vm_disks = fcvm::paths::vm_disks_dir();
        anyhow::ensure!(
            disk_dir.parent().and_then(|bucket| bucket.parent()) == Some(vm_disks.as_path())
                && disk_dir != vm_disks,
            "refusing to treat {} as one VM's disk directory",
            disk_dir.display()
        );
        anyhow::ensure!(
            data_dir == fcvm::paths::vm_runtime_dir(&state.vm_id)
                && data_dir
                    .parent()
                    .and_then(std::path::Path::parent)
                    .and_then(std::path::Path::file_name)
                    == Some(std::ffi::OsStr::new("vm")),
            "refusing to treat {} as one VM's runtime directory",
            data_dir.display()
        );
        found = Some(VmArtifacts {
            vm_id: state.vm_id.clone(),
            state,
            state_path: path,
            lock_path,
            data_dir,
            disk_dir,
        });
    }

    Ok(found)
}

/// Wait until the clone has published all three exact artifacts that its
/// orderly shutdown must reap. The child exiting before publication is a hard
/// failure rather than a reason to skip the cleanup assertions.
async fn wait_for_artifacts(
    vm_name: &str,
    child: &mut tokio::process::Child,
    timeout: Duration,
) -> Result<VmArtifacts> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(artifacts) = artifacts_for_name(vm_name)? {
            if artifacts.state_path.is_file()
                && artifacts.lock_path.is_file()
                && artifacts.data_dir.is_dir()
                && artifacts.disk_dir.is_dir()
            {
                return Ok(artifacts);
            }
        }
        if let Some(status) = child.try_wait()? {
            anyhow::bail!(
                "fcvm exited with {status:?} before publishing state, lock, and data for {vm_name}"
            );
        }
        if Instant::now() > deadline {
            anyhow::bail!(
                "state, lock, and data for {vm_name} were not all present within {timeout:?}"
            );
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// `cleanup_vm` removes all three paths synchronously before fcvm exits, but
/// poll briefly so the log-pump and filesystem visibility cannot make the
/// assertion timing-dependent under load.
async fn wait_for_artifacts_removed(artifacts: &VmArtifacts, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let state_exists = artifacts.state_path.exists();
        let lock_exists = artifacts.lock_path.exists();
        let data_exists = artifacts.data_dir.exists();
        let disk_exists = artifacts.disk_dir.exists();
        if !state_exists && !lock_exists && !data_exists && !disk_exists {
            return Ok(());
        }
        if Instant::now() > deadline {
            anyhow::bail!(
                "clone {} left artifacts after orderly exit: state={}, lock={}, data={}, \
                 disk={}\nstate_path={}\nlock_path={}\ndata_dir={}\ndisk_dir={}",
                artifacts.vm_id,
                state_exists,
                lock_exists,
                data_exists,
                disk_exists,
                artifacts.state_path.display(),
                artifacts.lock_path.display(),
                artifacts.data_dir.display(),
                artifacts.disk_dir.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Fixture shutdown used after both success and failure. It returns only after
/// `Child::wait` has reaped the exact pinned process; callers must not remove VM
/// files unless this proof succeeds.
async fn stop_test_child(child: &mut tokio::process::Child, process: &PinnedProcess) -> Result<()> {
    if child.try_wait()?.is_some() {
        return Ok(());
    }

    let term_result = process.signal(libc::SIGTERM);
    if let Ok(waited) = tokio::time::timeout(Duration::from_secs(30), child.wait()).await {
        waited.context("waiting for fixture child after SIGTERM")?;
        ignore_esrch_after_confirmed_exit(term_result)?;
        return Ok(());
    }

    let kill_result = process.signal(libc::SIGKILL);
    match tokio::time::timeout(Duration::from_secs(10), child.wait()).await {
        Ok(waited) => {
            waited.context("waiting for fixture child after SIGKILL")?;
            ignore_esrch_after_confirmed_exit(term_result)?;
            ignore_esrch_after_confirmed_exit(kill_result)?;
            Ok(())
        }
        Err(_) => anyhow::bail!(
            "fixture PID {} (start time {}) did not exit after pidfd SIGTERM and SIGKILL",
            process.pid,
            process.start
        ),
    }
}

fn ignore_esrch_after_confirmed_exit(signal_result: Result<()>) -> Result<()> {
    match signal_result {
        Err(error)
            if error.chain().any(|cause| {
                cause
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io_error| io_error.raw_os_error() == Some(libc::ESRCH))
            }) =>
        {
            Ok(())
        }
        other => other,
    }
}

#[test]
fn confirmed_exit_ignores_only_pidfd_esrch() {
    let esrch = Err(anyhow::Error::new(std::io::Error::from_raw_os_error(
        libc::ESRCH,
    )))
    .context("sending SIGTERM through pidfd");
    ignore_esrch_after_confirmed_exit(esrch).expect("ESRCH means the pinned child is gone");

    let eperm = Err(anyhow::Error::new(std::io::Error::from_raw_os_error(
        libc::EPERM,
    )))
    .context("sending SIGTERM through pidfd");
    let error = ignore_esrch_after_confirmed_exit(eperm)
        .expect_err("non-ESRCH signal failures must remain visible");
    assert!(
        error.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io_error| io_error.raw_os_error() == Some(libc::EPERM))
        }),
        "unexpected error: {error:#}"
    );
}

/// Remove only a previously deserialized clone's exact paths after a failed
/// assertion. This is test-fixture hygiene, never part of the passing oracle.
fn cleanup_exact_artifacts(artifacts: &VmArtifacts) -> Result<()> {
    let state_dir = fcvm::paths::state_dir();
    anyhow::ensure!(
        artifacts.state_path
            == fcvm::state::StateManager::new(state_dir.clone()).state_file(&artifacts.vm_id)
            && artifacts.lock_path
                == fcvm::state::StateManager::new(state_dir.clone()).lock_file(&artifacts.vm_id)
            && artifacts.data_dir == fcvm::paths::vm_runtime_dir(&artifacts.vm_id)
            && artifacts.disk_dir == fcvm::paths::vm_disk_dir(&artifacts.vm_id)
            && !artifacts.vm_id.is_empty(),
        "refusing cleanup for paths that are not one exact VM's artifacts: {artifacts:?}"
    );

    for path in [&artifacts.state_path, &artifacts.lock_path] {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing {}", path.display())),
        }
    }
    for dir in artifacts.dirs() {
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing {}", dir.display())),
        }
    }
    Ok(())
}

/// Spawn `fcvm exec --pid <pid> --vm -- sh -c <script>` with RUST_LOG=debug and
/// captured stdio, so the test can assert on the client's handshake debug lines
/// ("ACK received", "reconnecting to resend").
fn spawn_exec_capture(vm_pid: u32, script: &str) -> Result<tokio::process::Child> {
    let fcvm_path = common::find_fcvm_binary()?;
    let mut cmd = tokio::process::Command::new(fcvm_path);
    cmd.args([
        "exec",
        "--pid",
        &vm_pid.to_string(),
        "--vm",
        "--",
        "sh",
        "-c",
        script,
    ])
    .env("RUST_LOG", "debug")
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    cmd.spawn().context("spawning fcvm exec")
}

/// Same as [`spawn_exec_capture`], but stderr goes to a FILE so a test can
/// wait on a failpoint marker mid-flight (a piped stderr is only readable
/// after exit), and extra env (e.g. `FCVM_FAILPOINT`) can be armed on the
/// exec process alone.
fn spawn_exec_stderr_to_file(
    vm_pid: u32,
    script: &str,
    stderr_path: &Path,
    env: &[(&str, &str)],
) -> Result<tokio::process::Child> {
    let fcvm_path = common::find_fcvm_binary()?;
    let stderr_file =
        std::fs::File::create(stderr_path).context("creating exec stderr capture file")?;
    let mut cmd = tokio::process::Command::new(fcvm_path);
    cmd.args([
        "exec",
        "--pid",
        &vm_pid.to_string(),
        "--vm",
        "--",
        "sh",
        "-c",
        script,
    ])
    .env("RUST_LOG", "debug")
    .stdout(Stdio::piped())
    .stderr(std::process::Stdio::from(stderr_file))
    .kill_on_drop(true);
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd.spawn().context("spawning fcvm exec")
}

/// Exactly-once oracle for the nonce file written through a `--map`ed volume:
/// wait (≤10s) for the nonce to appear, then a 2s settle so a phantom second
/// execution would have landed too, then count matching lines.
async fn settled_nonce_count(file: &Path, nonce: &str) -> usize {
    let count = |content: String| content.lines().filter(|l| l.trim() == nonce).count();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let c = tokio::fs::read_to_string(file)
            .await
            .map(&count)
            .unwrap_or(0);
        if c > 0 || Instant::now() > deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    tokio::fs::read_to_string(file)
        .await
        .map(&count)
        .unwrap_or(0)
}

/// Best-effort removal of snapshot cache entries this test created (unique keys
/// per run, so nothing else can be restoring them). Also removes `.creating`
/// temp dirs left by an interrupted create. A startup snapshot of a run with
/// `--health-check` is not named `<pre-start key>-startup` (its name holds the URL
/// and the pre-start key does not), so the snapshots recorded as a key's diff
/// parent or diff child go too.
async fn cleanup_snapshot_keys(keys: &[Option<String>]) {
    let manager = fcvm::storage::SnapshotManager::new(fcvm::paths::snapshot_dir());
    let mut related = Vec::new();
    for key in keys.iter().flatten() {
        if let Ok(config) = manager.load_snapshot(key).await {
            related.extend(config.parent_snapshot);
        }
    }
    for name in manager.list_snapshots().await.unwrap_or_default() {
        if let Ok(config) = manager.load_snapshot(&name).await {
            if keys
                .iter()
                .flatten()
                .any(|key| config.parent_snapshot.as_ref() == Some(key))
            {
                related.push(name);
            }
        }
    }
    for name in &related {
        let _ = common::delete_snapshot(name).await;
    }
    for key in keys.iter().flatten() {
        let _ = common::delete_snapshot(key).await;
        let _ = common::delete_snapshot(&format!("{}-startup", key)).await;
        let _ = tokio::fs::remove_dir_all(
            fcvm::paths::snapshot_dir().join(format!("{}.creating", key)),
        )
        .await;
    }
}

/// Count non-overlapping occurrences of `needle` in `hay`.
fn count_occurrences(hay: &str, needle: &str) -> usize {
    hay.match_indices(needle).count()
}

// ---------------------------------------------------------------------------
// CASE: exec_resend_across_snapshot_pause
// ---------------------------------------------------------------------------

/// Pins: the exec handshake RESEND path against a REAL VM — an exec request
/// whose connection is killed by a snapshot pause is resent on a fresh
/// connection and executes exactly once (request → ACK → GO; fc-agent never
/// executes before consuming GO, so a request that was never sent, let alone
/// ACKed, is provably safe to resend).
///
/// The interleaving is ORDER-ONLY — no actor has to win a race:
/// 1. One exec (nonce append via a --map'd dir) parks at
///    `exec.post_connect_pre_send`: connection #1 exists and NOTHING has been
///    sent on it. The agent side sits in its natural request read.
/// 2. `fcvm snapshot create --pid` runs TO COMPLETION while the client is
///    parked. The pause resets vsock, killing connection #1 with certainty;
///    the agent's pending read fails and it returns to accept, having
///    consumed nothing.
/// 3. The go-file releases the client into the dead connection: the request
///    write fails (or the ACK read sees EOF) → "reconnecting to resend" →
///    connection #2 → ACK → GO → the command runs exactly once.
///
/// The previous version manufactured its in-flight window with a guest-side
/// 2s stall the host had to outrun (guest marker propagation + go-file poll +
/// the Pause call, all inside 2s). CI runners lost that race on all 8 jobs of
/// run 31470581069, both tries, at the "reconnecting to resend" assert. A
/// test that only passes when the machine is fast enough pins nothing; this
/// version replaces the sleep with a client-side hold and a COMPLETED
/// snapshot, so the orphan exists by construction at any machine speed.
///
/// Oracle: create exits 0; exec exits 0; the client log shows the resend
/// happened and the resent request completed ACK/GO; the nonce appears
/// EXACTLY once (double-execution tripwire: if fc-agent ever executed without
/// GO, or the client resent a consumed request, the count would be 2).
#[tokio::test]
async fn test_lifecycle_interleave_exec_resend_across_snapshot_pause() -> Result<()> {
    let (vm_name, _, snap_tag, _) = common::unique_names("ilv-resend");
    let host_dir = PathBuf::from(format!("/tmp/{}-map", vm_name));
    std::fs::create_dir_all(&host_dir)?;
    let map_arg = format!("{}:/mnt/test", host_dir.display());
    // Unique env → unique snapshot key → deterministic cold boot every run.
    let env_unique = format!("ILV_ID={}", vm_name);

    let (mut child, pid, _vm_log) = common::spawn_fcvm_with_env_and_log_path(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--map",
            &map_arg,
            "--env",
            &env_unique,
            "--health-check",
            "http://localhost/",
            common::TEST_IMAGE,
        ],
        &[],
    )
    .await?;
    common::poll_health_by_pid(pid, 300).await?;
    let base_key = ls_vm_by_pid(pid)
        .await?
        .and_then(|s| s.config.snapshot_name);

    // Launch the exec and wait until it is parked with connection #1 open and
    // the request unsent (the failpoint marker goes to its stderr FILE, which
    // is readable mid-flight, unlike a pipe).
    let nonce = format!("nonce-{}", vm_name);
    let script = format!("echo {} >> /mnt/test/nonce.txt", nonce);
    let go_file = PathBuf::from(format!("/tmp/{}-exec-go", vm_name));
    let _ = std::fs::remove_file(&go_file);
    let exec_stderr_path = PathBuf::from(format!("/tmp/{}-exec-stderr.log", vm_name));
    let failpoint_spec = format!(
        "exec.post_connect_pre_send:block_until_file:{}",
        go_file.display()
    );
    let exec_child = spawn_exec_stderr_to_file(
        pid,
        &script,
        &exec_stderr_path,
        &[("FCVM_FAILPOINT", &failpoint_spec)],
    )?;
    wait_for_marker(
        &exec_stderr_path,
        "FAILPOINT exec.post_connect_pre_send reached",
        0,
        Duration::from_secs(30),
    )
    .await?;

    // Snapshot create runs TO COMPLETION while the client is parked: after
    // this line, connection #1 is dead by construction — order, not timing.
    let (mut create_child, _create_pid, create_log) = common::spawn_fcvm_with_env_and_log_path(
        &[
            "snapshot",
            "create",
            "--pid",
            &pid.to_string(),
            "--tag",
            &snap_tag,
        ],
        &[],
    )
    .await?;
    let create_status = wait_exit(&mut create_child, Duration::from_secs(180)).await?;

    // Release the client into the dead connection.
    std::fs::write(&go_file, b"go").context("creating exec go-file")?;
    let exec_output = tokio::time::timeout(Duration::from_secs(120), exec_child.wait_with_output())
        .await
        .context("exec did not finish within 120s")?
        .context("collecting exec output")?;
    let exec_stderr =
        std::fs::read_to_string(&exec_stderr_path).context("reading exec stderr file")?;
    let nonce_count = settled_nonce_count(&host_dir.join("nonce.txt"), &nonce).await;

    // Teardown before asserting so a failed assert can't leak the VM.
    let _ = std::fs::remove_file(&go_file);
    common::kill_process(pid).await;
    let _ = child.wait().await;
    cleanup_snapshot_keys(&[base_key, Some(snap_tag.clone())]).await;
    let _ = std::fs::remove_dir_all(&host_dir);
    let _ = std::fs::remove_file(&exec_stderr_path);

    assert!(
        create_status.success(),
        "snapshot create must succeed (status {:?}); create log tail:\n{}",
        create_status,
        log_tail(&create_log, 40)
    );
    assert!(
        exec_output.status.success(),
        "exec must exit 0 after the resend (status {:?}); exec stderr:\n{}",
        exec_output.status,
        exec_stderr
    );
    assert!(
        !exec_stderr.contains("RELEASED BY TIMEOUT"),
        "the failpoint hold expired before the go-file — the snapshot create \
         outlived the hold cap and the interleaving degraded back into a race; \
         exec stderr:\n{}",
        exec_stderr
    );
    assert!(
        exec_stderr.contains("reconnecting to resend"),
        "the completed snapshot must have killed connection #1 and forced a \
         resend — without it this test pins nothing; exec stderr:\n{}",
        exec_stderr
    );
    assert!(
        exec_stderr.contains("ACK received, sending GO"),
        "the resent request must complete the ACK/GO handshake; exec stderr:\n{}",
        exec_stderr
    );
    assert_eq!(
        nonce_count, 1,
        "nonce must appear EXACTLY once (double-execution tripwire); exec stderr:\n{}",
        exec_stderr
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// CASE: go_floor_across_ack_stall
// ---------------------------------------------------------------------------

/// Pins: the GO read's 2s fresh floor after a long post-ACK stall (part of the
/// `exec-ready-ack` branch). fc-agent's whole handshake shares one 10s
/// deadline; the GO read recomputes `go_deadline = deadline.max(now + 2s)`
/// with `now` taken AFTER the `exec.post_ack_pre_go` hold. The client sends GO
/// immediately after ACK, so the GO bytes sit in the socket buffer across the
/// stall.
///
/// The stall is 12s — deliberately LONGER than the agent's 10s handshake
/// deadline. A shorter stall (e.g. 4s) leaves ~6s of the shared deadline and
/// passes even WITHOUT the floor, pinning nothing. At 12s the deadline is
/// exhausted when the hold releases: only the recomputed 2s floor lets the
/// agent consume the buffered GO. If the floor regresses (deadline computed
/// before the hold), the agent closes without executing and the client
/// surfaces a loud post-GO error → exit != 0 → this test fails.
///
/// Oracle: exec exits 0, the nonce appears exactly once, and the client log
/// shows a single handshake attempt (ACK on attempt 1, no resend).
#[tokio::test]
async fn test_lifecycle_interleave_go_floor_across_ack_stall() -> Result<()> {
    let (vm_name, _, _, _) = common::unique_names("ilv-gofloor");
    let host_dir = PathBuf::from(format!("/tmp/{}-map", vm_name));
    std::fs::create_dir_all(&host_dir)?;
    let map_arg = format!("{}:/mnt/test", host_dir.display());
    let env_unique = format!("ILV_ID={}", vm_name);

    let (mut child, pid, vm_log) = common::spawn_fcvm_with_env_and_log_path(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--map",
            &map_arg,
            "--env",
            &env_unique,
            "--health-check",
            "http://localhost/",
            common::TEST_IMAGE,
        ],
        &[("FCVM_GUEST_FAILPOINT", "exec.post_ack_pre_go:sleep:12000")],
    )
    .await?;

    common::poll_health_by_pid(pid, 300).await?;
    let base_key = ls_vm_by_pid(pid)
        .await?
        .and_then(|s| s.config.snapshot_name);

    let nonce = format!("nonce-{}", vm_name);
    let script = format!("echo {} >> /mnt/test/nonce.txt", nonce);
    let vm_cursor = log_len(&vm_log);
    let exec_child = spawn_exec_capture(pid, &script)?;

    // Non-vacuity: the stall must actually be armed and hit.
    wait_for_marker(
        &vm_log,
        "FAILPOINT exec.post_ack_pre_go reached",
        vm_cursor,
        Duration::from_secs(30),
    )
    .await?;

    let exec_output = tokio::time::timeout(Duration::from_secs(90), exec_child.wait_with_output())
        .await
        .context("exec did not finish within 90s (12s stall + command)")?
        .context("collecting exec output")?;
    let exec_stderr = String::from_utf8_lossy(&exec_output.stderr).to_string();
    let nonce_count = settled_nonce_count(&host_dir.join("nonce.txt"), &nonce).await;

    common::kill_process(pid).await;
    let _ = child.wait().await;
    cleanup_snapshot_keys(&[base_key]).await;
    let _ = std::fs::remove_dir_all(&host_dir);

    assert!(
        exec_output.status.success(),
        "exec must exit 0 across the 12s post-ACK stall (2s GO floor); \
         status {:?}; exec stderr:\n{}",
        exec_output.status,
        exec_stderr
    );
    assert_eq!(
        count_occurrences(&exec_stderr, "ACK received, sending GO"),
        1,
        "exactly one handshake attempt (ACK on the first connection); exec stderr:\n{}",
        exec_stderr
    );
    assert!(
        !exec_stderr.contains("reconnecting to resend")
            && !exec_stderr.contains("never acknowledged"),
        "no resend may happen — ACK arrived before the stall; exec stderr:\n{}",
        exec_stderr
    );
    assert_eq!(
        nonce_count, 1,
        "nonce must appear exactly once; exec stderr:\n{}",
        exec_stderr
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// CASE: slow_first_egress_connection
// ---------------------------------------------------------------------------

/// Pins: a guest whose egress proxy needs 15 s for its first connection starts its container.
/// Guests that shared their CPUs with many others took up to 13.6 s, and the agent gave the
/// launch up after 10 s ("Container failed to start").
#[tokio::test]
async fn test_lifecycle_interleave_a_slow_first_egress_connection_does_not_end_the_launch(
) -> Result<()> {
    let (vm_name, _, _, _) = common::unique_names("ilv-egress");
    let (mut child, pid, vm_log) = common::spawn_fcvm_with_env_and_log_path(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--no-snapshot",
            common::TEST_IMAGE,
        ],
        &[(
            "FCVM_GUEST_FAILPOINT",
            "launch.egress_pre_connect:sleep:15000",
        )],
    )
    .await?;
    let healthy = common::poll_health_by_pid(pid, 300).await;
    // Non-vacuity: the delay was armed and hit.
    let delayed = wait_for_marker(
        &vm_log,
        "FAILPOINT launch.egress_pre_connect reached",
        0,
        Duration::from_secs(5),
    )
    .await;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    delayed?;
    healthy.context("a guest whose first egress connection took 15 s")
}

// ---------------------------------------------------------------------------
// CASE: healthy_means_live_dataplane
// ---------------------------------------------------------------------------

/// Pins: the first-healthy gate (`healthy-after-startup-snapshot` branch).
/// The first healthy check triggers startup-snapshot creation, which PAUSES
/// the VM; the fix makes the health monitor defer persisting Healthy until
/// that pause/resume cycle completed and was acked. So the very first
/// externally observable Healthy implies running vCPUs and a live dataplane.
///
/// `snapshot.pre_pause:sleep:3000` in the VM process inflates every snapshot
/// pause window to ≥3s (pre-start AND startup snapshot). The test polls the
/// state file every 50ms and, at the FIRST observation of Healthy, fires a
/// single `curl --max-time 2` at the forwarded loopback ip:port. If the gate
/// ever regresses (Healthy persisted before/during the startup-snapshot
/// pause), the 50ms poll lands inside the ≥3s frozen window and the one-shot
/// 2s curl deterministically times out.
///
/// This test's SUBJECT is the startup-snapshot lifecycle, so it opts into
/// snapshots explicitly (`spawn_fcvm_snapshots_enabled_*`) instead of
/// inheriting the lane's env — the SnapshotDisabled CI lane's
/// `FCVM_NO_SNAPSHOT=1` covers the no-snapshot path of ORDINARY tests and
/// must not silently turn off the very pause this test pins.
#[tokio::test]
async fn test_lifecycle_interleave_healthy_means_live_dataplane() -> Result<()> {
    let (vm_name, _, _, _) = common::unique_names("ilv-healthy");
    // Unique env → unique base AND startup snapshot keys → the startup
    // snapshot is CREATED this run (a warm start would skip the pause and
    // make this test vacuous).
    let env_unique = format!("ILV_ID={}", vm_name);
    let (_host_port_held, host_port) = common::test_ports::reserved_port_number();
    let publish_arg = format!("{}:80", host_port);

    let (mut child, pid, vm_log) = common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--publish",
            &publish_arg,
            "--env",
            &env_unique,
            "--health-check",
            "http://localhost/",
            common::TEST_IMAGE,
        ],
        &[("FCVM_FAILPOINT", "snapshot.pre_pause:sleep:3000")],
    )
    .await?;

    // Discover vm_id + loopback IP as soon as the state file exists (long
    // before healthy), then poll the state FILE directly at 50ms — `fcvm ls`
    // subprocesses are too slow to pin a 3s window.
    let discover_deadline = Instant::now() + Duration::from_secs(180);
    let (vm_id, loopback_ip) = loop {
        if let Some(state) = ls_vm_by_pid(pid).await? {
            if let Some(ip) = state.config.network.loopback_ip.clone() {
                break (state.vm_id, ip);
            }
        }
        if child.try_wait()?.is_some() {
            anyhow::bail!(
                "fcvm exited before creating VM state; log tail:\n{}",
                log_tail(&vm_log, 40)
            );
        }
        if Instant::now() > discover_deadline {
            anyhow::bail!("VM state with loopback_ip never appeared");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let state_path = fcvm::state::StateManager::new(fcvm::paths::state_dir()).state_file(&vm_id);

    // 50ms poll for the FIRST Healthy observation.
    let poll_deadline = Instant::now() + Duration::from_secs(300);
    loop {
        let healthy = std::fs::read_to_string(&state_path)
            .ok()
            .and_then(|c| serde_json::from_str::<fcvm::state::VmState>(&c).ok())
            .map(|s| s.health_status == fcvm::state::HealthStatus::Healthy)
            .unwrap_or(false);
        if healthy {
            break;
        }
        if child.try_wait()?.is_some() {
            anyhow::bail!(
                "fcvm exited before Healthy; log tail:\n{}",
                log_tail(&vm_log, 40)
            );
        }
        if Instant::now() > poll_deadline {
            anyhow::bail!(
                "VM never became Healthy; log tail:\n{}",
                log_tail(&vm_log, 40)
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // FIRST observation of Healthy → immediately one single-shot curl.
    let curl = tokio::process::Command::from(common::direct_curl())
        .args([
            "-sS",
            "--max-time",
            "2",
            &format!("http://{}:{}/", loopback_ip, host_port),
        ])
        .output()
        .await
        .context("running curl")?;
    let curl_ok = curl.status.success() && !curl.stdout.is_empty();
    let curl_err = String::from_utf8_lossy(&curl.stderr).to_string();

    // Non-vacuity: this run must actually have created the startup snapshot
    // (the pause the gate defers Healthy across) with the inflated window.
    let created_startup = log_contains(&vm_log, "Creating startup snapshot");
    let prepause_hit = log_contains(&vm_log, "FAILPOINT snapshot.pre_pause reached");
    let base_key = ls_vm_by_pid(pid)
        .await?
        .and_then(|s| s.config.snapshot_name);

    common::kill_process(pid).await;
    let _ = child.wait().await;
    cleanup_snapshot_keys(&[base_key]).await;

    assert!(
        created_startup,
        "the startup snapshot must be created THIS run (cold boot) or the gate \
         is never exercised; log tail:\n{}",
        log_tail(&vm_log, 40)
    );
    assert!(
        prepause_hit,
        "the snapshot.pre_pause hold must have fired (failpoint armed); log tail:\n{}",
        log_tail(&vm_log, 40)
    );
    assert!(
        curl_ok,
        "single-shot curl at the FIRST observed Healthy must succeed — Healthy \
         with a paused/frozen dataplane is the exact bug the healthy-after-\
         startup-snapshot fix removed (curl status {:?}, stderr: {})",
        curl.status, curl_err
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// CASE: quiesce_survives_long_prepause
// ---------------------------------------------------------------------------

/// Pins: serial-safe pre-start snapshot creation (`serial-safe-snapshots`
/// branch). The guest quiesces its console (flush + gate + TIOCOUTQ drain)
/// BEFORE sending cache-ready; the host's pre-start snapshot pause can
/// therefore never capture the UART mid-transmit. A mid-transmit capture
/// poisons the snapshot: every restore has a dead serial console (the guest
/// 8250 driver waits forever for a TX interrupt that never comes).
///
/// Interleaving: the container spams console output; the guest holds 1s
/// between quiesce and the cache-ready send (`cache_ready.pre_send:sleep:1000`)
/// and the host holds 2s more before the pause (`snapshot.pre_pause:sleep:2000`)
/// — a ≥3s window in which un-quiesced output WOULD put bytes in the UART.
///
/// Run 1 (unique cmd → cold) CREATES the pre-start snapshot inside that
/// widened window. Run 2 (same cmd/env → same key) RESTORES it. Oracle on run
/// 2: the restore path was taken (no silent cold-boot fallback), an fc-agent
/// serial line and the container's output appear after restore, the
/// dead-serial watchdog ERROR ("captured the guest UART mid-transmit") never
/// fires, the run reaches healthy, and SIGTERM produces an orderly exit.
///
/// Both runs' SUBJECT is the pre-start snapshot lifecycle, so they opt into
/// snapshots explicitly (`spawn_fcvm_snapshots_enabled_*`) — the
/// SnapshotDisabled lane's `FCVM_NO_SNAPSHOT=1` must not leak in and remove
/// the create/restore path this test pins.
#[tokio::test]
async fn test_lifecycle_interleave_quiesce_survives_long_prepause() -> Result<()> {
    let (run1_name, run2_name, _, _) = common::unique_names("ilv-quiesce");
    let canary = format!("serial-canary-{}", run1_name);
    // Unique canary in the cmd → unique snapshot key → run 1 always cold.
    let script = format!(
        "i=0; while true; do echo {} $i; i=$((i+1)); sleep 1; done",
        canary
    );
    let env: [(&str, &str); 2] = [
        ("FCVM_FAILPOINT", "snapshot.pre_pause:sleep:2000"),
        ("FCVM_GUEST_FAILPOINT", "cache_ready.pre_send:sleep:1000"),
    ];

    // --- Run 1: cold boot, creates the pre-start snapshot inside the widened
    // quiesce window, and must itself have a live serial console.
    let (mut child1, pid1, log1) = common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
        &[
            "podman",
            "run",
            "--name",
            &run1_name,
            common::ALPINE_IMAGE,
            "sh",
            "-c",
            &script,
        ],
        &env,
    )
    .await?;
    common::poll_health_by_pid(pid1, 300).await?;
    wait_for_marker(
        &log1,
        "Pre-start snapshot created successfully",
        0,
        Duration::from_secs(60),
    )
    .await?;
    // The console guard buffers the guest hold's marker during the quiesce and
    // flushes it afterwards — its presence proves the guest hold really ran.
    wait_for_marker(
        &log1,
        "FAILPOINT cache_ready.pre_send reached",
        0,
        Duration::from_secs(60),
    )
    .await?;
    wait_for_marker(&log1, &canary, 0, Duration::from_secs(30)).await?;
    let run1_cold = log_contains(&log1, "Snapshot miss");
    let run1_prepause = log_contains(&log1, "FAILPOINT snapshot.pre_pause reached");
    let base_key = ls_vm_by_pid(pid1)
        .await?
        .and_then(|s| s.config.snapshot_name);
    common::kill_process(pid1).await;
    let _ = child1.wait().await;

    assert!(run1_cold, "run 1 must be a cold boot (unique cmd)");
    assert!(
        run1_prepause,
        "run 1 must hit the inflated snapshot.pre_pause hold"
    );

    // --- Run 2: same cmd + env → pre-start snapshot hit → restore.
    let (mut child2, pid2, log2) = common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
        &[
            "podman",
            "run",
            "--name",
            &run2_name,
            common::ALPINE_IMAGE,
            "sh",
            "-c",
            &script,
        ],
        &env,
    )
    .await?;
    let restore_hit = wait_for_marker(
        &log2,
        "Pre-start snapshot hit! Restoring from cached snapshot",
        0,
        Duration::from_secs(90),
    )
    .await;
    if let Err(e) = restore_hit {
        common::kill_process(pid2).await;
        let _ = child2.wait().await;
        cleanup_snapshot_keys(std::slice::from_ref(&base_key)).await;
        return Err(e.context("run 2 must restore the pre-start snapshot"));
    }
    common::poll_health_by_pid(pid2, 300).await?;
    // An fc-agent line over the restored UART. A restore's progress lines, the
    // quiesce guard's buffered ones included, reach the log over the output vsock
    // connection under `fcvm::agent` and prove nothing about the UART; the one line
    // fc-agent writes to the console when it hands them over is logged under
    // `fcvm::console`, as every console line of fc-agent's is.
    wait_for_marker(
        &log2,
        "fcvm::console: [fc-agent]",
        0,
        Duration::from_secs(30),
    )
    .await?;
    // The container's console output flows after restore too.
    wait_for_marker(&log2, &canary, 0, Duration::from_secs(90)).await?;

    let watchdog_fired = log_contains(&log2, "captured the guest UART mid-transmit");
    let run2_fell_back_cold = log_contains(&log2, "Snapshot miss");

    // Orderly shutdown is part of the oracle: raw SIGTERM, no SIGKILL fallback.
    sigterm(pid2).await;
    let exit2 = wait_exit(&mut child2, Duration::from_secs(60)).await;
    cleanup_snapshot_keys(&[base_key]).await;

    assert!(
        !watchdog_fired,
        "the dead-serial watchdog fired: the pre-start snapshot captured the \
         UART mid-transmit — the serial-safe-snapshots quiesce regressed; \
         run 2 log tail:\n{}",
        log_tail(&log2, 40)
    );
    assert!(
        !run2_fell_back_cold,
        "run 2 silently fell back to a cold boot instead of restoring; \
         log tail:\n{}",
        log_tail(&log2, 40)
    );
    let exit2 = exit2.context("run 2 must exit in bounded time after SIGTERM")?;
    println!("run 2 exited after SIGTERM with {:?}", exit2);
    Ok(())
}

// ---------------------------------------------------------------------------
// CASE: sigterm_before_cache_hit_restore_gate
// ---------------------------------------------------------------------------

/// Pins issue 1162: a SIGTERM that reaches `podman run` during a snapshot cache
/// hit, after `podman run` installed its signal handler and before the restore
/// created its own lifecycle gate and signal streams, stops the run.
///
/// Run 1 cold-boots a unique command and creates its pre-start snapshot. Run 2
/// repeats the command, so it restores, and is held at `restore.locked`: the
/// restore holds the snapshot's shared generation lock and has not yet created
/// its gate. SIGTERM is sent there, and `podman run`'s own handler records it
/// before the hold is released.
///
/// RED BEFORE THE FIX: the signal cancelled only `podman run`'s gate, which
/// nothing on the cache-hit path checks. The restore created a fresh gate, the
/// clone published lifecycle readiness and ran until the test killed it.
#[tokio::test]
async fn test_lifecycle_interleave_sigterm_before_cache_hit_restore_gate() -> Result<()> {
    let (run1_name, run2_name, _, _) = common::unique_names("ilv-hit-sigterm");
    // Unique command, unique snapshot key: run 1 is always cold, run 2 a hit.
    let script = format!("echo {run1_name}; sleep 3600");
    let go_file = PathBuf::from(format!("/tmp/{run2_name}-restore-locked-go"));
    remove_file_if_exists(&go_file).context("removing stale restore.locked go-file")?;

    let (mut child1, pid1, log1) = common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
        &[
            "podman",
            "run",
            "--name",
            &run1_name,
            common::ALPINE_IMAGE,
            "sh",
            "-c",
            &script,
        ],
        &[],
    )
    .await?;
    let seeded: Result<Option<String>> = async {
        common::poll_health_by_pid(pid1, 300).await?;
        wait_for_marker(
            &log1,
            "Pre-start snapshot created successfully",
            0,
            Duration::from_secs(60),
        )
        .await?;
        Ok(ls_vm_by_pid(pid1)
            .await?
            .and_then(|state| state.config.snapshot_name))
    }
    .await;
    common::kill_process(pid1).await;
    let _ = child1.wait().await;
    let base_key = seeded.context("run 1 must create the pre-start snapshot")?;
    anyhow::ensure!(base_key.is_some(), "run 1 recorded no snapshot key");

    let failpoint_spec = format!("restore.locked:block_until_file:{}", go_file.display());
    let (mut child2, pid2, log2) = common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
        &[
            "podman",
            "run",
            "--name",
            &run2_name,
            common::ALPINE_IMAGE,
            "sh",
            "-c",
            &script,
        ],
        &[("FCVM_FAILPOINT", &failpoint_spec)],
    )
    .await?;
    let exercise: Result<std::process::ExitStatus> = async {
        let held_at = wait_for_marker(
            &log2,
            "FAILPOINT restore.locked reached",
            0,
            Duration::from_secs(120),
        )
        .await
        .context("run 2 must restore the cached snapshot")?;
        sigterm(pid2).await;
        wait_for_marker(
            &log2,
            "received SIGTERM, shutting down VM",
            held_at,
            Duration::from_secs(30),
        )
        .await
        .context("podman run's handler must record the signal while the restore is held")?;
        anyhow::ensure!(
            search_log_from(&log2, "FAILPOINT restore.locked released", held_at).is_none(),
            "the restore left restore.locked before the signal was recorded"
        );
        std::fs::write(&go_file, b"go").context("releasing restore.locked")?;
        wait_exit(&mut child2, Duration::from_secs(60))
            .await
            .with_context(|| {
                format!(
                    "run 2 kept running after SIGTERM; log tail:\n{}",
                    log_tail(&log2, 40)
                )
            })
    }
    .await;

    let _ = std::fs::write(&go_file, b"cleanup");
    if exercise.is_err() {
        common::kill_process(pid2).await;
        let _ = child2.wait().await;
    }
    cleanup_snapshot_keys(&[base_key]).await;
    let _ = remove_file_if_exists(&go_file);

    let status = exercise?;
    anyhow::ensure!(
        !status.success(),
        "run 2 reported success after SIGTERM; log tail:\n{}",
        log_tail(&log2, 40)
    );
    anyhow::ensure!(
        !log_contains(&log2, "VM lifecycle ready"),
        "the clone published lifecycle readiness after SIGTERM; log tail:\n{}",
        log_tail(&log2, 40)
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// CASE: no_leaks_after_interleaved_teardown
// ---------------------------------------------------------------------------

/// Pins: teardown racing a HELD snapshot pause window leaks nothing. SIGTERM
/// is delivered while the VM process is parked inside the pre-start snapshot's
/// `snapshot.pre_pause` hold (sequenced on the failpoint marker, and proven by
/// the "released" marker not yet being in the log at signal time). The hold is
/// 10s: wide enough that the harness's marker-to-signal latency can never
/// escape the window.
///
/// By design the in-flight snapshot runs to completion after the signal
/// (dropping the create future between pause and resume would wedge the VM —
/// see `create_snapshot_interruptible`), then shutdown proceeds. The oracle is
/// the postcondition of the exec-orphaned/serial-safe/healthy-gate era
/// teardown work: the process exits within a bounded window WITHOUT SIGKILL,
/// and afterwards this VM's firecracker and pasta processes are gone and its
/// state file is deleted.
///
/// The interleaving under test IS the pre-start snapshot's pause window, so
/// the VM opts into snapshots explicitly (`spawn_fcvm_snapshots_enabled_*`) —
/// under the SnapshotDisabled lane's inherited `FCVM_NO_SNAPSHOT=1` the
/// snapshot.pre_pause hold would never be reached.
#[tokio::test]
async fn test_lifecycle_interleave_no_leaks_after_interleaved_teardown() -> Result<()> {
    let (vm_name, _, _, _) = common::unique_names("ilv-teardown");
    // Unique cmd → unique snapshot key → the pre-start snapshot is created
    // (and therefore snapshot.pre_pause is hit) on THIS run.
    let script = format!("echo boot-{}; exec sleep 300", vm_name);

    let (mut child, pid, vm_log) = common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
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
        &[("FCVM_FAILPOINT", "snapshot.pre_pause:sleep:10000")],
    )
    .await?;

    // Wait until the VM process is parked in the pre-pause hold.
    let reached_at = wait_for_marker(
        &vm_log,
        "FAILPOINT snapshot.pre_pause reached",
        0,
        Duration::from_secs(300),
    )
    .await?;

    // PID identity is published before lifecycle supervision is completely installed.
    // The readiness bit is the durable barrier that makes this exact child capture
    // meaningful rather than a race against final resource ownership publication.
    let ready_state = ls_vm_by_pid(pid)
        .await?
        .context("VM state disappeared at the held snapshot window")?;
    anyhow::ensure!(
        ready_state.lifecycle_ready,
        "snapshot.pre_pause must run only after lifecycle readiness is published"
    );

    // Capture THIS VM's firecracker and pasta (pid + start_time, immune to
    // PID reuse) while it is parked.
    let firecrackers = find_descendants_with_comm_prefix(pid, "firecracker");
    let pastas = find_descendants_with_comm_prefix(pid, "pasta");
    assert!(
        !firecrackers.is_empty(),
        "a running VM must have a firecracker descendant"
    );
    assert!(
        !pastas.is_empty(),
        "a rootless VM must have a pasta descendant"
    );

    // Prove we are still INSIDE the held window, then SIGTERM.
    assert!(
        search_log_from(&vm_log, "FAILPOINT snapshot.pre_pause released", reached_at).is_none(),
        "the pre-pause hold ended before SIGTERM could be delivered — the \
         interleaving did not happen (harness too slow?)"
    );
    sigterm(pid).await;

    // Bounded orderly exit. The bound covers the remaining hold (≤10s), the
    // to-completion snapshot (pause/save/resume of a 1GiB VM), and teardown.
    // No SIGKILL fallback: a hang here IS the bug this case exists to catch.
    let status = wait_exit(&mut child, Duration::from_secs(60))
        .await
        .with_context(|| {
            format!(
                "fcvm did not exit within 60s of SIGTERM during a held pre-pause \
                 window; log tail:\n{}",
                log_tail(&vm_log, 40)
            )
        })?;
    println!("fcvm exited after SIGTERM with {:?}", status);

    // No leaked processes for this VM (poll ≤15s: cleanup finishes just before
    // fcvm exits, but give reaping a moment under load).
    let leak_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let leaked: Vec<String> = firecrackers
            .iter()
            .chain(pastas.iter())
            .filter(|p| p.alive())
            .map(|p| format!("{} (pid {})", p.comm, p.pid))
            .collect();
        if leaked.is_empty() {
            break;
        }
        if Instant::now() > leak_deadline {
            panic!(
                "leaked processes after teardown during held pause window: {:?}",
                leaked
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // No state file for this VM remains.
    assert!(
        !state_file_for_name_exists(&vm_name),
        "state file for {} must be deleted on teardown",
        vm_name
    );

    // Best-effort cache cleanup: the interrupted-but-completed pre-start
    // snapshot left a cache entry under this run's unique key; recover the key
    // from the log line "Creating pre-start snapshot snapshot_key=<key>".
    if let Some(pos) = search_log_from(&vm_log, "Creating pre-start snapshot", 0) {
        let content = std::fs::read_to_string(&vm_log).unwrap_or_default();
        // Find the line containing that byte offset and extract snapshot_key=…
        let upto = (pos as usize).min(content.len());
        let line_start = content[..upto].rfind('\n').map(|i| i + 1).unwrap_or(0);
        let line = content[line_start..].lines().next().unwrap_or("");
        if let Some(key) = line
            .split_whitespace()
            .find_map(|tok| tok.strip_prefix("snapshot_key="))
        {
            let key = key.trim_matches('"').to_string();
            cleanup_snapshot_keys(&[Some(key)]).await;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// CASE: cancellation_wins_before_lifecycle_ready_claim
// ---------------------------------------------------------------------------

/// Holds the owner after its old cancellation precheck but before the atomic
/// lifecycle-ready claim. SIGTERM must claim cancellation while the hold is
/// active, and releasing the hold must lead directly to cleanup without ever
/// persisting `lifecycle_ready=true`.
#[tokio::test]
async fn test_lifecycle_interleave_cancellation_wins_before_lifecycle_ready_claim() -> Result<()> {
    let (vm_name, _, _, _) = common::unique_names("ilv-ready-cancel");
    let go_file = PathBuf::from(format!("/tmp/{}-ready-go", vm_name));
    remove_file_if_exists(&go_file).context("removing stale lifecycle-ready go-file")?;

    let failpoint_spec = format!(
        "lifecycle.before_ready_claim:block_until_file:{}",
        go_file.display()
    );
    let (child, pid, vm_log) = common::spawn_fcvm_with_env_and_log_path(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--network",
            "rootless",
            "--no-snapshot",
            common::ALPINE_IMAGE,
            "sleep",
            "300",
        ],
        &[("FCVM_FAILPOINT", &failpoint_spec)],
    )
    .await
    .context("spawning VM held before lifecycle-ready claim")?;
    let process = PinnedProcess::capture(pid).context("pinning held VM process")?;
    let mut fixture = Some((child, process));
    let mut exact_artifacts = None;

    let exercise: Result<()> = async {
        let reached_at = wait_for_marker(
            &vm_log,
            "FAILPOINT lifecycle.before_ready_claim reached",
            0,
            Duration::from_secs(180),
        )
        .await?;

        let (child, _) = fixture.as_mut().context("held VM fixture disappeared")?;
        let artifacts = wait_for_artifacts(&vm_name, child, Duration::from_secs(10)).await?;
        anyhow::ensure!(
            artifacts.state.pid == Some(pid),
            "readiness claim must follow PID publication, found {:?}",
            artifacts.state.pid
        );
        anyhow::ensure!(
            !artifacts.state.lifecycle_ready,
            "VM became lifecycle-ready before the held atomic claim"
        );
        exact_artifacts = Some(artifacts.clone());

        let (_, process) = fixture.as_ref().context("held VM identity disappeared")?;
        process.signal(libc::SIGTERM)?;
        wait_for_marker(
            &vm_log,
            "received SIGTERM, shutting down VM",
            reached_at,
            Duration::from_secs(10),
        )
        .await
        .context("signal handler did not claim cancellation while readiness was held")?;
        anyhow::ensure!(
            search_log_from(
                &vm_log,
                "FAILPOINT lifecycle.before_ready_claim released",
                reached_at
            )
            .is_none(),
            "readiness hold released before cancellation was observed"
        );

        let held_state = fcvm::state::StateManager::new(fcvm::paths::state_dir())
            .load_state(&artifacts.vm_id)
            .await
            .context("loading state after cancellation won readiness gate")?;
        anyhow::ensure!(
            !held_state.lifecycle_ready,
            "cancellation winner published lifecycle readiness while the claim was held"
        );

        std::fs::write(&go_file, b"go").context("releasing lifecycle-ready claim")?;
        wait_for_marker(
            &vm_log,
            "FAILPOINT lifecycle.before_ready_claim released",
            reached_at,
            Duration::from_secs(10),
        )
        .await?;

        let (child, _) = fixture
            .as_mut()
            .context("held VM disappeared before cleanup")?;
        wait_exit(child, Duration::from_secs(60))
            .await
            .with_context(|| {
                format!(
                    "VM did not clean up after cancellation won readiness; log tail:\n{}",
                    log_tail(&vm_log, 60)
                )
            })?;
        wait_for_artifacts_removed(&artifacts, Duration::from_secs(15)).await?;
        Ok(())
    }
    .await;

    let mut cleanup_errors = Vec::new();
    if let Err(error) = std::fs::write(&go_file, b"cleanup") {
        cleanup_errors.push(format!("releasing readiness hold during cleanup: {error}"));
    }
    let mut child_stopped = true;
    if let Some((child, process)) = fixture.as_mut() {
        if let Err(error) = stop_test_child(child, process).await {
            child_stopped = false;
            cleanup_errors.push(format!("stopping held VM fixture: {error:#}"));
        }
    }
    if exercise.is_err() && child_stopped {
        if exact_artifacts.is_none() {
            match artifacts_for_name(&vm_name) {
                Ok(found) => exact_artifacts = found,
                Err(error) => cleanup_errors.push(format!(
                    "finding held VM artifacts during cleanup: {error:#}"
                )),
            }
        }
        if let Some(artifacts) = &exact_artifacts {
            if let Err(error) = cleanup_exact_artifacts(artifacts) {
                cleanup_errors.push(format!("cleaning held VM artifacts: {error:#}"));
            }
        }
    }
    if let Err(error) = remove_file_if_exists(&go_file) {
        cleanup_errors.push(format!("removing lifecycle-ready go-file: {error:#}"));
    }

    if let Err(error) = exercise {
        if !cleanup_errors.is_empty() {
            return Err(error.context(format!(
                "fixture cleanup also failed:\n- {}",
                cleanup_errors.join("\n- ")
            )));
        }
        return Err(error);
    }
    if !cleanup_errors.is_empty() {
        anyhow::bail!("fixture cleanup failed:\n- {}", cleanup_errors.join("\n- "));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// CASE: early_published_connection_cannot_poison_restored_ingress
// ---------------------------------------------------------------------------

/// Pins the external-flow generation boundary against the exact hostile
/// ordering that used to wedge a later request for roughly one TCP timeout:
/// rootless pasta has already published the clone's host port, but the restored
/// VMM has not resumed yet. One client completes a host-side TCP connect and
/// closes it inside that window. After release, the clone must finish
/// cookie-bound cleanup and the first fresh HTTP request must succeed within a
/// short bound; retrying for 108 seconds would hide the failure.
#[tokio::test]
async fn test_lifecycle_interleave_early_connection_cannot_poison_restored_ingress() -> Result<()> {
    use tokio::io::AsyncWriteExt;

    let (baseline_name, clone_name, snapshot_name, _) = common::unique_names("ilv-early-ingress");
    let go_file = PathBuf::from(format!("/tmp/{clone_name}-restore-go"));
    remove_file_if_exists(&go_file).context("removing stale restore go-file")?;
    let (_host_port_held, host_port) = common::test_ports::reserved_port_number();
    let publish_arg = format!("{host_port}:80");

    let mut baseline: Option<(tokio::process::Child, PinnedProcess)> = None;
    let mut clone: Option<(tokio::process::Child, PinnedProcess, PathBuf)> = None;
    let mut clone_artifacts: Option<VmArtifacts> = None;
    let mut snapshot_created = false;

    let exercise: Result<()> = async {
        let (baseline_child, baseline_pid) = common::spawn_fcvm_with_logs(
            &[
                "podman",
                "run",
                "--name",
                &baseline_name,
                "--network",
                "rootless",
                "--no-snapshot",
                "--publish",
                &publish_arg,
                "--health-check",
                "http://localhost:80",
                common::TEST_IMAGE,
            ],
            &baseline_name,
        )
        .await
        .context("spawning published baseline")?;
        let baseline_process =
            PinnedProcess::capture(baseline_pid).context("pinning published baseline")?;
        baseline = Some((baseline_child, baseline_process));
        let (baseline_child, _) = baseline.as_mut().expect("baseline stored above");
        common::poll_health(baseline_child, 180)
            .await
            .context("waiting for published baseline health")?;
        common::create_snapshot_by_pid(baseline_pid, &snapshot_name)
            .await
            .context("creating published manual snapshot")?;
        snapshot_created = true;

        let (baseline_child, baseline_process) =
            baseline.as_mut().context("baseline fixture disappeared")?;
        stop_test_child(baseline_child, baseline_process)
            .await
            .context("stopping baseline before clone restore")?;
        baseline = None;

        let failpoint_spec = format!(
            "restore.post_network_pre_resume:block_until_file:{}",
            go_file.display()
        );
        let (clone_child, clone_pid, clone_log) = common::spawn_fcvm_with_env_and_log_path(
            &[
                "snapshot",
                "run",
                "--snapshot",
                &snapshot_name,
                "--name",
                &clone_name,
            ],
            &[("FCVM_FAILPOINT", &failpoint_spec)],
        )
        .await
        .context("spawning clone held before VMM resume")?;
        let clone_process = PinnedProcess::capture(clone_pid).context("pinning held clone")?;
        clone = Some((clone_child, clone_process, clone_log.clone()));

        let reached_at = wait_for_marker(
            &clone_log,
            "FAILPOINT restore.post_network_pre_resume reached",
            0,
            Duration::from_secs(120),
        )
        .await?;
        let (clone_child, _, _) = clone.as_mut().context("clone fixture disappeared")?;
        let artifacts = wait_for_artifacts(&clone_name, clone_child, Duration::from_secs(10))
            .await
            .context("waiting for held clone network state")?;
        // The name claim writes the clone's first state with its own PID; the restore
        // publishes `Running` with its network once the VMM exists.
        anyhow::ensure!(
            artifacts.state.pid == Some(clone_pid)
                && matches!(artifacts.state.status, fcvm::state::VmStatus::Starting)
                && !artifacts.state.lifecycle_ready,
            "restore hold must precede VMM/lifecycle publication: pid={:?} (clone {}) \
             status={:?} ready={}",
            artifacts.state.pid,
            clone_pid,
            artifacts.state.status,
            artifacts.state.lifecycle_ready
        );
        let loopback_ip = artifacts
            .state
            .config
            .network
            .loopback_ip
            .clone()
            .context("held rootless clone has no published loopback IP")?;
        clone_artifacts = Some(artifacts);

        // Non-vacuity: the hold is placed after the restore path's network
        // post-start, so pasta and its published-port listener are live, and
        // before the VMM resume, so the guest behind that listener has not run.
        // This connect+close is the adversarial flow; no retry is allowed, and
        // the absence of the release marker proves the guest cannot have run.
        let mut early = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::net::TcpStream::connect(format!("{loopback_ip}:{host_port}")),
        )
        .await
        .context("early published-port connect timed out")?
        .context("early published-port connect failed")?;
        early
            .shutdown()
            .await
            .context("closing adversarial early connection")?;
        drop(early);
        anyhow::ensure!(
            search_log_from(
                &clone_log,
                "FAILPOINT restore.post_network_pre_resume released",
                reached_at
            )
            .is_none(),
            "the VMM resumed before the adversarial connection completed"
        );

        std::fs::write(&go_file, b"go").context("releasing restore.post_network_pre_resume")?;
        let released_at = wait_for_marker(
            &clone_log,
            "FAILPOINT restore.post_network_pre_resume released",
            reached_at,
            Duration::from_secs(10),
        )
        .await?;
        let (clone_child, _, _) = clone.as_mut().context("clone fixture disappeared")?;
        common::poll_health(clone_child, 180)
            .await
            .with_context(|| {
                format!(
                    "clone did not become healthy; log tail:\n{}",
                    log_tail(&clone_log, 60)
                )
            })?;
        wait_for_marker(
            &clone_log,
            "snapshot network cleanup complete",
            released_at,
            Duration::from_secs(30),
        )
        .await
        .context("missing exact cookie-cleanup completion diagnostic")?;

        // One fresh request is the oracle. The regression stalls this request
        // for ~108s; retries or a matching timeout would conceal it.
        let fresh = common::curl_check_with_diag(&loopback_ip, host_port, 5, Some(clone_pid)).await;
        anyhow::ensure!(
            fresh.success && fresh.body_len > 0,
            "the first post-restore request was poisoned by the early connection: {}",
            fresh.error
        );
        Ok(())
    }
    .await;

    // Release first so fixture teardown can never wait for the failpoint's
    // hard cap. Stop exact pinned children before deleting their snapshot.
    let mut cleanup_errors = Vec::new();
    if let Err(error) = std::fs::write(&go_file, b"cleanup") {
        cleanup_errors.push(format!("releasing restore failpoint: {error}"));
    }
    let mut all_children_stopped = true;
    if let Some((child, process, _)) = clone.as_mut() {
        if let Err(error) = stop_test_child(child, process).await {
            all_children_stopped = false;
            cleanup_errors.push(format!("stopping clone: {error:#}"));
        }
    }
    if let Some((child, process)) = baseline.as_mut() {
        if let Err(error) = stop_test_child(child, process).await {
            all_children_stopped = false;
            cleanup_errors.push(format!("stopping baseline: {error:#}"));
        }
    }
    if all_children_stopped {
        if let Some(artifacts) = &clone_artifacts {
            if let Err(error) = wait_for_artifacts_removed(artifacts, Duration::from_secs(15)).await
            {
                cleanup_errors.push(format!("clone production cleanup: {error:#}"));
                if exercise.is_err() {
                    if let Err(cleanup_error) = cleanup_exact_artifacts(artifacts) {
                        cleanup_errors.push(format!(
                            "cleaning exact failed clone artifacts: {cleanup_error:#}"
                        ));
                    }
                }
            }
        }
    }
    if snapshot_created && all_children_stopped {
        if let Err(error) = common::delete_snapshot(&snapshot_name).await {
            cleanup_errors.push(format!("deleting snapshot {snapshot_name}: {error:#}"));
        }
    }
    if let Err(error) = remove_file_if_exists(&go_file) {
        cleanup_errors.push(format!("removing restore go-file: {error:#}"));
    }

    if let Err(error) = exercise {
        if cleanup_errors.is_empty() {
            return Err(error);
        }
        return Err(error.context(format!(
            "fixture cleanup also failed:\n- {}",
            cleanup_errors.join("\n- ")
        )));
    }
    anyhow::ensure!(
        cleanup_errors.is_empty(),
        "fixture cleanup failed:\n- {}",
        cleanup_errors.join("\n- ")
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// CASE: snapshot_run_sigterm_before_resume_cleans_exact_artifacts
// ---------------------------------------------------------------------------

/// Pins the signal-registration boundary of `fcvm snapshot run`. A rootless
/// clone is held at `restore.pre_resume:block_until_file` after clone setup has
/// published its state, lock, and runtime-data directory, but before the restore
/// function starts. No restored VMM exists at this boundary: the state carries the
/// PID the name claim wrote and is still `Starting`. SIGTERM must already be owned by fcvm in this window; otherwise
/// the kernel's default action exits without cleanup and strands those setup
/// artifacts.
///
/// The marker and go-file make the interleaving deterministic:
///
/// 1. wait for `restore.pre_resume reached` and all three exact clone artifacts;
/// 2. prove the state is still `Starting`, deliver SIGTERM, and require fcvm's
///    signal-handler log while the failpoint remains held;
/// 3. release the failpoint, require a bounded non-success exit, and require the
///    exact `state/<vm_id>.json`, `.json.lock`, and `vm-disks/<vm_id>` paths to
///    be gone.
///
/// All fixture processes, the unique snapshot, and exact failed-run artifacts
/// are cleaned even when an assertion fails.
#[tokio::test]
async fn test_lifecycle_interleave_snapshot_run_sigterm_before_resume_cleans_exact_artifacts(
) -> Result<()> {
    let (baseline_name, clone_name, snapshot_name, _) = common::unique_names("ilv-restore-term");
    let go_file = PathBuf::from(format!("/tmp/{}-restore-go", clone_name));
    remove_file_if_exists(&go_file).context("removing stale restore go-file")?;

    let mut baseline: Option<(tokio::process::Child, PinnedProcess)> = None;
    let mut clone: Option<(tokio::process::Child, PinnedProcess, PathBuf)> = None;
    let mut clone_artifacts: Option<VmArtifacts> = None;

    let exercise: Result<()> = async {
        // A manual full snapshot gives this test one explicit restore generation
        // without involving the podman pre-start snapshot cache.
        let (baseline_child, baseline_pid) = common::spawn_fcvm_with_logs(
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
        .await
        .context("spawning rootless baseline")?;
        let baseline_process = PinnedProcess::capture(baseline_pid)
            .context("pinning rootless baseline process")?;
        baseline = Some((baseline_child, baseline_process));
        common::poll_health_by_pid(baseline_pid, 180)
            .await
            .context("waiting for baseline health")?;
        common::create_snapshot_by_pid(baseline_pid, &snapshot_name)
            .await
            .context("creating manual snapshot")?;

        // The direct snapshot owns its disk and memory, so the baseline can be
        // stopped before the clone starts. Use the same orderly signal path the
        // clone must later exercise.
        let (baseline_child, baseline_process) = baseline
            .as_mut()
            .context("baseline child disappeared from fixture")?;
        baseline_process.signal(libc::SIGTERM)?;
        let baseline_status = wait_exit(baseline_child, Duration::from_secs(60))
            .await
            .context("baseline did not stop after SIGTERM")?;
        anyhow::ensure!(
            baseline_status.success(),
            "baseline exited unsuccessfully: {baseline_status:?}"
        );

        let failpoint_spec = format!(
            "restore.pre_resume:block_until_file:{}",
            go_file.display()
        );
        let (clone_child, clone_pid, clone_log) =
            common::spawn_fcvm_with_env_and_log_path(
                &[
                    "snapshot",
                    "run",
                    "--snapshot",
                    &snapshot_name,
                    "--name",
                    &clone_name,
                ],
                &[("FCVM_FAILPOINT", &failpoint_spec)],
            )
            .await
            .context("spawning clone held before restore resume")?;
        let clone_process = PinnedProcess::capture(clone_pid).context("pinning clone process")?;
        clone = Some((clone_child, clone_process, clone_log.clone()));

        let reached_at = wait_for_marker(
            &clone_log,
            "FAILPOINT restore.pre_resume reached",
            0,
            Duration::from_secs(120),
        )
        .await?;

        let (clone_child, _, _) = clone
            .as_mut()
            .context("clone child disappeared from fixture")?;
        let artifacts = wait_for_artifacts(&clone_name, clone_child, Duration::from_secs(10))
            .await
            .with_context(|| {
                format!(
                    "clone artifacts were not published inside the held restore window; log tail:\n{}",
                    log_tail(&clone_log, 40)
                )
            })?;
        // The name claim writes the clone's first state with its own PID; the restore
        // publishes `Running` with its network once the VMM exists.
        anyhow::ensure!(
            artifacts.state.pid == Some(clone_pid)
                && matches!(artifacts.state.status, fcvm::state::VmStatus::Starting),
            "restore.pre_resume must precede the restore's state publication, but clone {} \
             recorded PID {:?} (clone {}) and status {:?}",
            artifacts.vm_id,
            artifacts.state.pid,
            clone_pid,
            artifacts.state.status
        );
        anyhow::ensure!(
            !artifacts.state.lifecycle_ready,
            "restore.pre_resume must precede lifecycle readiness publication for clone {}",
            artifacts.vm_id
        );
        clone_artifacts = Some(artifacts.clone());

        anyhow::ensure!(
            search_log_from(
                &clone_log,
                "FAILPOINT restore.pre_resume released",
                reached_at
            )
            .is_none(),
            "restore.pre_resume was released before SIGTERM; the intended interleaving did not happen"
        );

        let (_, clone_process, _) = clone
            .as_ref()
            .context("clone identity disappeared from fixture")?;
        clone_process.signal(libc::SIGTERM)?;
        wait_for_marker(
            &clone_log,
            "received SIGTERM, shutting down VM",
            reached_at,
            Duration::from_secs(10),
        )
        .await
        .with_context(|| {
            format!(
                "fcvm did not handle SIGTERM while restore.pre_resume was held; log tail:\n{}",
                log_tail(&clone_log, 40)
            )
        })?;
        anyhow::ensure!(
            search_log_from(
                &clone_log,
                "FAILPOINT restore.pre_resume released",
                reached_at
            )
            .is_none(),
            "the handler observation happened after the failpoint released"
        );

        std::fs::write(&go_file, b"go").context("releasing restore.pre_resume")?;
        let released_at = wait_for_marker(
            &clone_log,
            "FAILPOINT restore.pre_resume released",
            reached_at,
            Duration::from_secs(10),
        )
        .await?;

        let (clone_child, _, _) = clone
            .as_mut()
            .context("clone child disappeared before exit")?;
        let clone_status = wait_exit(clone_child, Duration::from_secs(180))
            .await
            .with_context(|| {
                format!(
                    "clone did not exit after releasing the held restore; log tail:\n{}",
                    log_tail(&clone_log, 60)
                )
            })?;
        anyhow::ensure!(
            !clone_status.success(),
            "an interrupted clone setup reported success ({clone_status:?}); log tail:\n{}",
            log_tail(&clone_log, 60)
        );
        wait_for_marker(
            &clone_log,
            "clone setup cleanup complete",
            released_at,
            Duration::from_secs(10),
        )
        .await
        .context("waiting for the log consumer to drain the cleanup completion record")?;
        wait_for_marker(
            &clone_log,
            "interrupted by signal during clone setup",
            released_at,
            Duration::from_secs(10),
        )
        .await
        .context("waiting for the explicit interrupted-setup diagnostic")?;
        wait_for_artifacts_removed(&artifacts, Duration::from_secs(15)).await?;

        Ok(())
    }
    .await;

    // Always unblock a held restore before fixture teardown. If the production
    // handler regresses, the clone may already be dead; writing the unique file
    // is harmless and prevents the failpoint's 60s cap from delaying cleanup.
    let mut cleanup_errors = Vec::new();
    if let Err(e) = std::fs::write(&go_file, b"cleanup") {
        cleanup_errors.push(format!(
            "unblocking restore failpoint during cleanup: {:#}",
            anyhow::Error::new(e)
        ));
    }

    let mut all_children_stopped = true;
    if let Some((child, process, _)) = clone.as_mut() {
        if let Err(e) = stop_test_child(child, process).await {
            all_children_stopped = false;
            cleanup_errors.push(format!("stopping clone fixture: {e:#}"));
        }
    }
    if let Some((child, process)) = baseline.as_mut() {
        if let Err(e) = stop_test_child(child, process).await {
            all_children_stopped = false;
            cleanup_errors.push(format!("stopping baseline fixture: {e:#}"));
        }
    }

    // If the assertion failed before the normal cleanup oracle completed,
    // remove only the exact paths derived from this clone's deserialized state.
    // Preserve the original failure as the test result; fixture-cleanup errors
    // are added as context when there was no earlier failure.
    if exercise.is_err() && all_children_stopped {
        if clone_artifacts.is_none() {
            match artifacts_for_name(&clone_name) {
                Ok(found) => clone_artifacts = found,
                Err(e) => cleanup_errors.push(format!("finding failed clone artifacts: {:#}", e)),
            }
        }
        if let Some(artifacts) = &clone_artifacts {
            if let Err(e) = cleanup_exact_artifacts(artifacts) {
                cleanup_errors.push(format!("cleaning exact failed clone artifacts: {:#}", e));
            }
        }
    } else if exercise.is_err() && !all_children_stopped {
        cleanup_errors.push(
            "skipped exact artifact cleanup because a fixture child was not proven stopped"
                .to_string(),
        );
    }

    if all_children_stopped {
        if let Err(e) = common::delete_snapshot(&snapshot_name).await {
            cleanup_errors.push(format!("deleting unique manual snapshot: {e:#}"));
        }
        if common::snapshot_exists(&snapshot_name) {
            cleanup_errors.push(format!(
                "unique manual snapshot {snapshot_name} survived fixture cleanup"
            ));
        }
        if let Err(e) = remove_file_if_exists(&go_file) {
            cleanup_errors.push(format!("removing restore go-file: {e:#}"));
        }
    } else {
        cleanup_errors.push(
            "skipped snapshot and go-file removal because a fixture child was not proven stopped"
                .to_string(),
        );
    }

    if let Err(e) = exercise {
        if !cleanup_errors.is_empty() {
            return Err(e.context(format!(
                "fixture cleanup also failed:\n- {}",
                cleanup_errors.join("\n- ")
            )));
        }
        return Err(e);
    }
    if !cleanup_errors.is_empty() {
        anyhow::bail!("fixture cleanup failed:\n- {}", cleanup_errors.join("\n- "));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// cache-verdict-re-ask
// ---------------------------------------------------------------------------

/// A pre-start snapshot MISS on the resume flow, with the resume→ack window
/// deliberately widened (`cache.pre_ack:sleep:3000`). The snapshot save queues
/// a vsock TRANSPORT_RESET into the guest, so on resume the guest's handshake
/// session is severed 3s before the host's cache-ack can arrive — the guest
/// MUST classify from the host's verdict (re-ask → "cache-ack"), never from
/// the severed transport. Pre-protocol code read the severance as "I was
/// restored" and waited forever for a restore epoch no one publishes to a
/// source: this test then fails with the VM never Healthy and a single
/// cache-ready in the log.
#[tokio::test]
async fn test_lifecycle_interleave_resumed_source_survives_late_ack() -> Result<()> {
    let (vm_name, _, _, _) = common::unique_names("ilv-reask");
    // Unique env → unique snapshot key → the pre-start snapshot is CREATED
    // this run (a hit would restore instead and never cross the resume flow).
    let env_unique = format!("ILV_ID={}", vm_name);

    let (mut child, pid, vm_log) = common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--env",
            &env_unique,
            common::TEST_IMAGE,
        ],
        &[("FCVM_FAILPOINT", "cache.pre_ack:sleep:3000")],
    )
    .await?;

    // The boundary this test exists for: the miss path must actually create
    // the pre-start snapshot (pause → save → resume) this run.
    let created_at = wait_for_marker(
        &vm_log,
        "Pre-start snapshot created successfully",
        0,
        Duration::from_secs(300),
    )
    .await
    .context("pre-start snapshot was never created — the miss path did not run")?;

    // Outcome: the resumed source must still launch its container and become
    // Healthy. This is the line that hangs without the re-ask protocol.
    let vm_id = loop {
        if let Some(state) = ls_vm_by_pid(pid).await? {
            break state.vm_id;
        }
        anyhow::ensure!(
            child.try_wait()?.is_none(),
            "fcvm exited before creating VM state; log tail:\n{}",
            log_tail(&vm_log, 40)
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let state_path = fcvm::state::StateManager::new(fcvm::paths::state_dir()).state_file(&vm_id);
    let poll_deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let healthy = std::fs::read_to_string(&state_path)
            .ok()
            .and_then(|c| serde_json::from_str::<fcvm::state::VmState>(&c).ok())
            .map(|s| s.health_status == fcvm::state::HealthStatus::Healthy)
            .unwrap_or(false);
        if healthy {
            break;
        }
        anyhow::ensure!(
            child.try_wait()?.is_none(),
            "fcvm exited before Healthy; log tail:\n{}",
            log_tail(&vm_log, 40)
        );
        anyhow::ensure!(
            Instant::now() <= poll_deadline,
            "resumed source never became Healthy after its pre-start snapshot — \
             the severed handshake was read as a classification again; log tail:\n{}",
            log_tail(&vm_log, 40)
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // Non-vacuity, from the host's own markers:
    // (1) the widened window was actually armed and hit;
    let pre_ack_hit = log_contains(&vm_log, "FAILPOINT cache.pre_ack reached");
    // (2) the guest actually RE-ASKED after the severed session — the second
    //     "Cache-ready notification received" is the mechanism under test,
    //     and it must come after the snapshot boundary.
    let reask_after_boundary =
        search_log_from(&vm_log, "Cache-ready notification received", created_at).is_some();
    let ask_count = {
        let content = std::fs::read_to_string(&vm_log).unwrap_or_default();
        count_occurrences(&content, "Cache-ready notification received")
    };
    let base_key = ls_vm_by_pid(pid)
        .await?
        .and_then(|s| s.config.snapshot_name);

    common::kill_process(pid).await;
    let _ = child.wait().await;
    cleanup_snapshot_keys(&[base_key]).await;

    assert!(
        pre_ack_hit,
        "the cache.pre_ack failpoint never fired — the widened window was not exercised; \
         log tail:\n{}",
        log_tail(&vm_log, 40)
    );
    assert!(
        reask_after_boundary && ask_count >= 2,
        "expected a re-asked cache-ready after the snapshot boundary (got {} asks, \
         re-ask-after-boundary={}); the healthy outcome would be vacuous without it; \
         log tail:\n{}",
        ask_count,
        reask_after_boundary,
        log_tail(&vm_log, 40)
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Race gym cases (docs/race-gym.md): each replays a recorded schedule of concurrent
// actors and fails while the race it caught exists. `make race-gym-cases` runs them.
// ---------------------------------------------------------------------------

#[cfg(feature = "race-gym")]
#[path = "race_gym/mod.rs"]
mod race_gym;

/// Race gym replay `cold_run_restore_after_source_teardown` (cold-run, pair schedule 348:
/// actor 0 held at `teardown.pre_remove_data_dir#1`, actor 1 at `restore.pre_load#1`, actor 0
/// released first). On main, actor 0 removes the source VM's directory, which detaches the
/// bind that actor 1's VMM reads its disks through, and actor 1's LoadSnapshot fails with
/// `rootfs.raw` missing (replayed 10 of 10). The file is the schedule re-recorded with #1188,
/// where actor 0's removal waits for actor 1's load: on main that step diverges and the case
/// fails; with the fix it passes. Pinned to the outcome oracle; the source directory the
/// restore leaves behind is #1181.
#[cfg(feature = "race-gym")]
#[tokio::test]
async fn test_lifecycle_interleave_gym_cold_run_restore_after_source_teardown() -> Result<()> {
    race_gym::replay_case(include_str!(
        "race_gym/cases/cold_run_restore_after_source_teardown.json"
    ))
    .await
}

// ---------------------------------------------------------------------------
// CASE: source_teardown_does_not_wait_for_a_restoring_clone
// ---------------------------------------------------------------------------

/// A clone's VMM reaches the disks its snapshot names at the source VM's paths through
/// binds on a tmpfs over `vm-disks` in its own mount namespace (`utils::MountRedirects`),
/// so the source VM's teardown, which removes `vm-disks/<source>` on the host, detaches
/// nothing of the clone's and has nothing to wait for (#1311).
///
/// Cloud Hypervisor clones always take the mount view (CH has no drive overrides), so the
/// case runs there:
///
/// 1. snapshot a rootless baseline, and hold a clone of it at
///    `restore.post_network_pre_resume` (restored and paused, VMM spawned with its view);
/// 2. SIGTERM the baseline: its teardown must finish, and remove its directory, while the
///    clone is still held;
/// 3. release the clone: it must become healthy.
///
/// RED BEFORE THE FIX: the teardown took the directory's lease exclusively and waited for
/// the held clone's shared lease, so the baseline did not exit while the clone was held.
#[tokio::test]
async fn test_lifecycle_interleave_source_teardown_does_not_wait_for_a_restoring_clone(
) -> Result<()> {
    if fcvm::commands::common::find_cloud_hypervisor().is_err() {
        eprintln!("SKIP: cloud-hypervisor not found (#632/#61)");
        return Ok(());
    }
    let (baseline_name, clone_name, snapshot_name, _) = common::unique_names("ilv-src-teardown");
    let go_file = PathBuf::from(format!("/tmp/{clone_name}-pre-resume-go"));
    remove_file_if_exists(&go_file).context("removing stale pre-resume go-file")?;

    let mut baseline: Option<(tokio::process::Child, PinnedProcess)> = None;
    let mut clone: Option<(tokio::process::Child, PinnedProcess, PathBuf)> = None;
    let mut snapshot_created = false;

    let exercise: Result<()> = async {
        let (baseline_child, baseline_pid, baseline_log) =
            common::spawn_fcvm_with_env_and_log_path(
                &[
                    "podman",
                    "run",
                    "--name",
                    &baseline_name,
                    "--network",
                    "rootless",
                    "--hypervisor",
                    "cloud-hypervisor",
                    "--no-snapshot",
                    common::TEST_IMAGE,
                ],
                &[],
            )
            .await
            .context("spawning rootless baseline")?;
        let baseline_process =
            PinnedProcess::capture(baseline_pid).context("pinning rootless baseline")?;
        baseline = Some((baseline_child, baseline_process));
        common::poll_health_by_pid(baseline_pid, 300)
            .await
            .context("waiting for baseline health")?;
        let baseline_dirs = artifacts_for_name(&baseline_name)?
            .context("baseline published no state")?
            .dirs();
        common::create_snapshot_by_pid(baseline_pid, &snapshot_name)
            .await
            .context("creating the snapshot the clone restores")?;
        snapshot_created = true;

        let failpoint_spec = format!(
            "restore.post_network_pre_resume:block_until_file:{}",
            go_file.display()
        );
        let (clone_child, clone_pid, clone_log) = common::spawn_fcvm_with_env_and_log_path(
            &[
                "snapshot",
                "run",
                "--snapshot",
                &snapshot_name,
                "--name",
                &clone_name,
            ],
            &[("FCVM_FAILPOINT", &failpoint_spec)],
        )
        .await
        .context("spawning clone held before its resume")?;
        let clone_process = PinnedProcess::capture(clone_pid).context("pinning held clone")?;
        clone = Some((clone_child, clone_process, clone_log.clone()));
        let reached_at = wait_for_marker(
            &clone_log,
            "FAILPOINT restore.post_network_pre_resume reached",
            0,
            Duration::from_secs(180),
        )
        .await?;

        // The source goes away while the clone is held.
        let (baseline_child, baseline_process) =
            baseline.as_mut().context("baseline fixture disappeared")?;
        baseline_process.signal(libc::SIGTERM)?;
        let baseline_status = wait_exit(baseline_child, Duration::from_secs(60))
            .await
            .with_context(|| {
                format!(
                    "the baseline's teardown did not finish within 60 s while a clone of its \
                     snapshot was held; log tail:\n{}",
                    log_tail(&baseline_log, 40)
                )
            })?;
        baseline = None;
        anyhow::ensure!(
            baseline_status.success(),
            "baseline exited unsuccessfully: {baseline_status:?}"
        );
        anyhow::ensure!(
            all_gone(&baseline_dirs),
            "the baseline's teardown left {} or {}",
            baseline_dirs[0].display(),
            baseline_dirs[1].display()
        );
        anyhow::ensure!(
            search_log_from(
                &clone_log,
                "FAILPOINT restore.post_network_pre_resume released",
                reached_at
            )
            .is_none(),
            "the clone went on before the baseline's teardown finished"
        );

        std::fs::write(&go_file, b"go").context("releasing the held clone")?;
        let (clone_child, _, _) = clone.as_mut().context("clone fixture disappeared")?;
        common::poll_health(clone_child, 180)
            .await
            .with_context(|| {
                format!(
                    "clone did not become healthy after its source was torn down; log tail:\n{}",
                    log_tail(&clone_log, 60)
                )
            })?;
        Ok(())
    }
    .await;

    let mut cleanup_errors = Vec::new();
    if let Err(error) = std::fs::write(&go_file, b"cleanup") {
        cleanup_errors.push(format!("releasing the held clone: {error}"));
    }
    let mut all_children_stopped = true;
    if let Some((child, process, _)) = clone.as_mut() {
        if let Err(error) = stop_test_child(child, process).await {
            all_children_stopped = false;
            cleanup_errors.push(format!("stopping clone: {error:#}"));
        }
    }
    if let Some((child, process)) = baseline.as_mut() {
        if let Err(error) = stop_test_child(child, process).await {
            all_children_stopped = false;
            cleanup_errors.push(format!("stopping baseline: {error:#}"));
        }
    }
    if snapshot_created && all_children_stopped {
        if let Err(error) = common::delete_snapshot(&snapshot_name).await {
            cleanup_errors.push(format!("deleting snapshot {snapshot_name}: {error:#}"));
        }
    }
    if let Err(error) = remove_file_if_exists(&go_file) {
        cleanup_errors.push(format!("removing pre-resume go-file: {error:#}"));
    }

    if let Err(error) = exercise {
        if cleanup_errors.is_empty() {
            return Err(error);
        }
        return Err(error.context(format!(
            "fixture cleanup also failed:\n- {}",
            cleanup_errors.join("\n- ")
        )));
    }
    anyhow::ensure!(
        cleanup_errors.is_empty(),
        "fixture cleanup failed:\n- {}",
        cleanup_errors.join("\n- ")
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// CASE: clone_vsock_outlives_its_source
// ---------------------------------------------------------------------------

/// A vsock port no fcvm listener uses, for the guest-initiated probe below.
const PROBE_VSOCK_PORT: u32 = 47131;

/// Open one guest-initiated vsock stream from the clone to `<its vsock path>_<port>`
/// on the host, and require the host side to accept it and the guest to read the
/// host's reply. Every connection the guest starts (container status, output,
/// egress, a TTY) takes this path.
async fn probe_guest_initiated_vsock(clone_pid: u32, listener_path: &Path) -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    remove_file_if_exists(listener_path)?;
    let listener = tokio::net::UnixListener::bind(listener_path)
        .with_context(|| format!("binding {}", listener_path.display()))?;
    // The VMM may run as another user than this test (root in the clone's user
    // namespace); connecting needs write permission on the socket.
    std::fs::set_permissions(
        listener_path,
        std::os::unix::fs::PermissionsExt::from_mode(0o777),
    )?;
    let accept = async {
        let (mut stream, _) = listener.accept().await?;
        let mut hello = [0u8; 6];
        stream.read_exact(&mut hello).await?;
        anyhow::ensure!(&hello == b"probe\n", "the guest sent {hello:?}");
        stream.write_all(b"ok\n").await?;
        Ok::<_, anyhow::Error>(())
    };
    // exec_in_vm joins its arguments into one `sh -c` line.
    let probe = format!(
        "python3 -c 'import socket; s = socket.socket(socket.AF_VSOCK, socket.SOCK_STREAM); \
         s.settimeout(10); s.connect((2, {PROBE_VSOCK_PORT})); s.sendall(b\"probe\\n\"); \
         print(s.recv(3).decode().strip())'"
    );
    let argv = [probe.as_str()];
    let guest = common::exec_in_vm(clone_pid, &argv);
    let (accepted, replied) =
        tokio::join!(tokio::time::timeout(Duration::from_secs(20), accept), guest);
    let result = (|| {
        let replied = replied.context("the guest's vsock connection to the host failed")?;
        anyhow::ensure!(
            replied.trim() == "ok",
            "the guest read {replied:?} from the host"
        );
        accepted
            .context("the host never accepted the guest's vsock connection")?
            .context("the host side of the guest's vsock connection")?;
        Ok(())
    })();
    remove_file_if_exists(listener_path)?;
    result
}

/// A clone's VMM connects each guest-initiated vsock stream to `<uds>_<port>`, where
/// `<uds>` is the path its vsock device holds: the source VM's `vsock.sock` as the snapshot
/// recorded it (in its runtime directory) unless the snapshot load overrode it (Firecracker
/// 1.16.0 and later). Cloud Hypervisor takes no override, so its clones resolve that
/// path in their mount namespace for their whole life, and a running source VM's
/// teardown removes the directory it names (issue 1187).
///
/// 1. boot a baseline, snapshot it, restore a clone while the baseline runs;
/// 2. probe a guest-initiated vsock stream from the clone;
/// 3. stop the baseline and wait for its teardown to remove its directory;
/// 4. probe again: the clone must still reach its own listener.
///
/// RED BEFORE THE FIX on Cloud Hypervisor: the clone's bind sat on the baseline's
/// directory, the teardown's removal detached it, and the second probe's connection
/// was reset.
async fn clone_vsock_outlives_its_source(prefix: &str, hypervisor: &str) -> Result<()> {
    let (baseline_name, clone_name, snapshot_name, _) = common::unique_names(prefix);
    let mut baseline: Option<(tokio::process::Child, PinnedProcess)> = None;
    let mut clone: Option<(tokio::process::Child, PinnedProcess, PathBuf)> = None;
    let mut snapshot_created = false;

    let exercise: Result<()> = async {
        let (baseline_child, baseline_pid, _) = common::spawn_fcvm_with_env_and_log_path(
            &[
                "podman",
                "run",
                "--name",
                &baseline_name,
                "--network",
                "rootless",
                "--hypervisor",
                hypervisor,
                "--no-snapshot",
                common::TEST_IMAGE,
            ],
            &[],
        )
        .await
        .context("spawning the baseline")?;
        let baseline_process =
            PinnedProcess::capture(baseline_pid).context("pinning the baseline")?;
        baseline = Some((baseline_child, baseline_process));
        common::poll_health_by_pid(baseline_pid, 300)
            .await
            .context("waiting for baseline health")?;
        let baseline_dirs = artifacts_for_name(&baseline_name)?
            .context("baseline published no state")?
            .dirs();
        common::create_snapshot_by_pid(baseline_pid, &snapshot_name)
            .await
            .context("snapshotting the baseline")?;
        snapshot_created = true;

        let (clone_child, clone_pid, clone_log) = common::spawn_fcvm_with_env_and_log_path(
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
        .context("spawning the clone")?;
        let clone_process = PinnedProcess::capture(clone_pid).context("pinning the clone")?;
        clone = Some((clone_child, clone_process, clone_log.clone()));
        let (clone_child, _, _) = clone.as_mut().context("clone fixture disappeared")?;
        common::poll_health(clone_child, 300)
            .await
            .with_context(|| {
                format!(
                    "the clone did not become healthy; log tail:\n{}",
                    log_tail(&clone_log, 60)
                )
            })?;
        let clone_vsock = ls_vm_by_pid(clone_pid)
            .await?
            .and_then(|state| state.config.vsock_socket_path)
            .context("the clone recorded no vsock socket path")?;
        let listener_path = PathBuf::from(format!("{}_{PROBE_VSOCK_PORT}", clone_vsock.display()));

        probe_guest_initiated_vsock(clone_pid, &listener_path)
            .await
            .context("probing the clone's vsock while its source runs")?;

        let (baseline_child, baseline_process) =
            baseline.as_mut().context("baseline fixture disappeared")?;
        stop_test_child(baseline_child, baseline_process)
            .await
            .context("stopping the baseline")?;
        baseline = None;
        anyhow::ensure!(
            all_gone(&baseline_dirs),
            "the baseline's teardown left {} or {}",
            baseline_dirs[0].display(),
            baseline_dirs[1].display()
        );

        probe_guest_initiated_vsock(clone_pid, &listener_path)
            .await
            .with_context(|| {
                format!(
                    "probing the clone's vsock after its source's teardown; log tail:\n{}",
                    log_tail(&clone_log, 40)
                )
            })?;
        Ok(())
    }
    .await;

    let mut cleanup_errors = Vec::new();
    let mut all_children_stopped = true;
    if let Some((child, process, _)) = clone.as_mut() {
        if let Err(error) = stop_test_child(child, process).await {
            all_children_stopped = false;
            cleanup_errors.push(format!("stopping clone: {error:#}"));
        }
    }
    if let Some((child, process)) = baseline.as_mut() {
        if let Err(error) = stop_test_child(child, process).await {
            all_children_stopped = false;
            cleanup_errors.push(format!("stopping baseline: {error:#}"));
        }
    }
    if snapshot_created && all_children_stopped {
        if let Err(error) = common::delete_snapshot(&snapshot_name).await {
            cleanup_errors.push(format!("deleting snapshot {snapshot_name}: {error:#}"));
        }
    }
    exercise?;
    anyhow::ensure!(
        cleanup_errors.is_empty(),
        "fixture cleanup failed:\n- {}",
        cleanup_errors.join("\n- ")
    );
    Ok(())
}

/// Firecracker clones take the load's vsock override, so this guards that path.
#[tokio::test]
async fn test_lifecycle_interleave_clone_vsock_outlives_its_source() -> Result<()> {
    clone_vsock_outlives_its_source("ilv-vsock-src", "firecracker").await
}

/// Cloud Hypervisor clones reach their vsock listeners through the mount namespace.
// Host-Root CI provisions Cloud Hypervisor; container-test-all does not.
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_lifecycle_interleave_cloud_hypervisor_clone_vsock_outlives_its_source() -> Result<()>
{
    fcvm::commands::common::find_cloud_hypervisor()
        .context("this test requires the Cloud Hypervisor backend")?;
    clone_vsock_outlives_its_source("ilv-ch-vsock-src", "cloud-hypervisor").await
}

// ---------------------------------------------------------------------------
// CASE: clone_vmm_shares_the_host_mount_namespace
// ---------------------------------------------------------------------------

/// The Firecracker fcvm builds (`[firecracker]` in rootfs-config.toml) overrides every
/// path a snapshot names under its source VM's directory at load time: the drives
/// (`drive_overrides`) and the vsock socket (`vsock_override`). Its clones then need no
/// mount namespace, so the clone's Firecracker runs in the same one as this test, and
/// nothing about it depends on the source VM's directory.
///
/// RED BEFORE THE CHANGE: every clone's Firecracker unshared a mount namespace to bind
/// its directory over the source's.
#[tokio::test]
async fn test_lifecycle_interleave_clone_vmm_shares_the_host_mount_namespace() -> Result<()> {
    let (baseline_name, clone_name, snapshot_name, _) = common::unique_names("ilv-no-mntns");
    let mut baseline: Option<(tokio::process::Child, PinnedProcess)> = None;
    let mut clone: Option<(tokio::process::Child, PinnedProcess)> = None;
    let mut snapshot_created = false;

    let exercise: Result<()> = async {
        let (baseline_child, baseline_pid, _) = common::spawn_fcvm_with_env_and_log_path(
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
            &[],
        )
        .await
        .context("spawning the baseline")?;
        let baseline_process =
            PinnedProcess::capture(baseline_pid).context("pinning the baseline")?;
        baseline = Some((baseline_child, baseline_process));
        common::poll_health_by_pid(baseline_pid, 180)
            .await
            .context("waiting for baseline health")?;
        common::create_snapshot_by_pid(baseline_pid, &snapshot_name)
            .await
            .context("snapshotting the baseline")?;
        snapshot_created = true;

        let (clone_child, clone_pid, clone_log) = common::spawn_fcvm_with_env_and_log_path(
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
        .context("spawning the clone")?;
        let clone_process = PinnedProcess::capture(clone_pid).context("pinning the clone")?;
        clone = Some((clone_child, clone_process));
        let (clone_child, _) = clone.as_mut().context("clone fixture disappeared")?;
        common::poll_health(clone_child, 180)
            .await
            .with_context(|| {
                format!(
                    "the clone did not become healthy; log tail:\n{}",
                    log_tail(&clone_log, 60)
                )
            })?;

        let clone_dir = artifacts_for_name(&clone_name)?
            .context("the clone published no state")?
            .data_dir;
        let api = tokio::net::UnixStream::connect(clone_dir.join("firecracker.sock"))
            .await
            .context("connecting to the clone's Firecracker API socket")?;
        let firecracker_pid = api
            .peer_cred()
            .context("reading the clone's Firecracker credentials")?
            .pid()
            .context("the clone's Firecracker has no pid")?;
        let namespace = |pid: &str| {
            std::fs::read_link(format!("/proc/{pid}/ns/mnt"))
                .with_context(|| format!("reading the mount namespace of {pid}"))
        };
        let firecracker_namespace = namespace(&firecracker_pid.to_string())?;
        let own_namespace = namespace("self")?;
        anyhow::ensure!(
            firecracker_namespace == own_namespace,
            "the clone's Firecracker (pid {firecracker_pid}) runs in mount namespace {} and \
             this test in {}; log tail:\n{}",
            firecracker_namespace.display(),
            own_namespace.display(),
            log_tail(&clone_log, 40)
        );
        Ok(())
    }
    .await;

    let mut cleanup_errors = Vec::new();
    let mut all_children_stopped = true;
    if let Some((child, process)) = clone.as_mut() {
        if let Err(error) = stop_test_child(child, process).await {
            all_children_stopped = false;
            cleanup_errors.push(format!("stopping clone: {error:#}"));
        }
    }
    if let Some((child, process)) = baseline.as_mut() {
        if let Err(error) = stop_test_child(child, process).await {
            all_children_stopped = false;
            cleanup_errors.push(format!("stopping baseline: {error:#}"));
        }
    }
    if snapshot_created && all_children_stopped {
        if let Err(error) = common::delete_snapshot(&snapshot_name).await {
            cleanup_errors.push(format!("deleting snapshot {snapshot_name}: {error:#}"));
        }
    }
    exercise?;
    anyhow::ensure!(
        cleanup_errors.is_empty(),
        "fixture cleanup failed:\n- {}",
        cleanup_errors.join("\n- ")
    );
    Ok(())
}

/// A restore of a snapshot whose source VM is gone makes nothing on the host at the
/// source's runtime directory: the clone's binds sit on a tmpfs in its own namespace, so
/// `vm-disks/<source>` stays absent while the clone runs and after it exits (#1181, #1311).
///
/// RED BEFORE THE FIX on Cloud Hypervisor (and Firecracker before 1.16.0): the restore
/// recreated `vm-disks/<source>` on the host as a mountpoint for its lease and kept it for
/// the clone's life.
async fn restore_never_recreates_the_source_dir(prefix: &str, hypervisor: &str) -> Result<()> {
    if hypervisor == "cloud-hypervisor" && fcvm::commands::common::find_cloud_hypervisor().is_err()
    {
        eprintln!("SKIP: cloud-hypervisor not found (#632/#61)");
        return Ok(());
    }
    let (baseline_name, clone_name, snapshot_name, _) = common::unique_names(prefix);
    let mut clone: Option<(tokio::process::Child, PinnedProcess)> = None;
    let mut snapshot_created = false;

    let exercise: Result<()> = async {
        let (mut baseline_child, baseline_pid, _) = common::spawn_fcvm_with_env_and_log_path(
            &[
                "podman",
                "run",
                "--name",
                &baseline_name,
                "--network",
                "rootless",
                "--hypervisor",
                hypervisor,
                "--no-snapshot",
                common::TEST_IMAGE,
            ],
            &[],
        )
        .await
        .context("spawning rootless baseline")?;
        let baseline_process =
            PinnedProcess::capture(baseline_pid).context("pinning rootless baseline")?;
        let seeded: Result<[PathBuf; 2]> = async {
            common::poll_health_by_pid(baseline_pid, 300).await?;
            let dir = artifacts_for_name(&baseline_name)?
                .context("baseline published no state")?
                .dirs();
            common::create_snapshot_by_pid(baseline_pid, &snapshot_name).await?;
            Ok(dir)
        }
        .await;
        snapshot_created = seeded.is_ok();
        stop_test_child(&mut baseline_child, &baseline_process)
            .await
            .context("stopping the baseline")?;
        let baseline_dirs = seeded.context("snapshotting the baseline")?;
        anyhow::ensure!(
            all_gone(&baseline_dirs),
            "the baseline's teardown left {} or {}",
            baseline_dirs[0].display(),
            baseline_dirs[1].display()
        );

        let (clone_child, clone_pid, clone_log) = common::spawn_fcvm_with_env_and_log_path(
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
        .context("spawning the clone")?;
        let clone_process = PinnedProcess::capture(clone_pid).context("pinning the clone")?;
        clone = Some((clone_child, clone_process));
        let (clone_child, _) = clone.as_mut().context("clone fixture disappeared")?;
        common::poll_health(clone_child, 300)
            .await
            .with_context(|| {
                format!(
                    "the clone did not become healthy; log tail:\n{}",
                    log_tail(&clone_log, 60)
                )
            })?;
        anyhow::ensure!(
            ls_vm_by_pid(clone_pid).await?.is_some(),
            "the clone published no state"
        );
        anyhow::ensure!(
            all_gone(&baseline_dirs),
            "the restore made the source directory {} or {} on the host while the clone runs",
            baseline_dirs[0].display(),
            baseline_dirs[1].display()
        );
        let (clone_child, clone_process) = clone.as_mut().context("clone fixture disappeared")?;
        stop_test_child(clone_child, clone_process)
            .await
            .context("stopping the clone")?;
        clone = None;
        anyhow::ensure!(
            all_gone(&baseline_dirs),
            "the restore left the source directory {} or {}",
            baseline_dirs[0].display(),
            baseline_dirs[1].display()
        );
        Ok(())
    }
    .await;

    let mut cleanup_errors = Vec::new();
    let mut clone_stopped = true;
    if let Some((child, process)) = clone.as_mut() {
        if let Err(error) = stop_test_child(child, process).await {
            clone_stopped = false;
            cleanup_errors.push(format!("stopping clone: {error:#}"));
        }
    }
    if snapshot_created && clone_stopped {
        if let Err(error) = common::delete_snapshot(&snapshot_name).await {
            cleanup_errors.push(format!("deleting snapshot {snapshot_name}: {error:#}"));
        }
    }
    exercise?;
    anyhow::ensure!(
        cleanup_errors.is_empty(),
        "fixture cleanup failed:\n- {}",
        cleanup_errors.join("\n- ")
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// CASE: sigterm_while_waiting_for_the_vm_snapshot_lock
// ---------------------------------------------------------------------------

/// Hold `path`'s exclusive flock, as a `fcvm snapshot create` of the same VM does for as long
/// as its pause and save take. Blocks while another holder has it.
fn hold_vm_snapshot_lock(path: &Path) -> Result<std::fs::File> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    // SAFETY: `file` is an open descriptor for the whole call.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    anyhow::ensure!(
        rc == 0,
        "flock {}: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
    Ok(file)
}

/// The `snapshot.lock` of the VM that `pid` runs, once its state names a VM id.
async fn vm_snapshot_lock_path(pid: u32) -> Result<PathBuf> {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if let Some(state) = ls_vm_by_pid(pid).await? {
            return Ok(fcvm::commands::common::vm_snapshot_lock_path(
                &state.vm_runtime_dir(),
            ));
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "no state for fcvm pid {pid} within 120s"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Pins #1075: a `podman run` whose pre-start snapshot waits for the per-VM snapshot lock
/// stops when it is told to, instead of waiting for the holder first. The run is held at
/// `snapshot.create.locked` (it has the generation lock and not yet the per-VM one), the
/// test takes the per-VM lock as a `fcvm snapshot create` of the VM would, proves the run
/// is still inside the hold, and sends SIGTERM once the hold ends. The run must exit while
/// the test still holds the lock. Before the fix the lock wait was polled with nothing
/// else, so the run sat in it until the lock was given back.
#[tokio::test]
async fn test_lifecycle_interleave_sigterm_while_the_pre_start_snapshot_waits_for_the_vm_lock(
) -> Result<()> {
    let (vm_name, _, _, _) = common::unique_names("ilv-snaplock");
    // Unique cmd, unique snapshot key: this run creates the pre-start snapshot.
    let script = format!("echo boot-{}; exec sleep 300", vm_name);
    let (mut child, pid, vm_log) = common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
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
        &[("FCVM_FAILPOINT", "snapshot.create.locked:sleep:10000")],
    )
    .await?;

    let reached_at = wait_for_marker(
        &vm_log,
        "FAILPOINT snapshot.create.locked reached",
        0,
        Duration::from_secs(300),
    )
    .await?;
    let lock_path = vm_snapshot_lock_path(pid).await?;
    let holder = hold_vm_snapshot_lock(&lock_path)?;
    anyhow::ensure!(
        search_log_from(
            &vm_log,
            "FAILPOINT snapshot.create.locked released",
            reached_at
        )
        .is_none(),
        "the hold ended before the test held the per-VM snapshot lock, so the run may have \
         taken it first; log tail:\n{}",
        log_tail(&vm_log, 40)
    );
    let released_at = wait_for_marker(
        &vm_log,
        "FAILPOINT snapshot.create.locked released",
        reached_at,
        Duration::from_secs(30),
    )
    .await?;
    // The run is in the per-VM lock's wait.
    wait_for_marker(
        &vm_log,
        "waiting for per-VM snapshot lock",
        released_at,
        Duration::from_secs(30),
    )
    .await?;
    sigterm(pid).await;

    let exited = wait_exit(&mut child, Duration::from_secs(30)).await;
    // Give the lock back either way, so a run that is still waiting can finish its teardown.
    drop(holder);
    if exited.is_err() {
        let _ = wait_exit(&mut child, Duration::from_secs(120)).await;
    }
    let cleaned = cleanup_pre_start_key(&vm_log).await;
    let status = exited.with_context(|| {
        format!(
            "fcvm did not exit within 30s of SIGTERM while its pre-start snapshot waited for \
             the per-VM snapshot lock; log tail:\n{}",
            log_tail(&vm_log, 40)
        )
    })?;
    println!("fcvm exited after SIGTERM with {status:?}");
    anyhow::ensure!(
        !log_contains(&vm_log, "Pre-start snapshot created successfully"),
        "the run took its pre-start snapshot after SIGTERM; log tail:\n{}",
        log_tail(&vm_log, 40)
    );
    cleaned
}

/// Pins #1075's second wait: a `--free-page-reporting` run checks its balloon at the guest's
/// first cache request, under the per-VM snapshot lock. With the test holding that lock
/// before the guest asks, a SIGTERM must end the run while the lock is still held.
/// `--no-snapshot` keeps the run out of the cache, so the check is the only thing the request
/// arm waits for.
#[tokio::test]
async fn test_lifecycle_interleave_sigterm_while_the_balloon_check_waits_for_the_vm_lock(
) -> Result<()> {
    let (vm_name, _, _, _) = common::unique_names("ilv-fprlock");
    let (mut child, pid, vm_log) = common::spawn_fcvm_with_env_and_log_path(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--no-snapshot",
            "--balloon",
            "0",
            "--free-page-reporting",
            common::ALPINE_IMAGE,
            "sleep",
            "300",
        ],
        &[],
    )
    .await?;

    let lock_path = vm_snapshot_lock_path(pid).await?;
    // The VM directory is created with the state's VM id; wait for it to exist.
    let deadline = Instant::now() + Duration::from_secs(120);
    while !lock_path.parent().is_some_and(Path::is_dir) {
        anyhow::ensure!(
            Instant::now() < deadline,
            "{} never appeared",
            lock_path.display()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let holder = hold_vm_snapshot_lock(&lock_path)?;
    // The run takes the lock for the check and logs this after it, so with the lock held by
    // the test, its absence proves the check has not happened and cannot until the test
    // lets go.
    anyhow::ensure!(
        !log_contains(&vm_log, "the guest brought up its balloon device"),
        "the balloon check ran before the test held the lock; log tail:\n{}",
        log_tail(&vm_log, 40)
    );
    // The guest's first cache request: the run is now in the check, waiting for the lock.
    wait_for_marker(
        &vm_log,
        "waiting for per-VM snapshot lock",
        0,
        Duration::from_secs(300),
    )
    .await?;
    sigterm(pid).await;

    let exited = wait_exit(&mut child, Duration::from_secs(30)).await;
    drop(holder);
    if exited.is_err() {
        let _ = wait_exit(&mut child, Duration::from_secs(120)).await;
    }
    let status = exited.with_context(|| {
        format!(
            "fcvm did not exit within 30s of SIGTERM while its balloon check waited for the \
             per-VM snapshot lock; log tail:\n{}",
            log_tail(&vm_log, 40)
        )
    })?;
    println!("fcvm exited after SIGTERM with {status:?}");
    Ok(())
}

/// Remove the pre-start snapshot (and its startup sibling) named in `log`'s "Creating
/// pre-start snapshot" line, if the run got that far.
async fn cleanup_pre_start_key(log: &Path) -> Result<()> {
    let content = std::fs::read_to_string(log).unwrap_or_default();
    let key = content
        .lines()
        .filter(|line| line.contains("Creating pre-start snapshot"))
        .find_map(|line| {
            line.split_whitespace()
                .find_map(|tok| tok.strip_prefix("snapshot_key="))
                .map(|key| key.trim_matches('"').to_string())
        });
    cleanup_snapshot_keys(&[key]).await;
    Ok(())
}

#[tokio::test]
async fn test_lifecycle_interleave_restore_never_recreates_a_source_dir() -> Result<()> {
    restore_never_recreates_the_source_dir("ilv-recreated", "firecracker").await
}

#[tokio::test]
async fn test_lifecycle_interleave_cloud_hypervisor_restore_never_recreates_a_source_dir(
) -> Result<()> {
    restore_never_recreates_the_source_dir("ilv-ch-recreated", "cloud-hypervisor").await
}

// ---------------------------------------------------------------------------
// CASE: bridged_subnet_lock_spans_data_dirs
// ---------------------------------------------------------------------------

/// Two fcvm processes with different data directories share the host's routing table and
/// bridged subnets, so subnet selection serializes between them (#1882).
///
/// Process A parks at `bridged.subnet_locked`, inside the subnet lock. Process B, with a
/// data directory of its own, reaches the line it logs just before taking that lock and
/// must not get past it until A is released.
///
/// RED BEFORE THE CHANGE: the lock was a file in each process's own state directory, so B
/// took a lock of its own and reached `bridged.subnet_locked` while A was parked there.
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_lifecycle_interleave_bridged_subnet_lock_spans_data_dirs() -> Result<()> {
    let (a_name, b_name, _, _) = common::unique_names("ilv-hostlock");
    let scratch = tempfile::tempdir().context("creating the go-file directory")?;
    let go = scratch.path().join("go");
    let (a_dir, b_dir) = (
        common::short_data_dir(&fcvm::paths::data_dir(), "ra"),
        common::short_data_dir(&fcvm::paths::data_dir(), "rb"),
    );
    let a_fp = format!("bridged.subnet_locked:block_until_file:{}", go.display());
    let b_fp = "bridged.subnet_locked:sleep:0".to_string();
    let mut children: Vec<tokio::process::Child> = Vec::new();

    let exercise: Result<()> = async {
        let run = |name: &str| {
            [
                "podman",
                "run",
                "--name",
                name,
                "--network",
                "bridged",
                "--no-snapshot",
                common::TEST_IMAGE,
            ]
            .map(str::to_string)
        };
        let a_args = run(&a_name);
        let a_dir_str = a_dir.to_str().context("data dir path")?;
        let (a, _, a_log) = common::spawn_fcvm_with_env_and_log_path(
            &a_args.iter().map(String::as_str).collect::<Vec<_>>(),
            &[("FCVM_DATA_DIR", a_dir_str), ("FCVM_FAILPOINT", &a_fp)],
        )
        .await?;
        children.push(a);
        wait_for_marker(
            &a_log,
            "FAILPOINT bridged.subnet_locked reached",
            0,
            Duration::from_secs(120),
        )
        .await
        .context("process A never reached the subnet lock")?;

        let b_args = run(&b_name);
        let b_dir_str = b_dir.to_str().context("data dir path")?;
        let (b, _, b_log) = common::spawn_fcvm_with_env_and_log_path(
            &b_args.iter().map(String::as_str).collect::<Vec<_>>(),
            &[("FCVM_DATA_DIR", b_dir_str), ("FCVM_FAILPOINT", &b_fp)],
        )
        .await?;
        children.push(b);
        // B logs this immediately before it takes the subnet lock.
        let at_lock = wait_for_marker(
            &b_log,
            "setting up network namespace",
            0,
            Duration::from_secs(120),
        )
        .await
        .context("process B never reached bridged setup")?;
        // Without a shared lock B is inside within milliseconds of that line.
        tokio::time::sleep(Duration::from_secs(2)).await;
        anyhow::ensure!(
            search_log_from(&b_log, "FAILPOINT bridged.subnet_locked reached", at_lock).is_none(),
            "process B (data dir {}) entered the bridged subnet lock while process A (data dir {}) \
             held it: the lock does not span data directories",
            b_dir.display(),
            a_dir.display()
        );

        std::fs::write(&go, b"").context("releasing process A")?;
        wait_for_marker(
            &b_log,
            "FAILPOINT bridged.subnet_locked reached",
            at_lock,
            Duration::from_secs(60),
        )
        .await
        .context("process B never took the subnet lock after A released it")?;
        Ok(())
    }
    .await;

    let _ = std::fs::write(&go, b"");
    for child in &mut children {
        if let Some(pid) = child.id() {
            sigterm(pid).await;
        }
    }
    for child in &mut children {
        let _ = tokio::time::timeout(Duration::from_secs(60), child.wait()).await;
        let _ = child.start_kill();
        let _ = child.wait().await;
    }
    for dir in [&a_dir, &b_dir] {
        let _ = std::fs::remove_dir_all(dir);
    }
    exercise
}

/// A create of a tag takes the tag's lock exclusively, and an export holds it shared until
/// its last byte is written. The export here writes into a pipe nobody reads, so it stops
/// mid-archive with the lock held: a create of the same tag waits, and it finishes once the
/// pipe has been read to its end and the export has exited.
#[tokio::test]
async fn test_lifecycle_interleave_snapshot_create_waits_behind_an_export_of_the_tag() -> Result<()>
{
    use tokio::io::AsyncReadExt;

    let (vm_name, _, snapshot, _) = common::unique_names("ilv-export");
    let (mut vm, vm_pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "rootless",
        "--no-snapshot",
        common::TEST_IMAGE,
    ])
    .await?;

    let result = async {
        common::poll_health_by_pid(vm_pid, 120).await?;
        common::create_snapshot_by_pid(vm_pid, &snapshot).await?;

        let mut export = tokio::process::Command::new(common::find_fcvm_binary()?);
        export
            .args(["snapshot", "export", &snapshot])
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        common::set_test_pdeathsig(&mut export);
        let mut export = export.spawn().context("spawning the export")?;
        let mut archive = export.stdout.take().context("the export has no stdout")?;
        // The first block of the archive: the export holds the lock and is writing. The
        // memory image is far larger than the pipe and the export's buffer together, so
        // the export cannot finish until the rest is read.
        let mut first = [0u8; 512];
        archive
            .read_exact(&mut first)
            .await
            .context("reading the start of the archive")?;

        let (mut create, _, create_log) = common::spawn_fcvm_with_env_and_log_path(
            &[
                "snapshot",
                "create",
                "--pid",
                &vm_pid.to_string(),
                "--tag",
                &snapshot,
            ],
            &[],
        )
        .await?;
        wait_for_marker(
            &create_log,
            "waiting for a lock",
            0,
            Duration::from_secs(60),
        )
        .await?;
        tokio::time::sleep(Duration::from_secs(2)).await;
        anyhow::ensure!(
            create.try_wait()?.is_none(),
            "the create finished while the export of its tag was still writing; log tail:\n{}",
            log_tail(&create_log, 40)
        );
        anyhow::ensure!(
            export.try_wait()?.is_none(),
            "the export finished with its output unread, so it held no lock for the create \
             to wait on"
        );

        tokio::io::copy(&mut archive, &mut tokio::io::sink())
            .await
            .context("reading the rest of the archive")?;
        let exported = wait_exit(&mut export, Duration::from_secs(300)).await?;
        anyhow::ensure!(exported.success(), "the export failed: {exported}");
        let created = wait_exit(&mut create, Duration::from_secs(180)).await?;
        anyhow::ensure!(
            created.success(),
            "the create that waited behind the export failed: {created}; log tail:\n{}",
            log_tail(&create_log, 40)
        );
        Ok(())
    }
    .await;

    sigterm(vm_pid).await;
    let _ = wait_exit(&mut vm, Duration::from_secs(60)).await;
    common::delete_snapshot(&snapshot).await.ok();
    result
}

// ---------------------------------------------------------------------------
// CASE: killed_snapshot_create_resumes_its_source
// ---------------------------------------------------------------------------

/// Pins #1936: a `snapshot create` killed while its source is paused leaves nothing paused.
///
/// Interleaving: the create is held at `snapshot.post_save_pre_resume`, where the source's
/// VMM is paused and its guest gate shut, and is SIGKILLed there. A SIGKILL runs none of
/// the create's own reopen paths. Oracle: within 15 s the guest answers an exec and the
/// published port answers, and a following create of the same VM succeeds.
///
/// RED BEFORE THE FIX: nothing resumed the source; the exec and the port stayed dead, and
/// the next create failed to reach fc-agent.
async fn killed_snapshot_create_resumes_its_source(prefix: &str, hypervisor: &str) -> Result<()> {
    stopped_create_resumes_its_source(prefix, hypervisor, libc::SIGKILL).await
}

/// Pins #3337: Ctrl-C during `snapshot create --stop`, held at the same failpoint, gives the
/// source back: the create fails and says so, publishes nothing, and the source runs on.
///
/// RED BEFORE THE FIX: SIGINT killed the create and its source stayed paused.
async fn interrupted_stop_create_resumes_its_source(prefix: &str, hypervisor: &str) -> Result<()> {
    stopped_create_resumes_its_source(prefix, hypervisor, libc::SIGINT).await
}

/// A create that gets `signal` while it holds its source paused. With SIGINT it is a
/// `--stop` one, and goes on from the failpoint once it has heard the signal.
async fn stopped_create_resumes_its_source(
    prefix: &str,
    hypervisor: &str,
    signal: i32,
) -> Result<()> {
    let interrupted = signal == libc::SIGINT;
    let (vm_name, _, snapshot, second_snapshot) = common::unique_names(prefix);
    let (_host_port_held, host_port) = common::test_ports::reserved_port_number();
    let publish = format!("{host_port}:80");
    let (mut vm, vm_pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "rootless",
        "--hypervisor",
        hypervisor,
        "--no-snapshot",
        "--publish",
        &publish,
        common::TEST_IMAGE,
    ])
    .await?;
    // Outside the case, so every way out of it kills and reaps the create: one left held at
    // its failpoint keeps the snapshot's generation lock, which the cleanup's delete waits on.
    let mut held_create: Option<tokio::process::Child> = None;

    let result = async {
        common::poll_health_by_pid(vm_pid, 300).await?;
        let ip = common::get_loopback_ip(vm_pid).await?;
        // Healthy is the container started, not nginx listening: on Cloud Hypervisor the
        // first request after it was reset by pasta in 2 of 2 runs. Wait for the first answer.
        let listening_by = Instant::now() + Duration::from_secs(120);
        loop {
            let before = common::curl_check(&ip, host_port, 5).await;
            if before.success {
                break;
            }
            anyhow::ensure!(
                Instant::now() < listening_by,
                "the published port did not answer within 120 s of the VM turning healthy: {}",
                before.error
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let scratch = tempfile::tempdir().context("creating the hold directory")?;
        let release = scratch.path().join("release");
        let hold = format!(
            "snapshot.post_save_pre_resume:block_until_file:{}",
            release.display()
        );
        let vm = vm_pid.to_string();
        let mut args = vec!["snapshot", "create", "--pid", &vm, "--tag", &snapshot];
        if interrupted {
            args.push("--stop");
        }
        let (create, create_pid, create_log) = common::spawn_fcvm_with_env_and_log_path(
            &args,
            &[("FCVM_FAILPOINT", &hold)],
        )
        .await?;
        let create = held_create.insert(create);
        wait_for_marker(
            &create_log,
            "FAILPOINT snapshot.post_save_pre_resume reached",
            0,
            Duration::from_secs(180),
        )
        .await?;

        // Non-vacuity: the source is paused while the create is held.
        let held = common::curl_check(&ip, host_port, 2).await;
        anyhow::ensure!(
            !held.success,
            "the published port answered while the create held the source paused"
        );

        let deadline = Duration::from_secs(15);
        let in_time = |what: &str, at: Duration| {
            if at <= deadline {
                Ok(at)
            } else {
                Err(format!(
                    "{what} answered {at:?} after signal {signal}, past {deadline:?}"
                ))
            }
        };
        let killed_at = Instant::now();
        // SAFETY: kill(2) on the create's pid, which this test spawned and has not reaped.
        anyhow::ensure!(
            unsafe { libc::kill(create_pid as libc::pid_t, signal) } == 0,
            "signal {signal} to the create: {}",
            std::io::Error::last_os_error()
        );
        if interrupted {
            let heard = "SIGINT: no snapshot will be made";
            let heard = wait_for_marker(&create_log, heard, 0, Duration::from_secs(10));
            tokio::select! {
                heard = heard => heard.map(drop)?,
                _ = create.wait() => {}
            }
            std::fs::write(&release, "")?;
        }
        let status = wait_exit(create, Duration::from_secs(10)).await?;
        anyhow::ensure!(
            !status.success(),
            "the held create exited on its own: {status}"
        );

        let give_up = killed_at + deadline;
        let exec = loop {
            let attempt = tokio::time::timeout(
                Duration::from_secs(5),
                common::exec_in_vm(vm_pid, &["/bin/true"]),
            )
            .await;
            match attempt {
                Ok(Ok(_)) => break in_time("exec", killed_at.elapsed()),
                Ok(Err(error)) if Instant::now() >= give_up => break Err(format!("{error:#}")),
                Err(_) if Instant::now() >= give_up => break Err("exec timed out".to_string()),
                _ => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        };
        let port = loop {
            let attempt = common::curl_check(&ip, host_port, 2).await;
            if attempt.success {
                break in_time("port", killed_at.elapsed());
            }
            if Instant::now() >= give_up {
                break Err(attempt.error);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        println!("after signal {signal}: guest exec {exec:?}, published port {port:?}");
        anyhow::ensure!(
            exec.is_ok() && port.is_ok(),
            "the source did not answer within 15 s of signal {signal} to the create: exec {exec:?}, \
             port {port:?}; create log tail:\n{}",
            log_tail(&create_log, 40)
        );

        anyhow::ensure!(
            !fcvm::paths::snapshot_dir().join(&snapshot).exists(),
            "the create that was stopped published its snapshot"
        );
        if interrupted {
            wait_for_marker(&create_log, "still runs", 0, Duration::from_secs(5)).await?;
        }

        tokio::time::timeout(
            Duration::from_secs(300),
            common::create_snapshot_by_pid(vm_pid, &second_snapshot),
        )
        .await
        .context("the following create did not finish within 300 s")?
        .context("the following create of the same VM")?;
        Ok(())
    }
    .await;

    if let Some(mut create) = held_create.take() {
        let _ = create.start_kill();
        let _ = wait_exit(&mut create, Duration::from_secs(10)).await;
    }
    sigterm(vm_pid).await;
    let _ = wait_exit(&mut vm, Duration::from_secs(60)).await;
    common::delete_snapshot(&snapshot).await.ok();
    common::delete_snapshot(&second_snapshot).await.ok();
    result
}

// ---------------------------------------------------------------------------
// CASE: killed_disk_only_create_thaws_its_source
// ---------------------------------------------------------------------------

/// Pins #1939's disk-only half: a `snapshot create --disk-only` killed while its source's
/// filesystems are frozen leaves nothing frozen.
///
/// Interleaving: the create is held at `snapshot.disk_only.frozen`, after `fsfreeze --freeze`
/// of the guest's container storage and root filesystem and before the reflink, and is
/// SIGKILLed there. A SIGKILL runs none of the create's own unfreeze paths. Oracle: within
/// 15 s a file can be created on the guest's root filesystem, and a following disk-only
/// create of the same VM succeeds.
///
/// RED BEFORE THE FIX: nothing thawed the guest; every write to its root filesystem blocked
/// past the deadline.
async fn killed_disk_only_create_thaws_its_source(prefix: &str) -> Result<()> {
    let (vm_name, _, snapshot, second_snapshot) = common::unique_names(prefix);
    let (mut vm, vm_pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "rootless",
        "--no-snapshot",
        common::TEST_IMAGE,
    ])
    .await?;
    // Outside the case, so every way out of it kills and reaps the create: one left held at
    // its failpoint keeps the snapshot's generation lock, which the cleanup's delete waits on.
    let mut held_create: Option<tokio::process::Child> = None;
    // A file the guest creates on its root filesystem: blocks while that filesystem is
    // frozen. The 5 s cap on each try is this test's, so a blocked try is abandoned.
    let write_probe = |name: &str| {
        let cmd = format!("echo thawed > /root/{name} && cat /root/{name}");
        async move {
            tokio::time::timeout(Duration::from_secs(5), common::exec_in_vm(vm_pid, &[&cmd])).await
        }
    };

    let result = async {
        common::poll_health_by_pid(vm_pid, 300).await?;
        // The probe works on the healthy source before anything is frozen.
        let before = write_probe("fcvm-thaw-probe-before")
            .await
            .context("the write probe did not answer on the healthy source")??;
        anyhow::ensure!(
            before.contains("thawed"),
            "the write probe printed {before:?} on the healthy source"
        );

        let scratch = tempfile::tempdir().context("creating the hold directory")?;
        let hold = format!(
            "snapshot.disk_only.frozen:block_until_file:{}",
            scratch.path().join("never").display()
        );
        let (create, create_pid, create_log) = common::spawn_fcvm_with_env_and_log_path(
            &[
                "snapshot",
                "create",
                "--pid",
                &vm_pid.to_string(),
                "--tag",
                &snapshot,
                "--disk-only",
            ],
            &[("FCVM_FAILPOINT", &hold)],
        )
        .await?;
        let create = held_create.insert(create);
        wait_for_marker(
            &create_log,
            "FAILPOINT snapshot.disk_only.frozen reached",
            0,
            Duration::from_secs(180),
        )
        .await?;

        // Non-vacuity: the source's root filesystem is frozen while the create is held.
        anyhow::ensure!(
            write_probe("fcvm-thaw-probe-held").await.is_err(),
            "a file was created on the guest's root filesystem while the create held it frozen"
        );

        let deadline = Duration::from_secs(15);
        let killed_at = Instant::now();
        // SAFETY: kill(2) on the create's pid, which this test spawned and has not reaped.
        anyhow::ensure!(
            unsafe { libc::kill(create_pid as libc::pid_t, libc::SIGKILL) } == 0,
            "SIGKILL of the create: {}",
            std::io::Error::last_os_error()
        );
        let status = wait_exit(create, Duration::from_secs(10)).await?;
        anyhow::ensure!(
            !status.success(),
            "the held create exited on its own: {status}"
        );

        let give_up = killed_at + deadline;
        let thawed = loop {
            match write_probe("fcvm-thaw-probe-after").await {
                Ok(Ok(out)) if out.contains("thawed") => {
                    let at = killed_at.elapsed();
                    break if at <= deadline {
                        Ok(at)
                    } else {
                        Err(format!(
                            "the write answered {at:?} after the SIGKILL, past {deadline:?}"
                        ))
                    };
                }
                outcome if Instant::now() >= give_up => {
                    break Err(format!(
                        "{:?}",
                        outcome.map(|r| r.map_err(|e| format!("{e:#}")))
                    ))
                }
                _ => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        };
        println!("after the SIGKILL: guest root filesystem write {thawed:?}");
        anyhow::ensure!(
            thawed.is_ok(),
            "the source's root filesystem was not writable within 15 s of the create's SIGKILL: \
             {thawed:?}; create log tail:\n{}",
            log_tail(&create_log, 40)
        );

        let fcvm_path = common::find_fcvm_binary()?;
        let second = tokio::time::timeout(
            Duration::from_secs(300),
            tokio::process::Command::new(&fcvm_path)
                .args([
                    "snapshot",
                    "create",
                    "--pid",
                    &vm_pid.to_string(),
                    "--tag",
                    &second_snapshot,
                    "--disk-only",
                ])
                .output(),
        )
        .await
        .context("the following disk-only create did not finish within 300 s")?
        .context("running the following disk-only create")?;
        anyhow::ensure!(
            second.status.success(),
            "the following disk-only create of the same VM failed: {}",
            String::from_utf8_lossy(&second.stderr)
        );
        Ok(())
    }
    .await;

    if let Some(mut create) = held_create.take() {
        let _ = create.start_kill();
        let _ = wait_exit(&mut create, Duration::from_secs(10)).await;
    }
    sigterm(vm_pid).await;
    let _ = wait_exit(&mut vm, Duration::from_secs(60)).await;
    common::delete_snapshot(&snapshot).await.ok();
    common::delete_snapshot(&second_snapshot).await.ok();
    result
}

#[tokio::test]
async fn test_lifecycle_interleave_killed_disk_only_create_thaws_its_source() -> Result<()> {
    killed_disk_only_create_thaws_its_source("ilv-killed-disk-only").await
}

#[tokio::test]
async fn test_lifecycle_interleave_killed_snapshot_create_resumes_its_source() -> Result<()> {
    killed_snapshot_create_resumes_its_source("ilv-killed-create", "firecracker").await
}

#[tokio::test]
async fn test_lifecycle_interleave_interrupted_stop_create_resumes_its_source() -> Result<()> {
    interrupted_stop_create_resumes_its_source("ilv-int-create", "firecracker").await
}

/// The same on Cloud Hypervisor, whose create pauses its VMM the same way.
// Host-Root CI provisions Cloud Hypervisor; container-test-all does not.
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_lifecycle_interleave_cloud_hypervisor_killed_snapshot_create_resumes_its_source(
) -> Result<()> {
    fcvm::commands::common::find_cloud_hypervisor()
        .context("this test requires the Cloud Hypervisor backend")?;
    killed_snapshot_create_resumes_its_source("ilv-ch-killed-create", "cloud-hypervisor").await
}

/// Ctrl-C during `--stop` on Cloud Hypervisor.
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_lifecycle_interleave_cloud_hypervisor_interrupted_stop_create_resumes_its_source(
) -> Result<()> {
    fcvm::commands::common::find_cloud_hypervisor()
        .context("this test requires the Cloud Hypervisor backend")?;
    interrupted_stop_create_resumes_its_source("ilv-ch-int-create", "cloud-hypervisor").await
}
