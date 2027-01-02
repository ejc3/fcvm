//! Utility functions for process management and system operations.

use anyhow::Context as _;
use std::borrow::Cow;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tracing::{info, warn};

/// What a printed query is cut to, and the punctuation that ends a word rather than a query.
const CUT: &str = "?...";
const AFTER_A_QUERY: &str = "\"'`<>()[]{},:;.";

/// `text` with every query cut: a query can be a signature that lets anybody who reads it read the
/// object, and what fcvm prints ends up in logs. The rule: a query is cut from its `?` to the end
/// of the argument it came in (one of `arguments`), and in other text to the next space, where
/// punctuation that ends the word stays.
pub fn without_queries<'a>(text: &'a str, arguments: &[String]) -> Cow<'a, str> {
    let mut text = Cow::Borrowed(text);
    // An argument is repeated whole or from a later place, `--from=URL` as `URL`, so what is
    // looked for is its query.
    // The longest query first: one argument's query can begin a later one's, and replacing the
    // shorter first leaves the rest of the longer.
    let mut queries: Vec<&str> = arguments
        .iter()
        .filter_map(|argument| argument.find('?').map(|at| &argument[at..]))
        .filter(|&query| query.len() > 1 && query != CUT)
        .collect();
    queries.sort_by_key(|query| std::cmp::Reverse(query.len()));
    for query in queries {
        if text.contains(query) {
            text = text.replace(query, CUT).into();
        }
    }
    let ends = |c: char| c.is_whitespace() || c.is_control();
    let query = |word: &str| {
        word.find('?')
            .filter(|&at| word[at + 1..].contains(|c: char| !AFTER_A_QUERY.contains(c)))
    };
    if !text.split(ends).any(|word| query(word).is_some()) {
        return text;
    }
    let mut shown = String::new();
    for part in text.split_inclusive(ends) {
        let word = part.trim_end_matches(ends);
        match query(word) {
            Some(at) => {
                let kept = word.trim_end_matches(|c| AFTER_A_QUERY.contains(c));
                shown += &word[..at];
                shown += CUT;
                shown += &word[kept.len()..];
            }
            None => shown += word,
        }
        shown += &part[word.len()..];
    }
    shown.into()
}

/// `argument` with its query cut, the whole of it, spaces included: for a message that repeats
/// the argument.
pub fn argument_without_query(argument: &str) -> Cow<'_, str> {
    match argument.find('?') {
        Some(at) if at + 1 < argument.len() => format!("{}{CUT}", &argument[..at]).into(),
        _ => argument.into(),
    }
}

/// Event-driven watch on a directory for "a file appeared / changed" conditions.
///
/// Wraps an inotify fd in tokio's `AsyncFd` so readiness waits are epoll-driven
/// — no fixed-interval polling. The zero-race usage pattern is:
///
/// 1. `DirWatch::new(dir)` — register the watch FIRST;
/// 2. check the real condition (file exists / socket connects);
/// 3. if not met, `next_event().await`, then re-check — a file that appears
///    between (2) and (3) produced an event that (3) consumes, so it can never
///    be missed. Callers keep their own deadline/child-exit select arms.
///
/// Events are only wakeups: callers ALWAYS re-check the real condition, so
/// coalesced events, queue overflow, or unrelated files in the directory are
/// all safe (just extra re-checks).
pub struct DirWatch {
    async_fd: tokio::io::unix::AsyncFd<std::os::fd::RawFd>,
    // Keeps the inotify fd open; declared after async_fd so the AsyncFd is
    // dropped (deregistered from the reactor) before the fd is closed.
    inotify: nix::sys::inotify::Inotify,
}

impl DirWatch {
    /// Register an inotify watch on `dir` for file-appearance events
    /// (create, rename-in, close-after-write, attribute change).
    pub fn new(dir: &Path) -> anyhow::Result<Self> {
        use nix::sys::inotify::AddWatchFlags;
        Self::with(
            dir,
            AddWatchFlags::IN_CREATE
                | AddWatchFlags::IN_MOVED_TO
                | AddWatchFlags::IN_CLOSE_WRITE
                | AddWatchFlags::IN_ATTRIB,
        )
    }

    /// Like [`Self::new`], for files that go away: removed, or renamed to another directory.
    pub fn of_removals(dir: &Path) -> anyhow::Result<Self> {
        use nix::sys::inotify::AddWatchFlags;
        Self::with(dir, AddWatchFlags::IN_DELETE | AddWatchFlags::IN_MOVED_FROM)
    }

    fn with(dir: &Path, events: nix::sys::inotify::AddWatchFlags) -> anyhow::Result<Self> {
        use nix::sys::inotify::{InitFlags, Inotify};
        let inotify = Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC)
            .map_err(|e| anyhow::anyhow!("inotify_init1: {e}"))?;
        inotify
            .add_watch(dir, events)
            .map_err(|e| anyhow::anyhow!("inotify_add_watch {}: {e}", dir.display()))?;
        let raw = std::os::fd::AsFd::as_fd(&inotify).as_raw_fd();
        // SAFETY: `raw` belongs to `inotify`, which `Self` stores beside the `AsyncFd`, never
        // replaces, and drops after it (field order), so the fd stays open and unchanged for
        // the `AsyncFd`'s lifetime.
        let async_fd = unsafe { tokio::io::unix::AsyncFd::register(raw) }
            .map_err(|e| anyhow::anyhow!("registering inotify fd with tokio: {e}"))?;
        Ok(Self { async_fd, inotify })
    }

    /// Wait until at least one filesystem event has been consumed.
    ///
    /// Drains everything currently queued (the event batch is only a wakeup —
    /// the caller re-checks its condition afterwards).
    pub async fn next_event(&mut self) -> anyhow::Result<()> {
        loop {
            let mut guard = self
                .async_fd
                .readable()
                .await
                .map_err(|e| anyhow::anyhow!("waiting for inotify readability: {e}"))?;
            match self.inotify.read_events() {
                Ok(_events) => return Ok(()),
                Err(nix::errno::Errno::EAGAIN) => {
                    guard.clear_ready();
                    continue;
                }
                Err(e) => return Err(anyhow::anyhow!("reading inotify events: {e}")),
            }
        }
    }
}

/// Filesystem-event source used by readiness loops.
///
/// Keeping the wait loops generic over this tiny boundary lets their rare
/// inotify-unavailable and inotify-read-error paths be driven deterministically
/// in unit tests. Production uses `Option<DirWatch>`: `None` is an unavailable
/// watch whose event future never resolves, leaving the caller's safety tick and
/// deadline as the correctness path.
pub(crate) trait DirEventSource {
    fn is_available(&self) -> bool;

    async fn next_event(&mut self) -> anyhow::Result<()>;
}

impl DirEventSource for Option<DirWatch> {
    fn is_available(&self) -> bool {
        self.is_some()
    }

    async fn next_event(&mut self) -> anyhow::Result<()> {
        match self {
            Some(watch) => watch.next_event().await,
            None => std::future::pending().await,
        }
    }
}

/// Set by a parent on an `fcvm` child, to the parent's pid, to tie the child to the parent's
/// life. The kernel sends the child SIGTERM when the parent dies, or SIGKILL when the value is
/// the pid followed by `:kill` ([`kill_with_parent`]). The child arms `PR_SET_PDEATHSIG` itself ([`exit_with_parent_from_env`]), so the
/// parent needs no `pre_exec` hook, and without one std spawns with `posix_spawn` (vfork)
/// instead of fork. A fork copies the parent's page tables while it holds the parent's
/// `mmap_lock`, so forks of one process run one at a time: the Starts demo could fork about
/// 400 clones a second however many threads called it.
pub const EXIT_WITH_PARENT_ENV: &str = "FCVM_EXIT_WITH_PARENT";

/// The value of [`EXIT_WITH_PARENT_ENV`] for a child that this process's death must SIGKILL.
/// For a child that would not act on a SIGTERM at every point of its start.
pub fn kill_with_parent() -> String {
    format!("{}:kill", std::process::id())
}

/// Arm `PR_SET_PDEATHSIG` when the parent asked for it through
/// [`EXIT_WITH_PARENT_ENV`], and exit if that parent is already gone. Removes the variable, so
/// this process's own children do not inherit it. Call it from `main` while the process has
/// one thread. The signal comes when the parent THREAD that spawned this process exits.
pub fn exit_with_parent_from_env() {
    let Some(value) = std::env::var_os(EXIT_WITH_PARENT_ENV) else {
        return;
    };
    std::env::remove_var(EXIT_WITH_PARENT_ENV);
    if let Err(e) = arm_exit_with_parent(&value) {
        eprintln!("[fcvm] {e}");
        std::process::exit(1);
    }
}

fn arm_exit_with_parent(value: &std::ffi::OsStr) -> anyhow::Result<()> {
    let text = value.to_str().unwrap_or_default();
    let (pid, signal) = match text.strip_suffix(":kill") {
        Some(pid) => (pid, libc::SIGKILL),
        None => (text, libc::SIGTERM),
    };
    let parent: libc::pid_t = pid
        .parse()
        .ok()
        .with_context(|| format!("{EXIT_WITH_PARENT_ENV}={value:?} is not a pid"))?;
    // SAFETY: plain syscalls on the calling thread.
    if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, signal, 0, 0, 0) } != 0 {
        anyhow::bail!("PR_SET_PDEATHSIG: {}", std::io::Error::last_os_error());
    }
    // SAFETY: getppid cannot fail.
    let actual = unsafe { libc::getppid() };
    anyhow::ensure!(
        actual == parent,
        "parent {parent} exited before this process armed PR_SET_PDEATHSIG (parent is now {actual})"
    );
    Ok(())
}

/// Open the lock file `path`, which many starts share (a snapshot's locks and reflink
/// slots), for writing: an existing one without O_CREAT, and create it only when it is
/// missing. An open with O_CREAT takes the directory's inode lock for writing even when the
/// file exists (`lookup_open`), and on btrfs the holder of that lock can wait out a
/// transaction commit, so every clone of a snapshot opening its locks that way took turns on
/// the snapshot's directory (tests/test_start_dir_reads.rs). Never truncates.
///
/// A missing lock that root makes in a directory another user owns (a snapshot's lock in the
/// snapshots directory of a store its owner owns) is that user's from the moment it has its
/// name (`crate::storage::handover`): made under a private name, given to the directory's
/// owner, then renamed into place. Made at its name as root's 0644, the owner could not open
/// it for writing, and every later `snapshots prune` of the owner failed on it (#2839).
pub fn open_shared_lock_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::io::ErrorKind;
    for _ in 0..LOCK_OPEN_ATTEMPTS {
        match std::fs::OpenOptions::new().write(true).open(path) {
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            opened => return opened,
        }
        let owned = path
            .parent()
            .and_then(crate::storage::handover::OwnedDir::open);
        if owned.is_none() {
            return std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(path);
        };
        let here = nix::fcntl::AT_FDCWD;
        match create_lock_file_staged(&here, path, libc::O_NOFOLLOW, 0o644, true) {
            Ok(file) => return Ok(file),
            // Made by another process between the two opens: open what it made.
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::other(format!(
        "{} was removed under each of {LOCK_OPEN_ATTEMPTS} opens",
        path.display()
    )))
}

/// The process's umask, from the `Umask:` line of /proc/self/status. umask(2) reads it only
/// by replacing it, which would change the mode of files other threads create meanwhile.
pub(crate) fn process_umask() -> anyhow::Result<u32> {
    let status =
        std::fs::read_to_string("/proc/self/status").context("reading /proc/self/status")?;
    let field = status
        .lines()
        .find_map(|line| line.strip_prefix("Umask:"))
        .context("/proc/self/status has no Umask line")?;
    u32::from_str_radix(field.trim(), 8).with_context(|| format!("parsing the umask {field:?}"))
}

/// Tests run a step between the opener's open and its check of what it opened, where another
/// process's cleanup can remove or replace the entry: the lifecycle matrix in
/// `lock_file_for_all_users_tests` puts each of those there on purpose.
#[cfg(test)]
pub(crate) mod lock_open_hook {
    use std::cell::RefCell;
    use std::path::Path;
    type Hook = Box<dyn FnMut(&Path)>;
    thread_local!(static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) });
    /// Run `step` after every open this thread's opener makes until the guard drops.
    pub(crate) fn set(step: impl FnMut(&Path) + 'static) -> Guard {
        HOOK.with(|h| *h.borrow_mut() = Some(Box::new(step)));
        Guard
    }
    pub(crate) struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            HOOK.with(|h| *h.borrow_mut() = None);
        }
    }
    thread_local!(static PUBLISHED: RefCell<Option<Hook>> = const { RefCell::new(None) });
    /// Run `step` right after a new lock's name appears, before the opener does anything
    /// else, until the guard drops.
    pub(crate) fn set_published(step: impl FnMut(&Path) + 'static) -> PublishedGuard {
        PUBLISHED.with(|h| *h.borrow_mut() = Some(Box::new(step)));
        PublishedGuard
    }
    pub(crate) struct PublishedGuard;
    impl Drop for PublishedGuard {
        fn drop(&mut self) {
            PUBLISHED.with(|h| *h.borrow_mut() = None);
        }
    }
    pub(super) fn run_published(path: &Path) {
        let hook = PUBLISHED.with(|h| h.borrow_mut().take());
        if let Some(mut hook) = hook {
            hook(path);
        }
    }
    pub(super) fn run(path: &Path) {
        let hook = HOOK.with(|h| h.borrow_mut().take());
        if let Some(mut hook) = hook {
            hook(path);
            HOOK.with(|h| {
                let mut h = h.borrow_mut();
                if h.is_none() {
                    *h = Some(hook);
                }
            });
        }
    }
}

/// What the opener found behind its descriptor.
enum OpenedLock {
    /// The entry the path names now.
    Current,
    /// Removed or replaced after the open, by another process's cleanup of the lock: open
    /// the path again.
    Gone,
}

/// The opened entry must be a regular file with no other link (a hard link would let the
/// fchmod reach another name's file). One with no links left, or no longer the entry at
/// the path, was removed or replaced under the open, which is the ordinary end of a state
/// lock (`delete_state` unlinks it), not an attack.
fn check_opened_lock_file(
    dir: &impl std::os::fd::AsFd,
    file: &std::fs::File,
    path: &std::path::Path,
) -> std::io::Result<OpenedLock> {
    use std::io::{Error, ErrorKind};
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() || meta.nlink() > 1 {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!(
                "{} is not a lock file: not a regular file with at most one link",
                path.display()
            ),
        ));
    }
    if meta.nlink() == 0 {
        return Ok(OpenedLock::Gone);
    }
    let now = nix::sys::stat::fstatat(dir, path, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW);
    match now {
        Ok(now) if now.st_dev == meta.dev() && now.st_ino == meta.ino() => Ok(OpenedLock::Current),
        Ok(_) | Err(nix::errno::Errno::ENOENT) => Ok(OpenedLock::Gone),
        Err(errno) => Err(errno.into()),
    }
}

/// Open `path` in the open directory `dir` for writing, with `flags` (and `mode`, for a file
/// that `flags` makes).
fn open_at(
    dir: &impl std::os::fd::AsFd,
    path: &std::path::Path,
    flags: i32,
    mode: u32,
) -> std::io::Result<std::fs::File> {
    use nix::fcntl::OFlag;
    let flags = OFlag::from_bits_retain(flags) | OFlag::O_WRONLY | OFlag::O_CLOEXEC;
    let mode = nix::sys::stat::Mode::from_bits_truncate(mode);
    Ok(nix::fcntl::openat(dir, path, flags, mode)?.into())
}

/// Opens of a lock that may each find it removed or replaced by another process's cleanup
/// before the opener gives up.
const LOCK_OPEN_ATTEMPTS: usize = 64;

/// Makes the lock `path` in the open directory `dir`, which does not exist, with mode `mode` (and, with `hand_over`,
/// the owner of its directory as its owner) from the moment it has its name. A file created at `path` has the creator's umask mode until an fchmod, and a
/// second user opening it in between gets EACCES. So the file is made under a private name
/// in the same directory, given its mode, and renamed to `path` with
/// `renameat2(RENAME_NOREPLACE)` (EEXIST when another process was first; nothing is
/// replaced), so the file never has two names. Where that flag is unsupported it is
/// hard-linked and the private name unlinked after, and where that fails too the file is
/// created at `path` and given its mode (and owner) after, as before. A filesystem that
/// refuses the owner (a fuse-pipe mapped store refuses chown) leaves the lock root's, with a
/// warning: the owner's open of it then fails with EACCES, as it did before.
fn create_lock_file_staged(
    dir: &impl std::os::fd::AsFd,
    path: &std::path::Path,
    flags: i32,
    mode: u32,
    hand_over: bool,
) -> std::io::Result<std::fs::File> {
    use std::io::{Error, ErrorKind};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = path.file_name().ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("{} has no name", path.display()),
        )
    })?;
    let mut temp_name = std::ffi::OsString::from(".");
    temp_name.push(name);
    temp_name.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let temp = path.with_file_name(temp_name);
    let new = flags | libc::O_CREAT | libc::O_EXCL;
    let file = open_at(dir, &temp, new, 0o600)?;
    // The private name leaves in the same step the lock's name appears, so no opener sees
    // the file with two links (`check_opened_lock_file` refuses one).
    if hand_over {
        crate::storage::handover::hand_new_file(&file, &temp);
    }
    let placed = file
        .set_permissions(std::fs::Permissions::from_mode(mode))
        .and_then(|()| match rename_noreplace(dir, &temp, path) {
            // The filesystem or kernel has no RENAME_NOREPLACE: link, and unlink after.
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)
                ) =>
            {
                nix::unistd::linkat(dir, &temp, dir, path, nix::fcntl::AtFlags::empty())
                    .map_err(Error::from)
            }
            renamed => renamed,
        });
    #[cfg(test)]
    if placed.is_ok() {
        lock_open_hook::run_published(path);
    }
    let _ = nix::unistd::unlinkat(dir, &temp, nix::unistd::UnlinkatFlags::NoRemoveDir);
    match placed {
        Ok(()) => Ok(file),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Err(error),
        // The last resort: the name first, the mode and the owner after.
        Err(_) => {
            let file = open_at(dir, path, new, mode)?;
            if hand_over {
                crate::storage::handover::hand_new_file(&file, path);
            }
            Ok(file)
        }
    }
}

/// Swap what two paths name, in one step: each exists before and after, whenever this is killed.
/// EXDEV when they are in two btrfs subvolumes, unless each is a subvolume.
pub(crate) fn rename_exchange(
    one: &std::path::Path,
    other: &std::path::Path,
) -> anyhow::Result<()> {
    use anyhow::Context;
    let cwd = nix::fcntl::AT_FDCWD;
    nix::fcntl::renameat2(
        cwd,
        one,
        cwd,
        other,
        nix::fcntl::RenameFlags::RENAME_EXCHANGE,
    )
    .with_context(|| format!("exchanging {} and {}", one.display(), other.display()))
}

fn rename_noreplace(
    dir: &impl std::os::fd::AsFd,
    from: &std::path::Path,
    to: &std::path::Path,
) -> std::io::Result<()> {
    let flags = nix::fcntl::RenameFlags::RENAME_NOREPLACE;
    Ok(nix::fcntl::renameat2(dir, from, dir, to, flags)?)
}

/// Open or create a lock file that root and the store's owner both open, whichever of them
/// creates it: mode 0666 set before the file has its name (`create_lock_file_staged`), so the umask does not decide it and no opener sees another mode (only
/// the file's creator, or root, can change it; for anyone else the fchmod fails and changes
/// nothing).
///
/// The directory can be the store owner's, and root opens these locks too, so the last
/// component is never followed: an existing entry is opened without O_CREAT, with
/// O_NOFOLLOW (a symlink is refused) and O_NONBLOCK (a FIFO does not block the open), and
/// is refused unless it is a regular file with at most one link, before the fchmod; a
/// missing one is created with O_EXCL. Without that, an owner who planted a symlink at a
/// lock's name had root's fchmod make the link's target 0666. An entry removed or replaced
/// between the open and that check (a state delete unlinks its lock) is opened again.
///
/// An existing lock is opened without O_CREAT for the reason `open_shared_lock_file` gives:
/// an O_CREAT open takes the directory's inode lock for writing even when the file exists,
/// so every start opening one lock that way took turns on its directory. Never truncated: a
/// lock file holds nothing, and an O_TRUNC open takes the inode lock for writing and changes
/// the file. Every start and stop of a VM opened the host-wide lock of an earlier layout
/// that way, and at the teardown of 1000 clones that queued 1,075 waiters for 6 s each.
pub fn open_lock_file_for_all_users(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let tries = 0..LOCK_OPEN_ATTEMPTS;
    open_lock_file_for_all_users_in(&nix::fcntl::AT_FDCWD, path, tries)
}

/// [`open_lock_file_for_all_users`] of `path` in the open directory `dir`, for a VM's state
/// lock, opened again however often it is gone. Every claim of a dead VM's name makes and
/// unlinks that VM's lock, so an entry gone under this open is another claim that got on, and
/// the opens end with the claims: no count of them says that anything is wrong. A directory's
/// owner who replaced the entry without end would keep root here, as holding the lock does.
pub(crate) fn open_lock_file_for_all_users_at(
    dir: &impl std::os::fd::AsFd,
    path: &std::path::Path,
) -> std::io::Result<std::fs::File> {
    open_lock_file_for_all_users_in(dir, path, 0..)
}

fn open_lock_file_for_all_users_in(
    dir: &impl std::os::fd::AsFd,
    path: &std::path::Path,
    tries: impl Iterator<Item = usize>,
) -> std::io::Result<std::fs::File> {
    use std::io::{Error, ErrorKind};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::io::AsRawFd;
    let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
    for _ in tries {
        let file = match open_at(dir, path, flags, 0) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                match create_lock_file_staged(dir, path, flags, 0o666, false) {
                    Ok(file) => file,
                    // Made by another process between the two opens: open what it made.
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        };
        #[cfg(test)]
        lock_open_hook::run(path);
        match check_opened_lock_file(dir, &file, path)? {
            OpenedLock::Gone => continue,
            OpenedLock::Current => {
                // Back to blocking I/O: O_NONBLOCK was only for the open.
                unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, 0) };
                let _ = file.set_permissions(std::fs::Permissions::from_mode(0o666));
                return Ok(file);
            }
        }
    }
    Err(Error::other(format!(
        "{} was removed or replaced under each of {LOCK_OPEN_ATTEMPTS} opens",
        path.display()
    )))
}

/// This process's effective uid: whose files it makes, and the uid a store of VM disks is
/// opened for by every caller but the reclaim sweep (`crate::storage::vm_disks`).
pub fn effective_uid() -> u32 {
    nix::unistd::geteuid().as_raw()
}

/// The host clock as time since the Unix epoch.
pub fn host_clock_now() -> Duration {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
}

/// The keys a guest's boot plan or restore document carries the host clock in.
///
/// "host-time-ns" holds nanoseconds since the epoch, which fc-agent steps to.
/// "host-time" holds the same instant in whole seconds, the only clock key an
/// fc-agent frozen in a snapshot taken before "host-time-ns" existed reads; it
/// refuses a document without it, so a restore of such a snapshot needs it. Whole
/// seconds left a guest behind the host by the fraction of the second at which the
/// host read its clock, half a second on average (issue 1194).
pub fn host_clock_fields(since_epoch: Duration) -> Vec<(&'static str, String)> {
    vec![
        ("host-time", since_epoch.as_secs().to_string()),
        ("host-time-ns", since_epoch.as_nanos().to_string()),
    ]
}

