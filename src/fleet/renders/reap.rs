//! What ends pages mode's processes when the module does, however the module ends.
//!
//! The module starts one reaper before anything else and holds the write end of a pipe to
//! it. The reaper reads the pipe. End of file means the module is gone (stopped, failed or
//! SIGKILLed: the kernel closes the pipe in each case), and the reaper then removes
//! everything the module made:
//!
//! | made by the module | removed by |
//! |---|---|
//! | every process (replays, the namespace pool and its holders, the memory server, clones, engines, workers) | `cgroup.kill` on the module's cgroups, then a wait until they are empty |
//! | the cgroups | rmdir, children first |
//! | a killed clone's runtime directory | fcvm's owner records (`reclaim::reclaim_abandoned`) |
//! | a killed clone's and a killed memory server's state file | fcvm's stale-state sweep; one that could not run is reported (`state_unswept`) |
//! | a killed memory server's socket | by name: the snapshot's sockets whose process is gone or a zombie; the ones it could not remove are counted (`sockets_left`) |
//! | the run directory (certificates, logs, injected files) | `remove_dir_all`, when the path was claimed (`RunLock::claim`) |
//!
//! Listening ports, network namespaces and 2 MiB page reservations go with the processes.
//! No child is trusted to end itself: an engine is a `node` that starts `workerd` and arms
//! nothing, and a process that enters a user namespace loses its parent-death signal.
//!
//! The reaper is in its own session and ignores SIGTERM, SIGINT and SIGHUP, so a signal
//! sent to the module's process group or a unit being stopped lets it finish. It runs in
//! the module's own cgroup, never in one it kills. The same sweep runs when a module
//! starts, for what a host that lost power left.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::cli::FleetRendersReapArgs;
use crate::fleet::cpuset;

/// What a sweep found and what it could not remove.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Reaped {
    /// Cgroups that held a process when the sweep began.
    pub cgroups_populated: usize,
    /// Cgroups still there after it (a process outlived `cgroup.kill` for the deadline).
    pub cgroups_left: Vec<String>,
    /// Abandoned fcvm owners undone, and their resources.
    pub owners: usize,
    pub resources: usize,
    /// Owner resources that could not be undone yet.
    pub resources_left: usize,
    /// Memory server sockets of the snapshot removed because their process was gone (one the
    /// server's own exit removed first counts too).
    pub sockets: usize,
    /// Sockets of gone memory servers of the snapshot that the sweep could not remove, and
    /// what it could not look at: a socket whose owner's /proc entry could not be read, a
    /// data directory or entry it could not list (each logged with its error).
    #[serde(default)]
    pub sockets_left: usize,
    /// The stale-state sweep did not run (its lock could not be opened, or another sweep
    /// held it for 30 s), so state files of killed clones may be left.
    #[serde(default)]
    pub state_unswept: bool,
    /// Whether the run directory is still there.
    pub run_dir_left: bool,
}

impl Reaped {
    /// Nothing of the module is left.
    pub fn clean(&self) -> bool {
        self.cgroups_left.is_empty()
            && self.resources_left == 0
            && self.sockets_left == 0
            && !self.state_unswept
            && !self.run_dir_left
    }
}

/// What a reaper removes.
#[derive(Debug, Clone)]
pub struct Target {
    pub cgroups: Vec<PathBuf>,
    pub run_dir: PathBuf,
    pub snapshot_tag: String,
    /// How long a cgroup may take to empty after `cgroup.kill`.
    pub deadline: Duration,
}

/// `uffd-<tag>-<pid>-<start>.sock`: the process a memory server's socket names.
fn socket_owner(name: &str, tag: &str) -> Option<(u32, u64)> {
    let rest = name
        .strip_prefix("uffd-")?
        .strip_prefix(tag)?
        .strip_prefix('-')?
        .strip_suffix(".sock")?;
    let (pid, start) = rest.split_once('-')?;
    Some((pid.parse().ok()?, start.parse().ok()?))
}

/// What a socket sweep removed and what it left.
#[derive(Debug, Default, PartialEq)]
struct Sockets {
    removed: usize,
    left: usize,
}

/// Sweep the stale VM states of this boot's runtime directory, given the result of
/// binding it (read only). Returns whether the sweep ran: a store with no runtime
/// directory in this boot has no state to sweep, and a binding that cannot be read (its
/// directory hidden, or another base named) is a sweep that did not run.
async fn sweep_state(bound: anyhow::Result<bool>) -> bool {
    match bound {
        Ok(false) => true,
        Ok(true) => {
            crate::state::StateManager::new(crate::paths::state_dir())
                .sweep_stale()
                .await
        }
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "stale-state sweep: cannot read the store's runtime directory");
            false
        }
    }
}

/// Whether the memory server a socket names is running: the process at `pid` has the
/// recorded start time and has not exited. A zombie (exited, not yet waited for) is gone.
/// A /proc read that fails for another reason (out of descriptors, no permission) is an
/// error: the process may be running, and the socket is neither removed nor taken for a
/// live server's.
fn memory_server_alive(pid: u32, start: u64) -> std::io::Result<bool> {
    crate::state::manager::process_liveness(pid, Some(start))
}

/// Whether a socket's removal left it gone: a socket the server's own exit removed first is
/// gone too. Any other failure is logged and counts as left.
fn unlinked(result: std::io::Result<()>, path: &Path) -> bool {
    match result {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "cannot remove a memory server socket");
            false
        }
    }
}

