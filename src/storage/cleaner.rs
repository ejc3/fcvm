//! Ask btrfs to drop deleted subvolumes when fcvm deletes them, not at the next tick of the
//! transaction kthread.
//!
//! `btrfs subvolume delete` only detaches a subvolume. Its tree and every extent reference
//! it holds are dropped later by the filesystem's cleaner thread, and the cleaner runs when
//! the transaction kthread wakes it: once a commit interval, 30 s by default. A snapshot
//! create deletes the generation it replaces (`<tag>.old` and its `disk/`), so on a host
//! that sleeps VMs all the time the cleaner finds every generation deleted in the last 30 s
//! at once. Each generation's subvolume holds a reference on every extent of its memory
//! file, because the diff written into the next generation copied every leaf of the file's
//! extent items: in `potatobench burst` at 8 wakes and 8 sleeps a trial, a dead generation
//! cost the cleaner 6,008 data reference drops at the median and its `disk/` 1,162, about
//! 4 million in 70 trials (#2266).
//!
//! btrfs reserves metadata for every pending delayed reference head, so a pass that drops
//! a few hundred generations holds the metadata space at its reservation ceiling for two
//! to four seconds (bytes_may_use 8.7 GiB against 1 GiB of metadata on a 165 GiB store).
//! Every other reservation then waits on a ticket behind the cleaner's: a restore's
//! `mkdir` of its disk directory, its extent count's xattr and its reflink all waited 0.6
//! to 1.3 s together, ending at the same instant, about one trial in 30 to 150.
//!
//! [`drop_deleted_subvolumes`] wakes the cleaner when a deleted subvolume is queued for it.
//! The same work then runs in pieces of one generation, right after each deletion, instead
//! of all at once every 30 s.

use std::os::fd::AsRawFd;
use std::path::Path;

/// `BTRFS_IOC_SUBVOL_SYNC_WAIT`: `_IOW(0x94, 65, struct btrfs_ioctl_subvol_wait)`, Linux 6.8.
const BTRFS_IOC_SUBVOL_SYNC_WAIT: libc::c_ulong = 0x4010_9441;
/// The mode of [`BTRFS_IOC_SUBVOL_SYNC_WAIT`] that counts the deleted subvolumes the cleaner
/// has not dropped yet (`BTRFS_SUBVOL_SYNC_COUNT`).
const BTRFS_SUBVOL_SYNC_COUNT: u32 = 2;
/// `BTRFS_IOC_START_SYNC`: `_IOR(0x94, 24, __u64)`. Asks the transaction kthread to commit
/// and returns without waiting for the commit; the kthread wakes the cleaner on every pass.
const BTRFS_IOC_START_SYNC: libc::c_ulong = 0x8008_9418;

/// `struct btrfs_ioctl_subvol_wait` (include/uapi/linux/btrfs.h).
#[repr(C)]
#[derive(Default)]
struct SubvolWait {
    subvolid: u64,
    mode: u32,
    count: u32,
}

/// How many deleted subvolumes on the filesystem holding `dir` wait for the cleaner. None
/// where the filesystem cannot say: not btrfs, or a kernel older than 6.8.
fn queued(dir: &std::fs::File) -> Option<u32> {
    let mut args = SubvolWait {
        mode: BTRFS_SUBVOL_SYNC_COUNT,
        ..Default::default()
    };
    // SAFETY: the descriptor is open and `args` is a live, writable struct of the layout
    // the request number encodes.
    let rc = unsafe {
        libc::ioctl(
            dir.as_raw_fd(),
            BTRFS_IOC_SUBVOL_SYNC_WAIT as _,
            &mut args as *mut SubvolWait,
        )
    };
    (rc == 0).then_some(args.count)
}

/// `BTRFS_IOC_FS_INFO`: `_IOR(0x94, 31, struct btrfs_ioctl_fs_info_args)`.
const BTRFS_IOC_FS_INFO: libc::c_ulong = 0x8400_941f;

/// `struct btrfs_ioctl_fs_info_args` (include/uapi/linux/btrfs.h), 1024 bytes.
#[repr(C)]
struct FsInfo {
    max_id: u64,
    num_devices: u64,
    fsid: [u8; 16],
    nodesize: u32,
    sectorsize: u32,
    clone_alignment: u32,
    csum_type: u16,
    csum_size: u16,
    flags: u64,
    generation: u64,
    metadata_uuid: [u8; 16],
    reserved: [u8; 944],
}