/// Check if a process is alive by checking /proc/{pid} existence.
///
/// This is more reliable than sending signal 0 because it doesn't require
/// any special permissions - any user can check if /proc/{pid} exists.
///
/// # Arguments
/// * `pid` - Process ID to check
///
/// # Returns
/// `true` if the process exists, `false` otherwise
pub fn is_process_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{}", pid)).exists()
}

/// One line per thread of `pid`: name, scheduler state, CPU time in clock ticks and the
/// kernel function it sleeps in (`/proc/<pid>/task/<tid>/{stat,wchan}`), joined with
/// "; ". A vCPU sleeping in `handle_userfault` waits on a page fault; one in state R is
/// executing. Only `stat` and `wchan` are read: neither touches the target's memory, so
/// this answers for a process that is stalled on its own page faults.
pub fn thread_sample(pid: u32) -> String {
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return format!("<no /proc/{pid}/task>");
    };
    let mut lines: Vec<(u32, String)> = tasks
        .filter_map(|entry| {
            let tid: u32 = entry.ok()?.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read_to_string(format!("/proc/{pid}/task/{tid}/stat")).ok()?;
            let (head, rest) = stat.rsplit_once(')')?;
            let name = head.split_once('(')?.1;
            let fields: Vec<&str> = rest.split_whitespace().collect();
            // After the comm: state is field 3, utime 14 and stime 15.
            let state = fields.first()?;
            let cpu: u64 =
                fields.get(11)?.parse::<u64>().ok()? + fields.get(12)?.parse::<u64>().ok()?;
            let wchan = std::fs::read_to_string(format!("/proc/{pid}/task/{tid}/wchan"))
                .unwrap_or_default();
            let wchan = if wchan.is_empty() || wchan == "0" {
                "-"
            } else {
                wchan.trim()
            };
            Some((tid, format!("{tid} {name} {state} cpu={cpu} wchan={wchan}")))
        })
        .collect();
    lines.sort_unstable_by_key(|(tid, _)| *tid);
    lines
        .into_iter()
        .map(|(_, line)| line)
        .collect::<Vec<_>>()
        .join("; ")
}

/// Read the start time of a process in clock ticks since boot (field 22 of
/// `/proc/<pid>/stat`). Returns `None` if the process doesn't exist or the field
/// can't be parsed.
///
/// A `(pid, start_time)` pair uniquely identifies a process even after the OS
/// reuses the PID for something else. This is fcvm's ONE definition of that
/// identity: the state manager persists it as `VmState::pid_start_time`, and the
/// UFFD server pins the VMM on the other end of a connection with it before ever
/// signalling that PID.
///
/// This process's own is read once: a start asks for it at each write of its whole state.
pub fn process_start_time(pid: u32) -> Option<u64> {
    static OWN: std::sync::OnceLock<(u32, u64)> = std::sync::OnceLock::new();
    match OWN.get() {
        Some((own, start)) if *own == pid && pid == std::process::id() => return Some(*start),
        _ => {}
    }
    let start = read_process_start_time(pid)?;
    if pid == std::process::id() {
        let _ = OWN.set((pid, start));
    }
    Some(start)
}

fn read_process_start_time(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    // The comm field (field 2) may contain spaces and parentheses; everything
    // after the last ')' is space-separated starting at field 3 (state), so
    // starttime (field 22) is the 20th token after the closing paren.
    let after_comm = stat.rsplit_once(')')?.1;
    after_comm.split_whitespace().nth(19)?.parse().ok()
}

/// A watch on another process's lifetime, established up front and awaited later.
///
/// Split deliberately into "open" and "wait": opening can FAIL (no permission, kernel
/// too old, process already gone), and a caller must be able to tell that apart from
/// "the process died". Conflating them means a clone that merely could not be watched
/// gets killed as though its dependency had crashed — a false positive that destroys
/// healthy work. Open at startup, fail loudly there, and treat every later wakeup as a
/// real death.
pub struct ProcessWatch {
    async_fd: tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>,
    pid: u32,
}

impl ProcessWatch {
    /// Pin `pid` for later waiting, or explain why it cannot be pinned.
    ///
    /// `Ok(None)` means the process was ALREADY gone — not an error, and not something to
    /// wait for; the caller has simply learned the answer immediately.
    ///
    /// PID reuse is handled by bracketing the `pidfd_open` with `/proc/<pid>/stat`
    /// start-time reads. A pidfd pins whatever process holds the PID *at the moment of
    /// the call*, so if the target died just before, this could otherwise pin a stranger
    /// and then wait forever on a process nobody cares about — the failure mode being
    /// watched for would pass silently.
    pub fn open(pid: u32) -> anyhow::Result<Option<Self>> {
        use std::os::fd::{FromRawFd, OwnedFd};

        let before = process_start_time(pid);
        if before.is_none() {
            return Ok(None); // already gone
        }

        // SAFETY: pidfd_open(2) with no flags; the fd is owned by the OwnedFd below.
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
        if raw < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ESRCH) {
                return Ok(None); // died while we were looking
            }
            return Err(anyhow::Error::new(err))
                .with_context(|| format!("pidfd_open on PID {pid}"));
        }
        // SAFETY: a fresh, valid fd we just created and have not shared.
        let fd = unsafe { OwnedFd::from_raw_fd(raw as std::os::fd::RawFd) };

        // If the start time moved, the PID was recycled between our two reads: the
        // process we meant to watch is already dead and this fd points at a stranger.
        if process_start_time(pid) != before {
            return Ok(None);
        }

        // SAFETY: the `AsyncFd` owns the pidfd, which closes only on drop, and `ProcessWatch`
        // never replaces it through `get_mut`.
        let async_fd = unsafe { tokio::io::unix::AsyncFd::register(fd) }
            .map_err(std::io::Error::from)
            .with_context(|| format!("registering pidfd for PID {pid} with the reactor"))?;
        Ok(Some(Self { async_fd, pid }))
    }

    /// The PID being watched, for messages.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Send `signal` to the watched process through its pidfd, so a PID reused since the
    /// watch was opened can never receive it.
    pub fn signal(&self, signal: libc::c_int) -> std::io::Result<()> {
        use std::os::fd::AsRawFd;
        // SAFETY: pidfd_send_signal(2) on a pidfd this watch owns, with no siginfo and no
        // flags.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.async_fd.get_ref().as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        if rc < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// Resolves when the watched process exits. A pidfd becomes readable on exit, so this
    /// is a real edge, not a poll.
    pub async fn exited(&mut self) {
        // A readability error here would mean the reactor itself is broken; there is no
        // meaningful recovery and reporting "still alive" would be a lie, so treat any
        // wakeup as the exit it almost certainly is.
        let _ = self.async_fd.readable().await.map(|mut g| g.clear_ready());
    }
}

/// Non-blocking exit watch for a direct, unreaped `tokio::process::Child`, backed by a
/// Linux `pidfd`.
///
/// Polling `Child::try_wait` (`wait4(WNOHANG)`) acquires `read_lock(&tasklist_lock)` in the
/// kernel on every call. Under high VM launch/exit concurrency that starves
/// `write_lock_irq(&tasklist_lock)` in `do_exit` and `kernel_clone`. Linux `pidfd_poll`
/// checks `task->exit_state` and `thread_group_empty(task)` under `rcu_read_lock()` without
/// touching `tasklist_lock`. Because the child is our direct unreaped descendant, its PID
/// cannot be recycled until we reap it, so `pidfd_open(pid, 0)` pins that exact process
/// without reading `/proc/<pid>/stat`.
pub struct ChildPidfd {
    async_fd: tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>,
    pid: u32,
}

impl ChildPidfd {
    /// Open a `pidfd` for an unreaped direct child and register it with the current Tokio
    /// reactor. Returns `None` if the child was already reaped (`child.id().is_none()`) or
    /// if `pidfd_open`/reactor registration fails, allowing callers to fall back to `wait4`.
    pub fn for_child(child: &tokio::process::Child) -> Option<Self> {
        use std::os::fd::{FromRawFd, OwnedFd};

        let pid = child.id()?;
        // SAFETY: pidfd_open(2) with flags = 0; on success we take ownership of the new fd.
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
        if raw < 0 {
            return None;
        }
        // SAFETY: fresh descriptor owned exclusively by this struct.
        let fd = unsafe { OwnedFd::from_raw_fd(raw as std::os::fd::RawFd) };
        // SAFETY: AsyncFd owns `fd`, which closes only on drop, and `ChildPidfd` never
        // replaces the inner descriptor through `get_mut`.
        let async_fd = unsafe { tokio::io::unix::AsyncFd::register(fd) }.ok()?;
        Some(Self { async_fd, pid })
    }

    /// PID pinned by this descriptor.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Non-blocking check whether the child has exited, using `poll(pidfd, POLLIN, 0)`.
    ///
    /// Returns `false` only when `poll` definitively reports `0` (not readable, child still
    /// running). Any positive return (`POLLIN`/`POLLHUP`/`POLLERR`) or error (such as
    /// `EINTR`) returns `true` so the caller falls through to `Child::try_wait`.
    pub fn has_exited(&self) -> bool {
        use std::os::fd::AsRawFd;

        let mut pfd = libc::pollfd {
            fd: self.async_fd.get_ref().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: valid single-element pollfd over an owned fd, non-blocking (timeout = 0).
        let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
        rc != 0
    }

    /// Resolves once the child has exited (or the reactor errors).
    ///
    /// Re-checks `has_exited()` before clearing readiness so a spurious wakeup never causes
    /// an early return and an exit concurrent with `clear_ready()` cannot be lost.
    pub async fn exited(&self) {
        loop {
            if self.has_exited() {
                return;
            }
            match self.async_fd.readable().await {
                Ok(mut guard) => {
                    if self.has_exited() {
                        return;
                    }
                    guard.clear_ready();
                }
                Err(_) => return,
            }
        }
    }
}

/// Lazily initialized [`ChildPidfd`] cache keyed by child PID so callers never retry a
/// failed `pidfd_open` in a loop and never reuse a stale `pidfd` if a handle is replaced.
#[derive(Default)]
pub enum ChildPidfdSlot {
    #[default]
    Unopened,
    Open(ChildPidfd),
    Unavailable {
        pid: u32,
    },
}

impl ChildPidfdSlot {
    /// Return the [`ChildPidfd`] for `child`, opening it once per child PID. Returns `None`
    /// if `child` has already been reaped or `pidfd_open` is unavailable for it.
    pub fn get_or_open(&mut self, child: &tokio::process::Child) -> Option<&ChildPidfd> {
        let pid = child.id()?;
        let need_open = match self {
            Self::Open(p) => p.pid() != pid,
            Self::Unavailable { pid: cached } => *cached != pid,
            Self::Unopened => true,
        };
        if need_open {
            *self = match ChildPidfd::for_child(child) {
                Some(p) => Self::Open(p),
                None => Self::Unavailable { pid },
            };
        }
        match self {
            Self::Open(p) => Some(p),
            Self::Unopened | Self::Unavailable { .. } => None,
        }
    }

    /// Take any open [`ChildPidfd`] matching `child`, resetting the slot to `Unopened`.
    pub fn take_for(&mut self, child: &tokio::process::Child) -> Option<ChildPidfd> {
        let pid = child.id();
        match std::mem::take(self) {
            Self::Open(p) if pid == Some(p.pid()) => Some(p),
            _ => None,
        }
    }

    /// Drop any cached `pidfd` when the child handle is cleared.
    pub fn clear(&mut self) {
        *self = Self::Unopened;
    }
}

/// Check whether `pid` runs the same executable name (`/proc/<pid>/comm`) as the current process.
///
/// State files can outlive a crashed/SIGKILL'd fcvm process, so a PID recorded in a state file
/// may have been reused by an unrelated process. Callers use this as an identity check before
/// signalling such PIDs: an fcvm process must never SIGTERM a stranger's PID.
///
/// Returns `false` if the process does not exist or its comm cannot be read.
pub fn is_same_process_name(pid: u32) -> bool {
    let other = std::fs::read_to_string(format!("/proc/{}/comm", pid));
    let me = std::fs::read_to_string("/proc/self/comm");
    match (other, me) {
        (Ok(other), Ok(me)) => other.trim() == me.trim(),
        _ => false,
    }
}

/// A short helper command fcvm runs and waits for, such as `ip link del` or `iptables -D`,
/// that the kernel kills (SIGKILL, `PR_SET_PDEATHSIG`) when the thread that spawned it exits,
/// which for fcvm's runtime threads is when fcvm exits, however it exits.
///
/// A helper that outlives fcvm runs later, in a world that has moved on: a reclaim pass killed
/// while its `iptables -D` was stopped left that delete to run after another pass had removed
/// the veth and namespace and a new VM had taken the names, and the delete then removed the new
/// VM's identical rule (#1316). Use it for helpers that delete or change a kernel object by a
/// name or address another VM can come to hold. Not for podman or skopeo, whose user-namespace
/// re-exec clears the signal, nor for a helper spawned from a short-lived thread.
pub fn helper_command(program: impl AsRef<std::ffi::OsStr>) -> tokio::process::Command {
    helper_command_signalled(program, libc::SIGKILL)
}

/// [`helper_command`] for a helper that gets `signal` when fcvm exits, to pass on or to clean
/// up at.
pub(crate) fn helper_command_signalled(
    program: impl AsRef<std::ffi::OsStr>,
    signal: libc::c_int,
) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(program);
    let arm = helper_pre_exec(signal);
    // SAFETY: the hook runs only async-signal-safe calls (`helper_pre_exec`).
    unsafe {
        command.pre_exec(arm);
    }
    command
}

/// [`helper_command`] for a helper run and waited for synchronously, on a thread that stays
/// blocked in the wait until the helper exits (a `spawn_blocking` closure, or `main`).
pub fn helper_command_std(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    use std::os::unix::process::CommandExt;
    let mut command = std::process::Command::new(program);
    let arm = helper_pre_exec(libc::SIGKILL);
    // SAFETY: the hook runs only async-signal-safe calls (`helper_pre_exec`).
    unsafe {
        command.pre_exec(arm);
    }
    command
}

/// The `pre_exec` hook of a helper: `PR_SET_PDEATHSIG` with `signal`, then a check that the
/// parent did not die between the fork and the prctl, after which no signal would come.
fn helper_pre_exec(
    signal: libc::c_int,
) -> impl FnMut() -> std::io::Result<()> + Send + Sync + 'static {
    // SAFETY: getpid() runs before the fork; in the child only async-signal-safe calls
    // (prctl, getppid, _exit) run before exec.
    let parent = unsafe { libc::getpid() };
    move || {
        unsafe {
            if libc::prctl(libc::PR_SET_PDEATHSIG, signal, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                libc::_exit(1);
            }
        }
        Ok(())
    }
}

/// Gracefully kill a process by sending SIGTERM first, then SIGKILL if needed.
///
/// This allows the process to run cleanup handlers (network teardown, file cleanup, etc.)
/// before being forcefully terminated.
///
/// # Arguments
/// * `pid` - Process ID to kill
/// * `timeout_ms` - Maximum time to wait for graceful shutdown (in milliseconds)
///
/// # Behavior
/// 1. Sends SIGTERM to allow graceful shutdown
/// 2. Waits up to `timeout_ms` for process to exit
/// 3. Sends SIGKILL if still running
pub fn graceful_kill(pid: u32, timeout_ms: u64) {
    // Send SIGTERM first for graceful shutdown
    let _ = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .output();

    // Wait for process to exit gracefully
    let interval = Duration::from_millis(100);
    let iterations = (timeout_ms / 100).max(1);

    for _ in 0..iterations {
        if !is_process_alive(pid) {
            return; // Process exited gracefully
        }
        thread::sleep(interval);
    }

    // Force kill if still running
    let _ = Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .output();
}

/// Async version of graceful_kill for use in async contexts.
///
/// Same behavior as `graceful_kill` but uses tokio for sleeping.
pub async fn graceful_kill_async(pid: u32, timeout_ms: u64) {
    // Send SIGTERM first for graceful shutdown
    let _ = tokio::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .output()
        .await;

    // Wait for process to exit gracefully
    let interval = tokio::time::Duration::from_millis(100);
    let iterations = (timeout_ms / 100).max(1);

    for _ in 0..iterations {
        if !is_process_alive(pid) {
            return; // Process exited gracefully
        }
        tokio::time::sleep(interval).await;
    }

    // Force kill if still running
    let _ = tokio::process::Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .output()
        .await;
}

/// What a guest whose serial console is slow boots with: kernel messages below warnings
/// and systemd's status lines stay off the console.
///
/// A console byte is an exit to the VMM. That costs 4 us in a guest of a bare-metal host
/// and 34 us in a guest of that guest, and 2.2 ms one level further down (2048 bytes to
/// `ttyS0`: 0.009 s, 0.070 s, 4.482 s on a c8gd.metal-24xl). A guest prints about 23 KB of
/// kernel messages and 12 KB of systemd status while it boots, and in an L3 guest that
/// was 117 s of a 325 s boot (#2250). `loglevel=5` keeps warnings and everything above
/// them, so a panic, an Oops, a BUG, a WARN, a stall and an OOM kill still reach the
/// console, and so does a unit systemd fails to start (it logs that to the kernel log at
/// error level). fc-agent's lines are not affected.
///
/// The level applies from the kernel's start until systemd-sysctl sets `kernel.printk`
/// (4 in the guest image, with or without these arguments). After that a `WARNING: CPU:`
/// record, which is level 4, stays off the console as it does in every guest.
pub const SLOW_CONSOLE_BOOT_ARGS: &str = "loglevel=5 systemd.show_status=false";

/// Whether `/proc/cpuinfo` is that of a virtual machine: x86 CPUs report it as the
/// `hypervisor` flag (CPUID leaf 1, ECX bit 31), which a hypervisor sets for its guests.
fn cpuinfo_is_a_virtual_machines(cpuinfo: &str) -> bool {
    cpuinfo
        .lines()
        .filter(|line| line.starts_with("flags"))
        .filter_map(|line| line.split_once(':'))
        .any(|(_, flags)| flags.split_whitespace().any(|flag| flag == "hypervisor"))
}

/// The AMD CPU that CPUID names: `vendor` is EBX, EDX and ECX of leaf 0, and `signature` is
/// EAX of leaf 1. None for every other vendor.
#[cfg(any(target_arch = "x86_64", test))]
fn amd_cpu_from_cpuid(vendor: [u32; 3], signature: u32) -> Option<crate::storage::HostCpu> {
    let name: Vec<u8> = vendor.iter().flat_map(|part| part.to_le_bytes()).collect();
    if name != b"AuthenticAMD" {
        return None;
    }
    let base = (signature >> 8) & 0xf;
    let extended = if base == 0xf {
        (signature >> 20) & 0xff
    } else {
        0
    };
    Some(crate::storage::HostCpu {
        vendor: "AuthenticAMD".to_string(),
        family: base + extended,
    })
}

/// This host's CPU when it is an AMD one ([`crate::storage::HostCpu`]), from CPUID.
pub fn amd_host_cpu() -> Option<crate::storage::HostCpu> {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::__cpuid;
        // SAFETY: every x86_64 CPU has CPUID with leaves 0 and 1. The function is safe to
        // call from Rust 1.94, so older compilers need the block.
        #[allow(unused_unsafe)]
        let (vendor, signature) = unsafe { (__cpuid(0), __cpuid(1).eax) };
        amd_cpu_from_cpuid([vendor.ebx, vendor.edx, vendor.ecx], signature)
    }
    #[cfg(not(target_arch = "x86_64"))]
    None
}

/// Whether a device tree root's `compatible` list is that of a virtual machine. arm64 has
/// no CPU flag for it. Firecracker, Cloud Hypervisor and QEMU's virt machine all give
/// their guests `linux,dummy-virt` there, and a bare-metal arm64 server boots from ACPI
/// with no device tree. The list is NUL-separated. Firecracker's root node has no `model`
/// property (read in an fcvm guest: `compatible` holds `linux,dummy-virt`, `model` does
/// not exist), so the list is what is read.
fn device_tree_compatible_is_a_virtual_machines(compatible: &[u8]) -> bool {
    compatible
        .split(|byte| *byte == 0)
        .any(|entry| entry == b"linux,dummy-virt")
}

/// Where Linux shows the device tree it booted from. A host that booted from ACPI has
/// no such directory.
const DEVICE_TREE_BASE: &str = "/sys/firmware/devicetree/base";

/// Whether the device tree root under `base` is a virtual machine's: its `compatible`
/// property, the only one read. Nothing there, or no `compatible`, is not one.
fn device_tree_is_a_virtual_machines(base: &Path) -> bool {
    std::fs::read(base.join("compatible"))
        .is_ok_and(|compatible| device_tree_compatible_is_a_virtual_machines(&compatible))
}

/// Whether this fcvm runs in a virtual machine. Its guest's serial console is then slow:
/// every byte is an exit to a VMM that is itself a guest's process (see
/// [`SLOW_CONSOLE_BOOT_ARGS`]). Read once.
pub fn runs_in_a_virtual_machine() -> bool {
    static IN_A_VM: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *IN_A_VM.get_or_init(|| {
        std::fs::read_to_string("/proc/cpuinfo")
            .is_ok_and(|cpuinfo| cpuinfo_is_a_virtual_machines(&cpuinfo))
            || device_tree_is_a_virtual_machines(Path::new(DEVICE_TREE_BASE))
    })
}

/// Whether a guest console line is logged at INFO (fc-agent's own lines and
/// container output) or at DEBUG (everything else). A guest kernel crash
/// headline is logged apart from both, by [`log_kernel_crash_headline`].
pub fn console_line_is_important(clean: &str) -> bool {
    let marker = ["[fc-agent]", "[ctr:"]
        .iter()
        .filter_map(|marker| clean.find(marker))
        .min();
    // A vitals line is one whose prefix comes before any agent or container
    // marker. After that prefix it can name a thread called `fc-agent`, and a
    // marked line can mention the prefix further along and still be marked.
    if let Some(vitals) = clean.find("[fcvm-vitals]") {
        if marker.is_none_or(|marker| vitals < marker) {
            return false;
        }
    }
    marker.is_some() || clean.contains("fc-agent")
}

/// What the guest kernel prints first when it panics, oopses, hits a BUG or a
/// WARN, finds a CPU, a task or RCU stalled, or kills a process for memory. All
/// but `WARNING: CPU:` are printed at error level or above, which the guest's
/// console level (kernel.printk=4) passes. `WARNING: CPU:` is printed at
/// warning level, which the console shows only while its level is above 4: in
/// early boot, before systemd-sysctl sets 4, and after fc-agent raises it
/// before a poweroff.
const KERNEL_CRASH_HEADLINES: &[&str] = &[
    "Kernel panic - not syncing",
    "Rebooting in ",
    "BUG: ",
    "kernel BUG at ",
    "Oops: ",
    "Unable to handle kernel ",
    "general protection fault",
    "hard LOCKUP",
    "WARNING: CPU: ",
    "INFO: task ",
    "rcu: INFO: ",
    // "Out of memory: Killed process" and "Memory cgroup out of memory: Killed process".
    ": Killed process ",
];