/// Remove the snapshot's memory server sockets in `dir` whose process is gone; count the
/// ones of gone processes that could not be removed, the ones whose process could not be
/// looked up, and the directory entries that could not be read. A live server's socket is
/// not counted: it can be another serve of the same snapshot, and one of the module's that
/// outlived `cgroup.kill` holds its cgroup, which the sweep counts.
fn remove_dead_sockets(
    dir: &Path,
    tag: &str,
    alive: &dyn Fn(u32, u64) -> std::io::Result<bool>,
) -> Sockets {
    let mut out = Sockets::default();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return out,
        Err(error) => {
            tracing::warn!(dir = %dir.display(), %error, "cannot list the data directory for memory server sockets");
            out.left += 1;
            return out;
        }
    };
    for e in entries {
        let e = match e {
            Ok(e) => e,
            Err(error) => {
                tracing::warn!(dir = %dir.display(), %error, "cannot read an entry of the data directory");
                out.left += 1;
                continue;
            }
        };
        let name = e.file_name();
        let Some((pid, start)) = socket_owner(&name.to_string_lossy(), tag) else {
            continue;
        };
        match alive(pid, start) {
            Ok(true) => continue,
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(pid, %error, "cannot tell whether a memory server is running; its socket is left");
                out.left += 1;
                continue;
            }
        }
        let path = e.path();
        if unlinked(std::fs::remove_file(&path), &path) {
            out.removed += 1;
        } else {
            out.left += 1;
        }
    }
    out
}