/// The argument that makes the fcvm binary the commit request's helper, `fcvm __btrfs-kick
/// <lock fd> <dir>` ([`main_if_helper`]). Not a subcommand: the helper parses nothing else.
pub const HELPER_ARG: &str = "__btrfs-kick";

/// The helper's command name (`/proc/<pid>/comm`, 15 bytes at most). The stray-process
/// checks (`scripts/lib/vm-evidence.sh`, `bench/chromium/corpus_mem.py`) leave it out: it is
/// not a VM and exits within one commit interval.
pub const HELPER_COMM: &std::ffi::CStr = c"fcvm-btrfs-kick";

/// Set by the fcvm binary ([`enable`]). A library caller (a test binary) never starts a
/// helper: its own executable is not fcvm.
static ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Let [`drop_deleted_subvolumes`] start its helper from this process's executable, unless
/// `FCVM_CGROUP_PARENT=none` ([`helper_allowed`]). Called by the fcvm binary's `main`.
pub fn enable() {
    if helper_allowed(std::env::var(crate::cgroup::PARENT_ENV).ok().as_deref()) {
        ENABLED.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Whether this process may start the helper, given `FCVM_CGROUP_PARENT`. Not with `none`:
/// a harness placed fcvm in a cgroup it removes once fcvm has exited, and the helper,
/// which outlives its caller by up to one commit interval and has no VM scope's origin to
/// move to, would keep that cgroup populated and its `rmdir` failing with EBUSY.
fn helper_allowed(placement: Option<&str>) -> bool {
    placement != Some("none")
}

/// Wake the btrfs cleaner of the filesystem holding `path` when deleted subvolumes wait for
/// it, so it drops them now rather than at the transaction kthread's next tick. Returns how
/// many were waiting when it asked; None when none were, a request is already in flight, or
/// it could not ask (not btrfs, an older kernel, a path that cannot be opened, a process
/// other than the fcvm binary). Never fails and never waits for the request: a subvolume it
/// cannot hurry is still dropped at the next tick.
///
/// The request (`BTRFS_IOC_START_SYNC`) blocks its caller until the transaction it names
/// begins to commit, and that can be the kthread's next tick, 30 s later: a request made
/// while the kthread is in a commit of its own wakes a task that is already running, which
/// then sleeps its whole interval (observed: teardowns held 30.0 s in
/// `btrfs_commit_transaction_async < btrfs_ioctl_start_sync`). With the request in the
/// deleting process, a bulk `fcvm snapshots prune --all` of 447 snapshots took over 86
/// minutes on CI against 7 s without it (#2307). So the request is made by a helper process
/// nothing waits for ([`spawn_helper`]), and at most one is in flight per filesystem and data
/// directory: the helper holds an exclusive `flock` on `<data_dir>/btrfs-kick-<fs uuid>.lock`
/// until it exits, and a caller that finds the lock held asks nothing.
pub fn drop_deleted_subvolumes(path: &Path) -> Option<u32> {
    if !ENABLED.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    // Measurement switch (start-rate disk experiments, not for main): no START_SYNC per stop.
    if std::env::var(NO_KICK_ENV).is_ok_and(|v| v == "1") {
        return None;
    }
    ask(path, &crate::paths::data_dir(), || {
        std::process::Command::new("/proc/self/exe")
    })
}

/// `1` turns [`drop_deleted_subvolumes`] off: teardown asks btrfs for no commit.
pub const NO_KICK_ENV: &str = "FCVM_NO_BTRFS_KICK";

/// [`drop_deleted_subvolumes`] with the in-flight lock in `lock_dir` and the helper started
/// by `helper` (a command to which the helper's arguments are added).
pub(crate) fn ask(
    path: &Path,
    lock_dir: &Path,
    helper: impl FnOnce() -> std::process::Command,
) -> Option<u32> {
    let dir = super::fs_handle::open_for_filesystem_ioctl(path).ok()?;
    let waiting = queued(&dir).filter(|&count| count > 0)?;
    let uuid = filesystem_uuid(&dir)?;
    let lock = take_in_flight(&lock_dir.join(lock_name(&uuid)))?;
    spawn_helper(helper(), lock, path, crate::cgroup::origin_procs()).map(|_| waiting)
}

/// The id of the btrfs filesystem holding `dir` (`BTRFS_IOC_FS_INFO`), the same for every
/// subvolume of it. `statfs`'s `f_fsid` is not: btrfs folds the subvolume's root id into it.
fn filesystem_uuid(dir: &std::fs::File) -> Option<[u8; 16]> {
    // SAFETY: an all-zero FsInfo is valid; zero flags ask for the fields every kernel fills.
    let mut info: FsInfo = unsafe { std::mem::zeroed() };
    // SAFETY: the descriptor is open and `info` is a live, writable struct of the layout
    // the request number encodes.
    let rc = unsafe {
        libc::ioctl(
            dir.as_raw_fd(),
            BTRFS_IOC_FS_INFO as _,
            &mut info as *mut FsInfo,
        )
    };
    (rc == 0).then_some(info.fsid)
}

/// The in-flight lock's file name for the filesystem `uuid`.
fn lock_name(uuid: &[u8; 16]) -> String {
    let hex: String = uuid.iter().map(|b| format!("{b:02x}")).collect();
    format!("btrfs-kick-{hex}.lock")
}

/// The lock file at `path`, locked exclusively by this call; None when another process holds
/// it (a request is in flight) or it cannot be made. Mode 0600, and when root makes it in a
/// directory another user owns, it is handed to that user: only the store's owner and root
/// can hold it, so no other user can keep the requests off.
fn take_in_flight(path: &Path) -> Option<std::os::fd::OwnedFd> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) => {
            tracing::debug!(path = %path.display(), error = %e,
                "cannot open the btrfs commit request's lock; not asking");
            return None;
        }
    };
    // A FIFO or device planted at the path, or a second link to a file of someone else's,
    // is not this lock: root would hand that file to the store's owner below.
    match file.metadata() {
        Ok(meta) if meta.file_type().is_file() && meta.nlink() == 1 => {}
        Ok(meta) => {
            tracing::debug!(path = %path.display(), links = meta.nlink(),
                "the btrfs commit request's lock is not a file of one link; not asking");
            return None;
        }
        Err(e) => {
            tracing::debug!(path = %path.display(), error = %e,
                "cannot read the btrfs commit request's lock; not asking");
            return None;
        }
    }
    if nix::unistd::geteuid().is_root() {
        if let Some(owner) = path.parent().and_then(|dir| std::fs::metadata(dir).ok()) {
            if owner.uid() != 0 {
                let _ = std::os::unix::fs::fchown(&file, Some(owner.uid()), Some(owner.gid()));
            }
        }
    }
    // SAFETY: flock on a descriptor this function owns.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Some(file.into());
    }
    let e = std::io::Error::last_os_error();
    if e.raw_os_error() != Some(libc::EWOULDBLOCK) {
        tracing::debug!(path = %path.display(), error = %e,
            "cannot lock the btrfs commit request's lock; not asking");
    }
    None
}