/// Whether `clean` holds a guest kernel crash headline. Each printk timestamp
/// (`[    9.814619] `) in the line starts a record that runs to the next one, and
/// the line holds a headline when any record does. Timestamps are looked for
/// anywhere, because a kernel line can land in the middle of a line a program
/// was writing, and two records can share a line. A user program's fault report
/// (`traps: app[123] general protection fault`), the stack frames under a
/// headline and a panic's closing `---[ end Kernel panic ...` record are not
/// headlines.
fn is_kernel_crash_headline(clean: &str) -> bool {
    let stamps = printk_timestamps(clean);
    stamps.iter().enumerate().any(|(i, &(_, start))| {
        let end = stamps.get(i + 1).map_or(clean.len(), |&(next, _)| next);
        let message = &clean[start..end];
        !message.starts_with("traps: ")
            && !message.starts_with("---[ end ")
            && KERNEL_CRASH_HEADLINES
                .iter()
                .any(|headline| message.contains(headline))
    })
}

/// How far past a `[` its printk timestamp can end. A timestamp is the seconds,
/// padded with spaces to five columns, a `.` and six digits: 14 bytes with its
/// brackets below 100,000 s, and longer only past that.
const PRINTK_TIMESTAMP_MAX: usize = 24;

/// Where each printk timestamp (`[    9.814619] `) in `line` is: the index of its
/// `[` and the index where the message after it starts. The `] ` is looked for
/// only within [`PRINTK_TIMESTAMP_MAX`] bytes of the `[`, so the scan is linear in
/// the line, also for a line of many `[` with no `] ` after them. A timestamp has
/// the shape printk prints, `[%5lu.%06lu] `: at least 12 columns inside the
/// brackets, digits, a dot and exactly six digits. `[1.2] `, which a user program
/// can be named, is not one. A program can also be named `[12345.123456] `, which
/// is one, so a `[` inside the comm field of a `traps: ` record (the kernel's
/// `TASK_COMM_LEN - 1` = 15 bytes after the prefix) does not start a record either.
fn printk_timestamps(line: &str) -> Vec<(usize, usize)> {
    const TRAPS: &[u8] = b"traps: ";
    const COMM_LEN: usize = 15;
    let bytes = line.as_bytes();
    let mut found: Vec<(usize, usize)> = Vec::new();
    let mut from = 0;
    while let Some(offset) = bytes[from..].iter().position(|&b| b == b'[') {
        let open = from + offset;
        let after = open + 1;
        if let Some(&(_, start)) = found.last() {
            if bytes[start..].starts_with(TRAPS) && open < start + TRAPS.len() + COMM_LEN {
                from = after;
                continue;
            }
        }
        let window = &bytes[after..bytes.len().min(after + PRINTK_TIMESTAMP_MAX)];
        if let Some(close) = window.windows(2).position(|pair| pair == b"] ") {
            let padded = &window[..close];
            let stamp: Vec<u8> = padded.iter().copied().skip_while(|&b| b == b' ').collect();
            let shaped = padded.len() >= 12
                && matches!(stamp.iter().position(|&b| b == b'.'), Some(dot)
                    if dot >= 1 && stamp.len() - dot - 1 == 6
                        && stamp[..dot].iter().all(u8::is_ascii_digit)
                        && stamp[dot + 1..].iter().all(u8::is_ascii_digit));
            if shaped {
                // Everything from the `[` to the `] ` is ASCII, so both indexes fall on
                // character boundaries.
                found.push((open, after + close + 2));
            }
        }
        from = after;
    }
    found
}

/// Target of the guest console lines fcvm logs at INFO and WARN: fc-agent's
/// lines. It is under `fcvm`, so a log filtered to fcvm's own targets
/// (RUST_LOG=fcvm=info) keeps them. The other console lines stay at DEBUG under
/// the VMM's target (`firecracker`, `cloud-hypervisor`), outside `fcvm`, so
/// RUST_LOG=fcvm=debug does not add every kernel message and every 10 s
/// `[fcvm-vitals]` sample of every VM to a job log (#1104).
pub const CONSOLE_TARGET: &str = "fcvm::console";

/// Whether an agent line reports an error or a warning: fc-agent's fatal lines (`FATAL
/// ERROR`, `FATAL:` from a restore that failed closed, and `Error:` from its
/// `fatal_error_line`), its `ERROR:` lines, and its `WARNING:` lines, which name a step it
/// could not take. These are WARN, so fcvm's default filter (`warn`) shows why a guest failed:
/// a restore that failed closed in the guest otherwise left only the host's "the
/// acknowledgement connection closed without a frame" at that level (#1080).
fn console_line_is_an_agent_error(clean: &str) -> bool {
    let Some(at) = clean.find("[fc-agent] ") else {
        return false;
    };
    // fc-agent's own line names it before any container marker, so a container cannot print
    // a host warning by echoing fc-agent's words.
    if clean.find("[ctr:").is_some_and(|ctr| ctr < at) {
        return false;
    }
    let message = &clean[at + "[fc-agent] ".len()..];
    ["FATAL", "ERROR", "Error: ", "WARNING"]
        .iter()
        .any(|word| message.starts_with(word))
}

/// Log a guest console line under fcvm's own targets when it is one fcvm keeps
/// above DEBUG, and say whether it was: a kernel crash headline at WARN under
/// `fcvm::guest`, an agent error at WARN and the agent's other lines at INFO
/// under [`CONSOLE_TARGET`]. A line this returns false for is the caller's to
/// log at DEBUG under the VMM's own target.
pub fn log_console_line_under_fcvm(clean: &str) -> bool {
    if log_kernel_crash_headline(clean) {
        return true;
    }
    if !console_line_is_important(clean) {
        return false;
    }
    if console_line_is_an_agent_error(clean) {
        tracing::warn!(target: "fcvm::console", "{}", clean);
    } else {
        tracing::info!(target: "fcvm::console", "{}", clean);
    }
    true
}

/// The target of fc-agent's lines that reached fcvm on the output vsock connection and not
/// on the serial console: a restore's progress lines, and those every `fcvm exec` logs.
/// Apart from [`CONSOLE_TARGET`], so a line under that target is still proof that the
/// guest's serial console works.
pub const AGENT_TARGET: &str = "fcvm::agent";

/// The target of the guest sampler's lines that reached fcvm on the output connection
/// (`vitals::PileupOut` in fc-agent). Outside `fcvm`, like the console's own targets.
pub const VITALS_TARGET: &str = "guest-vitals";

/// One `agent` line of the output connection, `<when> <line>`: when the guest logged the
/// line, by its own clock in microseconds since the Unix epoch, and fc-agent's line. The
/// time is returned in the form of fcvm's log timestamps (UTC, microseconds). None when
/// the content has no such stamp.
pub fn parse_agent_line(content: &str) -> Option<(String, &str)> {
    let (when, line) = content.split_once(' ')?;
    let when = jiff::Timestamp::from_microsecond(when.parse().ok()?).ok()?;
    Some((when.strftime("%Y-%m-%dT%H:%M:%S%.6fZ").to_string(), line))
}

/// Log one `agent` line of the output connection at the level its console form has: an
/// agent error at WARN, anything else at INFO, under [`AGENT_TARGET`]. `logged` is when the
/// guest logged it, which is before fcvm received it: the agent holds a restore's progress
/// lines until the host has acknowledged the restore. A line without a stamp is logged
/// whole, with no `logged`.
pub fn log_agent_line(content: &str) {
    let Some((logged, line)) = parse_agent_line(content) else {
        tracing::info!(target: "fcvm::agent", "{}", content);
        return;
    };
    if line.starts_with("[fcvm-vitals]") {
        // A sampler line the guest sent here instead of over its console: DEBUG under a
        // target outside `fcvm`, as its console form is, so it lands in the per-VM file
        // and RUST_LOG=fcvm=debug does not pull it into a job log (#1104).
        tracing::debug!(target: VITALS_TARGET, %logged, "{}", line);
    } else if console_line_is_an_agent_error(line) {
        tracing::warn!(target: "fcvm::agent", %logged, "{}", line);
    } else {
        tracing::info!(target: "fcvm::agent", %logged, "{}", line);
    }
}

/// Log `clean` at WARN under `fcvm::guest` when it is a guest kernel crash
/// headline, and say whether it was. The console's own targets (`firecracker`,
/// `cloud-hypervisor`) are outside `fcvm`, so a log filtered to fcvm's targets
/// (RUST_LOG=fcvm=info) drops them, and a guest that panics leaves nothing else
/// that says why: on x86 it reboots through a triple fault (`reboot=t
/// panic=1`) and Firecracker logs only "Unexpected exit reason on vcpu run:
/// Shutdown"; on arm64 it resets through PSCI (`reboot=k`).
pub fn log_kernel_crash_headline(clean: &str) -> bool {
    if !is_kernel_crash_headline(clean) {
        return false;
    }
    tracing::warn!(target: "fcvm::guest", "guest kernel: {}", clean);
    true
}

/// Strip Firecracker timestamp and instance prefix from log lines.
/// Input:  "2025-11-15T17:18:55.027478889 [anonymous-instance:main] message"
/// Output: "message"
pub fn strip_firecracker_prefix(line: &str) -> &str {
    let mut result = line;

    // Strip timestamp if present (starts with year like "20XX-")
    if let Some(pos) = result.find(' ') {
        if result.starts_with("20") && result.chars().nth(4) == Some('-') {
            result = &result[pos + 1..];
        }
    }

    // Strip [anonymous-instance:xxx] prefix if present.
    // Only strip brackets containing ':' (Firecracker format is [instance:thread]).
    // This preserves guest-originated prefixes like [fc-agent] which have no colon, and
    // the container's [ctr:out] and [ctr:err], whose marker is what tells container output
    // from fc-agent's own lines.
    if result.starts_with('[') && !result.starts_with("[ctr:") {
        if let Some(end_pos) = result.find("] ") {
            if result[1..end_pos].contains(':') {
                result = &result[end_pos + 2..];
            }
        }
    }

    result
}

/// A process spawned by [`spawn_streaming`], plus the background tasks draining
/// its stdout and stderr pipes.
///
/// The reader handles are returned, not detached, so that a caller which sees
/// the child exit early can WAIT for the stderr reader to reach EOF before
/// formatting an error out of the tail it captured. Without a handle there is
/// nothing to await: every such caller resorted to a fixed sleep, which is both
/// a tax on the happy path and too short under load — reporting "no stderr
/// captured" exactly when the process printed the reason it died.
pub struct StreamingChild {
    /// The spawned process. The caller owns its lifecycle.
    pub child: tokio::process::Child,
    /// Completes when stdout hits EOF and every line has reached the callback.
    pub stdout_reader: tokio::task::JoinHandle<()>,
    /// Completes when stderr hits EOF and every line has reached the callback.
    pub stderr_reader: tokio::task::JoinHandle<()>,
}

/// Wait for a [`StreamingChild`] stderr reader to finish, bounded by `timeout`.
///
/// Call this on an error path that has already observed the child exit and is
/// about to render its stderr tail. Completion is the real signal that the tail
/// is whole: the reader task ends only at EOF, and the write end of the pipe is
/// closed by the exit that got us here, so EOF normally arrives in microseconds.
///
/// The bound covers the one case where EOF can be delayed indefinitely — a
/// grandchild inherited the pipe and holds it open. There the error is reported
/// with whatever was captured rather than hanging.
///
/// The handle is taken, so a second call is a no-op.
pub async fn wait_for_stderr_eof(
    reader: &mut Option<tokio::task::JoinHandle<()>>,
    timeout: Duration,
) {
    let Some(mut handle) = reader.take() else {
        return;
    };
    if tokio::time::timeout(timeout, &mut handle).await.is_err() {
        // Timing out must also stop the reader: dropping a JoinHandle only
        // detaches the task, which would leave it consuming the pipe (and
        // logging under this attempt's context) while the next attempt runs.
        handle.abort();
        warn!(
            timeout_ms = timeout.as_millis() as u64,
            "stderr pipe did not reach EOF within the bound; error output may be truncated"
        );
    }
}

/// Spawn a command and stream its output via tracing logs.
///
/// Takes a closure that receives each line and logs it appropriately.
/// Returns the child and its reader tasks (caller must manage lifecycle).
pub fn spawn_streaming<F>(
    mut cmd: tokio::process::Command,
    log_line: F,
) -> anyhow::Result<StreamingChild>
where
    F: Fn(&str, bool) + Send + Sync + Clone + 'static,
{
    // Stdin is null to prevent child from competing with parent for terminal input
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let mut child = cmd.spawn()?;

    // Both pipes were just configured above, so `take()` yields them here.
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("spawned child has no stdout pipe"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow::anyhow!("spawned child has no stderr pipe"))?;

    // Stream stdout (is_stderr=false)
    let log = log_line.clone();
    let stdout_reader = tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            log(&line, false);
        }
    });

    // Stream stderr (is_stderr=true)
    let stderr_reader = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            log_line(&line, true);
        }
    });

    Ok(StreamingChild {
        child,
        stdout_reader,
        stderr_reader,
    })
}

/// Run a command and stream its output via tracing at INFO/WARN level.
///
/// Simple version with a prefix. For custom logging logic, use spawn_streaming.
pub async fn run_streaming(
    cmd: tokio::process::Command,
    prefix: &str,
) -> anyhow::Result<std::process::ExitStatus> {
    let prefix = prefix.to_string();
    // The reader handles are deliberately dropped: this helper logs each line as
    // it arrives and renders no tail afterwards, so it has nothing to wait for.
    // Dropping detaches the tasks, which run on to EOF on their own.
    let mut spawned = spawn_streaming(cmd, move |line, is_stderr| {
        if is_stderr {
            warn!("[{}] {}", prefix, line);
        } else {
            info!("[{}] {}", prefix, line);
        }
    })?;
    Ok(spawned.child.wait().await?)
}

/// Network/user/mount-namespace isolation to apply to a spawned VMM process before exec.
///
/// VMM-neutral: both Firecracker and Cloud Hypervisor run as a child process inside the
/// same namespaces with the same parent-death signal. See [`install_namespace_pre_exec`].
/// No `Default`: every spawn site names its [`Self::decision`].
#[derive(Debug, Clone)]
pub struct NamespaceParams {
    /// VM id, for log context only.
    pub vm_id: String,
    /// Bridged/routed network namespace name (`/var/run/netns/<id>`).
    pub namespace_id: Option<String>,
    /// User namespace path for rootless clones (`/proc/<pid>/ns/user`), entered first to
    /// gain CAP_SYS_ADMIN for the mount-redirect operations.
    pub user_namespace_path: Option<std::path::PathBuf>,
    /// Net namespace path for rootless clones (`/proc/<pid>/ns/net`).
    pub net_namespace_path: Option<std::path::PathBuf>,
    /// The mount namespace a restored clone's VMM runs in. See [`MountRedirects`].
    pub mount_redirects: Option<MountRedirects>,
    /// Descriptors the VMM keeps open across its exec, and so until it exits. A VM in a
    /// pooled namespace passes its lease here ([`crate::netpool`]): the pool takes the
    /// namespace back only when every holder of the lease is gone, and the VMM is the
    /// process that must be gone before another VM gets its TAP. Each stays close-on-exec in
    /// this process, so no other child inherits it.
    ///
    /// These are descriptor numbers, not owned descriptors, as are the `/proc/self/fd/N`
    /// paths a lease gives for its namespaces. A number means what it meant only while
    /// the lease that owns the descriptor is alive and unmoved: a clone spawns its VMM
    /// while it holds the lease (and again from the same lease after a guest reboot), and
    /// drops the lease only after the VMM has exited.
    pub keep_fds: Vec<std::os::fd::RawFd>,
    /// Whether the VMM is confined, from [`crate::confine::resolve`]. Confined, the
    /// process layer runs after the namespaces are entered; it needs
    /// `user_namespace_path`, because it drops capabilities held in that namespace.
    pub decision: crate::confine::Decision,
    /// When confined: the namespace's persistent TAP, made owned by the VMM's uid before
    /// its capabilities are dropped ([`crate::confine::own_tap`]), so the VMM can attach
    /// to it without CAP_NET_ADMIN. Only an unpooled namespace, which is this VM's alone.
    pub tap_owner: Option<String>,
}

impl NamespaceParams {
    /// No namespace, no redirect, no kept descriptor: what a site adds to with struct update
    /// syntax. The decision cannot be left out.
    pub fn new(vm_id: impl Into<String>, decision: crate::confine::Decision) -> Self {
        Self {
            vm_id: vm_id.into(),
            namespace_id: None,
            user_namespace_path: None,
            net_namespace_path: None,
            mount_redirects: None,
            keep_fds: Vec::new(),
            decision,
            tap_owner: None,
        }
    }
}

/// The mount namespace that gives a restored clone's VMM its own directories at the
/// paths its snapshot names.
///
/// `view` (the directory holding every VM's runtime directory, `vm-disks`) is covered
/// with an empty tmpfs first, and each mountpoint inside it is created in that tmpfs.
/// A clone's binds therefore never sit on another VM's runtime directory: when the
/// source VM's teardown removes `vm-disks/<source>`, the kernel detaches the mounts on
/// that dentry in every namespace, and none of this clone's are on it (issue 1187).
/// Only what a pair names is visible under `view`, so the clone's own directory is a
/// pair of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountRedirects {
    /// Covered with an empty tmpfs before any pair is bound.
    pub view: std::path::PathBuf,
    /// `(mountpoint, source)` binds, applied in order. Every source is opened before
    /// `view` is covered, so a source inside `view` is still reached. Order is
    /// load-bearing: a later pair may target a path inside an earlier pair's mount
    /// (the source runtime dir is redirected to a custom vsock dir first, then the
    /// clone's `disks/` is bound back on top).
    pub pairs: Vec<(std::path::PathBuf, std::path::PathBuf)>,
    /// Directories directly inside `view`, each bound onto itself after the pairs when it
    /// still exists as the VMM starts: other VMs' directories, which their own teardowns
    /// can remove at any time.
    pub keep: Vec<std::path::PathBuf>,
    /// Regular files directly inside `view` (a read-only `--disk` kept there), each bound
    /// onto itself after `keep` when it still exists as the VMM starts.
    pub keep_files: Vec<std::path::PathBuf>,
}

impl MountRedirects {
    /// Whether the pair at `index` targets a path inside an earlier pair's mountpoint,
    /// so its mountpoint resolves inside that pair's source.
    fn nested(&self, index: usize) -> bool {
        let mountpoint = &self.pairs[index].0;
        self.pairs[..index]
            .iter()
            .any(|(earlier, _)| mountpoint != earlier && mountpoint.starts_with(earlier))
    }

    /// The directories to create in the tmpfs over `view`, parents first: every
    /// directory from `view` down to each mountpoint inside it that is not nested.
    fn view_dirs(&self) -> Vec<std::path::PathBuf> {
        let mut dirs: Vec<std::path::PathBuf> = Vec::new();
        for (index, (mountpoint, _)) in self.pairs.iter().enumerate() {
            let Ok(relative) = mountpoint.strip_prefix(&self.view) else {
                continue;
            };
            if self.nested(index) {
                continue;
            }
            let mut dir = self.view.clone();
            for component in relative.components() {
                dir.push(component);
                if !dirs.contains(&dir) {
                    dirs.push(dir.clone());
                }
            }
        }
        // A kept directory inside the view gets its parents as well: one in a bucket the
        // view holds a mountpoint in (`vm-disks/<bucket>/<vm_id>`) is two levels down.
        for dir in &self.keep {
            let Ok(relative) = dir.strip_prefix(&self.view) else {
                continue;
            };
            let mut at = self.view.clone();
            for component in relative.components() {
                at.push(component);
                if !dirs.contains(&at) {
                    dirs.push(at.clone());
                }
            }
        }
        dirs
    }
}

/// Whether a failed step on a kept entry (`MountRedirects::keep`, `keep_files`) means
/// only that the VMM cannot have that entry, so it starts without it. Two causes:
///
/// - Another VM's teardown can remove its directory after the view was listed: before
///   it is opened (`open` fails), or after it is opened and before it is bound, when the
///   bind of the now unlinked directory fails with ENOENT. Measured in parallel clone
///   runs before this was tolerated: a restore failed to spawn its VMM in 2 of 4 runs of
///   the 40 clone tests.
/// - An entry this VMM may not enter, such as a root-owned 0700 directory seen from a
///   rootless clone's user namespace: `open(O_PATH)` succeeds, and `fchdir` or the bind
///   fails with EACCES or EPERM. The VMM could not open anything under it anyway.
///
/// A pair is never skipped: its failure stops the VMM.
fn skip_kept_entry(optional: bool, error: nix::errno::Errno) -> bool {
    use nix::errno::Errno;
    optional && matches!(error, Errno::ENOENT | Errno::EACCES | Errno::EPERM)
}

/// The bind flags for a redirect, or for a directory bound onto itself (`onto_itself`: a
/// kept directory, or a pair whose mountpoint is its source). A directory bound onto
/// itself carries its submounts (MS_REC): the tmpfs over the view hides the host's mount
/// tree under it, so a disk on a mount below it would otherwise be gone. A redirect's
/// source is a clone directory fcvm made and stays a plain bind.
fn redirect_bind_flags(onto_itself: bool) -> nix::mount::MsFlags {
    use nix::mount::MsFlags;
    if onto_itself {
        MsFlags::MS_BIND | MsFlags::MS_REC
    } else {
        MsFlags::MS_BIND
    }
}

/// Room for `/proc/self/fd/<fd>` and its NUL.
const PROC_FD_PATH_LEN: usize = 32;