/// The scope the module's fcvm processes name in `FCVM_RECLAIM_SCOPE`: the path of the run
/// directory's lock, which is the same for every spelling of the run directory and for
/// every run of it. It is written into each owner record, so a run that lost its host
/// leaves records the next run's start sweep still finds.
pub fn scope_of(run_dir: &Path) -> String {
    lock_path(run_dir)
        .unwrap_or_else(|_| run_dir.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// The resources of this run directory's scope that a sweep could not undo. An owner
/// another fcvm user of the account left is not the module's and is not counted.
fn scoped_left(reclaimed: &crate::reclaim::Reclaimed, run_dir: &Path) -> usize {
    reclaimed
        .scoped
        .get(&scope_of(run_dir))
        .copied()
        .unwrap_or(0)
        + reclaimed.orphans_left
}

/// Remove everything a module with this target made. Idempotent.
pub async fn sweep(target: &Target) -> Reaped {
    let mut out = Reaped::default();
    let cgroups = target.cgroups.clone();
    let deadline = target.deadline;
    let (populated, left) = tokio::task::spawn_blocking(move || {
        let populated = cgroups.iter().filter(|c| cpuset::populated(c)).count();
        // Kill all of them before waiting for any: a clone's guard dies with its worker,
        // and nothing should start in one cgroup while another is being emptied.
        for c in &cgroups {
            let _ = std::fs::write(c.join("cgroup.kill"), "1");
        }
        let left: Vec<String> = cgroups
            .iter()
            .filter(|c| !cpuset::destroy(c, deadline))
            .map(|c| c.display().to_string())
            .collect();
        (populated, left)
    })
    .await
    .unwrap_or_default();
    out.cgroups_populated = populated;
    out.cgroups_left = left;

    let reclaimed = crate::reclaim::reclaim_abandoned().await;
    out.owners = reclaimed.owners;
    out.resources = reclaimed.resources;
    out.resources_left = scoped_left(&reclaimed, &target.run_dir);
    let bound = crate::paths::bind_runtime_dir(crate::runtime_dir::Access::Read);
    out.state_unswept = !sweep_state(bound).await;
    let sockets = remove_dead_sockets(
        &crate::paths::data_dir(),
        &target.snapshot_tag,
        &memory_server_alive,
    );
    out.sockets = sockets.removed;
    out.sockets_left = sockets.left;

    out.run_dir_left = remove_run_dir(&target.run_dir);
    out
}

/// `<run dir>.lock`, beside the run directory: the lock one module holds, and the record
/// that the path is a pages-mode run directory.
///
/// The directory holding the run directory is resolved, so two spellings of one path take
/// the one lock. The run directory itself is never followed: a `--run-dir` that is a link
/// is refused by [`RunLock::take`] (a lock named for the link and one named for its target
/// would be two locks for one directory).
fn lock_path(run_dir: &Path) -> anyhow::Result<PathBuf> {
    let name = run_dir
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("--run-dir {} has no name", run_dir.display()))?;
    let parent = match run_dir.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let parent = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    let mut name = name.to_os_string();
    name.push(".lock");
    Ok(parent.join(name))
}

/// Whether `file` is the file now at `path` (it was not unlinked since it was opened).
fn holds_path(file: &std::fs::File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (file.metadata(), std::fs::metadata(path)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

/// What the lock file holds once the path is the module's.
const CLAIMED: &str = "pages-mode run directory\n";

/// Whether `run_dir` is claimed as a pages-mode run directory ([`RunLock::claim`]). The
/// record is beside the directory, never in it: nothing a removal does to the directory,
/// cut short or refused part-way, changes whose it is, and a sweep removes only a claimed
/// one. Without the record a directory that holds files cannot be told from someone
/// else's, so a lock file that was removed while its directory held a run's files leaves
/// a directory a start refuses until a person removes it ([`RunLock::usable`] says so).
pub fn run_dir_owned(run_dir: &Path) -> bool {
    lock_path(run_dir)
        .ok()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .is_some_and(|text| text == CLAIMED)
}

/// Remove a run directory with everything in it, when the path was claimed; a path nobody
/// claimed stays as it is, an empty directory included. Returns whether anything is left:
/// an empty unclaimed directory is not. Once the directory is gone the claim ends with it, so what
/// someone else later puts at the path is theirs. The caller holds the path's lock ([`RunLock`]): a module at its start, or its
/// reaper.
fn remove_run_dir(run_dir: &Path) -> bool {
    let gone = |dir: &Path| matches!(std::fs::symlink_metadata(dir), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    if run_dir_owned(run_dir) {
        // A claimed path is the module's whatever has become of it: a file or a link there
        // is removed as the directory would be, and `remove_dir_all` would refuse it.
        if std::fs::symlink_metadata(run_dir).is_ok_and(|m| !m.is_dir()) {
            let _ = std::fs::remove_file(run_dir);
        }
        let _ = std::fs::remove_dir_all(run_dir);
        if gone(run_dir) {
            // A sweep ended between the two leaves a claimed path with no directory, which
            // the next start claims again.
            let _ = lock_path(run_dir)
                .and_then(|path| Ok(std::fs::OpenOptions::new().write(true).open(path)?))
                .and_then(|file| Ok(file.set_len(0)?));
        }
    } else {
        // An empty directory at a path nobody claimed (a person's `mkdir`) is nothing
        // left, and it stays as it is: removing it and making it again would lose its mode
        // and owner. Anything else there is somebody's.
        return match std::fs::read_dir(run_dir) {
            Ok(mut entries) => entries.next().is_some(),
            Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        };
    }
    !gone(run_dir)
}

/// One module at a time per run directory: an exclusive lock on `<run dir>.lock`, held by
/// the module and inherited by its reaper, so it is free only when both are gone. A second
/// module with the same run directory would otherwise sweep the first one's files at its
/// start, and a new module's directory could be removed by an old module's reaper.
pub struct RunLock {
    file: std::fs::File,
    path: PathBuf,
}

impl RunLock {
    pub fn take(run_dir: &Path) -> anyhow::Result<Self> {
        // `link/` names the link's target to lstat, so the check is made on the name alone.
        let bare = run_dir.file_name().map(|n| match run_dir.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.join(n),
            _ => PathBuf::from(n),
        });
        anyhow::ensure!(
            !bare.is_some_and(
                |b| std::fs::symlink_metadata(b).is_ok_and(|m| m.file_type().is_symlink())
            ),
            "--run-dir {} is a symbolic link; name the directory itself",
            run_dir.display()
        );
        let path = lock_path(run_dir)?;
        if let Some(parent) = path.parent() {
            crate::paths::ensure_dir(parent)?;
        }
        // A holder that refused its start removes the empty file it made ([`Self::usable`]),
        // so a file locked here may already be unlinked: it is then another file than the
        // path's, and the lock is taken again on the path's own.
        for _ in 0..16 {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
                .map_err(|e| anyhow::anyhow!("opening {}: {e}", path.display()))?;
            // SAFETY: flock on a descriptor this function owns.
            let taken =
                unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
            anyhow::ensure!(
                taken,
                "another pages-mode module, or its reaper, holds {} ({})",
                path.display(),
                std::io::Error::last_os_error()
            );
            if holds_path(&file, &path) {
                return Ok(RunLock { file, path });
            }
        }
        anyhow::bail!("{} keeps being replaced while it is locked", path.display())
    }

    /// Hand over a lock a caller inherited (`--lock-fd`): the descriptor is the module's,
    /// which holds the lock for as long as its reaper runs.
    pub fn inherited(fd: std::os::fd::RawFd, run_dir: &Path) -> anyhow::Result<Self> {
        use std::os::fd::FromRawFd;
        anyhow::ensure!(fd >= 0, "--lock-fd {fd} is not a descriptor");
        let path = lock_path(run_dir)?;
        // SAFETY: the module that started the reaper passed this descriptor for the reaper to
        // own. It is held in ManuallyDrop until it is shown to be the path's lock, so a wrong
        // number is not closed.
        let file = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd) });
        // The lock is on the open file description the module holds, so locking again through
        // this descriptor succeeds; it fails for a descriptor of anyone else's.
        // SAFETY: flock on a descriptor that is open or not (an error then).
        // The path is checked first: a lock taken on some other open file would stay taken.
        let locked = holds_path(&file, &path)
            && unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } == 0;
        anyhow::ensure!(
            locked,
            "--lock-fd {fd} is not the lock {} that the module holds",
            path.display()
        );
        // The reaper's own children (it runs `fcvm` helpers) must not keep the lock.
        // SAFETY: F_SETFD on the descriptor just checked.
        let cloexec = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == 0;
        anyhow::ensure!(
            cloexec,
            "--lock-fd {fd}: FD_CLOEXEC: {}",
            std::io::Error::last_os_error()
        );
        Ok(RunLock {
            file: std::mem::ManuallyDrop::into_inner(file),
            path,
        })
    }

    /// Remove the lock file when it holds nothing, under the lock, for a start that is
    /// refused: the file was made for the check, and nobody's record is in it.
    fn discard_if_empty(&self) {
        if holds_path(&self.file, &self.path)
            && std::fs::read(&self.path).is_ok_and(|held| held.is_empty())
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// Whether a module may use `run_dir`, before anything is removed or made. A claimed
    /// path may be, whatever its directory holds (what a module that lost its host left).
    /// A path nobody claimed may be only while its directory is absent or empty: one that
    /// holds files is someone else's as far as anything here can tell, and is refused and
    /// never removed. A lock file that holds anything but the record, or a record cut
    /// short while it was written, is someone else's file and is never written over.
    pub fn usable(&self, run_dir: &Path) -> anyhow::Result<()> {
        if run_dir_owned(run_dir) {
            return Ok(());
        }
        let held = std::fs::read(&self.path)
            .map_err(|e| anyhow::anyhow!("reading {}: {e}", self.path.display()))?;
        anyhow::ensure!(
            CLAIMED.as_bytes().starts_with(&held),
            "{} is not a pages-mode lock file (it holds something else); name a --run-dir whose `.lock` file is free",
            self.path.display()
        );
        let refused = |why: anyhow::Error| {
            self.discard_if_empty();
            why
        };
        let free = match std::fs::read_dir(run_dir) {
            Ok(mut entries) => entries.next().is_none(),
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        };
        if !free {
            return Err(refused(anyhow::anyhow!(
                "--run-dir {} holds files and {} does not record it as a pages-mode run directory. The module removes its run directory at start and at the end, so name a directory of its own; if an earlier pages-mode run left these, remove the directory by hand",
                run_dir.display(),
                self.path.display()
            )));
        }
        Ok(())
    }

    /// Make `run_dir` this run's, under the lock, after what an earlier run left is gone
    /// and before anything is made in it. The claim ends when a sweep has removed the
    /// directory ([`remove_run_dir`]).
    pub fn claim(&self, run_dir: &Path) -> anyhow::Result<()> {
        use std::os::unix::fs::FileExt;
        self.usable(run_dir)?;
        if run_dir_owned(run_dir) {
            return Ok(());
        }
        self.file.set_len(0)?;
        // at the start of the file, wherever an earlier claim through this descriptor ended
        self.file.write_all_at(CLAIMED.as_bytes(), 0)?;
        self.file.sync_all()?;
        anyhow::ensure!(
            run_dir_owned(run_dir),
            "{} does not read back as written",
            self.path.display()
        );
        Ok(())
    }
}

