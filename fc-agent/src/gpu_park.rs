//! Warm GPU snapshots: parking the guest's GPUs so the VM can be snapshotted.
//!
//! Firecracker cannot save a passthrough device, so a VM is snapshotted without
//! one. To keep what a CUDA process has on the GPU (a model's weights, its KV
//! cache, compiled kernels), `fc-agent --gpu-park` moves it into the process's
//! own memory first, with NVIDIA's cuda-checkpoint (driver API
//! `cuCheckpointProcess*`), and then lets go of the GPU:
//!
//! 1. lock every process that holds an NVIDIA device open, then checkpoint it:
//!    the driver copies its device memory to host memory and closes its GPU
//!    handles;
//! 2. stop nvidia-persistenced, the last holder;
//! 3. remove each GPU from the guest's PCI bus (`/sys/bus/pci/devices/<addr>/remove`),
//!    so the guest has no device for the host to take away;
//! 4. write the [`Parked`] record to [`PARKED_RECORD`] (on /run, which is in guest
//!    memory, so the snapshot carries it).
//!
//! The host then detaches the GPUs from the VMM and takes the snapshot. Undoing
//! it ([`unpark`]) is the same in the source VM (`fc-agent --gpu-unpark`, after the
//! host attaches the GPUs again) and in a clone (from the restore's GPU attach):
//! bring the GPUs up as for any restore, then restore each checkpointed process
//! onto them, mapping the snapshot's GPU UUIDs to the ones it now has, and unlock it.
//!
//! The NVIDIA kernel modules stay loaded across the park: unloading them would
//! change nothing a clone needs, and the container's device nodes keep their
//! numbers.
//!
//! A process that holds the GPU through a graphics API rather than CUDA (an Android
//! Emulator's renderer) cannot be checkpointed. Its container names a hook in the
//! [`GPU_HOOK_LABEL`] image label: park runs it with `release` first, and the hook
//! lets go of the GPU (no `/dev/nvidia*` descriptor or mapping left) while its
//! process keeps running; unpark runs it with `retake` once the GPUs are up and the
//! CUDA processes are restored. A hook whose image also sets [`GPU_HOOK_PREPARED_LABEL`]
//! takes `prepared-retake`: unpark starts it before it brings the GPUs up, so the container
//! exec and the hook's own checks are done by then, and writes `go` to its input once the
//! container may use the GPUs ([`gpu::bring_up`] says when). With no CUDA process to
//! restore first, that is while nvidia-persistenced is still initialising the GPU, and the
//! retake's own GPU initialisation overlaps it.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::gpu;

/// The record of a park. /run is a tmpfs, so it is in the snapshot.
pub const PARKED_RECORD: &str = "/run/fcvm-gpu/parked.json";
/// What a park in progress intends to do, written before each step. A park killed with
/// its exec (the host's `kill_on_disconnect` SIGKILLs the process group) runs no undo of
/// its own and has written no [`Parked`] record, so `--gpu-unpark` undoes the journal.
pub const PARKING_JOURNAL: &str = "/run/fcvm-gpu/parking.json";
/// Held by a park for its whole run and by an unpark while it works, so an unpark waits
/// for a dying park to be gone before it reads the journal.
pub const PARK_LOCK: &str = "/run/fcvm-gpu/park.lock";
/// Where the park's files live: the record, the journal, the lock and each create's
/// cancel mark (`park-cancel.<token>`, written by an unpark that found nothing to undo).
const PARK_DIR: &str = "/run/fcvm-gpu";
/// A cancel mark older than this belongs to a create long over and is removed by a park.
const CANCEL_MARK_MAX_AGE: Duration = Duration::from_secs(3600);

/// nvidia-persistenced's pid file (its default `--run-dir` is /var/run/nvidia-persistenced).
const PERSISTENCED_PID_FILE: &str = "/var/run/nvidia-persistenced/nvidia-persistenced.pid";

/// A lock waits for the process's submitted CUDA work to finish.
const LOCK_TIMEOUT_MS: u32 = 30_000;
/// One cuda-checkpoint call: a checkpoint or restore copies the process's device
/// memory once (a few GB on a T4 is a fraction of a second over PCIe).
const CHECKPOINT_TIMEOUT: Duration = Duration::from_secs(300);
/// How long nvidia-persistenced may take to exit after SIGTERM.
const PERSISTENCED_EXIT_TIMEOUT: Duration = Duration::from_secs(10);

/// The image label naming the container's GPU hook: an executable in the container
/// that `release` makes let go of the GPU and `retake` makes take it up again.
pub const GPU_HOOK_LABEL: &str = "dev.fcvm.gpu-hook";
/// The image label saying the GPU hook also takes `prepared-retake` (any non-empty value).
pub const GPU_HOOK_PREPARED_LABEL: &str = "dev.fcvm.gpu-hook-prepared";
/// One hook call. The emulator's release and retake each measure under a second on a
/// T4; the rest is the margin a cold page cache and a busy guest need.
const GPU_HOOK_TIMEOUT: Duration = Duration::from_secs(60);
/// The container fc-agent runs.
const CONTAINER: &str = "fcvm-container";

/// What a park did, so it can be undone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Parked {
    /// The checkpointed processes (guest pids), in the order they were checkpointed.
    pub pids: Vec<u32>,
    /// The parked GPUs' UUIDs, in `nvidia-smi -L` order.
    pub uuids: Vec<String>,
    /// The guest PCI addresses the GPUs were removed from.
    pub addresses: Vec<String>,
    /// The container's GPU hook, which released the GPU and must retake it.
    #[serde(default)]
    pub hook: Option<String>,
    /// Whether the hook takes `prepared-retake` ([`GPU_HOOK_PREPARED_LABEL`]).
    #[serde(default)]
    pub hook_prepared: bool,
}

impl Parked {
    /// The record at `path`, or `None` when there is none.
    pub fn load(path: &Path) -> Result<Option<Self>> {
        match std::fs::read(path) {
            Ok(bytes) => Ok(Some(
                serde_json::from_slice(&bytes)
                    .with_context(|| format!("parsing {}", path.display()))?,
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
        }
    }

    fn store(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(self)?)
            .with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, path).with_context(|| format!("renaming to {}", path.display()))
    }
}

/// The `--device-map` for cuda-checkpoint's restore: `old=new` for every GPU, or
/// `None` when every GPU kept its UUID. The parked and current lists are each
/// sorted, so a clone given other GPUs of the same count maps them in a fixed order.
pub fn device_map(parked: &[String], current: &[String]) -> Result<Option<String>> {
    if parked.len() != current.len() {
        bail!(
            "the snapshot's processes were checkpointed on {} GPU(s) ({}) and this VM has {} ({})",
            parked.len(),
            parked.join(", "),
            current.len(),
            current.join(", ")
        );
    }
    let mut old = parked.to_vec();
    let mut new = current.to_vec();
    old.sort();
    new.sort();
    if old == new {
        return Ok(None);
    }
    Ok(Some(
        old.iter()
            .zip(&new)
            .map(|(o, n)| format!("{o}={n}"))
            .collect::<Vec<_>>()
            .join(","),
    ))
}

/// Every process under `proc_root` with a file descriptor open on an NVIDIA device
/// (`/dev/nvidia*`), with those paths, leaving out the pids in `except`.
pub fn nvidia_device_holders(proc_root: &Path, except: &[u32]) -> BTreeMap<u32, Vec<String>> {
    let mut holders = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return holders;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if except.contains(&pid) {
            continue;
        }
        // A process can exit while it is read; its directory then reads as empty.
        let Ok(fds) = std::fs::read_dir(entry.path().join("fd")) else {
            continue;
        };
        let mut paths: Vec<String> = fds
            .flatten()
            .filter_map(|fd| std::fs::read_link(fd.path()).ok())
            .map(|target| target.to_string_lossy().into_owned())
            .filter(|target| target.starts_with("/dev/nvidia"))
            .collect();
        if !paths.is_empty() {
            paths.sort();
            paths.dedup();
            holders.insert(pid, paths);
        }
    }
    holders
}

