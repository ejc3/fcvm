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

/// An exclusive `flock` on `path`, ended when the returned file is dropped or its holder
/// dies. Without `wait`, a lock held elsewhere is an error.
fn lock_exclusive(path: &Path, wait: bool) -> Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    let flags = libc::LOCK_EX | if wait { 0 } else { libc::LOCK_NB };
    // SAFETY: flock on a descriptor this function owns; the lock ends with the descriptor.
    if unsafe { libc::flock(file.as_raw_fd(), flags) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("locking {}", path.display()));
    }
    Ok(file)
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

/// `fc-agent --gpu-park`. On failure every step already taken is undone, and the
/// error says what was undone and what could not be.
pub async fn park() -> Result<Parked> {
    let _lock = lock_exclusive(Path::new(PARK_LOCK), false)
        .context("another park or unpark of the GPUs is running")?;
    if let Some(parked) = Parked::load(Path::new(PARKED_RECORD))? {
        bail!(
            "the GPUs are already parked ({} process(es), GPUs {}); unpark them first",
            parked.pids.len(),
            parked.uuids.join(", ")
        );
    }
    if load_journal(Path::new(PARKING_JOURNAL))?.is_some() {
        bail!(
            "an earlier park left {PARKING_JOURNAL}; run --gpu-unpark to undo it before parking again"
        );
    }
    let mut journal = Journal::begin(Path::new(PARKING_JOURNAL))?;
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
    host_scrubbed: bool,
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
        let up = gpu::bring_up(announced, false, host_scrubbed, usable).await;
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

/// `fc-agent --gpu-unpark`, in the source VM after the host attached its GPUs again.
///
/// A park that was killed with its exec wrote no record, so its journal says what to undo.
/// The lock is waited for: a park whose process group was just killed may still be dying.
pub async fn unpark_source() -> Result<()> {
    let lock = tokio::task::spawn_blocking(|| lock_exclusive(Path::new(PARK_LOCK), true))
        .await
        .context("waiting for the park lock")??;
    let result = recover_source(Path::new(PARKED_RECORD), Path::new(PARKING_JOURNAL)).await;
    drop(lock);
    result
}

async fn recover_source(record: &Path, journal: &Path) -> Result<()> {
    match recovery_plan(Parked::load(record)?, load_journal(journal)?) {
        Recovery::Nothing => bail!("no GPUs are parked ({PARKED_RECORD} does not exist)"),
        Recovery::Parked(parked) => {
            // The source keeps its own GPUs: they hold nobody else's memory, and no host scrub ran.
            unpark(&parked, &parked.addresses, false).await?;
            remove_if_present(journal)
        }
        Recovery::Interrupted(done) => {
            eprintln!("[fc-agent] gpu: undoing a park that did not finish: {done:?}");
            let errors = undo(&done).await;
            remove_if_present(journal)?;
            if errors.is_empty() {
                Ok(())
            } else {
                bail!("undoing an unfinished park failed: {}", errors.join("; "))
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

    /// An unpark of a park killed before its record undoes the journal and removes it; with
    /// neither a record nor a journal it still refuses.
    #[tokio::test]
    async fn an_unpark_after_a_killed_park_undoes_the_journal_and_clears_it() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("parked.json");
        let journal = dir.path().join("parking.json");
        let error = recover_source(&record, &journal).await.unwrap_err();
        assert!(
            format!("{error:#}").contains("no GPUs are parked"),
            "{error:#}"
        );
        // A park killed at its very start: nothing was taken, the journal is empty.
        Journal::begin(&journal).unwrap();
        recover_source(&record, &journal).await.unwrap();
        assert!(!journal.exists());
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
        let entry = &code[code.find("pub async fn park()").unwrap()..];
        let entry = &entry[..entry.find("async fn park_steps(").unwrap()];
        assert!(
            at(entry, "lock_exclusive(Path::new(PARK_LOCK), false)") < at(entry, "Journal::begin(")
        );
        assert!(at(entry, "load_journal(") < at(entry, "Journal::begin("));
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
        let up = at("gpu::bring_up(announced, false, host_scrubbed, usable)");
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