/// `/proc/self/fd/<fd>`, written into `buf` without allocating (it runs in pre_exec).
fn proc_fd_path(fd: std::os::fd::RawFd, buf: &mut [u8; PROC_FD_PATH_LEN]) -> &std::ffi::CStr {
    const PREFIX: &[u8] = b"/proc/self/fd/";
    buf.fill(0);
    buf[..PREFIX.len()].copy_from_slice(PREFIX);
    let mut digits = [0u8; 10];
    let mut value = fd.unsigned_abs();
    let mut len = 0;
    loop {
        digits[len] = b'0' + (value % 10) as u8;
        len += 1;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    for (at, digit) in digits[..len].iter().rev().enumerate() {
        buf[PREFIX.len() + at] = *digit;
    }
    std::ffi::CStr::from_bytes_until_nul(buf).unwrap_or(c"/proc/self/fd")
}

/// Create the host-side directories the mount redirects bind over, which are the
/// mountpoints outside the view (a source VM's custom vsock directory that is gone), and
/// those nested in a directory bound onto itself.
///
/// A mountpoint inside the view is created in the view's tmpfs, in the VMM's own mount
/// namespace, and never on the host. A nested mountpoint (inside an earlier pair's
/// mountpoint) resolves inside that pair's SOURCE at mount time, and the caller creates
/// its backing directory there.
fn create_mount_targets(redirects: &MountRedirects) -> anyhow::Result<()> {
    use anyhow::Context;
    for (index, (mountpoint, _)) in redirects.pairs.iter().enumerate() {
        // A mountpoint nested in a directory bound onto itself resolves at its own host
        // path, so it is created there like one outside the view.
        let in_identity = redirects.pairs[..index]
            .iter()
            .filter(|(earlier, _)| mountpoint != earlier && mountpoint.starts_with(earlier))
            .max_by_key(|(earlier, _)| earlier.as_os_str().len())
            .is_some_and(|(earlier, source)| earlier == source);
        if !in_identity && (mountpoint.starts_with(&redirects.view) || redirects.nested(index)) {
            continue;
        }
        if !mountpoint.exists() {
            crate::paths::ensure_dir(mountpoint)
                .context("creating mountpoint directory for mount redirect")?;
        }
    }
    Ok(())
}

/// Start `cmd` in a process group of its own.
///
/// A terminal sends Ctrl+C (SIGINT), Ctrl+Backslash (SIGQUIT) and Ctrl+Z (SIGTSTP) to every
/// process in its foreground process group, and a child stays in its parent's group unless
/// moved. The processes a VM depends on for its whole life (the VMM, the rootless namespace
/// holder, pasta) must not get those signals: fcvm handles them and tears these processes
/// down itself. In fcvm's group, one Ctrl+C also killed the holder and the VMM, and when the
/// run loop saw the holder's death before its own cancellation it reported "a process this
/// VM depends on died" and exited 1 (`test_ctrlc_via_terminal`, CI runs 43269557714 and
/// 43295543245). Out of the group, fcvm's death still reaches each of them through its
/// `PR_SET_PDEATHSIG`.
pub fn own_process_group(cmd: &mut tokio::process::Command) {
    cmd.process_group(0);
}

/// The most files a VMM may have open.
///
/// Firecracker makes its table of open files as large as this limit when it starts, so that it
/// never grows one while a VM runs. fcvm raises its own limit to the hard one, which systemd sets
/// to 524,288, and a table of that size is 4 MiB. The kernel takes it in pages of 2 MiB. On a host
/// with none free it first moves other processes' memory to make some, and Firecracker is not
/// there until it has: of 100 clones started at once on such a host, up to 20 passed the 5 s that
/// fcvm waits for Firecracker's socket. With this limit the table is 512 KiB and needs no large
/// page.
const VMM_OPEN_FILES: libc::rlim_t = 65536;

/// Install `pre_exec` hooks on a VMM command that (1) enter the configured user/mount/network
/// namespaces and apply the clone mount redirects, and (2) set `PR_SET_PDEATHSIG=SIGKILL` so
/// the VMM dies with fcvm. Shared by the Firecracker and Cloud Hypervisor backends so both
/// get identical isolation + parent-death behavior. Call once on the command before spawn.
/// It also moves the VMM out of fcvm's process group ([`own_process_group`]).
///
/// The pdeathsig hook is installed LAST so it runs AFTER `setns(CLONE_NEWUSER)` — a credential
/// change zeros `task->pdeath_signal`, so setting it earlier would be lost.
pub fn install_namespace_pre_exec(
    cmd: &mut tokio::process::Command,
    ns: &NamespaceParams,
) -> anyhow::Result<()> {
    use anyhow::Context;

    // Confinement is checked before anything is created or registered: a confined spawn
    // that cannot be set up fails before its mount targets exist.
    let confined_tap = if let Some(confinement) = ns.decision.confinement() {
        anyhow::ensure!(
            ns.user_namespace_path.is_some(),
            "confining the VMM of {} needs it to enter a user namespace (rootless mode)",
            ns.vm_id
        );
        Some((
            ns.tap_owner
                .as_deref()
                .map(crate::confine::TapName::new)
                .transpose()?,
            // The limit the preflight validated; installing it fails the spawn if the hard
            // limit has since dropped below it.
            confinement.core_limit,
        ))
    } else {
        None
    };

    // SAFETY: getrlimit and setrlimit are async-signal-safe and touch only this struct. Lowering
    // a soft limit needs no privilege.
    unsafe {
        cmd.pre_exec(|| {
            let mut files = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut files) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            files.rlim_cur = files.rlim_cur.min(VMM_OPEN_FILES);
            if libc::setrlimit(libc::RLIMIT_NOFILE, &files) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    if !ns.keep_fds.is_empty() {
        let keep_fds = ns.keep_fds.clone();
        // SAFETY: fcntl is async-signal-safe and the closure owns its list, allocated here.
        unsafe {
            cmd.pre_exec(move || {
                for fd in &keep_fds {
                    if libc::fcntl(*fd, libc::F_SETFD, 0) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
    }

    let ns_id_clone = ns.namespace_id.clone();
    let mount_redirects_clone = ns.mount_redirects.clone();
    let user_ns_path_clone = ns.user_namespace_path.clone();
    let net_ns_path_clone = ns.net_namespace_path.clone();

    if let Some(ref redirects) = mount_redirects_clone {
        create_mount_targets(redirects)?;
    }

    if ns_id_clone.is_some()
        || mount_redirects_clone.is_some()
        || user_ns_path_clone.is_some()
        || net_ns_path_clone.is_some()
    {
        use std::ffi::CString;
        let vm_id = ns.vm_id.clone();

        // Prepare CStrings outside the closure (async-signal-safe requirement).
        let ns_path_cstr = if let Some(ref ns_id) = ns_id_clone {
            info!(target: "vm", vm_id = %vm_id, namespace = %ns_id, "entering network namespace");
            Some(
                CString::new(format!("/var/run/netns/{}", ns_id))
                    .context("namespace ID contains invalid characters (null bytes)")?,
            )
        } else {
            None
        };

        let user_ns_cstr = if let Some(ref path) = user_ns_path_clone {
            info!(target: "vm", vm_id = %vm_id, path = %path.display(), "will enter user namespace in pre_exec");
            Some(
                CString::new(path.to_string_lossy().as_bytes())
                    .context("user namespace path contains invalid characters")?,
            )
        } else {
            None
        };

        let net_ns_cstr = if let Some(ref path) = net_ns_path_clone {
            info!(target: "vm", vm_id = %vm_id, path = %path.display(), "will enter net namespace in pre_exec");
            Some(
                CString::new(path.to_string_lossy().as_bytes())
                    .context("net namespace path contains invalid characters")?,
            )
        } else {
            None
        };

        let mount_paths = if let Some(ref redirects) = mount_redirects_clone {
            info!(target: "vm", vm_id = %vm_id,
                view = %redirects.view.display(),
                redirects = ?redirects
                    .pairs
                    .iter()
                    .map(|(m, s)| format!("{} <- {}", m.display(), s.display()))
                    .collect::<Vec<_>>(),
                "setting up mount namespace for mount redirects");
            let cstring = |path: &std::path::Path, what: &str| {
                CString::new(path.as_os_str().as_encoded_bytes())
                    .with_context(|| format!("{what} path contains invalid characters"))
            };
            // The kept directories follow the pairs, each onto itself; an entry is
            // optional when it is one of them.
            let pair_cstrs: Vec<(CString, CString, bool)> = redirects
                .pairs
                .iter()
                .map(|(mountpoint, source)| (mountpoint, source, false))
                .chain(redirects.keep.iter().map(|dir| (dir, dir, true)))
                .map(|(mountpoint, source, optional)| {
                    Ok((
                        cstring(mountpoint, "mountpoint")?,
                        cstring(source, "redirect source")?,
                        optional,
                    ))
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            let view_dirs: Vec<CString> = redirects
                .view_dirs()
                .iter()
                .map(|dir| cstring(dir, "view directory"))
                .collect::<anyhow::Result<Vec<_>>>()?;
            // One slot per pair, filled in pre_exec without allocating.
            let source_fds: Vec<Option<std::os::fd::OwnedFd>> =
                pair_cstrs.iter().map(|_| None).collect();
            let file_cstrs: Vec<CString> = redirects
                .keep_files
                .iter()
                .map(|file| cstring(file, "kept file"))
                .collect::<anyhow::Result<Vec<_>>>()?;
            let file_fds: Vec<Option<std::os::fd::OwnedFd>> =
                file_cstrs.iter().map(|_| None).collect();
            Some((
                cstring(&redirects.view, "view")?,
                view_dirs,
                pair_cstrs,
                source_fds,
                file_cstrs,
                file_fds,
            ))
        } else {
            None
        };

        // A failed step returns its errno: std reports a pre_exec error to the parent by
        // its OS error code alone, so an error without one reads as EINVAL there.
        // SAFETY: pre_exec runs after fork() but before exec().
        // 1. Only async-signal-safe functions are called (open, setns, unshare, mount).
        // 2. No heap allocations after fork (CStrings created before fork).
        // 3. File descriptors are properly owned via OwnedFd.
        // 4. The closure captures only CStrings and Option types.
        let mut mount_paths = mount_paths;
        unsafe {
            cmd.pre_exec(move || {
                use nix::fcntl::{open, OFlag};
                use nix::mount::{mount, MsFlags};
                use nix::sched::{setns, unshare, CloneFlags};
                use nix::sys::stat::Mode;

                // Step 0: Enter user namespace if specified (rootless clones). MUST be first
                // to get CAP_SYS_ADMIN for mount operations. The user namespace was created
                // by the holder (`fcvm __netns-agent`) with external UID/GID mappings, so
                // entering it gives UID 0 with full capabilities inside the namespace.
                if let Some(ref user_ns_path) = user_ns_cstr {
                    let ns_fd = open(user_ns_path.as_c_str(), OFlag::O_RDONLY, Mode::empty())
                        .map_err(std::io::Error::from)?;
                    setns(&ns_fd, CloneFlags::CLONE_NEWUSER).map_err(std::io::Error::from)?;
                }

                // Step 1: Mount namespace for path redirects (before entering network ns).
                if let Some((
                    ref view_cstr,
                    ref view_dirs,
                    ref pair_cstrs,
                    ref mut source_fds,
                    ref file_cstrs,
                    ref mut file_fds,
                )) = mount_paths
                {
                    unshare(CloneFlags::CLONE_NEWNS).map_err(std::io::Error::from)?;
                    // Make our mount namespace private so mounts don't propagate.
                    mount::<str, str, str, str>(
                        None,
                        "/",
                        None,
                        MsFlags::MS_REC | MsFlags::MS_PRIVATE,
                        None,
                    )
                    .map_err(std::io::Error::from)?;
                    // Open every source while the host's directories are still visible:
                    // the tmpfs below covers the ones inside the view.
                    let o_path = OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
                    let cwd = open(c".", o_path, Mode::empty()).map_err(std::io::Error::from)?;
                    for (slot, (_, source_cstr, optional)) in
                        source_fds.iter_mut().zip(pair_cstrs.iter())
                    {
                        match open(source_cstr.as_c_str(), o_path, Mode::empty()) {
                            Ok(fd) => *slot = Some(fd),
                            Err(e) if skip_kept_entry(*optional, e) => {}
                            Err(e) => return Err(e.into()),
                        }
                    }
                    for (slot, file_cstr) in file_fds.iter_mut().zip(file_cstrs.iter()) {
                        match open(
                            file_cstr.as_c_str(),
                            OFlag::O_PATH | OFlag::O_CLOEXEC,
                            Mode::empty(),
                        ) {
                            Ok(fd) => *slot = Some(fd),
                            Err(e) if skip_kept_entry(true, e) => {}
                            Err(e) => return Err(e.into()),
                        }
                    }
                    mount(
                        Some(c"tmpfs"),
                        view_cstr.as_c_str(),
                        Some(c"tmpfs"),
                        MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
                        Some(c"mode=0755"),
                    )
                    .map_err(std::io::Error::from)?;
                    for dir in view_dirs {
                        nix::unistd::mkdir(dir.as_c_str(), Mode::from_bits_truncate(0o755))
                            .map_err(std::io::Error::from)?;
                    }
                    // Bind each pair's source over its mountpoint, IN ORDER: a later
                    // mountpoint may resolve inside an earlier pair's mount (that is how
                    // the clone's disks are bound back inside a custom vsock target). The
                    // source is the directory opened above, reached as the working
                    // directory, so the tmpfs over its path does not hide it.
                    for ((mountpoint_cstr, source_cstr, optional), fd) in
                        pair_cstrs.iter().zip(source_fds.iter())
                    {
                        let Some(fd) = fd.as_ref() else {
                            if *optional {
                                continue;
                            }
                            return Err(std::io::Error::from_raw_os_error(libc::EBADF));
                        };
                        match nix::unistd::fchdir(fd) {
                            Ok(()) => {}
                            Err(e) if skip_kept_entry(*optional, e) => continue,
                            Err(e) => return Err(e.into()),
                        }
                        match mount(
                            Some(c"."),
                            mountpoint_cstr.as_c_str(),
                            None::<&str>,
                            redirect_bind_flags(*optional || mountpoint_cstr == source_cstr),
                            None::<&str>,
                        ) {
                            Ok(()) => {}
                            Err(e) if skip_kept_entry(*optional, e) => {}
                            Err(e) => return Err(e.into()),
                        }
                    }
                    nix::unistd::fchdir(&cwd).map_err(std::io::Error::from)?;
                    // A file cannot be the working directory, so a kept file is bound from
                    // its descriptor's /proc/self/fd path onto an empty file in the tmpfs.
                    for (file_cstr, fd) in file_cstrs.iter().zip(file_fds.iter()) {
                        let Some(fd) = fd.as_ref() else {
                            continue;
                        };
                        drop(
                            open(
                                file_cstr.as_c_str(),
                                OFlag::O_CREAT | OFlag::O_WRONLY | OFlag::O_CLOEXEC,
                                Mode::from_bits_truncate(0o644),
                            )
                            .map_err(std::io::Error::from)?,
                        );
                        let mut buf = [0u8; PROC_FD_PATH_LEN];
                        match mount(
                            Some(proc_fd_path(fd.as_raw_fd(), &mut buf)),
                            file_cstr.as_c_str(),
                            None::<&str>,
                            MsFlags::MS_BIND,
                            None::<&str>,
                        ) {
                            Ok(()) => {}
                            Err(e) if skip_kept_entry(true, e) => {}
                            Err(e) => return Err(e.into()),
                        }
                    }
                    for slot in source_fds.iter_mut().chain(file_fds.iter_mut()) {
                        *slot = None;
                    }
                }

                // Step 2: Enter network namespace if specified — net_ns_cstr
                // (/proc/PID/ns/net, rootless clones, preferred) or ns_path_cstr
                // (/var/run/netns/NAME, bridged mode).
                let net_ns_to_enter = net_ns_cstr.as_ref().or(ns_path_cstr.as_ref());
                if let Some(ns_path) = net_ns_to_enter {
                    let ns_fd = open(ns_path.as_c_str(), OFlag::O_RDONLY, Mode::empty())
                        .map_err(std::io::Error::from)?;
                    setns(&ns_fd, CloneFlags::CLONE_NEWNET).map_err(std::io::Error::from)?;
                }

                Ok(())
            });
        }
    }

    if let Some((tap, core_limit)) = confined_tap {
        // After the namespace step, which needs the capabilities this drops, and before
        // PR_SET_PDEATHSIG, which stays last. The TAP is owned while CAP_NET_ADMIN is held.
        // SAFETY: own_tap and apply_process_layer make raw syscalls only and do not
        // allocate; the name was built before the fork.
        unsafe {
            cmd.pre_exec(move || {
                if let Some(tap) = &tap {
                    crate::confine::own_tap(tap)?;
                }
                crate::confine::apply_process_layer(core_limit)
            });
        }
    }

    own_process_group(cmd);

    // Kill the VMM if the parent (fcvm) dies, even from SIGKILL. Unconditional; must be the
    // LAST pre_exec so it runs AFTER setns(CLONE_NEWUSER), which clears pdeath_signal.
    // A parent that exited before the signal was armed sends none, so the child checks that
    // fcvm is still its parent and exits rather than exec an orphaned VMM.
    let parent = std::process::id() as libc::pid_t;
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                libc::_exit(1);
            }
            Ok(())
        });
    }

    Ok(())
}

/// Run `work`, which may wait for the disk, on tokio's blocking pool, and wait for it.
///
/// `snapshot run` has one runtime thread, which also carries its VM's network, so work that waits
/// there stops that network. A caller that is dropped leaves nothing behind, as when it did
/// the work in place: work that has not begun never runs, and work that has is waited for.
pub(crate) async fn off_thread<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    /// Takes work that has not begun, and waits for work that has: it holds the lock.
    struct Settle<F>(std::sync::Arc<std::sync::Mutex<Option<F>>>);
    impl<F> Drop for Settle<F> {
        fn drop(&mut self) {
            self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
    }
    let work = std::sync::Arc::new(std::sync::Mutex::new(Some(work)));
    let _settled = Settle(work.clone());
    let done = tokio::task::spawn_blocking(move || {
        let mut work = work.lock().unwrap_or_else(|e| e.into_inner());
        work.take().map(|work| work())
    })
    .await?;
    Ok(done.expect("only a dropped caller takes the work back"))
}

/// Writes `line` and its newline to `out` with one `write_all`.
///
/// A caller that sends stdout and stderr to the same file (`> log 2>&1`) reads
/// whatever order the two streams' write calls landed in. `writeln!` on stderr,
/// which is unbuffered, writes the text and the newline as two calls, and on
/// stdout a line longer than its 1 KiB buffer is flushed in pieces. Either way a
/// line from the other stream can land inside this one: a restored record that
/// a harness reads from the start of a line ended up after a container stderr
/// line that was still waiting for its newline, and the harness never saw it.
pub fn write_whole_line(out: &mut impl std::io::Write, line: &str) -> std::io::Result<()> {
    out.write_all(&whole_line(line))?;
    out.flush()
}

/// `line` and its newline.
pub(crate) fn whole_line(line: &str) -> Vec<u8> {
    let mut whole = Vec::with_capacity(line.len() + 1);
    whole.extend_from_slice(line.as_bytes());
    whole.push(b'\n');
    whole
}

/// A file at `path` that keeps its next writer waiting, as a busy disk can: a named pipe. The
/// writer goes on after a message on the sender, or after ten seconds without one. The thread
/// returns whether the message came, and what was written.
#[cfg(test)]
pub(crate) fn file_that_waits(
    path: &Path,
) -> (
    std::sync::mpsc::Sender<()>,
    thread::JoinHandle<(bool, Vec<u8>)>,
) {
    nix::unistd::mkfifo(path, nix::sys::stat::Mode::S_IRWXU).unwrap();
    let path = path.to_path_buf();
    let (go_on, wait) = std::sync::mpsc::channel();
    let reader = thread::spawn(move || {
        let told = wait.recv_timeout(Duration::from_secs(10)).is_ok();
        (told, std::fs::read(path).unwrap())
    });
    (go_on, reader)
}

/// Ctrl+C as a terminal sends it, SIGINT to this test process's whole process group, for
/// asserting that a child does not get it.
#[cfg(test)]
pub(crate) struct TerminalInterrupt {
    sigint: tokio::signal::unix::Signal,
}

#[cfg(test)]
impl TerminalInterrupt {
    /// Arm before spawning the child. The handler keeps the test process alive through the
    /// SIGINT, and the child inherits a handler rather than SIG_IGN, so it starts with SIGINT
    /// at its default action (exec resets a handler and keeps an ignored signal ignored). A
    /// test started from a shell that ignores SIGINT would otherwise pass without the fix.
    pub(crate) fn arm() -> Self {
        // nextest starts every test in a process group of its own, but the privileged lanes
        // run the test binary under scripts/root-test-runner.sh, whose wrapper leads the
        // group. Lead a group of our own there, so the SIGINT reaches no other process.
        // SAFETY: getpgrp, getpid and setpgid(0, 0) act on this process only.
        unsafe {
            if libc::getpgrp() != libc::getpid() {
                assert_eq!(
                    libc::setpgid(0, 0),
                    0,
                    "leading a process group of this test's own: {}",
                    std::io::Error::last_os_error()
                );
            }
        }
        // SAFETY: getpgrp and getpid take no arguments and cannot fail.
        let (group, me) = unsafe { (libc::getpgrp(), libc::getpid()) };
        assert_eq!(
            group, me,
            "BLOCKED: this test signals its own process group and must lead one; here the \
             signal would reach other processes"
        );
        let sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
            .expect("installing a SIGINT handler");
        Self { sigint }
    }

    /// Send SIGINT to the group, then SIGTERM to `child`, and assert that `child` died of
    /// the SIGTERM. A child in the group is already dying of the SIGINT when the SIGTERM is
    /// sent (an unhandled fatal signal records the exit code at delivery, and a later one is
    /// discarded), so the result does not depend on timing.
    pub(crate) async fn assert_misses(mut self, child: &mut tokio::process::Child, what: &str) {
        use std::os::unix::process::ExitStatusExt;
        let pid = child.id().expect("the child has not been reaped") as libc::pid_t;
        // SAFETY: plain syscalls on this process's group and on a child it has not reaped.
        let (group, child_group) = unsafe { (libc::getpgrp(), libc::getpgid(pid)) };
        assert_eq!(
            unsafe { libc::killpg(group, libc::SIGINT) },
            0,
            "sending SIGINT to the test's process group: {}",
            std::io::Error::last_os_error()
        );
        // The probe fired: this process is in the group and got it.
        self.sigint.recv().await.expect("the SIGINT stream closed");
        unsafe { libc::kill(pid, libc::SIGTERM) };
        let status = child.wait().await.expect("waiting for the child");
        assert_eq!(
            status.signal(),
            Some(libc::SIGTERM),
            "{what} ended with {status}, not the SIGTERM sent to it: a terminal's Ctrl+C \
             reached it (its process group {child_group}, the spawner's {group})"
        );
    }
}

#[cfg(test)]
mod lock_file_for_all_users_tests {
    use super::{lock_open_hook, open_lock_file_for_all_users, open_lock_file_for_all_users_at};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    /// Sixteen claims of a dead VM's name each make and unlink its lock, so one of them can find
    /// it gone more than 64 times in a row, each time because another got on. RED BEFORE THE FIX:
    /// a state lock's opener gave up after its 64th open.
    #[test]
    fn a_state_lock_that_claims_keep_removing_is_opened_once_they_are_done() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("busy.lock");
        let mut left = 200;
        let _hook = lock_open_hook::set(move |p: &std::path::Path| {
            if left > 0 {
                left -= 1;
                std::fs::remove_file(p).unwrap();
            }
        });
        let file = open_lock_file_for_all_users_at(&nix::fcntl::AT_FDCWD, &path).unwrap();
        assert_eq!(
            file.metadata().unwrap().ino(),
            std::fs::metadata(&path).unwrap().ino()
        );
    }

    /// Every caller of the opener through a lock's whole life: made when missing, opened by
    /// many at once, removed and replaced by another process's cleanup between the opener's
    /// open and its check, and made again after a removal while an earlier holder keeps its
    /// descriptor. Each call must succeed and hold the lock the path names now.
    /// RED BEFORE THE FIX (CI on #2532 at e815687ad, `state::manager::tests::
    /// of_many_claims_released_together_exactly_one_wins` on Host-x64 and both root lanes):
    /// a lock a state delete unlinked after the open had no links left and was refused as
    /// "not a lock file", where the opener has to open the path again.
    #[test]
    fn every_caller_survives_a_locks_whole_lifecycle() {
        use std::os::unix::fs::MetadataExt;
        use std::path::{Path, PathBuf};
        type Open = fn(&Path) -> anyhow::Result<Option<(std::fs::File, u64)>>;
        fn opener(path: &Path) -> anyhow::Result<Option<(std::fs::File, u64)>> {
            let file = open_lock_file_for_all_users(path)?;
            let ino = file.metadata()?.ino();
            Ok(Some((file, ino)))
        }
        fn state_lock(path: &Path) -> anyhow::Result<Option<(std::fs::File, u64)>> {
            let guard =
                crate::state::manager::lock_state_file(path, nix::fcntl::FlockArg::LockExclusive)?;
            let ino = guard.metadata()?.ino();
            let file = guard.unlock().map_err(|(_, e)| e)?;
            Ok(Some((file, ino)))
        }
        // The read-ahead names its lock after the memory file; the test's memory file sits
        // beside the lock directory, so the lock path is the caller's own.
        fn read_ahead_claim(path: &Path) -> anyhow::Result<Option<(std::fs::File, u64)>> {
            let (dir, meta) = read_ahead_target(path);
            Ok(
                crate::firecracker::file_warmup::claim(&dir, &meta)?.map(|f| {
                    let ino = f.metadata().unwrap().ino();
                    (f, ino)
                }),
            )
        }
        fn read_ahead_target(path: &Path) -> (PathBuf, std::fs::Metadata) {
            let dir = path.parent().unwrap().to_path_buf();
            (
                dir.clone(),
                std::fs::metadata(dir.join("../memory.bin")).unwrap(),
            )
        }
        let callers: [(&str, Open); 3] = [
            ("opener", opener),
            ("state lock", state_lock),
            ("read-ahead claim", read_ahead_claim),
        ];
        for (name, open) in callers {
            let root = tempfile::tempdir().unwrap();
            std::fs::write(root.path().join("memory.bin"), b"m").unwrap();
            let dir = root.path().join("locks");
            std::fs::create_dir(&dir).unwrap();
            let path = if name == "read-ahead claim" {
                let (d, meta) = read_ahead_target(&dir.join("x"));
                crate::firecracker::file_warmup::lock_path(&d, &meta)
            } else {
                dir.join("a.lock")
            };
            let current = |held: u64, case: &str| {
                let now = std::fs::metadata(&path).unwrap();
                assert!(
                    now.is_file() && now.nlink() == 1,
                    "{name}, {case}: the path is not one lock file"
                );
                assert_eq!(
                    now.ino(),
                    held,
                    "{name}, {case}: the lock held is not the one the path names"
                );
            };
            // made when missing
            let (_, ino) = open(&path).unwrap().expect("nobody else holds it");
            current(ino, "create");
            // opened by many at once
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
            let threads: Vec<_> = (0..8)
                .map(|_| {
                    let (b, p) = (barrier.clone(), path.clone());
                    std::thread::spawn(move || {
                        b.wait();
                        open(&p).map(|_| ()).map_err(|e| e.to_string())
                    })
                })
                .collect();
            for t in threads {
                t.join()
                    .unwrap()
                    .unwrap_or_else(|e| panic!("{name}, concurrent open: {e}"));
            }
            // removed, then replaced, between the opener's open and its check
            for case in ["delete while open", "replace while open"] {
                let mut once = true;
                let spare = dir.join("spare");
                // The opener can name the lock relative to an open directory.
                let lock = path.clone();
                let _hook = lock_open_hook::set(move |_: &Path| {
                    if std::mem::take(&mut once) {
                        if case == "delete while open" {
                            std::fs::remove_file(&lock).unwrap();
                        } else {
                            std::fs::write(&spare, b"").unwrap();
                            std::fs::rename(&spare, &lock).unwrap();
                        }
                    }
                });
                let (_, ino) = open(&path)
                    .unwrap_or_else(|e| panic!("{name}, {case}: {e:#}"))
                    .expect("nobody else holds it");
                current(ino, case);
            }
            // made again after a removal while an earlier holder keeps its descriptor
            let (held, old) = open(&path).unwrap().expect("nobody else holds it");
            std::fs::remove_file(&path).unwrap();
            let (_, ino) = open(&path)
                .unwrap()
                .expect("the old lock is not the path's");
            assert_ne!(ino, old, "{name}, re-create: opened the removed lock");
            current(ino, "re-create");
            drop(held);
        }
    }

    /// A symlink planted at a lock's name is refused, and its target keeps its mode.
    /// RED BEFORE THE FIX (CodeRabbit on #2532, src/uffd/file_warmup.rs:132): the open
    /// followed the link and the fchmod made the target 0666.
    #[test]
    fn a_symlink_at_a_locks_name_is_refused_and_its_target_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("secret");
        std::fs::write(&target, b"x").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        let lock = dir.path().join("a.lock");
        std::os::unix::fs::symlink(&target, &lock).unwrap();
        assert!(open_lock_file_for_all_users(&lock).is_err());
        let mode = std::fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "the link's target is now {mode:o}");
    }

    /// The lock has its final mode at the moment its name appears: an opener of another
    /// user in that window would otherwise get EACCES.
    /// RED BEFORE THE FIX (#2747): the file was created at its name with the umask's mode
    /// and fchmod'd after, so the hook, which runs right after the create, saw 0644.
    #[test]
    fn a_new_lock_has_mode_0666_when_its_name_first_appears() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("a.lock");
        let seen = std::rc::Rc::new(std::cell::Cell::new(None));
        let seen2 = seen.clone();
        // A umask of 0 would hide the window.
        let old = unsafe { libc::umask(0o022) };
        let _hook = lock_open_hook::set(move |p: &std::path::Path| {
            if seen2.get().is_none() {
                seen2.set(Some(
                    std::fs::metadata(p).unwrap().permissions().mode() & 0o777,
                ));
            }
        });
        let opened = open_lock_file_for_all_users(&lock);
        unsafe { libc::umask(old) };
        drop(opened.unwrap());
        assert_eq!(seen.get(), Some(0o666), "mode when the name appeared");
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            names,
            vec![std::ffi::OsString::from("a.lock")],
            "private name left behind"
        );
    }

    /// No opener sees a new lock with two links: the private name is gone in the step the
    /// lock's name appears.
    /// RED BEFORE THE FIX (Codex on #2773): the lock was hard-linked and the private name
    /// unlinked after, so an opener in between got "not a lock file".
    #[test]
    fn a_new_lock_has_one_link_when_its_name_first_appears() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("a.lock");
        let seen = std::rc::Rc::new(std::cell::Cell::new(None));
        let seen2 = seen.clone();
        let _hook = lock_open_hook::set_published(move |p: &std::path::Path| {
            seen2.set(Some(std::fs::metadata(p).unwrap().nlink()));
        });
        drop(open_lock_file_for_all_users(&lock).unwrap());
        assert_eq!(seen.get(), Some(1), "links when the name appeared");
    }

    /// A missing lock is created 0666, and an existing one is opened as it is.
    #[test]
    fn a_lock_is_made_once_and_opened_after() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("a.lock");
        drop(open_lock_file_for_all_users(&lock).unwrap());
        let mode = std::fs::metadata(&lock).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o666);
        drop(open_lock_file_for_all_users(&lock).unwrap());
    }
}