fn describe_holders(holders: &BTreeMap<u32, Vec<String>>) -> String {
    holders
        .iter()
        .map(|(pid, paths)| {
            let comm = std::fs::read_to_string(format!("/proc/{pid}/comm"))
                .map(|c| c.trim().to_string())
                .unwrap_or_else(|_| "?".to_string());
            format!("{pid} ({comm}): {}", paths.join(" "))
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn podman(args: &[&str]) -> tokio::process::Command {
    let mut argv: Vec<String> = crate::container::podman_cmd_prefix().to_vec();
    argv.push("podman".to_string());
    argv.extend(args.iter().map(|a| a.to_string()));
    let mut command = tokio::process::Command::new(&argv[0]);
    command.args(&argv[1..]);
    command
}

/// The running container's GPU hook.
#[derive(Debug, PartialEq, Eq)]
struct ContainerHook {
    /// What [`GPU_HOOK_LABEL`] names.
    path: String,
    /// Whether [`GPU_HOOK_PREPARED_LABEL`] is set.
    prepared: bool,
}

/// The GPU hook the running container's image names in [`GPU_HOOK_LABEL`], if any.
/// No container running means no hook; a container podman cannot inspect is an error,
/// since a hook that is not run leaves its process holding the GPU.
async fn container_gpu_hook() -> Result<Option<ContainerHook>> {
    let mut exists = podman(&["container", "exists", CONTAINER]);
    exists.kill_on_drop(true);
    let status = tokio::time::timeout(GPU_HOOK_TIMEOUT, exists.status())
        .await
        .map_err(|_| anyhow::anyhow!("podman container exists did not finish"))?
        .context("starting podman container exists")?;
    if status.code() == Some(1) {
        return Ok(None);
    }
    let format = format!(
        "{{{{index .Config.Labels \"{GPU_HOOK_LABEL}\"}}}}\n\
         {{{{index .Config.Labels \"{GPU_HOOK_PREPARED_LABEL}\"}}}}"
    );
    let labels = gpu::run_checked(
        &format!("podman inspect {CONTAINER}"),
        podman(&["inspect", "--format", &format, CONTAINER]),
        GPU_HOOK_TIMEOUT,
    )
    .await?;
    Ok(parse_hook_labels(&labels))
}

/// `podman inspect`'s rendering of [`GPU_HOOK_LABEL`] and [`GPU_HOOK_PREPARED_LABEL`], one
/// per line; each is empty or `<no value>` when unset.
fn parse_hook_labels(rendered: &str) -> Option<ContainerHook> {
    let set = |label: Option<&str>| {
        label
            .map(str::trim)
            .filter(|l| !l.is_empty() && *l != "<no value>")
            .map(str::to_string)
    };
    let mut lines = rendered.lines();
    let path = set(lines.next())?;
    Some(ContainerHook {
        path,
        prepared: set(lines.next()).is_some(),
    })
}

/// Runs `hook action` in the container and returns what it printed.
async fn run_gpu_hook(hook: &str, action: &str) -> Result<String> {
    gpu::run_checked(
        &format!("the container's GPU hook ({hook} {action})"),
        podman(&["exec", CONTAINER, hook, action]),
        GPU_HOOK_TIMEOUT,
    )
    .await
}

/// A hook's `prepared-retake`, started before the GPUs are up: it does its checks and then
/// waits for `go` on its input.
struct PreparedRetake {
    what: String,
    child: tokio::process::Child,
    input: tokio::process::ChildStdin,
}

impl PreparedRetake {
    /// Start `hook prepared-retake` in the container.
    fn start(hook: &str) -> Result<Self> {
        Self::spawn(
            format!("the container's GPU hook ({hook} prepared-retake)"),
            podman(&["exec", "-i", CONTAINER, hook, "prepared-retake"]),
        )
    }

    fn spawn(what: String, mut command: tokio::process::Command) -> Result<Self> {
        command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .with_context(|| format!("starting {what}"))?;
        let input = child.stdin.take().context("the hook has no input")?;
        Ok(Self { what, child, input })
    }

    /// Tell the hook the GPUs may be used, and wait for it to take them up. A hook
    /// dropped without this is killed, and its input ends without `go`.
    async fn go(mut self) -> Result<String> {
        use tokio::io::AsyncWriteExt;
        // A hook whose checks failed has exited and closed its input; its status and
        // output then say why, so a failed write is reported only if it exited 0.
        let sent = self.input.write_all(b"go\n").await;
        drop(self.input);
        let output = tokio::time::timeout(GPU_HOOK_TIMEOUT, self.child.wait_with_output())
            .await
            .map_err(|_| {
                anyhow::anyhow!("{} did not finish within {GPU_HOOK_TIMEOUT:?}", self.what)
            })?
            .with_context(|| format!("waiting for {}", self.what))?;
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if !output.status.success() {
            bail!("{} failed ({}): {}", self.what, output.status, text.trim());
        }
        sent.with_context(|| {
            format!(
                "{} exited before it was told to go: {}",
                self.what,
                text.trim()
            )
        })?;
        Ok(text)
    }
}

fn cuda_checkpoint(args: &[String]) -> tokio::process::Command {
    let root = Path::new(gpu::DRIVER_ROOT);
    let mut command = tokio::process::Command::new(root.join("usr/bin/cuda-checkpoint"));
    command
        .args(args)
        .env("LD_LIBRARY_PATH", gpu::library_dir(root));
    command
}

async fn run_cuda_checkpoint(args: &[String]) -> Result<String> {
    gpu::run_checked(
        &format!("cuda-checkpoint {}", args.join(" ")),
        cuda_checkpoint(args),
        CHECKPOINT_TIMEOUT,
    )
    .await
}

fn action(action: &str, pid: u32) -> Vec<String> {
    vec![
        "--action".to_string(),
        action.to_string(),
        "--pid".to_string(),
        pid.to_string(),
    ]
}

async fn checkpoint_state(pid: u32) -> Result<String> {
    let out = run_cuda_checkpoint(&[
        "--get-state".to_string(),
        "--pid".to_string(),
        pid.to_string(),
    ])
    .await?;
    Ok(out.trim().to_string())
}

fn persistenced_pid() -> Option<u32> {
    std::fs::read_to_string(PERSISTENCED_PID_FILE)
        .ok()?
        .trim()
        .parse()
        .ok()
}

fn pid_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

async fn stop_persistenced() -> Result<()> {
    let Some(pid) = persistenced_pid().filter(|pid| pid_alive(*pid)) else {
        bail!(
            "nvidia-persistenced is not running ({PERSISTENCED_PID_FILE} names no live \
             process); a GPU VM starts it when the GPU is attached"
        );
    };
    // SAFETY: kill(2) takes no pointers.
    if unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("signalling nvidia-persistenced ({pid})"));
    }
    let deadline = Instant::now() + PERSISTENCED_EXIT_TIMEOUT;
    while pid_alive(pid) {
        if Instant::now() >= deadline {
            bail!("nvidia-persistenced ({pid}) did not exit within {PERSISTENCED_EXIT_TIMEOUT:?} of SIGTERM");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

fn remove_function(sysfs: &Path, address: &str) -> Result<()> {
    let remove = sysfs.join("bus/pci/devices").join(address).join("remove");
    std::fs::write(&remove, "1").with_context(|| format!("writing {}", remove.display()))
}

/// Steps of a park that succeeded, undone in reverse when a later one fails.
#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Done {
    released_by_hook: Option<String>,
    locked: Vec<u32>,
    checkpointed: Vec<u32>,
    persistenced_stopped: bool,
    removed: Vec<String>,
}

async fn undo(done: &Done) -> Vec<String> {
    let mut errors = Vec::new();
    if !done.removed.is_empty() {
        let placeholders = done.removed.clone();
        if let Err(e) = gpu::rescan_for_gpus(Path::new("/sys"), &placeholders).await {
            errors.push(format!("{e:#}"));
        }
    }
    if done.persistenced_stopped {
        if let Err(e) = gpu::start_persistenced(Path::new(gpu::DRIVER_ROOT), false).await {
            errors.push(format!("{e:#}"));
        }
    }
    for &pid in done.checkpointed.iter().rev() {
        if let Err(e) = run_cuda_checkpoint(&action("restore", pid)).await {
            errors.push(format!("{e:#}"));
        }
    }
    for &pid in done.locked.iter().rev() {
        if let Err(e) = run_cuda_checkpoint(&action("unlock", pid)).await {
            errors.push(format!("{e:#}"));
        }
    }
    if let Some(hook) = &done.released_by_hook {
        if let Err(e) = run_gpu_hook(hook, "retake").await {
            errors.push(format!("{e:#}"));
        }
    }
    errors
}

/// The steps a park means to take, stored before each one is taken.
struct Journal {
    path: PathBuf,
    intent: Done,
}

impl Journal {
    fn begin(path: &Path) -> Result<Self> {
        let journal = Self {
            path: path.to_path_buf(),
            intent: Done::default(),
        };
        journal.store()?;
        Ok(journal)
    }

    /// Record `step` as intended, durably in the guest's memory, before it is taken.
    fn note(&mut self, step: impl FnOnce(&mut Done)) -> Result<()> {
        step(&mut self.intent);
        self.store()
    }

    fn store(&self) -> Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(&self.intent)?)
            .with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, &self.path)
            .with_context(|| format!("renaming to {}", self.path.display()))
    }

    fn remove(&self) -> Result<()> {
        remove_if_present(&self.path)
    }
}