/// Start `command` as the helper, `<command> __btrfs-kick <lock fd> <dir>`, which makes the
/// commit request for the filesystem holding `dir` and exits; return its pid without waiting
/// for it. A thread of this process reaps it, so it is never left a zombie, whoever this
/// process's parent or subreaper is; if this process exits first, its new parent does.
///
/// Before its exec the helper, which starts as a copy of this process:
/// - moves itself to the cgroup this process left for its VM scope (`origin_procs`, the
///   `cgroup.procs` there), so the scope holds no process once this one leaves it and its
///   `rmdir` does not fail with EBUSY;
/// - starts a session of its own, so a signal to this process's group does not reach it;
/// - marks every descriptor but the lock close-on-exec: a lock or a pipe end this process
///   holds (an inherited harness pipe included) must not stay open for the request's wait.
///
/// The exec drops every mapping of this process (a memory server's memory file, for one).
/// The helper's stdin, stdout and stderr are /dev/null. It holds two descriptors on the
/// store for up to one commit interval: the lock and `dir`. An `umount` of the store in that
/// time fails with EBUSY; `fuser -vm <store>` names `fcvm-btrfs-kick`, which exits by itself.
///
/// The lock stays held by the helper's copy of the descriptor until it exits: this process
/// drops its own when the helper is started, and when it could not be.
fn spawn_helper(
    mut command: std::process::Command,
    lock: std::os::fd::OwnedFd,
    dir: &Path,
    origin_procs: Option<&'static std::ffi::CStr>,
) -> Option<u32> {
    use std::os::unix::process::CommandExt;
    // Kept clear of 0 to 2, which the null stdio is put on before the hook runs.
    let lock = if lock.as_raw_fd() < 3 {
        // SAFETY: F_DUPFD_CLOEXEC on an open descriptor returns a new one this owns.
        let fd = unsafe { libc::fcntl(lock.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
        if fd < 0 {
            return None;
        }
        // SAFETY: `fd` was just made and nothing else owns it.
        unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) }
    } else {
        lock
    };
    let lock_fd = lock.as_raw_fd();
    command
        .arg(HELPER_ARG)
        .arg(lock_fd.to_string())
        .arg(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // SAFETY: the hook calls only open, write, close, setsid, close_range and fcntl, all
    // async-signal-safe, on memory made before the fork (`origin_procs` is 'static).
    unsafe {
        command.pre_exec(move || {
            if let Some(procs) = origin_procs {
                let fd = libc::open(procs.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
                if fd >= 0 {
                    // "0" moves the writing process. A failure leaves the helper in the
                    // scope, which the next sweep of the parent removes after it exits.
                    libc::write(fd, c"0".as_ptr().cast(), 1);
                    libc::close(fd);
                }
            }
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            const CLOSE_RANGE_CLOEXEC: libc::c_uint = 1 << 2;
            let cloexec = |first: libc::c_uint, last: libc::c_uint| {
                if first <= last
                    && libc::syscall(libc::SYS_close_range, first, last, CLOSE_RANGE_CLOEXEC) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            };
            cloexec(3, lock_fd as libc::c_uint - 1)?;
            cloexec(lock_fd as libc::c_uint + 1, libc::c_uint::MAX)?;
            if libc::fcntl(lock_fd, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // The reaper first: a helper started with no thread to wait for it would stay a zombie
    // for this process's life. Dropping `hand_over` unsent ends the thread.
    let (hand_over, take) = std::sync::mpsc::sync_channel::<std::process::Child>(1);
    if let Err(e) = std::thread::Builder::new()
        .name("fcvm-kick-reap".into())
        .spawn(move || {
            if let Ok(mut child) = take.recv() {
                let _ = child.wait();
            }
        })
    {
        tracing::debug!(error = %e,
            "cannot start the thread that would reap the btrfs commit request's helper; \
             not asking");
        return None;
    }
    let child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            tracing::debug!(dir = %dir.display(), error = %e,
                "cannot start the btrfs commit request's helper; not asking");
            return None;
        }
    };
    drop(lock);
    let pid = child.id();
    // The thread holds the receiver until it has a child, so the send cannot fail; if it
    // did, the child is waited for here rather than left a zombie.
    if let Err(std::sync::mpsc::SendError(mut child)) = hand_over.send(child) {
        let _ = child.wait();
    }
    Some(pid)
}

/// The helper's whole life, when this process was started as `fcvm __btrfs-kick <lock fd>
/// <dir>`: name itself [`HELPER_COMM`], make the commit request for the filesystem holding
/// `dir`, exit. It holds the lock descriptor it was handed, never reading it, until it exits.
/// None when this process is not the helper. Runs before anything else in `main`: no runtime,
/// no logging, no config.
pub fn main_if_helper() -> Option<i32> {
    let mut args = std::env::args_os().skip(1);
    if args.next()? != HELPER_ARG {
        return None;
    }
    let (Some(lock), Some(dir)) = (args.next(), args.next()) else {
        return Some(2);
    };
    Some(helper_main(&lock, Path::new(&dir)))
}

fn helper_main(lock: &std::ffi::OsStr, dir: &Path) -> i32 {
    // SAFETY: PR_SET_NAME reads a NUL-terminated string of at most 16 bytes.
    unsafe { libc::prctl(libc::PR_SET_NAME, HELPER_COMM.as_ptr()) };
    let Some(lock) = lock.to_str().and_then(|fd| fd.parse::<libc::c_int>().ok()) else {
        return 2;
    };
    // The lock is held through this descriptor until exit; nothing here closes it.
    // SAFETY: fcntl F_GETFD only reads the descriptor's flags.
    if unsafe { libc::fcntl(lock, libc::F_GETFD) } < 0 {
        return 2;
    }
    // Opened by name, unlike `ask`'s descriptor: nothing waits for this process, so an open of
    // a directory a create holds locked delays only the request, which waits for a commit
    // anyway, and the helper test holds the open on a FIFO.
    let Ok(dir) = std::fs::File::open(dir) else {
        return 1;
    };
    let mut transid = 0u64;
    // SAFETY: the descriptor is open and `transid` is a live u64, the size the request
    // number encodes.
    let rc = unsafe {
        libc::ioctl(
            dir.as_raw_fd(),
            BTRFS_IOC_START_SYNC as _,
            &mut transid as *mut u64,
        )
    };
    if rc == 0 {
        0
    } else {
        1
    }
}

/// [`drop_deleted_subvolumes`] on a blocking thread.
pub async fn drop_deleted_subvolumes_async(path: &Path) {
    let path = path.to_path_buf();
    let started = std::time::Instant::now();
    let asked = tokio::task::spawn_blocking({
        let path = path.clone();
        move || drop_deleted_subvolumes(&path)
    })
    .await
    .ok()
    .flatten();
    if let Some(waiting) = asked {
        tracing::debug!(path = %path.display(), waiting, elapsed_ms = started.elapsed().as_millis() as u64,
            "asked btrfs to drop the deleted subvolumes now");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `_IOC(dir, type, nr, size)` as asm-generic/ioctl.h encodes it, which arm64 and x86 use.
    fn ioc(dir: libc::c_ulong, ty: u8, nr: u8, size: usize) -> libc::c_ulong {
        (dir << 30)
            | ((size as libc::c_ulong) << 16)
            | ((ty as libc::c_ulong) << 8)
            | nr as libc::c_ulong
    }

    /// The request numbers are the kernel's: a wrong size changes the number itself, and the
    /// kernel then answers ENOTTY, which [`drop_deleted_subvolumes`] takes for "not btrfs"
    /// and never hurries the cleaner.
    #[test]
    fn the_cleaner_requests_have_the_kernels_numbers() {
        const WRITE: libc::c_ulong = 1;
        const READ: libc::c_ulong = 2;
        assert_eq!(std::mem::size_of::<SubvolWait>(), 16);
        assert_eq!(std::mem::offset_of!(SubvolWait, mode), 8);
        assert_eq!(std::mem::offset_of!(SubvolWait, count), 12);
        assert_eq!(
            BTRFS_IOC_SUBVOL_SYNC_WAIT,
            ioc(WRITE, 0x94, 65, std::mem::size_of::<SubvolWait>())
        );
        assert_eq!(BTRFS_IOC_START_SYNC, ioc(READ, 0x94, 24, 8));
        assert_eq!(std::mem::size_of::<FsInfo>(), 1024);
        assert_eq!(std::mem::offset_of!(FsInfo, fsid), 16);
        assert_eq!(std::mem::offset_of!(FsInfo, metadata_uuid), 64);
        assert_eq!(BTRFS_IOC_FS_INFO, ioc(READ, 0x94, 31, 1024));
    }

    /// A path that cannot be opened asks nothing and fails nothing.
    #[test]
    fn a_missing_path_asks_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let helper = || -> std::process::Command { unreachable!("nothing to ask") };
        assert_eq!(ask(&dir.path().join("gone"), dir.path(), helper), None);
    }

    /// The body of `name` in `source`, up to the closing brace at the start of a line.
    fn body<'a>(source: &'a str, name: &str) -> &'a str {
        let start = source
            .find(name)
            .unwrap_or_else(|| panic!("{name} is not in the source"));
        let rest = &source[start..];
        &rest[..rest.find("\n}\n").expect("the end of the function")]
    }

    /// The deleting process never makes the commit request itself: it can wait out the
    /// transaction kthread's whole interval, and a bulk prune that made it once per deleted
    /// snapshot ran for over 86 minutes (#2307). The request is made only by the helper
    /// ([`helper_main`]), and only by a caller that holds the filesystem's in-flight lock.
    #[test]
    fn the_commit_request_is_made_by_the_helper_alone() {
        let source = include_str!("cleaner.rs");
        let drop_now = body(source, "fn ask(");
        assert!(
            !drop_now.contains("BTRFS_IOC_START_SYNC as"),
            "drop_deleted_subvolumes makes the commit request in the deleting process"
        );
        let locked = drop_now
            .find("take_in_flight(")
            .expect("one request in flight");
        let spawned = drop_now
            .find("spawn_helper(")
            .expect("the request is the helper's");
        assert!(
            locked < spawned,
            "the in-flight lock is taken before the helper starts"
        );
        let helper = body(source, "fn helper_main(");
        assert!(helper.contains("BTRFS_IOC_START_SYNC as"), "{helper}");
        let code = &source[..source.find("#[cfg(test)]").unwrap()];
        assert_eq!(code.matches("BTRFS_IOC_START_SYNC as").count(), 1);
    }

    #[test]
    fn no_helper_where_the_caller_places_fcvm_in_its_own_cgroup() {
        // FCVM_CGROUP_PARENT=none: a harness put fcvm in a cgroup it removes once fcvm has
        // exited, and a helper left there waiting for a commit makes that rmdir fail.
        assert!(
            !helper_allowed(Some("none")),
            "the helper is started where the caller manages fcvm's cgroup"
        );
        assert!(helper_allowed(None));
        assert!(helper_allowed(Some("fcvm.slice")));
    }

    #[test]
    fn the_reaper_is_started_before_the_helper() {
        // A reaper thread that cannot be started after the helper was would drop its Child
        // unwaited, leaving a zombie for the caller's life.
        let source = include_str!("cleaner.rs");
        let spawn = body(source, "fn spawn_helper(");
        let reaper = spawn.find("fcvm-kick-reap").expect("no reaper thread");
        let helper = spawn.find("command.spawn()").expect("no helper spawn");
        assert!(
            reaper < helper,
            "spawn_helper starts the helper before its reaper thread"
        );
    }

    #[test]
    fn a_symlinked_lock_is_refused() {
        // Root hands a lock it made to the store's owner; through a symlink the owner
        // planted, that would be the ownership of any file root can open.
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::write(&target, b"").unwrap();
        let link = dir.path().join("btrfs-kick-link.lock");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(
            take_in_flight(&link).is_none(),
            "the lock was taken through a symlink"
        );
        let hard = dir.path().join("btrfs-kick-hard.lock");
        std::fs::hard_link(&target, &hard).unwrap();
        assert!(
            take_in_flight(&hard).is_none(),
            "the lock was taken on a file with another link"
        );
    }

    /// While another process holds the in-flight lock a caller asks nothing, and once it is
    /// free it is taken again. The lock file is the store owner's alone (0600): any user who
    /// could open it could keep every request off.
    #[test]
    fn one_commit_request_in_flight_per_lock() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test-kick.lock");
        let held = take_in_flight(&path).expect("the lock is free");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(
            take_in_flight(&path).is_none(),
            "a second request while one is in flight"
        );
        drop(held);
        assert!(take_in_flight(&path).is_some());
    }

    /// "One request per filesystem" is keyed on the filesystem's id, which every subvolume of
    /// it shares. `statfs`'s `f_fsid` is per subvolume on btrfs (the snapshots directory and a
    /// VM's disk directory differ), so a key on it let one request per subvolume run at once.
    #[tokio::test]
    async fn two_subvolumes_of_one_filesystem_share_one_key() {
        let dir = tempfile::tempdir_in("/mnt/fcvm-btrfs").expect("temp dir on the btrfs store");
        assert_eq!(
            nix::sys::statfs::statfs(dir.path())
                .unwrap()
                .filesystem_type(),
            nix::sys::statfs::BTRFS_SUPER_MAGIC,
            "/mnt/fcvm-btrfs is not btrfs here, so this test would not cover a subvolume"
        );
        let subvolume = dir.path().join("subvolume");
        crate::storage::disk::create_dir_or_subvolume(&subvolume)
            .await
            .unwrap();
        assert!(crate::storage::disk::is_btrfs_subvolume(&subvolume));
        let outer = std::fs::File::open(dir.path()).unwrap();
        let inner = std::fs::File::open(&subvolume).unwrap();
        let fsid = |f: &std::fs::File| nix::sys::statfs::fstatfs(f).unwrap().filesystem_id();
        assert_ne!(
            fsid(&outer),
            fsid(&inner),
            "f_fsid no longer differs per subvolume, so this test shows nothing"
        );
        let key = filesystem_uuid(&outer).expect("btrfs answers BTRFS_IOC_FS_INFO");
        assert_eq!(
            filesystem_uuid(&inner),
            Some(key),
            "two subvolumes of one filesystem have different in-flight keys"
        );
    }

    /// Run as the helper when this test binary was started as one (below).
    fn helper_if_asked() {
        let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
        if let Some(at) = args.iter().position(|arg| arg == HELPER_ARG) {
            std::process::exit(helper_main(&args[at + 1], Path::new(&args[at + 2])));
        }
    }

    /// Wait for `ready` at most two minutes, polling the state it reads; panic naming `what`.
    fn await_state(what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        while !ready() {
            assert!(std::time::Instant::now() < deadline, "never saw {what}");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// The helper is a process of its own and not a copy of the caller: it is exec'd (no
    /// mapping of the caller's), has its own name, moves itself to the cgroup the caller came
    /// from, runs in a session of its own and holds the lock and nothing else of the caller's.
    /// The call returns while the helper is still in its request, and the helper is reaped
    /// once it exits, leaving the lock free.
    ///
    /// The helper is this test binary run as one ([`helper_if_asked`]). Its `dir` is a FIFO,
    /// whose open blocks until the test opens the other end, so the helper is inspected while
    /// it waits there; the ioctl on the FIFO then fails at once (ENOTTY), as on any filesystem
    /// but btrfs. The cgroup's `cgroup.procs` is a plain file here, which shows the write.
    #[test]
    fn the_helper_is_exec_d_and_holds_only_the_lock() {
        use std::os::fd::AsRawFd;
        helper_if_asked();
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("dir");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let lock_path = dir.path().join("test-kick.lock");
        let lock = take_in_flight(&lock_path).unwrap();
        let procs = dir.path().join("cgroup.procs");
        std::fs::write(&procs, "").unwrap();
        let procs: &'static std::ffi::CStr = Box::leak(
            std::ffi::CString::new(procs.to_str().unwrap())
                .unwrap()
                .into_boxed_c_str(),
        );

        // A descriptor this process inherited without close-on-exec (a harness's pipe), and
        // a mapping of a file.
        let (pipe_read, pipe_write) = nix::unistd::pipe().unwrap();
        // SAFETY: clearing FD_CLOEXEC on an open descriptor this test owns.
        assert_eq!(
            unsafe { libc::fcntl(pipe_write.as_raw_fd(), libc::F_SETFD, 0) },
            0
        );
        let pipe_link =
            std::fs::read_link(format!("/proc/self/fd/{}", pipe_write.as_raw_fd())).unwrap();
        let mapped_path = dir.path().join("mapped");
        std::fs::write(&mapped_path, [1u8; 4096]).unwrap();
        let mapped = std::fs::File::open(&mapped_path).unwrap();
        // SAFETY: a private read-only mapping of a 4 KiB file, unmapped below.
        let map = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                4096,
                libc::PROT_READ,
                libc::MAP_SHARED,
                mapped.as_raw_fd(),
                0,
            )
        };
        assert_ne!(map, libc::MAP_FAILED);

        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command.args([
            "--exact",
            "storage::cleaner::tests::the_helper_is_exec_d_and_holds_only_the_lock",
            "--nocapture",
            "--test-threads=1",
        ]);
        let pid = spawn_helper(command, lock, &fifo, Some(procs)).expect("the helper started");
        // Whatever fails below, the helper does not stay blocked on the FIFO.
        struct Release(std::path::PathBuf);
        impl Drop for Release {
            fn drop(&mut self) {
                let _ = std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&self.0);
            }
        }
        use std::os::unix::fs::OpenOptionsExt;
        let release = Release(fifo.clone());

        let tasks = || -> Vec<std::path::PathBuf> {
            std::fs::read_dir(format!("/proc/{pid}/task"))
                .map(|dir| dir.flatten().map(|task| task.path()).collect())
                .unwrap_or_default()
        };
        await_state("the helper waiting in its open of the FIFO", || {
            tasks().iter().any(|task| {
                std::fs::read_to_string(task.join("syscall")).is_ok_and(|call| {
                    call.split_whitespace().next() == Some(&libc::SYS_openat.to_string())
                })
            })
        });

        let comms: Vec<String> = tasks()
            .iter()
            .filter_map(|task| std::fs::read_to_string(task.join("comm")).ok())
            .map(|comm| comm.trim().to_string())
            .collect();
        assert!(
            comms
                .iter()
                .any(|comm| comm.as_bytes() == HELPER_COMM.to_bytes()),
            "no thread of the helper is named {HELPER_COMM:?}: {comms:?}"
        );
        let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).unwrap();
        assert!(
            !maps.contains(mapped_path.to_str().unwrap()),
            "the helper holds the caller's mapping of {}",
            mapped_path.display()
        );
        let links: Vec<std::path::PathBuf> = std::fs::read_dir(format!("/proc/{pid}/fd"))
            .unwrap()
            .flatten()
            .filter_map(|fd| std::fs::read_link(fd.path()).ok())
            .collect();
        assert!(
            !links.contains(&pipe_link),
            "the helper holds the caller's pipe: {links:?}"
        );
        assert!(
            links.contains(&lock_path),
            "the helper does not hold the lock: {links:?}"
        );
        assert_eq!(
            std::fs::read_to_string(procs.to_str().unwrap()).unwrap(),
            "0",
            "the helper did not move itself to the caller's origin cgroup"
        );
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let session: u32 = stat[stat.rfind(')').unwrap() + 2..]
            .split_whitespace()
            .nth(3)
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(session, pid, "the helper is not in a session of its own");

        drop(release);
        await_state("the helper exiting and being reaped", || {
            std::fs::metadata(format!("/proc/{pid}")).is_err()
        });
        assert!(
            take_in_flight(&lock_path).is_some(),
            "the lock outlived the helper"
        );
        drop(pipe_write);
        let mut buf = [0u8; 1];
        assert_eq!(
            nix::unistd::read(&pipe_read, &mut buf).unwrap(),
            0,
            "the pipe has another writer"
        );
        // SAFETY: the mapping made above, unused since.
        unsafe { libc::munmap(map, 4096) };
    }

    /// Every deletion of a snapshot subvolume asks the cleaner to drop it now (#2266). A
    /// generation the deletion left mapped by a running VM is queued for the cleaner only when
    /// that VM's VMM exits, so a VM's teardown asks too, after its processes are gone. Without
    /// either, the generations deleted in 30 s are dropped in one pass that stalls every
    /// restore on the host for up to 1.3 s; the stall is a kernel timing a unit test cannot
    /// produce on every run, so the two call sites are held here.
    #[test]
    fn deleting_a_generation_asks_the_cleaner_to_drop_it_now() {
        let disk = include_str!("disk.rs");
        let remove = body(disk, "pub async fn remove_snapshot_dir(");
        let deleted = remove
            .find("delete_subvolume(dir).await")
            .expect("remove_snapshot_dir deletes the snapshot's subvolume");
        let asked = remove
            .find("crate::storage::cleaner::drop_deleted_subvolumes_async(")
            .expect("remove_snapshot_dir asks the cleaner to drop what it deleted");
        assert!(asked > deleted, "the cleaner is asked after the delete");

        let common = include_str!("../commands/common.rs");
        let teardown = body(common, "async fn cleanup_vm_inner(");
        let reaped = teardown
            .find("--- Phase 3")
            .expect("the teardown's processes are gone before its network phase");
        let asked = teardown
            .find("crate::storage::cleaner::drop_deleted_subvolumes_async(")
            .expect("a VM's teardown asks the cleaner to drop the generation its VMM held");
        assert!(
            asked > reaped,
            "the cleaner is asked once the VMM has exited"
        );
    }
}