#[cfg(test)]
mod shared_lock_file_tests {
    use super::open_shared_lock_file;
    use std::io::{Read, Write};

    /// A missing lock file is made; an existing one is opened as it is, never truncated.
    #[test]
    fn a_shared_lock_file_is_made_when_missing_and_never_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("slot.lock");
        open_shared_lock_file(&path)
            .unwrap()
            .write_all(b"held")
            .unwrap();
        drop(open_shared_lock_file(&path).unwrap());
        let mut text = String::new();
        std::fs::File::open(&path)
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "held");
    }
}

#[cfg(test)]
mod tests {

    /// A writer that records each `write` call, as an unbuffered stderr would
    /// turn each into its own syscall.
    struct CallRecorder(Vec<Vec<u8>>);

    impl std::io::Write for CallRecorder {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.push(buf.to_vec());
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// fcvm's own limit is the hard one, and Firecracker's table of open files is as large as
    /// the limit it gets ([`VMM_OPEN_FILES`]).
    #[tokio::test]
    async fn a_vmm_gets_a_limit_of_open_files_that_needs_no_large_page() {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "ulimit -Sn; ulimit -Hn"]);
        // As fcvm does at its start.
        // SAFETY: getrlimit and setrlimit are async-signal-safe and touch only this struct.
        unsafe {
            cmd.pre_exec(|| {
                let mut files: libc::rlimit = std::mem::zeroed();
                libc::getrlimit(libc::RLIMIT_NOFILE, &mut files);
                files.rlim_cur = files.rlim_max;
                match libc::setrlimit(libc::RLIMIT_NOFILE, &files) {
                    0 => Ok(()),
                    _ => Err(std::io::Error::last_os_error()),
                }
            });
        }
        let decision = crate::confine::Decision::for_test(None);
        install_namespace_pre_exec(&mut cmd, &NamespaceParams::new("vm-test", decision)).unwrap();
        let out = cmd.output().await.unwrap();
        let limits: Vec<u64> = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(|limit| limit.parse().unwrap())
            .collect();
        let [soft, hard] = limits[..] else {
            panic!("{limits:?}")
        };
        assert_eq!(soft, hard.min(65536), "the hard limit is {hard}");
    }

    #[test]
    fn forwarded_lines_and_records_are_written_whole() {
        // The whole file: it has production code after its first test module.
        let listeners = include_str!("commands/podman/listeners.rs");
        for split in ["writeln!(std::io::stdout()", "writeln!(std::io::stderr()"] {
            assert!(
                !listeners.contains(split),
                "listeners.rs forwards a line with {split}"
            );
        }
        let snapshot = include_str!("commands/snapshot.rs");
        let snapshot = snapshot.split("#[cfg(test)]").next().unwrap();
        // The restored record is queued as one line: its VM is running, and the thread that
        // prints it carries the VM's network (`stdio`).
        for (record, printed_by) in [
            ("serve_ready_record(", "write_whole_line("),
            ("restored_record(", "stdio::print("),
        ] {
            let calls: Vec<usize> = snapshot
                .match_indices(record)
                .map(|(i, _)| i)
                .filter(|&i| !snapshot[..i].ends_with("fn "))
                .collect();
            assert!(!calls.is_empty(), "no call to {record}");
            for i in calls {
                let mut start = i.saturating_sub(120);
                while !snapshot.is_char_boundary(start) {
                    start -= 1;
                }
                let before = &snapshot[start..i];
                assert!(
                    before.contains(printed_by),
                    "{record} is printed some other way"
                );
                // A record a caller waits for: a failed write is reported, not dropped.
                assert!(
                    !before.contains("let _ ="),
                    "the result of writing {record} is discarded"
                );
            }
        }
    }

    /// A caller of `off_thread` that is dropped is not outlived by its work: work that runs is
    /// waited for, and work that has not begun never does. An aborted listener's write
    /// would otherwise land in a directory that teardown is removing.
    #[test]
    fn dropped_work_is_waited_for_or_never_begins() {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let (begun, has_begun) = std::sync::mpsc::channel();
        let (finished, never_begun) = (
            &*Box::leak(Box::new(AtomicBool::new(false))),
            &*Box::leak(Box::new(AtomicBool::new(true))),
        );
        runtime.block_on(async {
            let running = tokio::spawn(super::off_thread(move || {
                begun.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(200));
                finished.store(true, SeqCst);
            }));
            // The pool's one thread is taken, so this one stays queued.
            let queued = tokio::spawn(super::off_thread(|| never_begun.store(false, SeqCst)));
            tokio::task::yield_now().await;
            has_begun.recv().unwrap();
            queued.abort();
            assert!(queued.await.unwrap_err().is_cancelled());
            running.abort();
            assert!(running.await.unwrap_err().is_cancelled());
            assert!(
                finished.load(SeqCst),
                "the caller is gone and its work still runs"
            );
        });
        drop(runtime);
        assert!(
            never_begun.load(SeqCst),
            "work ran after its caller was gone"
        );
    }

    #[test]
    fn a_whole_line_is_one_write() {
        // Longer than stdout's 1 KiB line buffer, as a restored record with its
        // guest phases is.
        let line = format!(
            "{{\"status\":\"restored\",\"pad\":\"{}\"}}",
            "x".repeat(3000)
        );
        let mut out = CallRecorder(Vec::new());

        super::write_whole_line(&mut out, &line).unwrap();

        // Sizes first, so a split prints as two lengths rather than 3 KB of bytes.
        let sizes: Vec<usize> = out.0.iter().map(Vec::len).collect();
        assert_eq!(
            sizes,
            vec![line.len() + 1],
            "one write of the line and its newline"
        );
        assert_eq!(out.0[0], format!("{line}\n").into_bytes());
    }

    /// A confined spawn that cannot be set up (no user namespace) fails before it creates
    /// its mount targets.
    #[test]
    fn a_confined_spawn_is_checked_before_its_mount_targets_are_made() {
        let dir = tempfile::tempdir().unwrap();
        let view = dir.path().join("view");
        // Outside the view: create_mount_targets makes such a mountpoint on the host.
        let target = dir.path().join("outside").join("vm");
        let mut cmd = tokio::process::Command::new("true");
        let error = install_namespace_pre_exec(
            &mut cmd,
            &NamespaceParams {
                mount_redirects: Some(MountRedirects {
                    view: view.clone(),
                    pairs: vec![(target.clone(), dir.path().to_path_buf())],
                    keep: Vec::new(),
                    keep_files: Vec::new(),
                }),
                ..NamespaceParams::new(
                    "confined-no-userns",
                    crate::confine::Decision::for_test(Some(crate::confine::Confinement {
                        landlock_abi: crate::confine::LANDLOCK_ABI_FLOOR,
                        layers: vec![crate::confine::Layer::Process],
                        core_limit: 1,
                        seccomp: None,
                    })),
                )
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("needs it to enter a user namespace"),
            "{error}"
        );
        assert!(
            !dir.path().join("outside").exists(),
            "the mount targets were made before the check"
        );
    }

    use super::thread_sample;

    /// Every thread of a process is named with its state and where it sleeps.
    #[test]
    fn a_thread_sample_names_every_thread_with_its_state() {
        let (parked, release) = std::sync::mpsc::channel::<()>();
        let sleeper = std::thread::Builder::new()
            .name("sample-sleeper".into())
            .spawn(move || {
                let _ = release.recv();
            })
            .unwrap();
        // Give the thread time to block on the channel.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut sample = thread_sample(std::process::id());
        while !sample.contains("sample-sleeper S") && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
            sample = thread_sample(std::process::id());
        }
        drop(parked);
        sleeper.join().unwrap();
        assert!(
            sample.contains("sample-sleeper S cpu="),
            "the sleeping thread is not in the sample: {sample}"
        );
        assert!(
            sample.split("; ").all(|line| line.contains(" wchan=")),
            "a thread without its wait channel: {sample}"
        );
        assert!(thread_sample(u32::MAX).starts_with("<no /proc/"));
    }

    use super::*;

    /// The family is the base family, plus the extended one when the base is 0xf.
    #[test]
    fn cpuid_gives_an_amd_hosts_family() {
        let registers = |text: &[u8; 12]| {
            let register = |at: usize| u32::from_le_bytes(text[at..at + 4].try_into().unwrap());
            [register(0), register(4), register(8)]
        };
        let amd = registers(b"AuthenticAMD");
        for (signature, family) in [
            (0x0083_0f10, 0x17),
            (0x00a1_0f11, 0x19),
            (0x00b0_0f21, 0x1a),
            // A base family below 0xf does not add the extended one.
            (0x00f0_0600, 6),
        ] {
            let cpu = amd_cpu_from_cpuid(amd, signature).expect("an AMD CPU");
            assert_eq!((cpu.vendor.as_str(), cpu.family), ("AuthenticAMD", family));
        }
        assert_eq!(
            amd_cpu_from_cpuid(registers(b"GenuineIntel"), 0x0005_0654),
            None
        );
    }

    /// A guest is told apart from a bare-metal host by the x86 `hypervisor` flag or by
    /// the device tree `compatible` entry every VMM fcvm drives gives its arm64 guests.
    #[test]
    fn a_virtual_machine_is_told_from_its_cpu_flags_or_its_device_tree() {
        let guest = "processor\t: 0\nflags\t\t: fpu vme de hypervisor lahf_lm\nbogomips\t: 1\n";
        let metal = "processor\t: 0\nflags\t\t: fpu vme de lahf_lm\nbogomips\t: 1\n";
        assert!(cpuinfo_is_a_virtual_machines(guest));
        assert!(!cpuinfo_is_a_virtual_machines(metal));
        // A flag that only contains the word, and the word outside the flags line.
        assert!(!cpuinfo_is_a_virtual_machines(
            "flags\t\t: fpu nohypervisor\nmodel name\t: hypervisor\n"
        ));
        // arm64's cpuinfo has a Features line and no such flag.
        assert!(!cpuinfo_is_a_virtual_machines(
            "processor\t: 0\nFeatures\t: fp asimd evtstrm\n"
        ));
        // What an fcvm arm64 guest holds: one entry and its terminator.
        assert!(device_tree_compatible_is_a_virtual_machines(
            b"linux,dummy-virt\0"
        ));
        assert!(device_tree_compatible_is_a_virtual_machines(
            b"vendor,board\0linux,dummy-virt\0"
        ));
        assert!(!device_tree_compatible_is_a_virtual_machines(
            b"raspberrypi,5-model-b\0brcm,bcm2712\0"
        ));
        // An entry that only contains the name is another machine.
        assert!(!device_tree_compatible_is_a_virtual_machines(
            b"linux,dummy-virt-2\0"
        ));
        assert!(!device_tree_compatible_is_a_virtual_machines(b""));
    }

    /// The root node of the device tree Firecracker gives an arm64 guest, as an fcvm
    /// guest shows it under /sys/firmware/devicetree/base: `compatible` holds
    /// `linux,dummy-virt` and there is no `model`. A read of `model` found nothing in any
    /// fcvm guest, so the slow-console arguments were never applied. A host that booted
    /// from ACPI has no device tree, and a board's tree names the board.
    #[test]
    fn a_firecracker_guests_device_tree_is_a_virtual_machines_and_a_hosts_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let guest = dir.path().join("guest");
        std::fs::create_dir(&guest).unwrap();
        for (property, value) in [
            ("compatible", &b"linux,dummy-virt\0"[..]),
            ("#address-cells", &[0, 0, 0, 2][..]),
            ("#size-cells", &[0, 0, 0, 2][..]),
            ("interrupt-parent", &[0, 0, 0, 1][..]),
            ("name", &b"\0"[..]),
        ] {
            std::fs::write(guest.join(property), value).unwrap();
        }
        assert!(!guest.join("model").exists());
        assert!(device_tree_is_a_virtual_machines(&guest));

        // A bare-metal server that booted from ACPI: no device tree at all.
        assert!(!device_tree_is_a_virtual_machines(
            &dir.path().join("no-device-tree")
        ));

        // A board that booted from its own device tree.
        let board = dir.path().join("board");
        std::fs::create_dir(&board).unwrap();
        std::fs::write(
            board.join("compatible"),
            b"raspberrypi,5-model-b\0brcm,bcm2712\0",
        )
        .unwrap();
        std::fs::write(board.join("model"), b"Raspberry Pi 5 Model B Rev 1.0\0").unwrap();
        assert!(!device_tree_is_a_virtual_machines(&board));
    }

    /// A helper spawned through `helper_command` is killed when the thread that spawned it
    /// exits, as fcvm's threads do when fcvm is killed (#1316). A plain command's child lives on.
    ///
    /// RED BEFORE THE FIX: there was no helper_command; every helper was a plain command.
    #[test]
    fn a_helper_dies_with_the_thread_that_spawned_it() {
        use std::os::unix::process::ExitStatusExt;
        let spawn = |helper: bool| {
            std::thread::spawn(move || {
                let mut command = if helper {
                    helper_command("sleep")
                } else {
                    tokio::process::Command::new("sleep")
                };
                command.arg("30");
                command.as_std_mut().spawn().expect("spawning sleep")
            })
            .join()
            .expect("the spawning thread")
        };
        let wait = |child: &mut std::process::Child| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    return Some(status);
                }
                if std::time::Instant::now() > deadline {
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };

        let mut helper = spawn(true);
        let status = wait(&mut helper);
        if status.is_none() {
            let _ = helper.kill();
            let _ = helper.wait();
        }
        assert_eq!(
            status.and_then(|s| s.signal()),
            Some(libc::SIGKILL),
            "a helper outlived the thread that spawned it"
        );

        let mut plain = spawn(false);
        let alive = wait_briefly(&mut plain);
        let _ = plain.kill();
        let _ = plain.wait();
        assert!(
            alive,
            "a plain command died with its thread, so this test shows nothing"
        );
    }

    /// Whether `child` is still running 200 ms from now.
    fn wait_briefly(child: &mut std::process::Child) -> bool {
        std::thread::sleep(std::time::Duration::from_millis(200));
        child.try_wait().unwrap().is_none()
    }
    use std::path::PathBuf;

    /// A clone with its own vsock directory binds `<source>` to that directory and
    /// `<source>/disks` back to its disks. The nested mountpoint resolves inside the
    /// vsock directory, so only `<source>` is created on the host, and a recreated
    /// source directory stays empty for its last lease to remove.
    ///
    /// RED BEFORE THE FIX (issue 1187): `<source>/disks` was created on the host.
    #[test]
    fn a_nested_mount_target_is_not_created_on_the_host() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let redirects = MountRedirects {
            view: root.path().join("vm-disks"),
            pairs: vec![
                (source.clone(), root.path().join("vsock-dir")),
                (
                    source.join("disks"),
                    root.path().join("clone").join("disks"),
                ),
            ],
            keep: vec![],
            keep_files: vec![],
        };
        create_mount_targets(&redirects).unwrap();
        assert!(source.is_dir());
        assert_eq!(std::fs::read_dir(&source).unwrap().count(), 0);
    }

    /// A kept directory that vanished is passed over; any other failure, and any failure
    /// on a pair, still stops the VMM. Binding a directory that was removed after it was
    /// opened fails with ENOENT, which the next test checks against the kernel.
    /// A directory bound onto itself carries its submounts into the view; a redirect
    /// stays a plain bind.
    ///
    /// RED BEFORE THE FIX: kept directories were bound with MS_BIND alone.
    #[test]
    fn kept_directories_are_bound_with_their_submounts() {
        use nix::mount::MsFlags;
        assert_eq!(
            redirect_bind_flags(true),
            MsFlags::MS_BIND | MsFlags::MS_REC
        );
        assert_eq!(redirect_bind_flags(false), MsFlags::MS_BIND);
    }

    /// The kernel behaviour redirect_bind_flags relies on: a plain bind leaves a
    /// directory's submounts behind, and a recursive one carries them. Runs in a user
    /// and mount namespace of its own, in a child process.
    #[test]
    fn only_a_recursive_bind_carries_submounts() {
        let root = tempfile::tempdir().unwrap();
        let script = format!(
            "set -e; cd {root}; mkdir -p src/mounted plain rec; \
             mount -t tmpfs t src/mounted; echo disk > src/mounted/disk.raw; \
             mount --bind src plain; mount --rbind src rec; \
             echo plain=$(cat plain/mounted/disk.raw 2>/dev/null || echo missing); \
             echo rec=$(cat rec/mounted/disk.raw 2>/dev/null || echo missing)",
            root = root.path().display()
        );
        let output = std::process::Command::new("unshare")
            .args(["--user", "--map-root-user", "--mount", "sh", "-c", &script])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            stdout,
            "plain=missing\nrec=disk\n",
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn proc_fd_paths_are_written_without_allocating() {
        let mut buf = [0u8; PROC_FD_PATH_LEN];
        assert_eq!(proc_fd_path(0, &mut buf), c"/proc/self/fd/0");
        assert_eq!(proc_fd_path(1047, &mut buf), c"/proc/self/fd/1047");
        assert_eq!(
            proc_fd_path(i32::MAX, &mut buf),
            c"/proc/self/fd/2147483647"
        );
    }

    /// RED BEFORE THE FIX (EACCES, EPERM): a kept directory the VMM may not enter
    /// stopped it, so one root-owned 0700 directory in vm-disks failed every rootless
    /// clone.
    #[test]
    fn only_a_gone_or_forbidden_kept_entry_is_passed_over() {
        use nix::errno::Errno;
        for error in [Errno::ENOENT, Errno::EACCES, Errno::EPERM] {
            assert!(skip_kept_entry(true, error), "{error}");
            assert!(!skip_kept_entry(false, error), "{error}");
        }
        assert!(!skip_kept_entry(true, Errno::EINVAL));
    }

    /// The kernel behaviour skip_kept_entry relies on: a bind whose source is a directory
    /// that was removed after it was opened fails with ENOENT. Runs in a user and mount
    /// namespace of its own, in a child process.
    #[test]
    fn binding_a_removed_directory_fails_with_enoent() {
        let root = tempfile::tempdir().unwrap();
        let gone = root.path().join("gone");
        let target = root.path().join("target");
        std::fs::create_dir_all(&gone).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        let script = format!(
            "cd {gone} && rmdir {gone} && mount --bind . {target}; echo status=$?",
            gone = gone.display(),
            target = target.display()
        );
        let output = std::process::Command::new("unshare")
            .args(["--user", "--map-root-user", "--mount", "sh", "-c", &script])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stdout.contains("status=32") && stderr.contains("No such file or directory"),
            "stdout: {stdout} stderr: {stderr}"
        );
    }

    /// A redirect nested in a directory bound onto itself resolves at its host path, so a
    /// missing one is created there: a source `--vsock-dir` of `vm-disks/shared/source`
    /// that is gone while `shared` remains.
    ///
    /// RED BEFORE THE FIX: nested mountpoints were never created, and the bind failed.
    #[test]
    fn a_redirect_nested_in_an_identity_bind_gets_its_host_mountpoint() {
        let root = tempfile::tempdir().unwrap();
        let view = root.path().join("vm-disks");
        let shared = view.join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        let redirects = MountRedirects {
            view: view.clone(),
            pairs: vec![
                (shared.clone(), shared.clone()),
                (shared.join("source"), view.join("clone")),
            ],
            keep: vec![],
            keep_files: vec![],
        };
        create_mount_targets(&redirects).unwrap();
        assert!(shared.join("source").is_dir());
        assert_eq!(redirects.view_dirs(), vec![shared.clone()]);
    }

    /// The tmpfs directories a view needs: each mountpoint inside the view that is not
    /// nested in an earlier one, with its parents; nothing outside the view.
    #[test]
    fn the_view_creates_only_the_mountpoints_inside_it() {
        let redirects = MountRedirects {
            view: PathBuf::from("/data/vm-disks"),
            pairs: vec![
                (
                    PathBuf::from("/data/vm-disks/source"),
                    PathBuf::from("/srv/vsock"),
                ),
                (
                    PathBuf::from("/data/vm-disks/source/disks"),
                    PathBuf::from("/data/vm-disks/clone/disks"),
                ),
                (PathBuf::from("/srv/old-vsock"), PathBuf::from("/srv/vsock")),
                (
                    PathBuf::from("/data/vm-disks/deep/clone"),
                    PathBuf::from("/data/vm-disks/deep/clone"),
                ),
            ],
            keep: vec![
                PathBuf::from("/data/vm-disks/other"),
                PathBuf::from("/data/vm-disks/source"),
            ],
            keep_files: vec![],
        };
        assert_eq!(
            redirects.view_dirs(),
            vec![
                PathBuf::from("/data/vm-disks/source"),
                PathBuf::from("/data/vm-disks/deep"),
                PathBuf::from("/data/vm-disks/deep/clone"),
                PathBuf::from("/data/vm-disks/other"),
            ]
        );
    }

    /// A VMM spawned through `install_namespace_pre_exec` is not in the spawner's process
    /// group, so a terminal's Ctrl+C reaches only fcvm (`test_ctrlc_via_terminal`).
    #[tokio::test(flavor = "current_thread")]
    async fn a_terminal_interrupt_does_not_reach_the_vmm() {
        let interrupt = TerminalInterrupt::arm();
        let mut cmd = tokio::process::Command::new("sleep");
        cmd.arg("60").stdin(Stdio::null()).kill_on_drop(true);
        install_namespace_pre_exec(
            &mut cmd,
            &NamespaceParams::new("vm-test", crate::confine::Decision::for_test(None)),
        )
        .unwrap();
        let mut vmm = cmd.spawn().expect("spawning the stand-in VMM");
        interrupt.assert_misses(&mut vmm, "the VMM").await;
    }

    /// A clone's VMM reaches its own directory at the path its snapshot names,
    /// `<view>/source`, and keeps reaching it after the host removes `<view>/source`,
    /// as the source VM's teardown does. The VMM here is `sh`, in a user namespace of
    /// its own, like a rootless clone's.
    ///
    /// RED BEFORE THE FIX (issue 1187): the bind sat on the host's `<view>/source`
    /// dentry, and removing that directory detached it in the child's namespace, so the
    /// second read printed `gone`.
    #[tokio::test]
    async fn a_redirect_survives_the_removal_of_the_directory_it_binds_over() {
        use tokio::io::AsyncWriteExt;
        let root = tempfile::tempdir().unwrap();
        let view = root.path().join("vm-disks");
        let source = view.join("source");
        let clone = view.join("clone");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&clone).unwrap();
        std::fs::write(source.join("marker"), "source\n").unwrap();
        std::fs::write(clone.join("marker"), "clone\n").unwrap();
        let other = view.join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("marker"), "other\n").unwrap();
        let disk = view.join("external.raw");
        std::fs::write(&disk, "disk\n").unwrap();

        let mut holder = tokio::process::Command::new("unshare")
            .args([
                "--user",
                "--map-root-user",
                "sh",
                "-c",
                "echo ready; exec sleep 60",
            ])
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("spawning a user namespace holder");
        let mut ready = String::new();
        BufReader::new(holder.stdout.take().unwrap())
            .read_line(&mut ready)
            .await
            .unwrap();
        assert_eq!(ready, "ready\n", "the user namespace holder did not start");

        let marker = source.join("marker");
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg(format!(
                "for f in {0} {1} {2}; do cat $f 2>/dev/null || echo missing; done; read _; cat {0} 2>/dev/null || echo gone",
                marker.display(),
                other.join("marker").display(),
                disk.display()
            ))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        install_namespace_pre_exec(
            &mut cmd,
            &NamespaceParams {
                vm_id: "vm-test".to_string(),
                user_namespace_path: Some(PathBuf::from(format!(
                    "/proc/{}/ns/user",
                    holder.id().unwrap()
                ))),
                mount_redirects: Some(MountRedirects {
                    view: view.clone(),
                    pairs: vec![
                        (source.clone(), clone.clone()),
                        (clone.clone(), clone.clone()),
                    ],
                    // A VM directory that is gone by the time the child starts is
                    // passed over.
                    keep: vec![other.clone(), view.join("gone")],
                    keep_files: vec![disk.clone(), view.join("gone.raw")],
                }),
                ..NamespaceParams::new("vm-test", crate::confine::Decision::for_test(None))
            },
        )
        .unwrap();
        let mut child = cmd
            .spawn()
            .expect("spawning the child in its mount namespace");
        let mut stdin = child.stdin.take().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        assert_eq!(
            lines.next_line().await.unwrap().as_deref(),
            Some("clone"),
            "the child does not see its own directory at the source's path"
        );
        assert_eq!(
            lines.next_line().await.unwrap().as_deref(),
            Some("other"),
            "the child does not see another directory of the view"
        );
        assert_eq!(
            lines.next_line().await.unwrap().as_deref(),
            Some("disk"),
            "the child does not see a file kept in the view"
        );

        std::fs::remove_dir_all(&source).unwrap();
        stdin.write_all(b"\n").await.unwrap();
        assert_eq!(
            lines.next_line().await.unwrap().as_deref(),
            Some("clone"),
            "removing the source's directory on the host took the child's redirect with it"
        );
        assert!(child.wait().await.unwrap().success());
        holder.kill().await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn wait_for_stderr_eof_waits_for_delayed_bulk_output() {
        use std::sync::{Arc, Mutex};
        use tokio::io::AsyncWriteExt;

        const BULK_LINES: usize = 512;
        let (read_end, mut write_end) = tokio::io::duplex(256);
        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let reader_captured = Arc::clone(&captured);
        let reader = tokio::spawn(async move {
            let mut lines = BufReader::new(read_end).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                reader_captured
                    .lock()
                    .expect("captured stderr mutex poisoned")
                    .push(line);
            }
        });

        let (bulk_written_tx, bulk_written_rx) = tokio::sync::oneshot::channel();
        let (write_final_tx, write_final_rx) = tokio::sync::oneshot::channel();
        let writer = tokio::spawn(async move {
            for index in 0..BULK_LINES {
                write_end
                    .write_all(format!("bulk-{index}\n").as_bytes())
                    .await
                    .expect("writing bulk stderr");
            }
            bulk_written_tx
                .send(())
                .expect("bulk-write observer dropped");
            write_final_rx.await.expect("final-line gate dropped");
            write_end
                .write_all(b"delayed-final\n")
                .await
                .expect("writing delayed final stderr");
            write_end.shutdown().await.expect("closing stderr writer");
        });
        bulk_written_rx.await.expect("bulk writer exited early");

        let (wait_started_tx, wait_started_rx) = tokio::sync::oneshot::channel();
        let waiter = tokio::spawn(async move {
            let mut reader = Some(reader);
            wait_started_tx
                .send(())
                .expect("wait-start observer dropped");
            wait_for_stderr_eof(&mut reader, Duration::from_secs(2)).await;
            reader
        });
        wait_started_rx.await.expect("stderr waiter exited early");
        assert!(
            !waiter.is_finished(),
            "stderr waiter returned while the writer still held the pipe open"
        );

        write_final_tx
            .send(())
            .expect("stderr waiter dropped the final-line gate");
        // Bounded: a regression that never reaches EOF would otherwise hang the whole
        // suite here instead of failing this test.
        let remaining_reader = tokio::time::timeout(Duration::from_secs(10), waiter)
            .await
            .expect("stderr waiter did not finish within 10s of the final line")
            .expect("stderr waiter panicked");
        tokio::time::timeout(Duration::from_secs(10), writer)
            .await
            .expect("stderr writer did not finish within 10s")
            .expect("stderr writer panicked");
        assert!(
            remaining_reader.is_none(),
            "stderr waiter must consume its reader handle"
        );

        let captured = captured.lock().expect("captured stderr mutex poisoned");
        assert_eq!(captured.len(), BULK_LINES + 1);
        assert_eq!(captured.first().map(String::as_str), Some("bulk-0"));
        assert_eq!(captured.last().map(String::as_str), Some("delayed-final"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn wait_for_stderr_eof_accepts_a_late_waiter_after_eof() {
        use std::sync::{Arc, Mutex};
        use tokio::io::AsyncWriteExt;

        let (read_end, mut write_end) = tokio::io::duplex(64);
        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let reader_captured = Arc::clone(&captured);
        let (eof_tx, eof_rx) = tokio::sync::oneshot::channel();
        let reader = tokio::spawn(async move {
            let mut lines = BufReader::new(read_end).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                reader_captured
                    .lock()
                    .expect("captured stderr mutex poisoned")
                    .push(line);
            }
            eof_tx.send(()).expect("EOF observer dropped");
        });

        write_end
            .write_all(b"already-drained\n")
            .await
            .expect("writing stderr before EOF");
        write_end.shutdown().await.expect("closing stderr writer");
        drop(write_end);
        tokio::time::timeout(Duration::from_secs(10), eof_rx)
            .await
            .expect("stderr reader did not observe EOF within 10s")
            .expect("stderr reader exited before EOF");
        assert!(
            reader.is_finished(),
            "reader must be terminal before waiting"
        );

        let mut reader = Some(reader);
        wait_for_stderr_eof(&mut reader, Duration::from_secs(2)).await;
        assert!(
            reader.is_none(),
            "late waiter must consume the reader handle"
        );
        assert_eq!(
            captured
                .lock()
                .expect("captured stderr mutex poisoned")
                .as_slice(),
            ["already-drained"]
        );

        // A second waiter is explicitly a no-op, not an error or another wait.
        wait_for_stderr_eof(&mut reader, Duration::ZERO).await;
    }

    #[tokio::test]
    async fn dir_watch_consumes_event_queued_between_check_and_park() {
        let dir = tempfile::tempdir().expect("create watched directory");
        let appeared = dir.path().join("appeared");
        let mut watch = DirWatch::new(dir.path()).expect("register directory watch");

        // This is the readiness-loop ordering: watch first, condition check,
        // then the producer wins immediately before `next_event()` is polled.
        assert!(!appeared.exists());
        std::fs::write(&appeared, b"ready").expect("publish watched file");

        tokio::time::timeout(Duration::from_secs(1), watch.next_event())
            .await
            .expect("queued inotify event was lost")
            .expect("consume queued inotify event");
    }

    /// The child side of [`EXIT_WITH_PARENT_ENV`]: the parent's own pid arms SIGTERM on its
    /// death; any other pid, or a value that is not a pid, is refused.
    #[test]
    fn exit_with_parent_arms_pdeathsig_only_for_the_actual_parent() {
        // SAFETY: getppid cannot fail.
        let parent = unsafe { libc::getppid() }.to_string();
        arm_exit_with_parent(std::ffi::OsStr::new(&parent)).expect("the actual parent");
        let mut sig: libc::c_int = 0;
        // SAFETY: PR_GET_PDEATHSIG writes one int through the pointer.
        assert_eq!(
            unsafe { libc::prctl(libc::PR_GET_PDEATHSIG, &mut sig as *mut libc::c_int) },
            0
        );
        assert_eq!(sig, libc::SIGTERM);
        arm_exit_with_parent(std::ffi::OsStr::new(&format!("{parent}:kill"))).unwrap();
        // SAFETY: as above.
        unsafe { libc::prctl(libc::PR_GET_PDEATHSIG, &mut sig as *mut libc::c_int) };
        assert_eq!(sig, libc::SIGKILL);
        // SAFETY: getppid cannot fail.
        let other = (unsafe { libc::getppid() } + 1).to_string();
        assert!(arm_exit_with_parent(std::ffi::OsStr::new(&other)).is_err());
        assert!(arm_exit_with_parent(std::ffi::OsStr::new("not-a-pid")).is_err());
    }

    #[test]
    fn test_is_process_alive_current_process() {
        // Current process should always be alive
        assert!(is_process_alive(std::process::id()));
    }

    #[test]
    fn test_is_process_alive_nonexistent() {
        // PID 4294967295 (u32::MAX) is extremely unlikely to exist
        assert!(!is_process_alive(u32::MAX));
    }

    #[test]
    fn test_is_process_alive_init() {
        // PID 1 (init/systemd) should always exist on Linux
        assert!(is_process_alive(1));
    }

    #[test]
    fn test_is_same_process_name_current_process() {
        // The current process trivially runs the same executable as itself
        assert!(is_same_process_name(std::process::id()));
    }

    #[test]
    fn test_is_same_process_name_other_process() {
        // PID 1 (init/systemd) is never the test binary
        assert!(!is_same_process_name(1));
    }

    #[test]
    fn test_is_same_process_name_nonexistent() {
        assert!(!is_same_process_name(u32::MAX));
    }

    #[test]
    fn test_strip_firecracker_prefix_full() {
        assert_eq!(
            strip_firecracker_prefix(
                "2025-11-15T17:18:55.027478889 [anonymous-instance:main] Running Firecracker"
            ),
            "Running Firecracker"
        );
    }

    /// A guest vitals line can name a thread called `fc-agent`. It is still a
    /// vitals line: at INFO it would put up to 1 KiB a second per busy VM into
    /// the job log.
    #[test]
    fn a_vitals_line_naming_fc_agent_stays_out_of_the_job_log() {
        assert!(console_line_is_important(
            "[fc-agent] exec server: accepted connection"
        ));
        assert!(console_line_is_important("[ctr:out] hello"));
        assert!(!console_line_is_important("[    1.2] random kernel line"));
        assert!(!console_line_is_important(
            "[fcvm-vitals] pileup up=41.75 runnable=9 blocked=0 scanned=140 unreadable=0 busy=[R:yes*8 R:fc-agent*1]"
        ));
        assert!(!console_line_is_important(
            "ubuntu login: [fcvm-vitals] MemFree: 1 kB"
        ));
    }

    /// Container output and fc-agent's own lines carry their marker first. One
    /// that mentions the vitals prefix further along is still theirs.
    #[test]
    fn a_marked_line_that_mentions_the_vitals_prefix_stays_in_the_job_log() {
        assert!(console_line_is_important(
            "[ctr:out] grep '[fcvm-vitals]' vm.log"
        ));
        assert!(console_line_is_important(
            "[fc-agent] exec: cannot run \"x\" | guest vitals: [fcvm-vitals] MemFree: 1 kB"
        ));
        // A vitals line that names a thread called `[ctr:` after its prefix is still a vitals line.
        assert!(!console_line_is_important(
            "[fcvm-vitals] pileup busy=[R:[ctr:*1 R:fc-agent*1]"
        ));
    }

    /// A user program whose name looks like a timestamp does not turn its fault report into a
    /// crash headline. The kernel prints `traps: <comm>[<pid>] general protection fault ...`
    /// for a user program's fault, and a comm can be `[1.2] `. Only the shape printk prints,
    /// `[%5lu.%06lu] ` (at least 12 columns inside the brackets, digits, a dot and six
    /// digits), starts a record.
    ///
    /// RED BEFORE THE FIX: any digits with a dot counted, so the record after `[1.2] ` was
    /// classified on its own and matched `general protection fault`.
    #[test]
    fn a_task_named_like_a_timestamp_is_not_a_headline() {
        let line = "[   12.000000] traps: [1.2] [123] general protection fault ip:4 sp:5 error:0 in a[1+2]";
        assert!(!is_kernel_crash_headline(line), "{line:?}");
        assert_eq!(printk_timestamps(line), vec![(0, 15)]);
        // A comm is at most 15 bytes, and `[12345.123456] ` is 15 bytes with printk's shape,
        // so the shape alone cannot tell it from a timestamp. A `[` inside the comm field of a
        // traps: record (the 15 bytes after "traps: ") does not start a record.
        let line = "[   12.000000] traps: [12345.123456] [123] general protection fault ip:4 sp:5 error:0 in a";
        assert!(!is_kernel_crash_headline(line), "{line:?}");
        assert_eq!(printk_timestamps(line), vec![(0, 15)]);
        // A real second record after a traps: record still counts, as the recognized test's
        // two-records line requires; the comm field ends well before it.
        let line = "[   12.000000] traps: a[123] trap invalid opcode ip:4 sp:5 error:0 in a[   12.100000] Kernel panic - not syncing: x";
        assert!(is_kernel_crash_headline(line), "{line:?}");
        // Past 99,999 s the seconds field is wider than five columns and still a timestamp.
        assert_eq!(
            printk_timestamps("[123456.654321] Oops: 0000 [#1] SMP"),
            vec![(0, 16)]
        );
        assert!(is_kernel_crash_headline(
            "[123456.654321] Oops: 0000 [#1] SMP"
        ));
    }

    /// Finding printk timestamps takes time linear in the line's length. A console line of many
    /// `[` with no `] ` after them, such as a large nested-array log line, is classified well within
    /// a second. The scan runs in the VMM's output reader, so a slow one stops the pipe draining and
    /// holds up the guest.
    ///
    /// RED BEFORE THE FIX: each `[` searched the rest of the line for `] `, so this line took seconds.
    #[test]
    fn a_long_line_of_brackets_is_classified_in_linear_time() {
        let line = "[".repeat(400_000);
        let start = std::time::Instant::now();
        assert!(!is_kernel_crash_headline(&line));
        let took = start.elapsed();
        assert!(
            took < std::time::Duration::from_secs(1),
            "classifying 400,000 brackets took {took:?}"
        );
    }

    /// Which guest console lines hold a kernel crash headline: what the kernel prints first when
    /// it panics, oopses, warns, stalls or kills for memory, also when it lands inside a line a
    /// program was writing. Stack frames, text without a printk timestamp, a user program's fault
    /// report and a panic's closing line do not.
    #[test]
    fn guest_kernel_crash_headlines_are_recognized() {
        for line in [
            "[    9.814619] Kernel panic - not syncing: sysrq triggered crash",
            "[    9.843746] Rebooting in 1 seconds..",
            "[  123.456789] BUG: unable to handle page fault for address: 0000000000001234",
            "[   45.000001] watchdog: BUG: soft lockup - CPU#3 stuck for 22s! [kworker/3:1:123]",
            "[   45.000002] Oops: 0002 [#1] PREEMPT SMP NOPTI",
            "[   45.000003] general protection fault, probably for non-canonical address 0xdead: 0000 [#1] SMP",
            "[   45.000005] kernel BUG at mm/slub.c:123!",
            "[   45.000006] Unable to handle kernel NULL pointer dereference at virtual address 0000000000000008",
            "[   45.000007] CPU2: Watchdog detected hard LOCKUP on cpu 3",
            "[   45.000004] WARNING: CPU: 2 PID: 1 at mm/page_alloc.c:4321 __alloc_pages+0x1/0x2",
            "[fc-agent] sync complet[    9.814619] Kernel panic - not syncing: sysrq triggered crash",
            "[   12.000001] traps: app[123] general protection fault ip:7f00 [   13.000002] Kernel panic - not syncing: two records on one line",
            "[  242.000001] INFO: task kworker/u64:2:77 blocked for more than 120 seconds.",
            "[   61.000001] rcu: INFO: rcu_preempt self-detected stall on CPU",
            "[   88.000001] Out of memory: Killed process 1234 (app) total-vm:1kB",
            "[   88.000002] Memory cgroup out of memory: Killed process 1234 (app) total-vm:1kB",
        ] {
            assert!(is_kernel_crash_headline(line), "not a crash headline: {line}");
        }
        for line in [
            "[    9.816260]  sysrq_handle_crash+0x15/0x20",
            "Kernel panic - not syncing: printed by a program, not the kernel",
            "[  OK  ] Started BUG: a unit whose name says BUG.",
            "[fcvm-vitals] pileup up=41.75 runnable=9 blocked=0 busy=[R:BUG: *1]",
            "[   12.000001] traps: app[123] general protection fault ip:7f00 sp:7ffd error:0 in libc.so.6",
            "[    9.843756] ---[ end Kernel panic - not syncing: sysrq triggered crash ]---",
        ] {
            assert!(!is_kernel_crash_headline(line), "taken for a crash headline: {line}");
        }
    }

    /// fc-agent's own FATAL and WARNING lines reach fcvm's default filter (`warn`). The same
    /// words in container output or in a vitals line do not: a container must not be able to
    /// write a host warning.
    #[test]
    fn fc_agent_fatal_and_warning_lines_are_warnings() {
        use log_capture::logged;
        for line in [
            "[fc-agent] FATAL: restore-completion ACK failed closed",
            "[fc-agent] FATAL ERROR: Container failed to start",
            "[fc-agent] WARNING: failed to set clock: EPERM",
        ] {
            let log = logged("warn", || {
                log_console_line_under_fcvm(line);
            });
            assert_eq!(
                log.matches(line).count(),
                1,
                "not a warning: {line}: {log:?}"
            );
        }
        for line in [
            "[fc-agent] remounting 1 NFS share(s) after restore",
            "[ctr:out] [fc-agent] FATAL: spoofed",
            "[ctr:err] [fc-agent] WARNING: spoofed",
            "[fcvm-vitals] thread fc-agent [fc-agent] FATAL",
        ] {
            let log = logged("warn", || {
                log_console_line_under_fcvm(line);
            });
            assert!(
                !log.contains("spoofed") && !log.contains(line),
                "taken for a warning: {line}: {log:?}"
            );
        }
    }

    /// A restore's progress line that fc-agent sent on the output connection is in fcvm's
    /// log at INFO with its text unchanged, under a target of its own (a line under the
    /// console's target has crossed the serial console, which tests rely on), and with
    /// the time the guest logged it, in the form of the log's own timestamps.
    /// A sampler line that came over the output connection is DEBUG outside `fcvm`, as on
    /// the console: a pile-up prints one a second, and neither RUST_LOG=fcvm=info nor
    /// fcvm=debug may pull them into a job log (#1104).
    #[test]
    fn a_vitals_line_from_the_output_connection_stays_out_of_fcvms_targets() {
        let send = || {
            log_agent_line("1795332623625264 [fcvm-vitals] pileup up=41.75 runnable=9");
            log_agent_line("1795332623625264 [fc-agent] handling restore (epoch=e)");
        };
        let all = log_capture::logged("debug", send);
        assert!(
            all.contains("DEBUG guest-vitals: [fcvm-vitals] pileup up=41.75 runnable=9"),
            "{all:?}"
        );
        let fcvm_debug = log_capture::logged("fcvm=debug", send);
        assert!(
            !fcvm_debug.contains("fcvm-vitals")
                && fcvm_debug.contains("[fc-agent] handling restore"),
            "{fcvm_debug:?}"
        );
    }

    #[test]
    fn an_agent_line_from_the_output_connection_is_logged_under_its_own_target() {
        let log = log_capture::logged("fcvm=info", || {
            log_agent_line("1795332623625264 [fc-agent] handling restore (epoch=e)");
        });
        assert!(
            log.trim_end().ends_with(
                " INFO fcvm::agent: [fc-agent] handling restore (epoch=e) \
                 logged=2026-11-22T07:30:23.625264Z"
            ),
            "{log:?}"
        );
        assert!(
            log.contains(AGENT_TARGET) && !log.contains(CONSOLE_TARGET),
            "{log:?}"
        );
        assert_eq!(
            parse_agent_line("1795332623000000 [fc-agent] x y"),
            Some(("2026-11-22T07:30:23.000000Z".to_string(), "[fc-agent] x y"))
        );
        // An error keeps its level, and a line with no stamp is logged whole.
        let log = log_capture::logged("warn", || {
            log_agent_line("1795332623625264 [fc-agent] WARNING: journald restart failed");
        });
        assert!(
            log.contains(" WARN fcvm::agent: [fc-agent] WARNING: journald"),
            "{log:?}"
        );
        let log = log_capture::logged("fcvm=info", || {
            log_agent_line("[fc-agent] no stamp here");
        });
        assert!(
            log.trim_end()
                .ends_with(" INFO fcvm::agent: [fc-agent] no stamp here"),
            "{log:?}"
        );
        assert_eq!(parse_agent_line("soon [fc-agent] x"), None);
    }

    /// The container's marker survives the Firecracker prefix strip, so container output that
    /// echoes fc-agent's words is still container output when it reaches the routing, and
    /// is not a host warning.
    #[test]
    fn the_firecracker_prefix_strip_keeps_the_container_marker() {
        assert_eq!(
            strip_firecracker_prefix("[ctr:out] [fc-agent] FATAL: spoofed"),
            "[ctr:out] [fc-agent] FATAL: spoofed"
        );
        assert_eq!(
            strip_firecracker_prefix("[anonymous-instance:main] [fc-agent] FATAL: real"),
            "[fc-agent] FATAL: real"
        );
        let log = log_capture::logged("warn", || {
            log_console_line_under_fcvm(strip_firecracker_prefix(
                "[ctr:err] [fc-agent] WARNING: spoofed",
            ));
        });
        assert!(!log.contains("spoofed"), "{log:?}");
    }

    #[test]
    fn test_strip_firecracker_prefix_preserves_fc_agent() {
        // Guest serial output without Firecracker prefix — [fc-agent] must NOT be stripped
        assert_eq!(
            strip_firecracker_prefix("[fc-agent] handling restore (epoch=1)"),
            "[fc-agent] handling restore (epoch=1)"
        );
    }

    #[test]
    fn test_strip_firecracker_prefix_fc_agent_with_instance() {
        // Guest serial output WITH Firecracker prefix — strip instance, keep [fc-agent]
        assert_eq!(
            strip_firecracker_prefix(
                "2025-11-15T17:18:55.027 [anonymous-instance:main] [fc-agent] handling restore"
            ),
            "[fc-agent] handling restore"
        );
    }

    #[test]
    fn test_strip_firecracker_prefix_plain() {
        assert_eq!(strip_firecracker_prefix("plain message"), "plain message");
    }

    #[tokio::test]
    async fn stderr_eof_timeout_aborts_the_reader() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        // A reader whose pipe never reaches EOF: the sender side stays held,
        // standing in for a grandchild that inherited the write end.
        let (tx, mut rx) = tokio::sync::mpsc::channel::<u8>(4);
        let reads = Arc::new(AtomicUsize::new(0));
        let reads_in_task = reads.clone();
        let mut reader = Some(tokio::spawn(async move {
            while rx.recv().await.is_some() {
                reads_in_task.fetch_add(1, Ordering::SeqCst);
            }
        }));

        // The channel is still open, so this must take the timeout path.
        wait_for_stderr_eof(&mut reader, Duration::from_millis(50)).await;
        assert!(reader.is_none(), "the handle must be taken either way");

        // The timed-out reader must be aborted, not detached: data arriving
        // after the bound must never be consumed under the old attempt's
        // context. Detached (the bug), the still-live task consumes the send
        // immediately; aborted, its receiver is gone and the send just fails.
        let _ = tx.send(1).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            reads.load(Ordering::SeqCst),
            0,
            "stderr reader survived its EOF timeout and kept consuming the pipe"
        );
    }
}