fn remove_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("removing {}", path.display())),
    }
}

fn load_journal(path: &Path) -> Result<Option<Done>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(
            serde_json::from_slice(&bytes)
                .with_context(|| format!("parsing {}", path.display()))?,
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

/// An exclusive `flock` on `path`, ended when the returned guard is dropped or its holder
/// dies. Without `wait`, a lock held elsewhere is an error.
fn lock_exclusive(path: &Path, wait: bool) -> Result<crate::flock::Held> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    let held = if wait {
        Some(crate::flock::exclusive(file))
    } else {
        crate::flock::try_exclusive(file).transpose()
    };
    match held {
        Some(held) => held.with_context(|| format!("locking {}", path.display())),
        None => Err(std::io::Error::from(std::io::ErrorKind::WouldBlock))
            .with_context(|| format!("locking {}", path.display())),
    }
}

/// What `--gpu-unpark` finds in the guest.
#[derive(Debug, PartialEq, Eq)]
enum Recovery {
    /// A finished park: its record names what to bring back.
    Parked(Parked),
    /// A park that was killed before it wrote its record: undo what it meant to do.
    Interrupted(Done),
    Nothing,
}

/// A record wins over a journal: the park finished, and the journal is only stale.
fn recovery_plan(record: Option<Parked>, journal: Option<Done>) -> Recovery {
    match (record, journal) {
        (Some(parked), _) => Recovery::Parked(parked),
        (None, Some(done)) => Recovery::Interrupted(done),
        (None, None) => Recovery::Nothing,
    }
}

/// The files of a park and an unpark: the guest's /run in fc-agent, a directory of its
/// own in a test.
struct ParkFiles {
    dir: PathBuf,
    record: PathBuf,
    journal: PathBuf,
    lock: PathBuf,
}

impl ParkFiles {
    fn guest() -> Self {
        Self {
            dir: PathBuf::from(PARK_DIR),
            record: PathBuf::from(PARKED_RECORD),
            journal: PathBuf::from(PARKING_JOURNAL),
            lock: PathBuf::from(PARK_LOCK),
        }
    }

    // Not `cfg(test)`: the source-order tests cut this file at its first one.
    #[cfg_attr(not(test), allow(dead_code))]
    fn in_dir(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            record: dir.join("parked.json"),
            journal: dir.join("parking.json"),
            lock: dir.join("park.lock"),
        }
    }

    fn cancel_mark(&self, token: &str) -> PathBuf {
        self.dir.join(format!("park-cancel.{token}"))
    }

    /// Remove cancel marks older than [`CANCEL_MARK_MAX_AGE`]. Best effort.
    fn remove_old_cancel_marks(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > CANCEL_MARK_MAX_AGE);
            if old
                && entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("park-cancel.")
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// A create's token, as the host passes it to `--gpu-park` and `--gpu-unpark`: it names a
/// file, so it is letters, digits and `-` only.
pub fn check_token(token: &str) -> Result<()> {
    anyhow::ensure!(
        !token.is_empty()
            && token.len() <= 64
            && token.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
        "a park token is 1 to 64 letters, digits and '-'"
    );
    Ok(())
}

/// Everything a park does before its first step, under the park lock: a park whose
/// create's unpark already ran (its cancel mark is there) is refused, as is a park over a
/// record or a journal. Returns the lock, held until the park ends, and the new journal.
fn begin_park(files: &ParkFiles, token: Option<&str>) -> Result<(crate::flock::Held, Journal)> {
    let lock = lock_exclusive(&files.lock, false)
        .context("another park or unpark of the GPUs is running")?;
    if let Some(token) = token {
        check_token(token)?;
        let mark = files.cancel_mark(token);
        if mark.exists() {
            bail!(
                "this create's unpark ran before its park ({} exists); nothing was parked",
                mark.display()
            );
        }
    }
    files.remove_old_cancel_marks();
    if let Some(parked) = Parked::load(&files.record)? {
        bail!(
            "the GPUs are already parked ({} process(es), GPUs {}); unpark them first",
            parked.pids.len(),
            parked.uuids.join(", ")
        );
    }
    if load_journal(&files.journal)?.is_some() {
        bail!(
            "an earlier park left {}; run --gpu-unpark to undo it before parking again",
            files.journal.display()
        );
    }
    let journal = Journal::begin(&files.journal)?;
    Ok((lock, journal))
}

/// `fc-agent --gpu-park [TOKEN]`. On failure every step already taken is undone, and the
/// error says what was undone and what could not be. With the create's `token`, a park
/// that starts after that create's unpark has run is refused before it takes a step.
pub async fn park(token: Option<&str>) -> Result<Parked> {
    let (_lock, mut journal) = begin_park(&ParkFiles::guest(), token)?;
    let mut done = Done::default();
    match park_steps(&mut done, &mut journal).await {
        Ok(parked) => {
            journal.remove()?;
            Ok(parked)
        }
        Err(error) => {
            let undo_errors = undo(&done).await;
            if undo_errors.is_empty() {
                journal.remove()?;
                Err(error.context("parking the GPUs failed; every step taken was undone"))
            } else {
                Err(error.context(format!(
                    "parking the GPUs failed, and undoing it also failed: {}",
                    undo_errors.join("; ")
                )))
            }
        }
    }
}