/// The module's hold on its reaper: dropping it (or dying) starts the sweep.
pub struct Reaper {
    child: tokio::process::Child,
    hold: Option<OwnedFd>,
}

impl Reaper {
    /// Start `exe fleet renders-reap` for `target`, with `report` as a file it also writes
    /// its result to (for a caller that will not be there to read it).
    pub fn start(
        exe: &Path,
        target: &Target,
        report: Option<&Path>,
        lock: &RunLock,
    ) -> anyhow::Result<Self> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: a two-element array for pipe2 to fill. O_CLOEXEC keeps both ends out of
        // every other child: one that inherited the write end would hold the reaper off
        // for as long as it lived.
        anyhow::ensure!(
            unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } == 0,
            "pipe for the reaper: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: both descriptors were just returned by pipe2 and are owned here alone.
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        let read_fd = read.as_raw_fd();
        let lock_fd = lock.file.as_raw_fd();
        let mut cmd = std::process::Command::new(exe);
        cmd.args(["fleet", "renders-reap", "--watch-fd", &read_fd.to_string()])
            .args(["--lock-fd", &lock_fd.to_string()])
            .args(["--run-dir".as_ref(), target.run_dir.as_os_str()])
            .args(["--snapshot-tag", &target.snapshot_tag])
            .args(["--deadline-ms", &target.deadline.as_millis().to_string()]);
        for c in &target.cgroups {
            cmd.args(["--cgroup".as_ref(), c.as_os_str()]);
        }
        if let Some(r) = report {
            cmd.args(["--report".as_ref(), r.as_os_str()]);
        }
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit());
        // SAFETY: runs in the forked child before exec; setsid and fcntl are
        // async-signal-safe. The reaper inherits the read end under its own number: only
        // its close-on-exec flag is cleared, so no descriptor of the child is replaced.
        unsafe {
            use std::os::unix::process::CommandExt;
            cmd.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // The run directory's lock too: the reaper holds it until its sweep is done.
                for fd in [read_fd, lock_fd] {
                    if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let child = tokio::process::Command::from(cmd)
            .kill_on_drop(false)
            .spawn()
            .map_err(|e| anyhow::anyhow!("starting the reaper ({}): {e}", exe.display()))?;
        drop(read);
        Ok(Reaper {
            child,
            hold: Some(write),
        })
    }

    /// Let go, and wait for what the reaper found.
    pub async fn finish(mut self) -> anyhow::Result<Reaped> {
        use tokio::io::AsyncReadExt;
        self.hold.take();
        let mut text = String::new();
        if let Some(mut out) = self.child.stdout.take() {
            out.read_to_string(&mut text).await?;
        }
        let status = self.child.wait().await?;
        let line = text.lines().last().unwrap_or_default();
        serde_json::from_str(line)
            .map_err(|e| anyhow::anyhow!("the reaper ({status}) reported {line:?}: {e}"))
    }
}