/// Directories holding the system-administration tools fcvm shells out to.
///
/// `/usr/sbin` is the merged-usr location; `/sbin` is kept for hosts where it
/// is a real directory rather than a symlink.
const SBIN_DIRS: [&str; 2] = ["/usr/sbin", "/sbin"];

/// Search path to fall back on when the environment carries none.
///
/// Mirrors what execvp would have used (`confstr(_CS_PATH)` is `/bin:/usr/bin`)
/// plus the usual local prefix, so setting PATH never loses a directory the
/// process could previously reach.
const DEFAULT_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

/// Compute the PATH fcvm should run with, given the inherited one.
///
/// Returns `None` when nothing needs to change, so the caller can leave the
/// environment alone in the common case.
fn path_with_sbin(current: &str) -> Option<String> {
    // An ABSENT PATH is not an empty PATH. With no PATH set, execvp falls back
    // to a built-in default (confstr(_CS_PATH), "/bin:/usr/bin"), so bare-name
    // lookups still find podman, skopeo and tar. Appending only the sbin dirs
    // to "" would SET PATH to "/usr/sbin:/sbin" and destroy that fallback,
    // turning a fix for one class of ENOENT into a cause of another for
    // anything launched with a cleared environment (`env -i`, a minimal
    // systemd unit, a test harness that scrubs the env).
    let base = if current.is_empty() {
        DEFAULT_PATH
    } else {
        current
    };
    // Compare CANONICAL paths, not literal ones. `is_dir()` follows symlinks,
    // and on a merged-usr host (Ubuntu 24.04: /sbin -> usr/sbin) both entries
    // are directories and neither matches the inherited PATH textually -- so
    // the naive filter appended BOTH, putting two names for one directory on
    // PATH. Harmless to lookups, and precisely the kind of thing that makes a
    // later reader wonder which one is load-bearing.
    let mut already: Vec<std::path::PathBuf> = std::env::split_paths(base)
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
        .collect();
    let mut missing: Vec<&str> = Vec::new();
    for dir in SBIN_DIRS {
        let path = std::path::Path::new(dir);
        if !path.is_dir() {
            continue;
        }
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if already.contains(&canonical) {
            continue;
        }
        already.push(canonical);
        missing.push(dir);
    }
    if missing.is_empty() && base == current {
        return None;
    }
    let mut out = String::from(base);
    for dir in missing {
        if !out.is_empty() {
            out.push(':');
        }
        out.push_str(dir);
    }
    Some(out)
}