async fn park_steps(done: &mut Done, journal: &mut Journal) -> Result<Parked> {
    let started = Instant::now();
    let root = Path::new(gpu::DRIVER_ROOT);
    let sysfs = Path::new("/sys");
    let gpus = gpu::nvidia_gpus(&gpu::read_pci_functions(sysfs)?);
    if gpus.is_empty() {
        bail!("this VM has no NVIDIA GPU to park");
    }
    let mut smi = tokio::process::Command::new(root.join("usr/bin/nvidia-smi"));
    smi.arg("-L").env("LD_LIBRARY_PATH", gpu::library_dir(root));
    let uuids =
        gpu::parse_smi_uuids(&gpu::run_checked("nvidia-smi -L", smi, CHECKPOINT_TIMEOUT).await?);
    if uuids.len() != gpus.len() {
        bail!(
            "the guest bus has {} NVIDIA GPU(s) and nvidia-smi -L lists {} UUID(s)",
            gpus.len(),
            uuids.len()
        );
    }

    // A process holding the GPU outside CUDA lets go of it through its container's
    // hook first; whatever still holds a device afterwards must be a CUDA process.
    let container_hook = container_gpu_hook().await?;
    let hook_prepared = container_hook.as_ref().is_some_and(|h| h.prepared);
    let hook = container_hook.map(|h| h.path);
    let mut release_ms = 0.0;
    if let Some(hook) = &hook {
        // Recorded before the release runs: a hook that released the GPU and then failed
        // or timed out still gets its retake when the park is undone. A retake of a GPU
        // that was never released does nothing.
        journal.note(|j| j.released_by_hook = Some(hook.clone()))?;
        done.released_by_hook = Some(hook.clone());
        let release_started = Instant::now();
        let out = run_gpu_hook(hook, "release").await?;
        release_ms = release_started.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "[fc-agent] gpu: the container's hook released the GPU in {release_ms:.1} ms: {}",
            out.trim()
        );
    }

    let me = std::process::id();
    let daemon = persistenced_pid();
    let except: Vec<u32> = std::iter::once(me).chain(daemon).collect();
    let holders = nvidia_device_holders(Path::new("/proc"), &except);
    let mut pids = Vec::new();
    for &pid in holders.keys() {
        match checkpoint_state(pid).await {
            Ok(state) if state == "running" => pids.push(pid),
            Ok(state) => bail!(
                "process {pid} holds an NVIDIA device and its CUDA state is {state:?}, not \
                 \"running\"; holders: {}",
                describe_holders(&holders)
            ),
            Err(error) => bail!(
                "process {pid} holds an NVIDIA device but cuda-checkpoint cannot checkpoint it \
                 ({error:#}); every process with a GPU open must be a CUDA process. Holders: {}",
                describe_holders(&holders)
            ),
        }
    }

    let lock_started = Instant::now();
    for &pid in &pids {
        let mut args = action("lock", pid);
        args.extend(["--timeout".to_string(), LOCK_TIMEOUT_MS.to_string()]);
        journal.note(|j| j.locked.push(pid))?;
        run_cuda_checkpoint(&args).await?;
        done.locked.push(pid);
    }
    let lock_ms = lock_started.elapsed().as_secs_f64() * 1000.0;
    let checkpoint_started = Instant::now();
    for &pid in &pids {
        journal.note(|j| j.checkpointed.push(pid))?;
        run_cuda_checkpoint(&action("checkpoint", pid)).await?;
        done.checkpointed.push(pid);
    }
    let checkpoint_ms = checkpoint_started.elapsed().as_secs_f64() * 1000.0;

    let still = nvidia_device_holders(Path::new("/proc"), &except);
    if !still.is_empty() {
        bail!(
            "after the checkpoint these processes still hold an NVIDIA device: {}",
            describe_holders(&still)
        );
    }
    journal.note(|j| j.persistenced_stopped = true)?;
    stop_persistenced().await?;
    done.persistenced_stopped = true;
    let still = nvidia_device_holders(Path::new("/proc"), &[me]);
    if !still.is_empty() {
        bail!(
            "with nvidia-persistenced stopped these processes still hold an NVIDIA device: {}",
            describe_holders(&still)
        );
    }

    let addresses: Vec<String> = gpus.iter().map(|g| g.address.clone()).collect();
    for address in &addresses {
        journal.note(|j| j.removed.push(address.clone()))?;
        remove_function(sysfs, address)?;
        done.removed.push(address.clone());
    }
    let left = gpu::nvidia_gpus(&gpu::read_pci_functions(sysfs)?);
    if !left.is_empty() {
        bail!(
            "after removing them the guest bus still shows NVIDIA GPU(s): {}",
            left.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    let parked = Parked {
        pids,
        uuids,
        addresses,
        hook,
        hook_prepared,
    };
    parked.store(Path::new(PARKED_RECORD))?;
    eprintln!(
        "[fc-agent] gpu: parked {} GPU(s) ({}), {} process(es) {:?}: hook_release_ms={release_ms:.1} \
         lock_ms={lock_ms:.1} checkpoint_ms={checkpoint_ms:.1} total_ms={:.1}",
        parked.uuids.len(),
        parked.uuids.join(", "),
        parked.pids.len(),
        parked.pids,
        started.elapsed().as_secs_f64() * 1000.0
    );
    Ok(parked)
}

/// Bring the GPUs up again and restore the parked processes onto them.
/// `announced` names the GPUs the host attached (only the count is used).
/// Returns the bring-up's report (the GPUs initialised and each step's duration).
pub async fn unpark(
    parked: &Parked,
    announced: &[String],
    host_word: gpu::HostWord,
) -> Result<gpu::AttachReport> {
    if announced.len() != parked.uuids.len() {
        bail!(
            "this VM's processes were checkpointed on {} GPU(s) and the host attached {}; a \
             warm GPU snapshot must be restored with as many GPUs as it parked",
            parked.uuids.len(),
            announced.len()
        );
    }
    let started = Instant::now();
    // A hook that takes `prepared-retake` starts now, beside the bring-up. One that cannot
    // be started is retaken as before, after the bring-up.
    let mut prepared = match (&parked.hook, parked.hook_prepared) {
        (Some(hook), true) => match PreparedRetake::start(hook) {
            Ok(prepared) => Some(prepared),
            Err(error) => {
                eprintln!("[fc-agent] gpu: WARNING {error:#}; retaking after the bring-up");
                None
            }
        },
        _ => None,
    };
    // With no CUDA process to restore onto the GPUs first, the hook goes as soon as the
    // bring-up says the container may use them.
    let early = prepared.is_some() && parked.pids.is_empty();
    let (usable_tx, usable_rx) = tokio::sync::oneshot::channel();
    let bring_up = |usable| async move {
        let started = Instant::now();
        let up = gpu::bring_up(announced, false, host_word, usable).await;
        (up, started.elapsed().as_secs_f64() * 1000.0)
    };
    let ((up, up_ms), early_retake) = if early {
        let prepared = prepared.take().expect("checked above");
        let retake = async move {
            usable_rx.await.map_err(|_| {
                anyhow::anyhow!("the GPU bring-up ended before the GPUs were usable")
            })?;
            let retake_started = Instant::now();
            let out = prepared.go().await?;
            Ok::<_, anyhow::Error>((out, retake_started.elapsed().as_secs_f64() * 1000.0))
        };
        let (up, retake) = tokio::join!(bring_up(Some(usable_tx)), retake);
        (up, Some(retake))
    } else {
        (bring_up(None).await, None)
    };
    let up = up?;
    let map = device_map(&parked.uuids, &up.uuids)?;
    let restore_started = Instant::now();
    for &pid in &parked.pids {
        let mut args = action("restore", pid);
        if let Some(map) = &map {
            args.extend(["--device-map".to_string(), map.clone()]);
        }
        run_cuda_checkpoint(&args)
            .await
            .with_context(|| format!("restoring parked process {pid} onto the GPU"))?;
    }
    let restore_ms = restore_started.elapsed().as_secs_f64() * 1000.0;
    for &pid in &parked.pids {
        run_cuda_checkpoint(&action("unlock", pid))
            .await
            .with_context(|| format!("unlocking parked process {pid}"))?;
    }
    let retaken = match (early_retake, &parked.hook) {
        (Some(retake), _) => Some(retake),
        (None, Some(hook)) => {
            let retake_started = Instant::now();
            let out = match prepared {
                Some(prepared) => prepared.go().await,
                None => run_gpu_hook(hook, "retake").await,
            };
            Some(out.map(|out| (out, retake_started.elapsed().as_secs_f64() * 1000.0)))
        }
        (None, None) => None,
    };
    let mut retake_ms = 0.0;
    if let Some(retaken) = retaken {
        let (out, ms) =
            retaken.context("the container's GPU hook could not take the GPU up again")?;
        retake_ms = ms;
        eprintln!(
            "[fc-agent] gpu: the container's hook retook the GPU in {retake_ms:.1} ms{}: {}",
            if early { ", beside the bring-up" } else { "" },
            out.trim().replace('\n', "; ")
        );
    }
    let mut report = up.report;
    report.steps.clocks_ms = up.clocks.wait().await;
    let record = PathBuf::from(PARKED_RECORD);
    std::fs::remove_file(&record).with_context(|| format!("removing {}", record.display()))?;
    eprintln!(
        "[fc-agent] gpu: unparked {} process(es) onto {} GPU(s){}: bring_up_ms={up_ms:.1} \
         cuda_restore_ms={restore_ms:.1} hook_retake_ms={retake_ms:.1} total_ms={:.1}",
        parked.pids.len(),
        report.gpus,
        if map.is_some() { " (other GPUs)" } else { "" },
        started.elapsed().as_secs_f64() * 1000.0
    );
    Ok(report)
}

/// `fc-agent --gpu-unpark [TOKEN]`, in the source VM after the host attached its GPUs again.
///
/// A park that was killed with its exec wrote no record, so its journal says what to undo.
/// The lock is waited for: a park whose process group was just killed may still be dying.
/// With the create's `token`, finding nothing to undo is not an error: the unpark leaves
/// that create's cancel mark, so a park of it that has yet to take the lock is refused.
pub async fn unpark_source(token: Option<&str>) -> Result<()> {
    if let Some(token) = token {
        check_token(token)?;
    }
    let files = ParkFiles::guest();
    let lock_path = files.lock.clone();
    let lock = tokio::task::spawn_blocking(move || lock_exclusive(&lock_path, true))
        .await
        .context("waiting for the park lock")??;
    let result = recover_source(&Guest, &files, token).await;
    drop(lock);
    result
}

/// What recovering a source asks of the guest, so its decisions can be tested on a fake.
#[allow(async_fn_in_trait)]
trait RecoverySteps {
    /// The process's CUDA state (`running`, `locked`, `checkpointed`, ...), or `None` when
    /// the process is gone. A state that cannot be read is some other text.
    async fn cuda_state(&self, pid: u32) -> Option<String>;
    /// Whether nvidia-persistenced is running.
    fn persistenced_running(&self) -> bool;
    /// Stop nvidia-persistenced and wait for it to exit.
    async fn stop_persistenced(&self) -> Result<()>;
    /// Wait until no `hook release` started by a park is still running in the container;
    /// an error when one still runs at the hook's timeout.
    async fn wait_for_release(&self, hook: &str) -> Result<()>;
    /// Undo `done`, returning the errors.
    async fn undo(&self, done: &Done) -> Vec<String>;
    /// Unpark a finished park.
    async fn unpark(&self, parked: &Parked) -> Result<()>;
}

/// The guest itself.
struct Guest;

impl RecoverySteps for Guest {
    async fn cuda_state(&self, pid: u32) -> Option<String> {
        if !pid_alive(pid) {
            return None;
        }
        Some(
            checkpoint_state(pid)
                .await
                .unwrap_or_else(|error| format!("unreadable: {error:#}")),
        )
    }

    fn persistenced_running(&self) -> bool {
        persistenced_pid().is_some_and(pid_alive)
    }

    async fn stop_persistenced(&self) -> Result<()> {
        stop_persistenced().await
    }

    async fn wait_for_release(&self, hook: &str) -> Result<()> {
        let deadline = Instant::now() + GPU_HOOK_TIMEOUT;
        loop {
            let running = release_hook_pids(Path::new("/proc"), hook);
            if running.is_empty() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!("{hook} release (pids {running:?}) still runs after {GPU_HOOK_TIMEOUT:?}");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn undo(&self, done: &Done) -> Vec<String> {
        undo(done).await
    }

    async fn unpark(&self, parked: &Parked) -> Result<()> {
        // The source keeps its own GPUs: they hold nobody else's memory, and no host scrub ran.
        unpark(parked, &parked.addresses, gpu::HostWord::Nothing)
            .await
            .map(|_| ())
    }
}

/// The processes under `proc_root` running `hook release`: the hook executed directly, or
/// as a script under its interpreter, with or without the interpreter's own options. A park
/// runs the hook through `podman exec`, and the process in the container outlives a park
/// killed with its exec. Every process's command line is read: a script started through
/// `#!/usr/bin/env` has the interpreter's command name, not the hook's. `podman` itself,
/// whose command line also holds `hook release`, is not the release.
fn release_hook_pids(proc_root: &Path, hook: &str) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return Vec::new();
    };
    let mut pids = Vec::new();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let args: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
        let program = args.first().copied().unwrap_or_default();
        let is_podman = program.rsplit(|b| *b == b'/').next() == Some(b"podman".as_slice());
        let is_release = args
            .windows(2)
            .any(|pair| pair[0] == hook.as_bytes() && pair[1] == b"release");
        if is_release && !is_podman {
            pids.push(pid);
        }
    }
    pids.sort();
    pids
}