/// `fcvm fleet renders-reap`: wait for the module to go, then sweep.
pub async fn cmd(args: FleetRendersReapArgs) -> anyhow::Result<()> {
    // The module's reaper owns the lock the module holds (`--lock-fd`); one started by hand
    // takes the path's lock itself and is refused while a module or another reaper has it.
    let _lock = match args.lock_fd {
        Some(fd) => RunLock::inherited(fd, &args.run_dir)?,
        None => RunLock::take(&args.run_dir)?,
    };
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGPIPE] {
        // SAFETY: SIG_IGN is a valid disposition for each of these signals.
        unsafe { libc::signal(sig, libc::SIG_IGN) };
    }
    let fd = args.watch_fd;
    tokio::task::spawn_blocking(move || {
        let mut byte = [0u8; 1];
        loop {
            // SAFETY: a one-byte buffer of the length given, on the descriptor the module
            // handed over.
            let n = unsafe { libc::read(fd, byte.as_mut_ptr().cast(), 1) };
            if n == 0 {
                return;
            }
            if n < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                return;
            }
        }
    })
    .await?;
    let reaped = sweep(&Target {
        cgroups: args.cgroup,
        run_dir: args.run_dir,
        snapshot_tag: args.snapshot_tag,
        deadline: Duration::from_millis(args.deadline_ms),
    })
    .await;
    let line = serde_json::to_string(&reaped)?;
    if let Some(report) = &args.report {
        let tmp = report.with_extension("tmp");
        if std::fs::write(&tmp, format!("{line}\n")).is_ok() {
            let _ = std::fs::rename(&tmp, report);
        }
    }
    // A sweep that ended the claim left the lock file empty: nothing records anything in
    // it, so it goes (a start made meanwhile locks the path's own file, see `take`).
    _lock.discard_if_empty();
    // The module may be gone, and its end of this pipe with it.
    use std::io::Write;
    let _ = writeln!(std::io::stdout(), "{line}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_memory_servers_socket_names_its_process() {
        assert_eq!(
            socket_owner("uffd-gold-42-1000.sock", "gold"),
            Some((42, 1000))
        );
        assert_eq!(
            socket_owner("uffd-gold-huge-42-1000.sock", "gold-huge"),
            Some((42, 1000))
        );
        // another snapshot whose tag starts with this one's
        assert_eq!(socket_owner("uffd-gold-huge-42-1000.sock", "gold"), None);
        assert_eq!(socket_owner("uffd-gold-42.sock", "gold"), None);
        assert_eq!(socket_owner("gold-42-1000.sock", "gold"), None);
    }

    /// The state sweep looks in the runtime directory the store is bound to in this boot:
    /// a binding that cannot be read (its directory hidden, or another base named by
    /// `FCVM_RUNTIME_DIR`) is a sweep that did not run, and a store with no runtime
    /// directory in this boot has no state to sweep (#2352).
    #[tokio::test]
    async fn the_state_sweep_runs_only_in_the_bound_runtime_directory() {
        assert!(
            !sweep_state(Err(anyhow::anyhow!(
                "the recorded runtime directory is not here"
            )))
            .await
        );
        assert!(sweep_state(Ok(false)).await);
        let src = include_str!("reap.rs");
        let body = &src[src.find("pub async fn sweep(").unwrap()..];
        let body: String = body[..body.find("\n}\n").unwrap()]
            .split_whitespace()
            .collect();
        assert!(
            body.contains("letbound=crate::paths::bind_runtime_dir(crate::runtime_dir::Access::Read);out.state_unswept=!sweep_state(bound).await;"),
            "sweep binds the runtime directory before it sweeps the states"
        );
    }

    /// A dead server's socket the sweep could not remove is counted as left, and a sweep
    /// that left one is not clean (#2148). A live server's socket is not counted: it can be
    /// another serve of the same snapshot, and a server of the module that outlived
    /// `cgroup.kill` is counted by the cgroup it holds (#2352).
    #[test]
    fn a_socket_the_sweep_keeps_is_counted_and_makes_the_sweep_unclean() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["uffd-gold-42-1000.sock", "uffd-gold-43-2000.sock"] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        // a dead server's entry that cannot be unlinked as a file
        std::fs::create_dir(dir.path().join("uffd-gold-44-3000.sock")).unwrap();
        let swept = remove_dead_sockets(dir.path(), "gold", &|pid, _| Ok(pid == 43));
        assert_eq!(
            swept,
            Sockets {
                removed: 1,
                left: 1
            }
        );
        assert!(!Reaped {
            sockets_left: 1,
            ..Default::default()
        }
        .clean());
    }

    #[test]
    fn a_socket_the_server_removed_while_the_sweep_ran_is_not_left() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("uffd-gold-7-8.sock");
        std::fs::write(&socket, "").unwrap();
        // the server's own exit removes its socket between the listing and the sweep's unlink
        let swept = remove_dead_sockets(dir.path(), "gold", &|_, _| {
            std::fs::remove_file(&socket).unwrap();
            Ok(false)
        });
        assert_eq!(
            swept,
            Sockets {
                removed: 1,
                left: 0
            }
        );
    }

    #[test]
    fn a_socket_that_is_already_gone_is_not_left() {
        let path = Path::new("uffd-gold-1-2.sock");
        assert!(unlinked(Ok(()), path));
        assert!(unlinked(Err(std::io::ErrorKind::NotFound.into()), path));
        assert!(!unlinked(
            Err(std::io::ErrorKind::PermissionDenied.into()),
            path
        ));
    }

    /// A socket whose owner cannot be looked up (a /proc read that fails) is left alone and
    /// counted, and so is a directory that cannot be read: neither is a clean sweep.
    #[test]
    fn a_socket_whose_owner_cannot_be_looked_up_is_counted_not_taken_for_alive() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["uffd-gold-42-1000.sock", "uffd-gold-43-2000.sock"] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        let swept = remove_dead_sockets(dir.path(), "gold", &|pid, _| {
            if pid == 42 {
                Err(std::io::Error::from_raw_os_error(libc::EMFILE))
            } else {
                Ok(false)
            }
        });
        assert_eq!(
            swept,
            Sockets {
                removed: 1,
                left: 1
            }
        );
        assert!(dir.path().join("uffd-gold-42-1000.sock").exists());
        // a "directory" that is a file cannot be listed; an absent one holds nothing
        let file = dir.path().join("not-a-directory");
        std::fs::write(&file, "").unwrap();
        let alive = |_: u32, _: u64| Ok(false);
        assert_eq!(
            remove_dead_sockets(&file, "gold", &alive),
            Sockets {
                removed: 0,
                left: 1
            }
        );
        assert_eq!(
            remove_dead_sockets(&dir.path().join("absent"), "gold", &alive),
            Sockets::default()
        );
    }

    /// A memory server that has exited and not been reaped by its parent is not alive: its
    /// socket goes (#2148).
    #[test]
    fn a_zombie_memory_server_is_not_alive() {
        let child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        let start = crate::utils::process_start_time(pid).unwrap();
        // Wait for the exit and leave the child a zombie.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: waitid writes only into `info`.
        let rc =
            unsafe { libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOWAIT) };
        assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
        assert!(!memory_server_alive(pid, start).unwrap());
        let mut child = child;
        child.wait().unwrap();
        assert!(memory_server_alive(
            std::process::id(),
            crate::utils::process_start_time(std::process::id()).unwrap()
        )
        .unwrap());
    }

    #[test]
    fn only_the_snapshots_sockets_of_dead_processes_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "uffd-gold-42-1000.sock",
            "uffd-gold-43-2000.sock",
            "uffd-other-44-3000.sock",
            "memory.bin",
        ] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        let swept = remove_dead_sockets(dir.path(), "gold", &|pid, _| Ok(pid == 43));
        assert_eq!(swept.removed, 1);
        let mut left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "memory.bin",
                "uffd-gold-43-2000.sock",
                "uffd-other-44-3000.sock"
            ]
        );
    }

    /// A directory that holds someone's files is refused and stays theirs. An absent or
    /// empty one becomes the module's, and stays the module's whatever it holds afterwards.
    #[test]
    fn a_run_directory_is_claimed_once_and_never_taken_from_someone_else() {
        let root = tempfile::tempdir().unwrap();
        let theirs = root.path().join("theirs");
        std::fs::create_dir(&theirs).unwrap();
        std::fs::write(theirs.join("notes.txt"), "keep").unwrap();
        let lock = RunLock::take(&theirs).unwrap();
        let refused = lock.claim(&theirs).unwrap_err();
        assert!(
            refused.to_string().contains("does not record it"),
            "{refused}"
        );
        assert!(!run_dir_owned(&theirs));
        drop(lock);

        for start in ["absent", "empty"] {
            let run = root.path().join(start);
            if start == "empty" {
                std::fs::create_dir(&run).unwrap();
            }
            assert!(!run_dir_owned(&run));
            let lock = RunLock::take(&run).unwrap();
            lock.claim(&run).unwrap();
            assert!(run_dir_owned(&run), "{start}");
        }
    }

    /// However a removal ended, what the module left in its directory is still the module's:
    /// the record is beside the directory, and nothing in the directory decides.
    #[test]
    fn what_a_module_left_behind_is_still_its_run_directory() {
        let root = tempfile::tempdir().unwrap();
        let run = root.path().join("run");
        let lock = RunLock::take(&run).unwrap();
        lock.claim(&run).unwrap();
        // the module made it and filled it; then a removal lost some of it and not the rest
        std::fs::create_dir_all(run.join("certs-fcvm")).unwrap();
        std::fs::write(run.join("certs-fcvm/ca.pem"), "x").unwrap();
        assert!(run_dir_owned(&run));
        // and the next module's claim on the path is the one already made
        lock.claim(&run).unwrap();
        // someone else's directory with the same contents is not: the record decides
        let theirs = root.path().join("theirs");
        std::fs::create_dir_all(theirs.join("certs-fcvm")).unwrap();
        std::fs::write(theirs.join("certs-fcvm/ca.pem"), "x").unwrap();
        assert!(!run_dir_owned(&theirs));
    }

    /// A claimed path that has become a file is removed by the sweep, not left to fail every
    /// later start with a message about processes.
    #[test]
    fn a_claimed_path_that_became_a_file_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let run = root.path().join("run");
        let lock = RunLock::take(&run).unwrap();
        lock.claim(&run).unwrap();
        std::fs::write(&run, "not a directory").unwrap();
        assert!(!remove_run_dir(&run));
        assert!(!run.exists());
    }

    /// A sweep removes a claimed run directory with everything in it, and leaves alone a
    /// directory nobody claimed.
    #[test]
    fn only_a_claimed_run_directory_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let run = root.path().join("run");
        let lock = RunLock::take(&run).unwrap();
        lock.claim(&run).unwrap();
        std::fs::create_dir_all(run.join("logs")).unwrap();
        std::fs::write(run.join("logs/engine-0.log"), "x").unwrap();
        assert!(!remove_run_dir(&run));
        assert!(!run.exists());
        // The claim ended with the directory: what someone puts at the path afterwards is
        // theirs, refused at the next start and left where it is.
        assert!(!run_dir_owned(&run));
        std::fs::create_dir(&run).unwrap();
        std::fs::write(run.join("thesis.tex"), "keep").unwrap();
        let refused = lock.claim(&run).unwrap_err();
        assert!(
            refused.to_string().contains("remove the directory by hand"),
            "{refused}"
        );
        assert!(remove_run_dir(&run));
        assert!(run.join("thesis.tex").is_file());

        let theirs = root.path().join("theirs");
        std::fs::create_dir(&theirs).unwrap();
        std::fs::write(theirs.join("notes.txt"), "keep").unwrap();
        assert!(remove_run_dir(&theirs));
        assert!(theirs.join("notes.txt").is_file());
    }

    /// A file at the lock's path that holds someone's text is not written over, and a
    /// record cut short while it was written is finished.
    #[test]
    fn a_lock_file_that_holds_something_else_is_left_as_it_is() {
        let root = tempfile::tempdir().unwrap();
        let run = root.path().join("build");
        std::fs::write(root.path().join("build.lock"), "pid 4242\n").unwrap();
        let lock = RunLock::take(&run).unwrap();
        let refused = lock.claim(&run).unwrap_err();
        assert!(refused.to_string().contains("build.lock"), "{refused}");
        assert_eq!(
            std::fs::read_to_string(root.path().join("build.lock")).unwrap(),
            "pid 4242\n"
        );
        assert!(!run_dir_owned(&run));

        let run = root.path().join("run");
        std::fs::write(root.path().join("run.lock"), &CLAIMED[..9]).unwrap();
        assert!(!run_dir_owned(&run));
        let lock = RunLock::take(&run).unwrap();
        lock.claim(&run).unwrap();
        assert!(run_dir_owned(&run));
    }

    #[test]
    fn an_empty_directory_nobody_claimed_keeps_its_mode_through_a_sweep() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let root = tempfile::tempdir().unwrap();
        let run = root.path().join("run");
        std::fs::create_dir(&run).unwrap();
        std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o750)).unwrap();
        let inode = std::fs::metadata(&run).unwrap().ino();
        assert!(!remove_run_dir(&run));
        let after = std::fs::metadata(&run).expect("the person's directory is still there");
        assert_eq!(
            (after.ino(), after.permissions().mode() & 0o777),
            (inode, 0o750)
        );
    }

    /// The start's own order (usable, sweep, claim) on a directory that is there, empty
    /// and nobody's: a person's `mkdir`. The sweep must not report it as left.
    #[test]
    fn an_empty_directory_nobody_claimed_is_taken_at_a_start() {
        let root = tempfile::tempdir().unwrap();
        let run = root.path().join("run");
        std::fs::create_dir(&run).unwrap();
        let lock = RunLock::take(&run).unwrap();
        lock.usable(&run).unwrap();
        assert!(
            !remove_run_dir(&run),
            "an empty directory is not something left"
        );
        lock.claim(&run).unwrap();
        assert!(run_dir_owned(&run));
        // a second claim after a sweep emptied the record writes the whole record again (the
        // first sweep left the directory, so this one removes the claimed one)
        assert!(!remove_run_dir(&run));
        assert!(!run_dir_owned(&run));
        lock.claim(&run).unwrap();
        assert!(run_dir_owned(&run));
    }

    /// The lock's descriptor is close-on-exec, so no child but the reaper (which clears the
    /// flag for it alone) can hold the lock past the module.
    #[test]
    fn the_lock_descriptor_is_not_inherited_by_other_children() {
        let root = tempfile::tempdir().unwrap();
        let lock = RunLock::take(&root.path().join("run")).unwrap();
        // SAFETY: F_GETFD on a descriptor this test owns.
        let flags = unsafe { libc::fcntl(lock.file.as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0);
        let src = include_str!("reap.rs");
        let start = &src[src.find("pub fn start(").unwrap()..];
        let start = &start[..start.find("let child = tokio::process::Command").unwrap()];
        assert!(
            start.contains("for fd in [read_fd, lock_fd]"),
            "the reaper's pre_exec keeps the lock"
        );
    }

    #[test]
    fn one_module_holds_a_run_directory_at_a_time() {
        let root = tempfile::tempdir().unwrap();
        let run_dir = root.path().join("fcvm-renders");
        let first = RunLock::take(&run_dir).unwrap();
        let refused = RunLock::take(&run_dir)
            .err()
            .expect("a second module is refused");
        assert!(
            refused.to_string().contains("fcvm-renders.lock"),
            "{refused}"
        );
        assert!(
            !run_dir.exists(),
            "the lock is beside the directory, not in it"
        );
        // Dropping it frees the lock. A process another thread is starting holds a copy of
        // the descriptor from its fork to its exec, and the lock with it, so the lock is
        // free a moment after the drop and not always at once.
        drop(first);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while let Err(held) = RunLock::take(&run_dir) {
            assert!(std::time::Instant::now() < deadline, "{held}");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// Two spellings of one path take one lock, and a link to a run directory is refused
    /// (a sweep of it would remove the link and leave the directory and its record).
    #[test]
    fn spellings_of_one_run_directory_take_one_lock_and_a_link_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let other = root.path().join("sub");
        std::fs::create_dir(&other).unwrap();
        let first = RunLock::take(&real).unwrap();
        let respelled = other.join("..").join("real");
        let refused = RunLock::take(&respelled).err().expect("the same directory");
        assert!(refused.to_string().contains("real.lock"), "{refused}");
        drop(first);
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let refused = RunLock::take(&link).err().expect("a link is refused");
        assert!(refused.to_string().contains("symbolic link"), "{refused}");
        assert!(!root.path().join("link.lock").exists());
        let slashed = std::path::PathBuf::from(format!("{}/", link.display()));
        let refused = RunLock::take(&slashed).err().expect("a link with a slash");
        assert!(refused.to_string().contains("symbolic link"), "{refused}");
        assert!(!root.path().join("link.lock").exists());
    }

    /// The lock the reaper is handed is the path's own: a descriptor of anything else (a
    /// standard stream, the watch pipe) is refused and not closed, and the one it keeps is
    /// not inherited by its children.
    #[test]
    fn a_reaper_accepts_only_the_lock_it_was_handed() {
        let root = tempfile::tempdir().unwrap();
        let run = root.path().join("run");
        let lock = RunLock::take(&run).unwrap();
        let other = std::fs::File::create(root.path().join("other")).unwrap();
        let refused = RunLock::inherited(other.as_raw_fd(), &run)
            .err()
            .expect("another file");
        assert!(refused.to_string().contains("--lock-fd"), "{refused}");
        // still open: the refusal did not close it, and left no lock on it
        assert!(other.metadata().is_ok());
        let again = std::fs::File::open(root.path().join("other")).unwrap();
        // SAFETY: flock on a descriptor this test owns.
        assert_eq!(
            unsafe { libc::flock(again.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0,
            "a refused descriptor is not left locked"
        );
        let refused = RunLock::inherited(-1, &run)
            .err()
            .expect("no such descriptor");
        assert!(refused.to_string().contains("--lock-fd"), "{refused}");
        // the module's descriptor, as the reaper receives it (the flag cleared before exec)
        // SAFETY: dup of a descriptor this test owns; the copy is the one `inherited` takes.
        let copy = unsafe { libc::dup(lock.file.as_raw_fd()) };
        let held = RunLock::inherited(copy, &run).unwrap();
        // SAFETY: F_GETFD on a descriptor this test owns.
        let flags = unsafe { libc::fcntl(held.file.as_raw_fd(), libc::F_GETFD) };
        assert!(flags & libc::FD_CLOEXEC != 0);
        // a descriptor of someone else's lock on the path is not the module's
        drop(held);
        drop(lock);
        let theirs = RunLock::take(&run).unwrap();
        let outsider = std::fs::OpenOptions::new()
            .write(true)
            .open(root.path().join("run.lock"))
            .unwrap();
        let refused = RunLock::inherited(outsider.as_raw_fd(), &run)
            .err()
            .expect("another description of the file");
        assert!(refused.to_string().contains("--lock-fd"), "{refused}");
        drop(theirs);
    }

    /// A start refused because the directory holds someone's files leaves no lock file
    /// beside it, and a lock taken on the file that start removed is taken again on the
    /// path's own.
    #[test]
    fn a_refused_start_leaves_no_lock_file() {
        let root = tempfile::tempdir().unwrap();
        let theirs = root.path().join("theirs");
        std::fs::create_dir(&theirs).unwrap();
        std::fs::write(theirs.join("notes.txt"), "keep").unwrap();
        let lock = RunLock::take(&theirs).unwrap();
        assert!(lock.usable(&theirs).is_err());
        assert!(!root.path().join("theirs.lock").exists());
        // the descriptor of a file that was unlinked is not the path's
        assert!(!holds_path(&lock.file, &root.path().join("theirs.lock")));
        // a later start locks the path's own file, not the unlinked one the refused start holds
        let fresh = RunLock::take(&theirs).unwrap();
        assert!(holds_path(&fresh.file, &root.path().join("theirs.lock")));
        // and the refused start's lock does not unlink the file that start made
        lock.discard_if_empty();
        assert!(root.path().join("theirs.lock").exists());
        drop(lock);
    }

    /// A reaper started by hand takes the path's lock, and the module's passes its own.
    #[test]
    fn the_reaper_holds_the_run_directorys_lock() {
        let src = include_str!("reap.rs");
        let cmd = &src[src.find("pub async fn cmd(").unwrap()..];
        let cmd = &cmd[..cmd.find("\n}\n").unwrap()];
        let lock = cmd
            .find("RunLock::take(&args.run_dir)")
            .expect("takes the lock");
        let wait = cmd.find("spawn_blocking").unwrap();
        assert!(
            lock < wait,
            "the lock is taken before the reaper waits or sweeps"
        );
        let start = &src[src.find("pub fn start(").unwrap()..];
        let start = &start[..start.find("let child = tokio::process::Command").unwrap()];
        assert!(start.contains("\"--lock-fd\""));
    }

    /// An abandoned owner of another fcvm user of the account is not the module's: only the
    /// scope of the module's run directory is counted (#2148).
    #[test]
    fn an_unrelated_abandoned_owner_does_not_make_the_sweep_unclean() {
        let run_dir = Path::new("/nonexistent-parent/run");
        let mut reclaimed = crate::reclaim::Reclaimed {
            remaining: 3,
            ..Default::default()
        };
        reclaimed
            .scoped
            .insert("/nonexistent-parent/other.lock".into(), 2);
        let left = scoped_left(&reclaimed, run_dir);
        assert_eq!(left, 0);
        assert!(Reaped {
            resources_left: left,
            ..Default::default()
        }
        .clean());
    }

    /// What a run of the module's own run directory left still counts, and the scope is the
    /// same for every run and spelling of the directory.
    #[test]
    fn a_leftover_of_the_modules_own_scope_still_counts() {
        let run_dir = Path::new("/nonexistent-parent/run");
        let mut reclaimed = crate::reclaim::Reclaimed::default();
        reclaimed.scoped.insert(scope_of(run_dir), 2);
        reclaimed.remaining = 2;
        let left = scoped_left(&reclaimed, run_dir);
        assert_eq!(left, 2);
        assert!(!Reaped {
            resources_left: left,
            ..Default::default()
        }
        .clean());
        assert_eq!(
            scope_of(run_dir),
            scope_of(Path::new("/nonexistent-parent/./run"))
        );
    }

    /// A disk directory no record names cannot be given a scope, and one the sweep could
    /// not remove is still left: it counts for the module.
    #[test]
    fn an_orphan_disk_the_sweep_could_not_remove_still_counts() {
        let reclaimed = crate::reclaim::Reclaimed {
            remaining: 1,
            orphans_left: 1,
            ..Default::default()
        };
        assert_eq!(
            scoped_left(&reclaimed, Path::new("/nonexistent-parent/run")),
            1
        );
    }

    #[test]
    fn a_sweep_is_clean_only_when_nothing_is_left() {
        assert!(Reaped::default().clean());
        assert!(Reaped {
            cgroups_populated: 3,
            owners: 2,
            resources: 2,
            sockets: 1,
            ..Default::default()
        }
        .clean());
        for dirty in [
            Reaped {
                cgroups_left: vec!["x".into()],
                ..Default::default()
            },
            Reaped {
                resources_left: 1,
                ..Default::default()
            },
            Reaped {
                run_dir_left: true,
                ..Default::default()
            },
            Reaped {
                state_unswept: true,
                ..Default::default()
            },
        ] {
            assert!(!dirty.clean(), "{dirty:?}");
        }
    }
}