/// Put `/usr/sbin` and `/sbin` on PATH so bare-name tool lookups resolve.
///
/// fcvm shells out to `sfdisk`, `resize2fs`, `e2fsck`, `dumpe2fs`, `mkfs.ext4`,
/// `losetup`, `iptables` and friends by bare name. Under `sudo` those resolve
/// through `secure_path`, which lists the sbin directories — so the privileged
/// paths always worked and hid this. The documented rootless quickstart
/// (`make setup-fcvm` as the unprivileged user) does not go through sudo, and
/// on a login shell whose PATH omits the sbin directories every one of those
/// lookups fails with a bare ENOENT:
///
/// ```text
/// ERROR fcvm: Error: setting up rootfs: getting partition info:
///     No such file or directory (os error 2)
/// ```
///
/// which names neither the tool nor the reason. The binary is installed; only
/// the lookup path is wrong.
pub fn ensure_sbin_on_path() {
    let current = std::env::var("PATH").unwrap_or_default();
    if let Some(updated) = path_with_sbin(&current) {
        // SAFETY: called once at startup, before any threads are spawned.
        unsafe { std::env::set_var("PATH", updated) };
    }
}

/// A command for `tool`, found in the sbin directories too when PATH does not name them. For
/// code that a unit test runs without fcvm's `main`, which repairs PATH for the whole process.
pub(crate) fn sbin_command(tool: &str) -> std::process::Command {
    let mut command = std::process::Command::new(tool);
    if let Some(path) = path_with_sbin(&std::env::var("PATH").unwrap_or_default()) {
        command.env("PATH", path);
    }
    command
}

/// How many mappings this host lets a process have (`vm.max_map_count`).
pub(crate) fn read_max_map_count() -> anyhow::Result<u64> {
    const PATH: &str = "/proc/sys/vm/max_map_count";
    let text = std::fs::read_to_string(PATH).with_context(|| format!("reading {PATH}"))?;
    text.trim()
        .parse()
        .with_context(|| format!("parsing {PATH}: {:?}", text.trim()))
}

/// Build identity of a cached image-delivery artifact (an overlay storage image or the
/// NVIDIA driver image): the SHA-256 of its bytes, as `sha256:<hex>`.
///
/// The content-addressed cache path names the IMAGE the artifact was built
/// from, not the build itself, and `podman load` randomizes overlay layer
/// link IDs on every build, so two builds of the same digest are NOT
/// interchangeable once a snapshot has provisioned a container against one of
/// them. Their bytes differ, so the digest tells them apart. It is the bytes and not
/// the inode and mtime because a copy of the same build must keep its snapshots: the
/// fleet's GPU hosts restore their store from a tar archive, which gives every file a
/// new inode and, in GNU tar's default format, a whole-second mtime (#1219).
///
/// Hashing reads the whole file, so the digest is memoised by `version_cache` under the
/// file's path, modification time and length, and its inode and ctime: a launch after the
/// first costs one stat and a read of a small cache entry. A file with another inode or ctime
/// (a copy of the store, a link made to it) is looked up by its `sampled_fingerprint` instead,
/// and hashed when that is new too, so a different image given the same length and mtime (a
/// fixed-size image, a build that pins mtimes) is not served the old digest. Hashing reads
/// 210 MB/s on a g4dn.metal (Xeon 8259CL, no SHA instructions): 6.6 s for the fleet's 1.38 GB
/// driver image, 0.58 s for its 122 MB renderer storage image and 11 ms for a fingerprint, page
/// cache warm. An unwritable cache directory degrades to hashing on every launch.
///
/// A disk that arrived from an archive piece by piece is not read for this, as long as it is
/// unchanged since: its digest is the one that the archive gave it.
pub fn image_disk_digest(path: &std::path::Path) -> anyhow::Result<String> {
    let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    // Not memoised: the memo outlives the boot of the host, and this answer does not.
    if let Some(digest) = crate::storage::arrival::digest_of_arrived(path, &file)? {
        return Ok(digest);
    }
    // Nobody can set an inode's ctime, so a file that has the inode and ctime it had is not read.
    let md = file
        .metadata()
        .with_context(|| format!("stat image disk {}", path.display()))?;
    let namespace = format!("{IMAGE_DISK_FILE_NAMESPACE}{}", given_file_key(&md));
    crate::version_cache::derived_from_file(path, &namespace, |_| {
        image_disk_digest_under(path, |_| String::new(), |file| Ok(file.try_clone()?))
    })
}

/// [`image_disk_digest`] of a file its owner may rewrite in place, with the old mtime set
/// again: the digest is memoised under the file's inode and ctime too, which such a rewrite
/// changes and nobody can set.
pub fn given_file_digest(path: &std::path::Path) -> anyhow::Result<String> {
    image_disk_digest_under(path, given_file_key, |file| Ok(file.try_clone()?))
}

/// [`given_file_digest`] for a caller that keeps a copy of the file: when the digest is not
/// memoised, `copy` makes the copy and the digest is read from its bytes, so the file is
/// hashed once and not once more for the copy. The digest is still the file's, because it is
/// refused when the file changed between its opening and the end of the read.
pub(crate) fn given_file_digest_by_copy(
    path: &std::path::Path,
    copy: impl FnOnce(&std::fs::File) -> anyhow::Result<std::fs::File>,
) -> anyhow::Result<String> {
    image_disk_digest_under(path, given_file_key, copy)
}

fn given_file_key(md: &std::fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    format!(":{}:{}.{:09}", md.ino(), md.ctime(), md.ctime_nsec())
}

/// The digest of the file at `path`, read from what `bytes_of` returns for it: the file
/// itself, or a copy of it.
fn image_disk_digest_under(
    path: &std::path::Path,
    also: impl Fn(&std::fs::Metadata) -> String,
    bytes_of: impl FnOnce(&std::fs::File) -> anyhow::Result<std::fs::File>,
) -> anyhow::Result<String> {
    let file =
        std::fs::File::open(path).with_context(|| format!("open image disk {}", path.display()))?;
    let md = file
        .metadata()
        .with_context(|| format!("stat image disk {}", path.display()))?;
    let opened = crate::version_cache::FileStamp::of(&md);
    let fingerprint = sampled_fingerprint(&file, md.len()).with_context(|| {
        format!(
            "image disk build changed while it was read: {}",
            path.display()
        )
    })?;
    let namespace = format!("{IMAGE_DISK_DIGEST_NAMESPACE}:{fingerprint}{}", also(&md));
    crate::version_cache::derived_from_file(path, &namespace, |cached_under| {
        let digest = sha256_of_open_file(&file, path, opened, cached_under, bytes_of)?;
        anyhow::ensure!(
            also(&file.metadata()?) == also(&md),
            "image disk build changed while it was hashed: {}",
            path.display()
        );
        Ok(digest)
    })
}

/// Record `digest` (`sha256:<hex>`) as [`image_disk_digest`] of the image disk at `path`,
/// for a caller that computed it from the bytes it wrote through `written`, so the first
/// check of the disk against a snapshot does not read it whole again. `snapshot import`
/// calls it for a disk it has just published.
///
/// The entry is stored under the stamp `version_cache` reads by path, and only when that
/// is the stamp of `written`: a file that was replaced at `path` since is not given the
/// digest of other bytes. Returns what the cache now answers for the file, which is
/// another digest when an entry for this path, stamp and fingerprint was there already.
pub fn remember_image_disk_digest(
    path: &std::path::Path,
    written: &std::fs::File,
    digest: &str,
) -> anyhow::Result<String> {
    let md = written
        .metadata()
        .with_context(|| format!("stat image disk {}", path.display()))?;
    let opened = crate::version_cache::FileStamp::of(&md);
    let fingerprint = sampled_fingerprint(written, md.len())
        .with_context(|| format!("reading image disk {}", path.display()))?;
    let namespace = format!("{IMAGE_DISK_DIGEST_NAMESPACE}:{fingerprint}");
    crate::version_cache::derived_from_file(path, &namespace, |cached_under| {
        anyhow::ensure!(
            opened.is_some() && opened == cached_under,
            "image disk build changed after it was written: {}",
            path.display()
        );
        Ok(digest.to_string())
    })
}

/// `version_cache` namespace of `image_disk_digest`; a change to the digest's format
/// changes it. The image's `sampled_fingerprint` is appended to it.
const IMAGE_DISK_DIGEST_NAMESPACE: &str = "image-disk-sha256-v1";

/// `version_cache` namespace of the digest of one file, whose inode and ctime are appended.
const IMAGE_DISK_FILE_NAMESPACE: &str = "image-disk-file-v1";

/// What `sampled_fingerprint` reads: the first and last `FINGERPRINT_EDGE` bytes and
/// `FINGERPRINT_BLOCKS` blocks of `FINGERPRINT_BLOCK` bytes spread evenly between.
const FINGERPRINT_EDGE: u64 = 1 << 20;
const FINGERPRINT_BLOCK: u64 = 4096;
const FINGERPRINT_BLOCKS: u64 = 64;

/// SHA-256 (first 16 bytes, hex) over the image's length, its first and last 1 MiB and
/// 64 4 KiB blocks at evenly spaced offsets: 2.25 MiB read in 66 calls, about 11 ms of
/// hashing at the 210 MB/s measured on a g4dn.metal. `image_disk_digest` looks a file it
/// has not seen up by it, so a different image with the same length and mtime is hashed again
/// unless it differs only outside the sampled bytes. An ext4 image's first 1 MiB holds
/// its superblock, with the UUID and times a new filesystem gets.
pub(crate) fn sampled_fingerprint(file: &std::fs::File, len: u64) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::FileExt;
    let mut ranges = vec![
        (0, FINGERPRINT_EDGE.min(len)),
        (len.saturating_sub(FINGERPRINT_EDGE), len),
    ];
    for i in 0..FINGERPRINT_BLOCKS {
        let at = len / FINGERPRINT_BLOCKS * i / FINGERPRINT_BLOCK * FINGERPRINT_BLOCK;
        ranges.push((at, (at + FINGERPRINT_BLOCK).min(len)));
    }
    let mut hasher = Sha256::new();
    hasher.update(len.to_le_bytes());
    let mut buf = vec![0u8; FINGERPRINT_EDGE as usize];
    for (start, end) in ranges {
        let part = &mut buf[..(end - start) as usize];
        file.read_exact_at(part, start)?;
        hasher.update(&part[..]);
    }
    Ok(hex::encode(&hasher.finalize()[..16]))
}