/// The steps of `intent` the guest shows were taken, and the errors of settling them. The
/// journal records a step before it is taken, so a park killed between the two leaves a
/// step that was never taken, and undoing it can fail (an unlock of a process that is
/// running). A step whose state cannot be read is kept: its undo then reports.
///
/// nvidia-persistenced is the exception: a running daemon may be one the park signalled
/// and that has not exited yet, so it is stopped here and started again by the undo, which
/// leaves it running either way.
async fn steps_taken<S: RecoverySteps>(steps: &S, intent: &Done) -> (Done, Vec<String>) {
    let mut errors = Vec::new();
    let persistenced_stopped = if intent.persistenced_stopped && steps.persistenced_running() {
        match steps.stop_persistenced().await {
            Ok(()) => true,
            // It exited between the look and the stop: the park's signal, landing late.
            Err(_) if !steps.persistenced_running() => true,
            Err(error) => {
                errors.push(format!("{error:#}"));
                false
            }
        }
    } else {
        intent.persistenced_stopped
    };
    let mut taken = Done {
        // A retake of a GPU that was never released does nothing, and a rescan finds what
        // is on the bus.
        released_by_hook: intent.released_by_hook.clone(),
        removed: intent.removed.clone(),
        persistenced_stopped,
        ..Done::default()
    };
    for &pid in &intent.locked {
        match steps.cuda_state(pid).await.as_deref() {
            None | Some("running") => {}
            Some(_) => taken.locked.push(pid),
        }
    }
    for &pid in &intent.checkpointed {
        match steps.cuda_state(pid).await.as_deref() {
            None | Some("running") | Some("locked") => {}
            Some(_) => taken.checkpointed.push(pid),
        }
    }
    (taken, errors)
}

async fn recover_source<S: RecoverySteps>(
    steps: &S,
    files: &ParkFiles,
    token: Option<&str>,
) -> Result<()> {
    match recovery_plan(Parked::load(&files.record)?, load_journal(&files.journal)?) {
        Recovery::Nothing => match token {
            Some(token) => {
                let mark = files.cancel_mark(token);
                std::fs::create_dir_all(&files.dir)
                    .with_context(|| format!("creating {}", files.dir.display()))?;
                std::fs::write(&mark, b"")
                    .with_context(|| format!("writing {}", mark.display()))?;
                eprintln!(
                    "[fc-agent] gpu: nothing is parked; a park of this create is refused from now on"
                );
                Ok(())
            }
            None => bail!(
                "no GPUs are parked ({} does not exist)",
                files.record.display()
            ),
        },
        Recovery::Parked(parked) => {
            // A finished park stopped nvidia-persistenced, so a daemon running now was started
            // by an unpark that was killed with its exec. It still holds its pid file, and the
            // daemon this unpark starts fails with "Failed to lock PID file": stop it first,
            // and wait for it to exit if it is already dying.
            if steps.persistenced_running() {
                if let Err(error) = steps.stop_persistenced().await {
                    if steps.persistenced_running() {
                        return Err(error.context(
                            "stopping the nvidia-persistenced of an unpark that did not finish",
                        ));
                    }
                }
            }
            steps.unpark(&parked).await?;
            remove_if_present(&files.journal)
        }
        Recovery::Interrupted(intent) => {
            if let Some(hook) = &intent.released_by_hook {
                // A retake while the release still runs could be followed by the release
                // giving the GPU up again, so nothing is undone and the journal is kept.
                steps.wait_for_release(hook).await.with_context(|| {
                    format!(
                        "undoing an unfinished park: nothing undone, and {} is kept for the \
                         next --gpu-unpark",
                        files.journal.display()
                    )
                })?;
            }
            let (taken, mut errors) = steps_taken(steps, &intent).await;
            eprintln!(
                "[fc-agent] gpu: undoing a park that did not finish: journal {intent:?}, taken {taken:?}"
            );
            errors.extend(steps.undo(&taken).await);
            if errors.is_empty() {
                remove_if_present(&files.journal)
            } else {
                bail!(
                    "undoing an unfinished park failed, and {} is kept for the next \
                     --gpu-unpark: {}",
                    files.journal.display(),
                    errors.join("; ")
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_gpus_need_no_device_map() {
        let gpus = vec!["GPU-b".to_string(), "GPU-a".to_string()];
        let same = vec!["GPU-a".to_string(), "GPU-b".to_string()];
        assert_eq!(device_map(&gpus, &same).unwrap(), None);
    }

    #[test]
    fn other_gpus_are_mapped_in_sorted_order() {
        let parked = vec!["GPU-2".to_string(), "GPU-1".to_string()];
        let now = vec!["GPU-9".to_string(), "GPU-8".to_string()];
        assert_eq!(
            device_map(&parked, &now).unwrap().as_deref(),
            Some("GPU-1=GPU-8,GPU-2=GPU-9")
        );
    }

    #[test]
    fn a_different_gpu_count_is_refused() {
        let err = device_map(&["GPU-1".to_string()], &[]).unwrap_err();
        assert!(format!("{err:#}").contains("1 GPU(s)"), "{err:#}");
    }

    #[test]
    fn holders_are_processes_with_an_nvidia_device_open() {
        let proc_root = tempfile::tempdir().unwrap();
        let mk = |pid: u32, targets: &[&str]| {
            let fd = proc_root.path().join(pid.to_string()).join("fd");
            std::fs::create_dir_all(&fd).unwrap();
            for (i, target) in targets.iter().enumerate() {
                std::os::unix::fs::symlink(target, fd.join(i.to_string())).unwrap();
            }
        };
        mk(
            10,
            &["/dev/nvidia0", "/dev/nvidiactl", "/dev/nvidia0", "/tmp/x"],
        );
        mk(11, &["/dev/null", "socket:[1]"]);
        mk(12, &["/dev/nvidia-uvm"]);
        mk(13, &["/dev/nvidiactl"]);
        std::fs::create_dir_all(proc_root.path().join("self")).unwrap();
        let holders = nvidia_device_holders(proc_root.path(), &[13]);
        assert_eq!(
            holders.into_iter().collect::<Vec<_>>(),
            vec![
                (
                    10,
                    vec!["/dev/nvidia0".to_string(), "/dev/nvidiactl".to_string()]
                ),
                (12, vec!["/dev/nvidia-uvm".to_string()]),
            ]
        );
    }

    #[test]
    fn the_parked_record_round_trips_and_is_absent_until_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gpu/parked.json");
        assert_eq!(Parked::load(&path).unwrap(), None);
        let parked = Parked {
            pids: vec![42, 43],
            uuids: vec!["GPU-1".to_string()],
            addresses: vec!["0000:00:06.0".to_string()],
            hook: Some("/usr/local/bin/gpu-hook".to_string()),
            hook_prepared: true,
        };
        parked.store(&path).unwrap();
        assert_eq!(Parked::load(&path).unwrap(), Some(parked));
    }

    /// A record written before the hook existed loads as parked without one.
    #[test]
    fn a_record_without_a_hook_loads_with_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("parked.json");
        std::fs::write(
            &path,
            r#"{"pids":[7],"uuids":["GPU-1"],"addresses":["0000:00:06.0"]}"#,
        )
        .unwrap();
        let parked = Parked::load(&path).unwrap().unwrap();
        assert_eq!(parked.hook, None);
        assert!(!parked.hook_prepared);
    }

    /// A snapshot parked by a hook without `prepared-retake` is retaken as before.
    #[test]
    fn a_record_without_hook_prepared_loads_unprepared() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("parked.json");
        std::fs::write(
            &path,
            r#"{"pids":[],"uuids":["GPU-1"],"addresses":["0000:00:06.0"],"hook":"/h"}"#,
        )
        .unwrap();
        let parked = Parked::load(&path).unwrap().unwrap();
        assert_eq!(parked.hook.as_deref(), Some("/h"));
        assert!(!parked.hook_prepared);
    }

    #[test]
    fn the_hook_labels_name_the_hook_and_whether_it_is_prepared() {
        assert_eq!(parse_hook_labels("\n"), None);
        assert_eq!(parse_hook_labels("<no value>\n<no value>\n"), None);
        assert_eq!(parse_hook_labels("<no value>\n1\n"), None);
        let hook = |prepared| ContainerHook {
            path: "/usr/local/bin/gpu-hook".to_string(),
            prepared,
        };
        assert_eq!(
            parse_hook_labels("/usr/local/bin/gpu-hook\n<no value>\n"),
            Some(hook(false))
        );
        assert_eq!(
            parse_hook_labels("/usr/local/bin/gpu-hook\n"),
            Some(hook(false))
        );
        assert_eq!(
            parse_hook_labels("/usr/local/bin/gpu-hook\n1\n"),
            Some(hook(true))
        );
    }

    fn prepared(script: &str) -> PreparedRetake {
        let mut command = tokio::process::Command::new("sh");
        command.arg("-c").arg(script);
        PreparedRetake::spawn("a test hook".to_string(), command).unwrap()
    }

    /// The hook runs before `go` and takes the GPU up only after it.
    #[tokio::test]
    async fn a_prepared_retake_waits_for_go() {
        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("retaken");
        let hook = prepared(&format!(
            "echo prepared; IFS= read -r line; [ \"$line\" = go ] || exit 1; touch {}; echo retaken_ms=5",
            mark.display()
        ));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!mark.exists(), "the hook retook before it was told to go");
        let out = hook.go().await.unwrap();
        assert!(mark.exists());
        assert!(
            out.contains("prepared") && out.contains("retaken_ms=5"),
            "{out}"
        );
    }

    /// A hook whose checks failed before `go` fails the unpark with what it printed.
    #[tokio::test]
    async fn a_prepared_retake_that_failed_its_checks_says_why() {
        let hook = prepared("echo 'the emulator exited'; exit 1");
        tokio::time::sleep(Duration::from_millis(200)).await;
        let error = format!("{:#}", hook.go().await.unwrap_err());
        assert!(error.contains("the emulator exited"), "{error}");
    }

    /// A prepared retake dropped without `go` (the bring-up failed) is killed, and its
    /// input ends: the hook takes nothing up.
    #[tokio::test]
    async fn a_prepared_retake_dropped_without_go_takes_nothing_up() {
        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("retaken");
        let hook = prepared(&format!(
            "IFS= read -r line && [ \"$line\" = go ] && touch {}",
            mark.display()
        ));
        drop(hook);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!mark.exists());
    }

    /// The park's journal is how an unpark finds a park killed with its exec: a record
    /// wins, a journal alone is undone, neither is an error.
    #[test]
    fn a_journal_without_a_record_is_an_interrupted_park() {
        let parked = Parked {
            pids: vec![1],
            uuids: vec!["GPU-a".into()],
            addresses: vec!["0000:00:05.0".into()],
            hook: None,
            hook_prepared: false,
        };
        let done = Done {
            locked: vec![7],
            ..Done::default()
        };
        assert_eq!(
            recovery_plan(Some(parked.clone()), Some(done.clone())),
            Recovery::Parked(parked.clone())
        );
        assert_eq!(
            recovery_plan(Some(parked.clone()), None),
            Recovery::Parked(parked)
        );
        assert_eq!(
            recovery_plan(None, Some(done.clone())),
            Recovery::Interrupted(done)
        );
        assert_eq!(recovery_plan(None, None), Recovery::Nothing);
    }

    /// A noted step is on disk before `note` returns, so a SIGKILL right after it leaves it
    /// in the journal.
    #[test]
    fn a_noted_step_is_in_the_journal_before_it_is_taken() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("parking.json");
        let mut journal = Journal::begin(&path).unwrap();
        assert_eq!(load_journal(&path).unwrap(), Some(Done::default()));
        journal.note(|j| j.locked.push(41)).unwrap();
        journal.note(|j| j.persistenced_stopped = true).unwrap();
        let on_disk = load_journal(&path).unwrap().unwrap();
        assert_eq!(on_disk.locked, vec![41]);
        assert!(on_disk.persistenced_stopped);
        journal.remove().unwrap();
        assert_eq!(load_journal(&path).unwrap(), None);
        journal.remove().unwrap();
    }

    /// The guest as a recovery sees it: CUDA states by pid, whether nvidia-persistenced
    /// runs, the errors each undo returns in turn, and every call made.
    #[derive(Default)]
    struct FakeGuest {
        states: BTreeMap<u32, &'static str>,
        persistenced_running: std::sync::atomic::AtomicBool,
        /// The daemon exits on its own as the stop starts, which then fails.
        persistenced_exits_before_the_stop: bool,
        /// The release a killed park started never exits.
        release_never_ends: bool,
        undo_errors: std::sync::Mutex<Vec<Vec<String>>>,
        calls: std::sync::Mutex<Vec<String>>,
        undone: std::sync::Mutex<Vec<Done>>,
    }

    impl RecoverySteps for FakeGuest {
        async fn cuda_state(&self, pid: u32) -> Option<String> {
            self.states.get(&pid).map(|s| s.to_string())
        }
        fn persistenced_running(&self) -> bool {
            self.persistenced_running
                .load(std::sync::atomic::Ordering::SeqCst)
        }
        async fn stop_persistenced(&self) -> Result<()> {
            self.calls
                .lock()
                .unwrap()
                .push("stop persistenced".to_string());
            self.persistenced_running
                .store(false, std::sync::atomic::Ordering::SeqCst);
            if self.persistenced_exits_before_the_stop {
                bail!("nvidia-persistenced is not running");
            }
            Ok(())
        }
        async fn wait_for_release(&self, hook: &str) -> Result<()> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("wait for {hook} release"));
            if self.release_never_ends {
                bail!("{hook} release still runs");
            }
            Ok(())
        }
        async fn undo(&self, done: &Done) -> Vec<String> {
            self.calls.lock().unwrap().push("undo".to_string());
            self.undone.lock().unwrap().push(done.clone());
            let mut errors = self.undo_errors.lock().unwrap();
            if errors.is_empty() {
                Vec::new()
            } else {
                errors.remove(0)
            }
        }
        async fn unpark(&self, _parked: &Parked) -> Result<()> {
            self.calls.lock().unwrap().push("unpark".to_string());
            // The bring-up starts nvidia-persistenced, which refuses while another holds
            // its pid file.
            if self.persistenced_running() {
                bail!("nvidia-persistenced failed: Failed to lock PID file");
            }
            Ok(())
        }
    }

    /// A create killed during its unpark leaves the record and the nvidia-persistenced that
    /// unpark started. The guard's unpark stops that daemon before its own bring-up starts
    /// one, so the source gets its processes back (measured on a g4dn.metal: the guard's
    /// unpark failed with "Failed to lock PID file" and left the renderer checkpointed).
    /// RED WITHOUT THE STOP: the unpark fails and the record stays.
    #[tokio::test]
    async fn an_unpark_after_a_killed_unpark_stops_the_daemon_it_left() {
        let dir = tempfile::tempdir().unwrap();
        let files = ParkFiles::in_dir(dir.path());
        Parked {
            pids: vec![7],
            uuids: vec!["GPU-a".to_string()],
            addresses: vec!["0000:00:07.0".to_string()],
            hook: None,
            hook_prepared: false,
        }
        .store(&files.record)
        .unwrap();
        let guest = FakeGuest {
            persistenced_running: true.into(),
            ..FakeGuest::default()
        };
        recover_source(&guest, &files, None).await.unwrap();
        assert_eq!(
            *guest.calls.lock().unwrap(),
            ["stop persistenced", "unpark"]
        );
        // The daemon is already exiting, so the stop finds it gone: the unpark still runs.
        let guest = FakeGuest {
            persistenced_running: true.into(),
            persistenced_exits_before_the_stop: true,
            ..FakeGuest::default()
        };
        recover_source(&guest, &files, None).await.unwrap();
        assert_eq!(
            *guest.calls.lock().unwrap(),
            ["stop persistenced", "unpark"]
        );
    }

    /// An unpark of a park killed before its record undoes the journal and removes it; with
    /// neither a record nor a journal and no token it still refuses.
    #[tokio::test]
    async fn an_unpark_after_a_killed_park_undoes_the_journal_and_clears_it() {
        let dir = tempfile::tempdir().unwrap();
        let files = ParkFiles::in_dir(dir.path());
        let guest = FakeGuest::default();
        let error = recover_source(&guest, &files, None).await.unwrap_err();
        assert!(
            format!("{error:#}").contains("no GPUs are parked"),
            "{error:#}"
        );
        // A park killed at its very start: nothing was taken, the journal is empty.
        Journal::begin(&files.journal).unwrap();
        recover_source(&guest, &files, None).await.unwrap();
        assert!(!files.journal.exists());
    }

    /// The journal names each step before it is taken, so the undo of a killed park undoes
    /// only what the guest shows was taken: a process still running was never locked, and
    /// one only locked was never checkpointed.
    /// RED WITHOUT THE STATE CHECKS: the undo is given the journal as it stands.
    #[tokio::test]
    async fn the_undo_of_a_journal_skips_steps_the_guest_shows_were_not_taken() {
        let dir = tempfile::tempdir().unwrap();
        let files = ParkFiles::in_dir(dir.path());
        let mut journal = Journal::begin(&files.journal).unwrap();
        journal
            .note(|j| {
                j.locked = vec![7, 8, 9, 10];
                j.checkpointed = vec![7, 8, 9];
                j.persistenced_stopped = true;
                j.removed = vec!["0000:00:05.0".to_string()];
            })
            .unwrap();
        let guest = FakeGuest {
            // 7 checkpointed, 8 locked, 9 running, 10 gone.
            states: BTreeMap::from([(7, "checkpointed"), (8, "locked"), (9, "running")]),
            ..FakeGuest::default()
        };
        recover_source(&guest, &files, None).await.unwrap();
        assert_eq!(
            *guest.undone.lock().unwrap(),
            [Done {
                released_by_hook: None,
                locked: vec![7, 8],
                checkpointed: vec![7],
                persistenced_stopped: true,
                removed: vec!["0000:00:05.0".to_string()],
            }]
        );
    }

    /// A park killed after it signalled nvidia-persistenced and before the daemon exited
    /// leaves it running for a moment and then gone. The undo stops it and starts it again,
    /// so it runs afterwards whether or not the park reached its signal.
    /// RED WITHOUT IT: the running daemon was taken as never stopped, the undo started
    /// nothing, and the daemon then exited for good.
    #[tokio::test]
    async fn a_daemon_the_killed_park_was_stopping_is_started_again() {
        let dir = tempfile::tempdir().unwrap();
        let files = ParkFiles::in_dir(dir.path());
        let mut journal = Journal::begin(&files.journal).unwrap();
        journal.note(|j| j.persistenced_stopped = true).unwrap();
        let guest = FakeGuest {
            persistenced_running: true.into(),
            ..FakeGuest::default()
        };
        recover_source(&guest, &files, None).await.unwrap();
        assert_eq!(*guest.calls.lock().unwrap(), ["stop persistenced", "undo"]);
        assert!(guest.undone.lock().unwrap()[0].persistenced_stopped);
        // It exits between the look and the stop, so the stop fails: still started again.
        // RED WITHOUT IT: the failed stop was an error and the undo started nothing.
        let mut journal = Journal::begin(&files.journal).unwrap();
        journal.note(|j| j.persistenced_stopped = true).unwrap();
        let guest = FakeGuest {
            persistenced_running: true.into(),
            persistenced_exits_before_the_stop: true,
            ..FakeGuest::default()
        };
        recover_source(&guest, &files, None).await.unwrap();
        assert!(guest.undone.lock().unwrap()[0].persistenced_stopped);
    }

    /// An undo of a journal that fails keeps the journal, so the next unpark tries again and
    /// a park is still refused meanwhile; the try that succeeds removes it.
    /// RED WITHOUT IT: the journal is removed before the errors are looked at.
    #[tokio::test]
    async fn a_journal_whose_undo_fails_is_kept_for_the_next_unpark() {
        let dir = tempfile::tempdir().unwrap();
        let files = ParkFiles::in_dir(dir.path());
        let mut journal = Journal::begin(&files.journal).unwrap();
        journal.note(|j| j.checkpointed.push(7)).unwrap();
        let guest = FakeGuest {
            states: BTreeMap::from([(7, "checkpointed")]),
            undo_errors: std::sync::Mutex::new(vec![vec!["restoring 7 failed".to_string()]]),
            ..FakeGuest::default()
        };
        let error = recover_source(&guest, &files, None).await.unwrap_err();
        assert!(format!("{error:#}").contains("is kept"), "{error:#}");
        assert!(files.journal.exists());
        assert!(begin_park(&files, None).is_err());
        recover_source(&guest, &files, None).await.unwrap();
        assert!(!files.journal.exists());
        assert_eq!(guest.undone.lock().unwrap().len(), 2);
    }

    /// The guard's unpark can run after its create told it the park was coming and before
    /// that park took the lock. With the create's token it leaves a cancel mark, and the park
    /// of that create is refused before its first step; another create's park is not.
    /// RED WITHOUT THE TOKEN: the unpark finds nothing and fails, and the park goes ahead.
    #[tokio::test]
    async fn an_unpark_that_runs_before_its_creates_park_refuses_that_park() {
        let dir = tempfile::tempdir().unwrap();
        let files = ParkFiles::in_dir(dir.path());
        let guest = FakeGuest::default();
        recover_source(&guest, &files, Some("create-a"))
            .await
            .unwrap();
        let error = begin_park(&files, Some("create-a")).err().unwrap();
        assert!(
            format!("{error:#}").contains("unpark ran before its park"),
            "{error:#}"
        );
        assert!(!files.journal.exists(), "a refused park began a journal");
        let (_lock, journal) = begin_park(&files, Some("create-b")).unwrap();
        journal.remove().unwrap();
        assert!(check_token("../x").is_err());
        assert!(check_token("").is_err());
    }

    /// A park killed while its container hook releases the GPU leaves the hook running in
    /// the container (`podman exec` does not end it), so the undo waits for that release to
    /// finish before its retake. RED WITHOUT THE WAIT: the undo runs first.
    #[tokio::test]
    async fn the_undo_of_a_park_killed_in_its_release_waits_for_the_release() {
        let dir = tempfile::tempdir().unwrap();
        let files = ParkFiles::in_dir(dir.path());
        let mut journal = Journal::begin(&files.journal).unwrap();
        journal
            .note(|j| j.released_by_hook = Some("/gpu-hook".to_string()))
            .unwrap();
        let guest = FakeGuest::default();
        recover_source(&guest, &files, None).await.unwrap();
        assert_eq!(
            *guest.calls.lock().unwrap(),
            ["wait for /gpu-hook release", "undo"]
        );
    }

    /// A release that still runs at the hook's timeout fails the unpark with nothing undone
    /// and the journal kept, so a later unpark tries again.
    /// RED WITHOUT IT: the undo ran with the release still running and removed the journal.
    #[tokio::test]
    async fn a_release_that_does_not_end_keeps_the_journal_and_undoes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let files = ParkFiles::in_dir(dir.path());
        let mut journal = Journal::begin(&files.journal).unwrap();
        journal
            .note(|j| j.released_by_hook = Some("/gpu-hook".to_string()))
            .unwrap();
        let guest = FakeGuest {
            release_never_ends: true,
            ..FakeGuest::default()
        };
        let error = recover_source(&guest, &files, None).await.unwrap_err();
        assert!(format!("{error:#}").contains("is kept"), "{error:#}");
        assert_eq!(*guest.calls.lock().unwrap(), ["wait for /gpu-hook release"]);
        assert!(files.journal.exists());
    }

    /// The release is found run directly and as a script under its interpreter, whatever
    /// its command name, and not in `podman exec`'s own command line or under another action.
    #[test]
    fn a_running_release_is_found_by_its_command_line() {
        let proc_root = tempfile::tempdir().unwrap();
        let process = |pid: u32, comm: &str, argv: &[&str]| {
            let dir = proc_root.path().join(pid.to_string());
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("comm"), format!("{comm}\n")).unwrap();
            let mut cmdline = argv.join("\0");
            cmdline.push('\0');
            std::fs::write(dir.join("cmdline"), cmdline).unwrap();
        };
        let hook = "/opt/emulator/fcvm-gpu-hook-long-name";
        process(10, "fcvm-gpu-hook-l", &[hook, "release"]);
        process(11, "fcvm-gpu-hook-l", &["/bin/sh", hook, "release"]);
        process(
            12,
            "podman",
            &["podman", "exec", "fcvm-container", hook, "release"],
        );
        process(13, "fcvm-gpu-hook-l", &[hook, "retake"]);
        process(14, "python3", &["python3", "-u", hook, "release"]);
        process(
            15,
            "podman",
            &["/usr/bin/podman", "exec", "c", hook, "release"],
        );
        // RED WITH A COMMAND NAME FILTER: 14, a hook run through `#!/usr/bin/env python3`
        // with an interpreter option, was not found.
        assert_eq!(release_hook_pids(proc_root.path(), hook), [10, 11, 14]);
    }

    /// The park holds the lock for its whole run and an unpark waits for it, so a park whose
    /// process group is still dying has finished writing its journal when the unpark reads it.
    #[test]
    fn an_unpark_waits_for_the_park_lock_and_a_second_park_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("park.lock");
        let held = lock_exclusive(&path, false).unwrap();
        assert!(lock_exclusive(&path, false).is_err());
        let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let waiter_path = path.clone();
        let waiter = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let _lock = lock_exclusive(&waiter_path, true).unwrap();
            acquired_tx.send(()).unwrap();
        });
        started_rx.recv().unwrap();
        assert!(matches!(
            acquired_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        drop(held);
        acquired_rx.recv().unwrap();
        waiter.join().unwrap();
    }

    /// Each step of a park is in the journal before it is taken, and a park takes the lock and
    /// refuses a leftover journal before it begins one.
    #[test]
    fn the_park_journals_each_step_before_taking_it() {
        let source = include_str!("gpu_park.rs");
        let code = source.split("#[cfg(test)]").next().unwrap();
        let park = &code[code.find("async fn park_steps(").unwrap()..];
        let at =
            |body: &str, needle: &str| body.find(needle).unwrap_or_else(|| panic!("no {needle}"));
        for (note, step) in [
            (
                "journal.note(|j| j.released_by_hook",
                "run_gpu_hook(hook, \"release\")",
            ),
            (
                "journal.note(|j| j.locked.push(pid))",
                "run_cuda_checkpoint(&args)",
            ),
            (
                "journal.note(|j| j.checkpointed.push(pid))",
                "run_cuda_checkpoint(&action(\"checkpoint\"",
            ),
            (
                "journal.note(|j| j.persistenced_stopped = true)",
                "stop_persistenced().await",
            ),
            (
                "journal.note(|j| j.removed.push(",
                "remove_function(sysfs, address)",
            ),
        ] {
            assert!(
                at(park, note) < at(park, step),
                "{note} must come before {step}"
            );
        }
        let entry = &code[code.find("fn begin_park(").unwrap()..];
        let entry = &entry[..entry.find("pub async fn park(").unwrap()];
        assert!(at(entry, "lock_exclusive(&files.lock, false)") < at(entry, "cancel_mark(token)"));
        assert!(at(entry, "cancel_mark(token)") < at(entry, "Journal::begin("));
        assert!(at(entry, "load_journal(") < at(entry, "Journal::begin("));
        let park = &code[code.find("pub async fn park(").unwrap()..];
        assert!(park.find("begin_park(").unwrap() < park.find("park_steps(").unwrap());
    }

    /// The hook releases the GPU before any holder is read or checkpointed (a process
    /// it releases must not be taken for a CUDA process), and retakes it only once the
    /// CUDA processes are restored and unlocked, before the record goes.
    #[test]
    fn the_hook_releases_before_the_holders_are_read_and_retakes_after_the_unlock() {
        let source = include_str!("gpu_park.rs");
        let code = source.split("#[cfg(test)]").next().unwrap();
        let park = &code[code.find("async fn park_steps(").unwrap()..];
        let at =
            |body: &str, needle: &str| body.find(needle).unwrap_or_else(|| panic!("no {needle}"));
        assert!(
            at(park, "run_gpu_hook(hook, \"release\")")
                < at(park, "nvidia_device_holders(Path::new(\"/proc\"), &except)")
        );
        // The retake is registered for the undo before the release runs, so a release
        // that failed after the hook let go of the GPU is still retaken.
        assert!(
            at(park, "done.released_by_hook = Some(") < at(park, "run_gpu_hook(hook, \"release\")")
        );
        let unpark = &code[code.find("pub async fn unpark(").unwrap()..];
        let unlock = at(unpark, "action(\"unlock\", pid)");
        let retake = at(unpark, "run_gpu_hook(hook, \"retake\")");
        let go = at(unpark, "Some(prepared) => prepared.go().await");
        let record = at(unpark, "remove_file(&record)");
        assert!(unlock < retake && retake < record);
        assert!(unlock < go && go < record);
    }

    /// A prepared hook goes beside the bring-up only when no CUDA process must be restored
    /// onto the GPUs first, and only once the bring-up says they are usable.
    #[test]
    fn a_prepared_hook_goes_beside_the_bring_up_only_without_cuda_processes() {
        let source = include_str!("gpu_park.rs");
        let code = source.split("#[cfg(test)]").next().unwrap();
        let body = &code[code.find("pub async fn unpark(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(body.contains("(Some(hook), true) => match PreparedRetake::start(hook)"));
        assert!(body.contains("let early = prepared.is_some() && parked.pids.is_empty();"));
        let wait = body.find("usable_rx").unwrap();
        let go = body.find("prepared.go().await?").unwrap();
        assert!(wait < go, "the early hook goes before the GPUs are usable");
        assert!(body.contains("tokio::join!(bring_up(Some(usable_tx)), retake)"));
    }

    /// The park order is fixed: every process is locked before any is
    /// checkpointed, nothing holds a GPU before persistenced stops and before
    /// the functions are removed, and the record is written last.
    #[test]
    fn park_locks_checkpoints_stops_the_daemon_then_removes_the_gpus() {
        let source = include_str!("gpu_park.rs");
        let code = source.split("#[cfg(test)]").next().unwrap();
        let body = &code[code.find("async fn park_steps(").unwrap()..];
        let at = |needle: &str| body.find(needle).unwrap_or_else(|| panic!("no {needle}"));
        let lock = at("action(\"lock\", pid)");
        let checkpoint = at("action(\"checkpoint\", pid)");
        let stop = at("stop_persistenced().await");
        let remove = at("remove_function(sysfs, address)");
        let store = at("parked.store(");
        assert!(lock < checkpoint && checkpoint < stop && stop < remove && remove < store);
    }

    /// Unpark restores every process before unlocking any, and only after the
    /// GPUs are up.
    #[test]
    fn unpark_brings_the_gpus_up_restores_then_unlocks() {
        let source = include_str!("gpu_park.rs");
        let code = source.split("#[cfg(test)]").next().unwrap();
        let body = &code[code.find("pub async fn unpark(").unwrap()..];
        let at = |needle: &str| body.find(needle).unwrap_or_else(|| panic!("no {needle}"));
        let up = at("gpu::bring_up(announced, false, host_word, usable)");
        let restore = at("action(\"restore\", pid)");
        let unlock = at("action(\"unlock\", pid)");
        let record = at("remove_file(&record)");
        assert!(up < restore && restore < unlock && unlock < record);
    }

    #[test]
    fn smi_uuids_are_read_in_order() {
        let listed = "GPU 0: Tesla T4 (UUID: GPU-aaa)\nGPU 1: Tesla T4 (UUID: GPU-bbb)\n";
        assert_eq!(
            gpu::parse_smi_uuids(listed),
            vec!["GPU-aaa".to_string(), "GPU-bbb".to_string()]
        );
    }
}