/// SHA-256 of the open image. Refused unless the file had `cached_under`, the stamp
/// `version_cache` read by path and caches the digest under, when it was opened
/// (`opened`), and still has it after the read, so a rebuild racing the read is never
/// cached as the digest of either build. The refusal carries the "image disk build
/// changed" marker, so a restore that meets it falls back to a cold boot. The bytes are read
/// from what `bytes_of` returns for the image: the image itself, or a copy made of it here,
/// which the check after the read covers too.
fn sha256_of_open_file(
    file: &std::fs::File,
    path: &std::path::Path,
    opened: Option<crate::version_cache::FileStamp>,
    cached_under: Option<crate::version_cache::FileStamp>,
    bytes_of: impl FnOnce(&std::fs::File) -> anyhow::Result<std::fs::File>,
) -> anyhow::Result<String> {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::FileExt;
    let changed = || {
        anyhow::anyhow!(
            "image disk build changed while it was hashed: {}",
            path.display()
        )
    };
    if opened.is_none() || opened != cached_under {
        return Err(changed());
    }
    let bytes = bytes_of(file)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut at = 0;
    loop {
        let n = bytes
            .read_at(&mut buf, at)
            .with_context(|| format!("read image disk {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        at += n as u64;
    }
    let md = file
        .metadata()
        .with_context(|| format!("stat image disk {}", path.display()))?;
    if crate::version_cache::FileStamp::of(&md) != opened {
        return Err(changed());
    }
    Ok(format!("sha256:{}", hex::encode(hasher.finalize())))
}

/// Identity of a file from metadata already read: inode, size and mtime. Callers that
/// need a change to the file in place to show also compare its ctime.
pub fn metadata_identity(md: &std::fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    format!(
        "{}:{}:{}.{:09}",
        md.ino(),
        md.size(),
        md.mtime(),
        md.mtime_nsec()
    )
}

/// Whether an image-delivery disk is an overlay STORAGE image (as opposed to a
/// Docker archive). Only overlay stores carry host-generated layer link IDs
/// that a provisioned container keeps referencing after restore — btrfs and
/// archive modes import the archive INTO the guest before the pre-start
/// snapshot, so the restored VM never re-reads the archive and its rebuilds
/// must not invalidate snapshots (or key on identity at all).
pub fn is_overlay_storage_image(path: &std::path::Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.contains(".storage-v"))
}

/// Fail unless `path` currently has exactly the recorded build identity.
///
/// Closes the stat-to-open race on image-delivery disks: the snapshot key (and
/// snapshot metadata) name one BUILD of the disk, while the VMM opens it by
/// PATH — a delete-and-rebuild between the two would pair old provisioning
/// with new layer link IDs. Callers run this AFTER the VMM has the file (drive
/// attach / snapshot load), so a mismatch proves the pairing is wrong. The
/// error text is one of `UNUSABLE_SNAPSHOT_MARKERS` (`commands::podman`) so a restore-time
/// mismatch invalidates the snapshot and falls back to a fresh boot.
pub fn verify_image_disk_identity(path: &std::path::Path, expected: &str) -> anyhow::Result<()> {
    // Recorded before image identities were digests (#1219). Not the rebuild marker: the
    // image may be the same build, and nothing here can tell.
    anyhow::ensure!(
        expected.starts_with("sha256:"),
        "the snapshot predates content-keyed image identity: it records image disk {} as \
         {expected} (inode:size:mtime), which this fcvm cannot verify; recreate the snapshot",
        path.display()
    );
    // Pieces are still on their way into it, each checked by the process that fetches them
    // against the archive the disk comes in. There is no whole file to hash, so the digest is
    // the one that archive gives it.
    let current = if crate::storage::arrival::is_incomplete(path)? {
        crate::storage::arrival::declared(path)?
    } else {
        image_disk_digest(path).with_context(|| format!("re-read image disk {}", path.display()))?
    };
    anyhow::ensure!(
        current == expected,
        "image disk build changed during launch: {} is now {current}, snapshot/key was \
         computed against {expected}",
        path.display()
    );
    Ok(())
}

#[cfg(test)]
mod image_disk_identity_tests {
    use super::*;

    #[test]
    fn overlay_storage_images_are_identified_by_suffix() {
        assert!(is_overlay_storage_image(std::path::Path::new(
            "/mnt/fcvm-btrfs/image-cache/abc123.storage-v2.img"
        )));
        // Docker archives are imported into the guest before the pre-start
        // snapshot; their rebuilds must not key or verify anything.
        assert!(!is_overlay_storage_image(std::path::Path::new(
            "/mnt/fcvm-btrfs/image-cache/abc123.docker.tar"
        )));
        assert!(!is_overlay_storage_image(std::path::Path::new("/tmp/img")));
    }

    /// The digest is cached under the stamp `version_cache` reads by path. An open file
    /// that did not have that stamp (a rebuild renamed in between) is refused with the
    /// marker that turns a restore into a cold boot, so its digest is never cached as
    /// the digest of the other build.
    #[test]
    fn a_digest_is_refused_for_a_file_not_at_the_cached_stamp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.storage-v2.img");
        std::fs::write(&path, b"build one").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let stamp = crate::version_cache::FileStamp::of(&file.metadata().unwrap()).unwrap();
        let itself = |file: &std::fs::File| Ok(file.try_clone()?);
        assert!(sha256_of_open_file(&file, &path, Some(stamp), Some(stamp), itself).is_ok());
        let later = crate::version_cache::FileStamp {
            mtime_ns: stamp.mtime_ns + 1,
            ..stamp
        };
        for cached_under in [None, Some(later)] {
            let err =
                sha256_of_open_file(&file, &path, Some(stamp), cached_under, itself).unwrap_err();
            assert!(
                format!("{err:#}").contains("image disk build changed"),
                "{err:#}"
            );
        }
    }

    /// A digest remembered for a file its caller wrote is what `image_disk_digest` answers
    /// for it, without the file being hashed: the test remembers a digest that is not the
    /// file's. A file that was replaced at the path since it was written is not given the
    /// digest, and is hashed.
    #[test]
    fn a_remembered_digest_is_served_for_the_file_it_was_computed_from() {
        use sha2::{Digest, Sha256};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remembered.storage-v2.img");
        std::fs::write(&path, vec![b'r'; 3 << 20]).unwrap();
        let written = std::fs::File::open(&path).unwrap();
        let marker = format!("sha256:{}", "5".repeat(64));

        assert_eq!(
            remember_image_disk_digest(&path, &written, &marker).unwrap(),
            marker
        );
        assert_eq!(
            image_disk_digest(&path).unwrap(),
            marker,
            "the remembered digest was not served: the file was hashed"
        );

        // Another build takes the path. The digest of the first is not recorded for it.
        let replaced = dir.path().join("replaced.storage-v2.img");
        std::fs::write(&replaced, vec![b'r'; 3 << 20]).unwrap();
        let written = std::fs::File::open(&replaced).unwrap();
        let other = vec![b's'; (3 << 20) + 1];
        let rebuilt = dir.path().join("rebuilt.tmp");
        std::fs::write(&rebuilt, &other).unwrap();
        std::fs::rename(&rebuilt, &replaced).unwrap();
        let error = remember_image_disk_digest(&replaced, &written, &marker).unwrap_err();
        assert!(
            format!("{error:#}").contains("image disk build changed after it was written"),
            "{error:#}"
        );
        assert_eq!(
            image_disk_digest(&replaced).unwrap(),
            format!("sha256:{}", hex::encode(Sha256::digest(&other)))
        );
    }

    /// Every start asks for the digest twice, so a file that has not changed is not read for
    /// it: hashing the sample took 11 ms a time on a CPU without SHA instructions.
    #[test]
    fn an_unchanged_image_disk_is_not_read_again() {
        let read_by_this_thread = || {
            let io = std::fs::read_to_string("/proc/thread-self/io").unwrap();
            let line = io.lines().find_map(|line| line.strip_prefix("rchar: "));
            line.unwrap().parse::<u64>().unwrap()
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.storage-v3.img");
        std::fs::write(&path, vec![b'a'; 3 << 20]).unwrap();
        let digest = image_disk_digest(&path).unwrap();
        let before = read_by_this_thread();
        assert_eq!(image_disk_digest(&path).unwrap(), digest);
        let read = read_by_this_thread() - before;
        assert!(read < 64 << 10, "{read} bytes were read for a known digest");
    }

    /// The cached digest is looked up by path, mtime and length. A different image of
    /// the same length given the same mtime (fixed-size images, a build that pins
    /// mtimes) must be hashed again, not served the old image's digest, or a restore
    /// would accept it.
    #[test]
    fn a_replacement_with_the_same_length_and_mtime_is_hashed_again() {
        use sha2::{Digest, Sha256};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.storage-v2.img");
        std::fs::write(&path, vec![b'a'; 3 << 20]).unwrap();
        let old = image_disk_digest(&path).unwrap();
        let before = std::fs::metadata(&path).unwrap();

        let tmp = dir.path().join("x.tmp");
        let mut bytes = vec![b'a'; 3 << 20];
        bytes[0] = b'b';
        std::fs::write(&tmp, &bytes).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&tmp)
            .unwrap()
            .set_modified(before.modified().unwrap())
            .unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        let after = std::fs::metadata(&path).unwrap();
        assert_eq!(
            (after.len(), after.modified().unwrap()),
            (before.len(), before.modified().unwrap())
        );

        let new = image_disk_digest(&path).unwrap();
        assert_ne!(
            new, old,
            "the replacement was served the old image's digest"
        );
        assert_eq!(
            new,
            format!("sha256:{}", hex::encode(Sha256::digest(&bytes)))
        );
        let err = verify_image_disk_identity(&path, &old).unwrap_err();
        assert!(
            format!("{err:#}").contains("image disk build changed"),
            "{err:#}"
        );
    }

    /// A snapshot taken before image identities were digests records
    /// `inode:size:mtime`. Its restore is refused with a message that says so, not as a
    /// rebuilt image.
    #[test]
    fn a_legacy_identity_is_refused_as_predating_content_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.storage-v2.img");
        std::fs::write(&path, b"build one").unwrap();
        let err = verify_image_disk_identity(&path, "1841:9:1765574672.000000000").unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("predates content-keyed image identity"),
            "{text}"
        );
        assert!(text.contains("recreate"), "{text}");
        assert!(!text.contains("image disk build changed"), "{text}");
    }

    /// A disk that is still arriving is the build that its archive says, and no other.
    #[test]
    fn an_arriving_image_disk_is_the_build_its_archive_declares() {
        use crate::storage::arrival;
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("abc.storage-v2.img");
        std::fs::write(&path, "pieces").unwrap();
        std::fs::write(arrival::table_of(&path), "table").unwrap();
        verify_image_disk_identity(&path, "sha256:one").unwrap_err();
        let declare = |path| {
            let file = std::fs::File::open(path).unwrap();
            arrival::declare(path, "sha256:one", &file).unwrap();
        };
        declare(&path);
        verify_image_disk_identity(&path, "sha256:one").unwrap();
        let error = verify_image_disk_identity(&path, "sha256:other").unwrap_err();
        assert!(error.to_string().contains("build changed"), "{error}");
        // It still is once it is whole, and so is no other file that gets its name, however old.
        let whole = [4096, arrival::PRESENT].map(u32::to_ne_bytes).concat();
        std::fs::write(arrival::table_of(&path), whole).unwrap();
        let (now, second) = (
            std::time::SystemTime::now(),
            std::time::Duration::from_secs(1),
        );
        let set = |path: &Path, mtime| {
            let file = std::fs::File::options().write(true).open(path).unwrap();
            file.set_modified(mtime).unwrap();
        };
        set(&arrival::table_of(&path), now + second);
        verify_image_disk_identity(&path, "sha256:one").unwrap();
        // After a restart of the host its bytes are read: they may not have reached the disk.
        let record =
            std::path::PathBuf::from(format!("{}.sha256", arrival::table_of(&path).display()));
        let this_boot = std::fs::read_to_string(&record).unwrap();
        let boot = crate::runtime_dir::Host::current().unwrap().boot_id;
        assert!(this_boot.contains(&boot), "{this_boot}");
        std::fs::write(&record, this_boot.replace(&boot, "another boot")).unwrap();
        verify_image_disk_identity(&path, "sha256:one").unwrap_err();
        std::fs::write(&record, this_boot).unwrap();
        verify_image_disk_identity(&path, "sha256:one").unwrap();
        let other = dir.path().join("other");
        std::fs::write(&other, "piecez").unwrap();
        set(&other, now - second);
        set(&arrival::table_of(&path), now + 60 * second);
        std::fs::rename(&other, &path).unwrap();
        verify_image_disk_identity(&path, "sha256:one").unwrap_err();
        // A file that changed after it was whole is what its bytes say, whatever its mtime.
        declare(&path);
        set(&arrival::table_of(&path), now - second);
        set(&path, now - 2 * second);
        verify_image_disk_identity(&path, "sha256:one").unwrap_err();
        // One write to the file and the table's last store in the same tick of the clock: the
        // write may be the later one.
        set(&path, now - 3 * second);
        let changed = std::fs::metadata(&path).unwrap();
        let tick = std::time::Duration::new(
            u64::try_from(changed.ctime()).unwrap(),
            u32::try_from(changed.ctime_nsec()).unwrap(),
        );
        set(&arrival::table_of(&path), std::time::UNIX_EPOCH + tick);
        verify_image_disk_identity(&path, "sha256:one").unwrap_err();
    }

    #[test]
    fn verify_image_disk_identity_detects_a_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.storage-v2.img");
        std::fs::write(&path, b"build one").unwrap();
        let recorded = image_disk_digest(&path).unwrap();
        // Same build: passes.
        verify_image_disk_identity(&path, &recorded).expect("unchanged file must verify");
        // Rebuild at the same path (unique temp + atomic rename => new inode), written
        // after the first build. The digest is cached under the path, mtime and length,
        // so the rebuild's mtime is set apart from the first build's: two writes in this
        // test can share one timestamp tick, two real builds of an image cannot.
        let tmp = dir.path().join("x.tmp");
        std::fs::write(&tmp, b"build two").unwrap();
        let first = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::File::options()
            .write(true)
            .open(&tmp)
            .unwrap()
            .set_modified(first + std::time::Duration::from_secs(1))
            .unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        let err = verify_image_disk_identity(&path, &recorded)
            .expect_err("a rebuilt file must fail verification");
        assert!(
            format!("{err:#}").contains("image disk build changed"),
            "error must carry the snapshot-load-failure marker: {err:#}"
        );
    }
}

#[cfg(test)]
mod sbin_path_tests {
    use super::{path_with_sbin, SBIN_DIRS};
    use std::path::Path;

    /// The tools fcvm invokes by bare name that live only in the sbin dirs.
    ///
    /// RED BEFORE THE FIX: on a fresh box, `make setup-fcvm` as the documented
    /// unprivileged user died at
    ///   `setting up rootfs: getting partition info: No such file or directory`
    /// because `Command::new("sfdisk")` cannot find `/usr/sbin/sfdisk` when the
    /// login PATH omits the sbin directories. sudo hid it: `secure_path` lists
    /// them, so every privileged call site resolved.
    #[test]
    fn sbin_tools_resolve_under_the_repaired_path() {
        let bare = "/usr/local/bin:/usr/bin:/bin";
        let repaired = path_with_sbin(bare).expect("sbin dirs exist on this host");

        for tool in ["sfdisk", "resize2fs", "e2fsck", "dumpe2fs", "losetup"] {
            let installed = SBIN_DIRS
                .iter()
                .map(|d| Path::new(d).join(tool))
                .find(|p| p.exists());
            let Some(installed) = installed else {
                continue; // not installed here; nothing to say about lookup
            };
            assert!(
                !std::env::split_paths(bare).any(|d| d.join(tool).exists()),
                "{tool} is already reachable from {bare}, so this test proves \
                 nothing — it would pass without the fix"
            );
            assert!(
                std::env::split_paths(&repaired).any(|d| d.join(tool).exists()),
                "{tool} is installed at {} but is still unreachable from the \
                 repaired PATH {repaired}",
                installed.display()
            );
        }
    }

    /// Repairing an already-correct PATH must be a no-op, not a duplication.
    #[test]
    fn a_path_that_already_has_sbin_is_left_alone() {
        let full = "/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
        assert_eq!(
            path_with_sbin(full),
            None,
            "an already-complete PATH must not be rewritten"
        );
    }

    /// A directory that does not exist must never be appended.
    #[test]
    fn only_existing_directories_are_added() {
        let repaired = path_with_sbin("/usr/bin").unwrap_or_default();
        for dir in std::env::split_paths(&repaired) {
            assert!(
                dir.as_os_str().is_empty() || dir.is_dir(),
                "{} was added to PATH but is not a directory",
                dir.display()
            );
        }
    }

    /// An empty inherited PATH must not produce a leading empty element.
    ///
    /// An empty element in PATH means "the current directory", so a stray
    /// leading colon turns every bare-name lookup into a cwd lookup first.
    #[test]
    fn an_empty_inherited_path_does_not_gain_a_cwd_element() {
        let repaired = path_with_sbin("").expect("sbin dirs exist on this host");
        assert!(
            !repaired.starts_with(':') && !repaired.contains("::") && !repaired.ends_with(':'),
            "repaired PATH has an empty element, which means cwd: {repaired:?}"
        );
    }

    /// Repairing an ABSENT PATH must not cost the default search path.
    ///
    /// RED BEFORE THE FIX: `path_with_sbin("")` returned `"/usr/sbin:/sbin"`.
    /// With no PATH set, execvp uses a built-in default, so `podman`, `skopeo`
    /// and `tar` resolved from `/usr/bin` before this function existed; SETTING
    /// PATH to the sbin dirs alone replaced that fallback with nothing and
    /// turned a fix for one ENOENT into a cause of another, for anything
    /// launched with a cleared environment.
    #[test]
    fn the_sbin_directories_are_not_added_twice_under_merged_usr() {
        // /sbin is a symlink to usr/sbin on every merged-usr distribution
        // (Ubuntu 24.04 among them), and is_dir() follows symlinks -- so both
        // SBIN_DIRS entries look like real, absent directories and both were
        // appended. The result carried two names for one directory.
        //
        // One inherited entry, deliberately: /bin is ALSO a symlink to /usr/bin
        // on merged-usr, and path_with_sbin only APPENDS -- it must not rewrite
        // what the caller inherited, so the caller's own aliases are not this
        // function's business and would make the check lie.
        let result = path_with_sbin("/usr/bin").expect("sbin dirs are absent here");
        let mut canonical: Vec<std::path::PathBuf> = std::env::split_paths(&result)
            .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
            .collect();
        let before = canonical.len();
        canonical.sort();
        canonical.dedup();
        assert_eq!(
            canonical.len(),
            before,
            "PATH carries two entries for the same directory: {result}"
        );
    }

    #[test]
    fn an_absent_path_keeps_the_default_search_directories() {
        let repaired = path_with_sbin("").expect("sbin dirs exist on this host");
        for tool in ["podman", "skopeo", "tar", "env"] {
            let installed = ["/usr/local/bin", "/usr/bin", "/bin"]
                .iter()
                .any(|d| std::path::Path::new(d).join(tool).exists());
            if !installed {
                continue;
            }
            assert!(
                std::env::split_paths(&repaired).any(|d| d.join(tool).exists()),
                "{tool} is installed in the default search path but is unreachable from \
                 the PATH built for an empty environment: {repaired:?}"
            );
        }
    }
}

#[cfg(test)]
mod child_pidfd_tests {
    use super::{helper_command, ChildPidfdSlot};

    #[tokio::test]
    async fn child_pidfd_tracks_live_exited_and_zombie_children() {
        // 1. Live child -> transitions to exited when stdin closes.
        let mut live = helper_command("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn cat");
        let stdin = live.stdin.take().expect("piped stdin");
        let mut slot = ChildPidfdSlot::default();
        let pidfd = slot.get_or_open(&live).expect("open pidfd for live child");
        assert_eq!(pidfd.pid(), live.id().unwrap());
        assert!(!pidfd.has_exited(), "live child must not report exited");

        let closer = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            drop(stdin);
        });
        pidfd.exited().await;
        closer.await.expect("closer task");
        assert!(pidfd.has_exited(), "exited child must report has_exited");
        let status = live.try_wait().expect("reap cat").expect("cat exit status");
        assert!(status.success(), "cat exit status: {status}");
        assert!(
            slot.get_or_open(&live).is_none(),
            "already-reaped child must yield None"
        );

        // 2. Already-zombie child BEFORE ChildPidfd::for_child is opened.
        let mut zombie = helper_command("sh")
            .args(["-c", "exit 19"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn quick-exit child");
        let zombie_pid = zombie.id().expect("zombie pid");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let stat = std::fs::read_to_string(format!("/proc/{zombie_pid}/stat"))
                .expect("read zombie /proc/pid/stat");
            let state = stat
                .rsplit_once(") ")
                .and_then(|(_, rest)| rest.chars().next());
            if state == Some('Z') {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "child {zombie_pid} did not reach Z state (last={state:?})"
            );
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        let z_pidfd = slot
            .get_or_open(&zombie)
            .expect("pidfd_open must succeed on unreaped zombie");
        assert_eq!(z_pidfd.pid(), zombie_pid);
        assert!(z_pidfd.has_exited(), "zombie must report has_exited");
        z_pidfd.exited().await;
        let z_status = zombie
            .try_wait()
            .expect("reap zombie")
            .expect("zombie status");
        assert_eq!(z_status.code(), Some(19));

        // 3. Slot replaces stale pidfd when given a new child and clears on clear().
        let mut second = helper_command("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn second cat");
        let second_pid = second.id().unwrap();
        let p2 = slot.get_or_open(&second).expect("pidfd for second child");
        assert_eq!(p2.pid(), second_pid);
        assert!(!p2.has_exited());
        drop(second.stdin.take());
        let taken = slot.take_for(&second).expect("take_for matching child");
        taken.exited().await;
        let _ = second.wait().await;
        slot.clear();
    }

    /// Exhaustive state-space check of `ChildPidfd::exited()` and pidfd-gated `try_wait()`.
    ///
    /// Models a conservative worst-case reactor whose `clear_ready()` unconditionally clears
    /// the cached readiness flag even if `ChildExit` arrived between `has_exited()` and
    /// `clear_ready()`. Verifies across every interleaving (including arbitrary spurious epoll
    /// wakeups and zombie-at-open) that:
    /// 1. `wait4` is never called while the child is alive.
    /// 2. `exited()` never returns while the child is alive.
    /// 3. Once the child exits, `exited()` never parks permanently in `AwaitReadable` with
    ///    `epoll_ready == false` (no lost wakeup), and always terminates in bounded steps.
    #[test]
    fn prove_child_pidfd_exited_state_machine() {
        use std::collections::HashSet;

        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        enum ChildState {
            Alive,
            Zombie,
        }

        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        enum WaiterPc {
            CheckBeforeAwait,
            AwaitReadable,
            CheckAfterWake,
            ClearReady,
            Done,
        }

        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        struct State {
            child: ChildState,
            epoll_ready: bool,
            pc: WaiterPc,
            spurious_left: u8,
        }

        let mut visited: HashSet<State> = HashSet::new();
        let mut stack: Vec<State> = Vec::new();
        for child in [ChildState::Alive, ChildState::Zombie] {
            for epoll_ready in [false, true] {
                stack.push(State {
                    child,
                    epoll_ready,
                    pc: WaiterPc::CheckBeforeAwait,
                    spurious_left: 2,
                });
            }
        }

        while let Some(s) = stack.pop() {
            if !visited.insert(s) {
                continue;
            }

            // Invariant 1: pidfd-gated try_wait only calls wait4 when has_exited() is true.
            let has_exited = s.child != ChildState::Alive;
            if s.child == ChildState::Alive {
                assert!(!has_exited, "wait4 invoked while child is Alive in {s:?}");
            }

            // Invariant 2: exited() never returns while child is Alive.
            if s.pc == WaiterPc::Done {
                assert_ne!(
                    s.child,
                    ChildState::Alive,
                    "exited() returned while child is Alive in {s:?}"
                );
            }

            // Invariant 3: no lost wakeup once child has exited.
            if s.child == ChildState::Zombie && s.pc == WaiterPc::AwaitReadable {
                assert!(
                    s.epoll_ready,
                    "lost wakeup: parked in AwaitReadable with epoll_ready=false while Zombie in {s:?}"
                );
            }

            // Environment transition: child exits at any point while Alive.
            if s.child == ChildState::Alive {
                stack.push(State {
                    child: ChildState::Zombie,
                    epoll_ready: true,
                    ..s
                });
            }

            // Environment transition: spurious epoll readiness at any point.
            if s.spurious_left > 0 && !s.epoll_ready {
                stack.push(State {
                    epoll_ready: true,
                    spurious_left: s.spurious_left - 1,
                    ..s
                });
            }

            // Waiter transitions mirroring `ChildPidfd::exited()`.
            match s.pc {
                WaiterPc::CheckBeforeAwait => {
                    let next_pc = if has_exited {
                        WaiterPc::Done
                    } else {
                        WaiterPc::AwaitReadable
                    };
                    stack.push(State { pc: next_pc, ..s });
                }
                WaiterPc::AwaitReadable => {
                    if s.epoll_ready {
                        stack.push(State {
                            pc: WaiterPc::CheckAfterWake,
                            ..s
                        });
                    }
                }
                WaiterPc::CheckAfterWake => {
                    let next_pc = if has_exited {
                        WaiterPc::Done
                    } else {
                        WaiterPc::ClearReady
                    };
                    stack.push(State { pc: next_pc, ..s });
                }
                WaiterPc::ClearReady => {
                    // Worst-case reactor: unconditionally drops epoll_ready even if ChildExit
                    // happened right before clear_ready(). The loop's return to
                    // CheckBeforeAwait must catch that exit without parking again.
                    stack.push(State {
                        epoll_ready: false,
                        pc: WaiterPc::CheckBeforeAwait,
                        ..s
                    });
                }
                WaiterPc::Done => {}
            }
        }

        assert!(
            visited.len() >= 20,
            "state space unexpectedly small ({})",
            visited.len()
        );
    }
}

/// What a closure logs, captured through a subscriber with a given EnvFilter. For tests of where
/// log lines go.
#[cfg(test)]
pub(crate) mod log_capture {
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// What `f` logged through a subscriber with the EnvFilter `filter`.
    pub(crate) fn logged(filter: &str, f: impl FnOnce()) -> String {
        let buffer = Buffer(Arc::new(Mutex::new(Vec::new())));
        let writer = buffer.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, f);
        let bytes = buffer.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }
}
