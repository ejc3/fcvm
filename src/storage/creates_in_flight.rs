//! Whether a snapshot create is running on a store, so a clone can tell when a subvolume
//! snapshot of its disk directory will wait behind a slow transaction commit.
//!
//! A subvolume snapshot ends in a transaction commit, and a commit writes out everything the
//! filesystem has dirtied since the last one and waits for the commit before it. With nothing
//! else writing, that is cheaper than a reflink of the disk (#2252). A snapshot create
//! dirties a great deal (its staging subvolume snapshot, the memory diff written into a file
//! that shares its parent's extents, the deletion of the generation it replaces), so a clone
//! that starts while one runs waits out the create's commits. In `potatobench burst` at 8
//! wakes beside 8 sleeps (7.3.6-fcvm, local NVMe) the median disk step was about the same
//! either way (17 to 21 ms as a snapshot, 19 as a reflink), its p90 55 to 62 ms against 28 to
//! 30, single disk steps took up to 900 ms, and wakes took p50 140 to 152 ms, p90 233 ms
//! against 124 to 125 ms and 163 ms (#2301). On the stock 7.0 kernel with the store on a
//! loop device the median moved too (33 to 40 ms against 12).
//!
//! The mark is per btrfs filesystem, because the commit it predicts is: the file is named
//! by the filesystem's UUID (`BTRFS_IOC_FS_INFO`) in a directory every user can write
//! ([`MARK_DIR`]), so a create in another data directory on the same filesystem (root's
//! beside a user's) is seen. A directory of snapshots on a filesystem that answers no such
//! ioctl keeps its own file inside it, as it did before.
//!
//! Every snapshot create holds a read lock (an open file description lock, which the kernel
//! drops when the process dies) on the first byte of that file ([`CreateInFlight`]). A clone tests that byte without taking it
//! ([`a_create_is_in_flight`]), and takes one of the file's [`REFLINK_SLOTS`] reflink slots
//! (a write lock on one of the bytes after it, [`take_reflink_slot`]) while it reflinks, so at
//! most that many clones reflink at once: reflinks run one after another on the tree the
//! clones land in, and a ninth waits less as a subvolume snapshot.

use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

/// The most clones of one store that reflink their disk at once.
pub const REFLINK_SLOTS: u64 = 8;

/// The directory that holds the per-filesystem mark files: world-writable with the sticky
/// bit, as `/tmp` is, so root and every user share the file of one filesystem.
pub const MARK_DIR: &str = "/tmp/fcvm-fs-marks";

/// Replaces [`MARK_DIR`] when set (tests give each process a directory of its own).
pub const MARK_DIR_ENV: &str = "FCVM_FS_MARK_DIR";

/// `BTRFS_IOC_FS_INFO`: `_IOR(0x94, 31, struct btrfs_ioctl_fs_info_args)`, a 1024-byte struct.
const BTRFS_IOC_FS_INFO: libc::c_ulong = (2 << 30) | (1024 << 16) | (0x94 << 8) | 31;

/// The UUID of the btrfs filesystem that holds the directory of snapshots `snapshots_dir`, or
/// None when it is not on one (or does not exist). `struct btrfs_ioctl_fs_info_args` is
/// `max_id: u64`, `num_devices: u64` and then `fsid: [u8; 16]`.
///
/// The ioctl is sent to [`directory_to_ask`], not to `snapshots_dir`: the ioctl needs an open
/// descriptor, and opening a directory on btrfs (`btrfs_opendir` -> `btrfs_get_dir_last_index`)
/// takes the directory's inode lock exclusively. Every snapshot create makes its subvolume
/// snapshots in `snapshots_dir` and holds that lock across their transaction commit, so a
/// clone that opened it waited out a create's commit in [`a_create_is_in_flight`] and
/// [`take_reflink_slot`]: in `potatobench burst` at 8 wakes beside 8 sleeps the clone's disk
/// step went from 6 to 310 ms at the median and the wake from 135 to 465 ms (#2338).
fn filesystem_id(snapshots_dir: &Path) -> Option<[u8; 16]> {
    let dir = std::fs::File::open(directory_to_ask(snapshots_dir)).ok()?;
    let mut args = [0u8; 1024];
    // SAFETY: the descriptor is open and `args` is the 1024 bytes the ioctl writes.
    let rc = unsafe { libc::ioctl(dir.as_raw_fd(), BTRFS_IOC_FS_INFO as _, args.as_mut_ptr()) };
    (rc == 0).then(|| args[16..32].try_into().unwrap())
}

/// The directory whose filesystem [`filesystem_id`] asks for: the parent of `snapshots_dir`
/// (the data directory, in which fcvm makes no subvolume) when the two are on one mount, and
/// so on one filesystem, which gives every process the UUID it would get from
/// `snapshots_dir` itself. `snapshots_dir` otherwise: a mount on it, a symlink to another
/// filesystem, or a parent that cannot be read. `statx` reads the mount ids without opening
/// either directory.
fn directory_to_ask(snapshots_dir: &Path) -> &Path {
    match snapshots_dir
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        Some(parent) if mount_id(parent).is_some_and(|id| mount_id(snapshots_dir) == Some(id)) => {
            parent
        }
        _ => snapshots_dir,
    }
}

/// The id of the mount that holds `path`, following symlinks, or None when it cannot be read.
fn mount_id(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: a zeroed statx is a valid buffer for the kernel to fill.
    let mut stx: libc::statx = unsafe { std::mem::zeroed() };
    // SAFETY: `path` is a NUL-terminated string and `stx` a live statx.
    let rc = unsafe {
        libc::statx(
            libc::AT_FDCWD,
            path.as_ptr(),
            libc::AT_STATX_DONT_SYNC,
            libc::STATX_MNT_ID,
            &mut stx,
        )
    };
    (rc == 0 && stx.stx_mask & libc::STATX_MNT_ID != 0).then_some(stx.stx_mnt_id)
}

/// The mark file for a directory of snapshots whose filesystem is `fsid`: one file per
/// filesystem in `mark_dir`, else (no `fsid`) one inside the directory. `+` is not a
/// character of a snapshot name, so the in-directory name is never a snapshot's or one of
/// its sibling files'.
fn mark_path_in(snapshots_dir: &Path, mark_dir: &Path, fsid: Option<[u8; 16]>) -> PathBuf {
    match fsid {
        Some(id) => {
            let hex: String = id.iter().map(|byte| format!("{byte:02x}")).collect();
            mark_dir.join(format!("{hex}.lock"))
        }
        None => snapshots_dir.join("+creates-in-flight.lock"),
    }
}

/// The mark directory this test process uses instead of the environment variable, which a
/// test must not set (`test_env`).
#[cfg(test)]
static TEST_MARK_DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();

/// Give this test process its own mark directory: `tempfile::tempdir()` is on the btrfs
/// store on some hosts, where every directory would share the filesystem's one mark.
#[cfg(test)]
pub(crate) fn use_private_marks() {
    TEST_MARK_DIR.get_or_init(|| tempfile::tempdir().unwrap());
}

fn mark_dir() -> PathBuf {
    #[cfg(test)]
    if let Some(dir) = TEST_MARK_DIR.get() {
        return dir.path().to_path_buf();
    }
    std::env::var_os(MARK_DIR_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(MARK_DIR))
}

/// The mark file of the snapshots directory `snapshots_dir`.
pub fn mark_path(snapshots_dir: &Path) -> PathBuf {
    mark_path_in(snapshots_dir, &mark_dir(), filesystem_id(snapshots_dir))
}

/// `fcntl(F_OFD_*)` on byte `byte` of `file`, with lock type `kind`. Returns the lock type
/// the kernel wrote back (F_GETLK: `F_UNLCK` when nothing conflicts).
fn ofd_lock(
    file: &std::fs::File,
    cmd: libc::c_int,
    kind: libc::c_int,
    byte: u64,
) -> std::io::Result<libc::c_int> {
    // SAFETY: a zeroed flock is valid (l_pid must be 0 for the OFD commands).
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = kind as _;
    lock.l_whence = libc::SEEK_SET as _;
    lock.l_start = byte as _;
    lock.l_len = 1;
    // SAFETY: the descriptor is open and `lock` is a live flock.
    if unsafe { libc::fcntl(file.as_raw_fd(), cmd, &mut lock as *mut libc::flock) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(lock.l_type as libc::c_int)
}

/// Make `dir` (and its parents) if need be, world-writable with the sticky bit, for the
/// per-filesystem files. A symlink there is refused, not followed: `/tmp` is writable by
/// everyone, and following another user's link would change a directory of theirs choosing.
fn ensure_mark_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    std::fs::create_dir_all(dir)?;
    // Opened without following a symlink, and checked and changed through the descriptor, so
    // the path cannot be swapped for a link between the check and the change.
    let handle = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)?;
    if handle.metadata()?.permissions().mode() & 0o7777 != 0o1777 {
        // A directory this user does not own stays as it is: the open that follows decides.
        let _ = handle.set_permissions(std::fs::Permissions::from_mode(0o1777));
    }
    Ok(())
}

/// Make the mark file `path` readable and writable by every user, atomically: it is made
/// under a name of its own, given its mode, and only then linked to `path`, so no other user
/// can open it while it is still read-only (the creating process's umask would leave it 0644
/// until a later `set_permissions`, and an opener then gets the read-only fallback and takes
/// no slot). A file that is already there is left alone.
fn make_mark_file(path: &Path) -> std::io::Result<()> {
    make_mark_file_with(path, || ())
}

/// [`make_mark_file`], calling `before_link` once the file is staged and has its mode, which
/// is the last moment `path` does not exist.
fn make_mark_file_with(path: &Path, before_link: impl FnOnce()) -> std::io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let staged = path.with_extension(format!(
        "tmp.{}.{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o666)
        .open(&staged)?;
    let linked = file
        .set_permissions(std::fs::Permissions::from_mode(0o666))
        .and_then(|()| {
            before_link();
            std::fs::hard_link(&staged, path)
        });
    let _ = std::fs::remove_file(&staged);
    match linked {
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        other => other,
    }
}

/// The mark file of `snapshots_dir`, made readable and writable by every user when this call
/// makes it, as the store's other lock files are: root and a user can share a data directory.
fn open_mark(snapshots_dir: &Path, create: bool) -> std::io::Result<std::fs::File> {
    let dir = mark_dir();
    let path = mark_path_in(snapshots_dir, &dir, filesystem_id(snapshots_dir));
    open_mark_file(&path, create)
}

fn open_mark_file(path: &Path, create: bool) -> std::io::Result<std::fs::File> {
    let open_rw = || {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
    };
    match open_rw() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && create => {
            if let Some(parent) = path.parent() {
                if parent == mark_dir() {
                    ensure_mark_dir(parent)?;
                }
            }
            make_mark_file(path)?;
            open_rw()
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            std::fs::OpenOptions::new().read(true).open(path)
        }
        opened => opened,
    }
}

/// A snapshot create in flight on a store, until it is dropped or its process dies.
pub struct CreateInFlight {
    _file: std::fs::File,
}

/// Mark a snapshot create in flight in `snapshots_dir`. Read locks never conflict with each
/// other, so this never waits.
pub fn mark_create_in_flight(snapshots_dir: &Path) -> std::io::Result<CreateInFlight> {
    let file = open_mark(snapshots_dir, true)?;
    ofd_lock(&file, libc::F_OFD_SETLK, libc::F_RDLCK, 0)?;
    Ok(CreateInFlight { _file: file })
}

/// Whether a snapshot create holds the mark of `snapshots_dir`. False when there is no mark
/// file or it cannot be read: the clone then takes the subvolume snapshot, as with none.
pub fn a_create_is_in_flight(snapshots_dir: &Path) -> bool {
    let Ok(file) = open_mark(snapshots_dir, false) else {
        return false;
    };
    matches!(ofd_lock(&file, libc::F_OFD_GETLK, libc::F_WRLCK, 0), Ok(kind) if kind != libc::F_UNLCK)
}

/// A reflink slot of a store, held until it is dropped or its process dies.
pub struct ReflinkSlot {
    _file: std::fs::File,
}

/// Take a free reflink slot of `snapshots_dir`, or None when all [`REFLINK_SLOTS`] are held
/// or the mark file cannot be written.
pub fn take_reflink_slot(snapshots_dir: &Path) -> Option<ReflinkSlot> {
    let file = open_mark(snapshots_dir, true).ok()?;
    (1..=REFLINK_SLOTS)
        .any(|byte| ofd_lock(&file, libc::F_OFD_SETLK, libc::F_WRLCK, byte).is_ok())
        .then_some(ReflinkSlot { _file: file })
}

/// The slot's byte a waiter blocks on. Each clone is a process of its own whose counter
/// starts at 0, so the process id is part of the choice: otherwise every queued clone waits
/// on the same slot while the others fall idle.
fn slot_to_wait_on(pid: u32, turn: u64) -> u64 {
    1 + (u64::from(pid).wrapping_add(turn)) % REFLINK_SLOTS
}

/// Take a reflink slot of `snapshots_dir`, waiting for one to be released when all
/// [`REFLINK_SLOTS`] are held: for a reflink that has no cheaper way to be made (an extra
/// disk), where [`take_reflink_slot`] gives a clone the subvolume snapshot instead. Blocks in
/// the kernel on one slot's byte, chosen by process id and a counter so that waiters spread
/// over the slots, and returns when its holder drops it or dies. None when the mark file
/// cannot be written.
pub fn wait_reflink_slot(snapshots_dir: &Path) -> Option<ReflinkSlot> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let file = open_mark(snapshots_dir, true).ok()?;
    let free = (1..=REFLINK_SLOTS)
        .any(|byte| ofd_lock(&file, libc::F_OFD_SETLK, libc::F_WRLCK, byte).is_ok());
    if !free {
        let turn = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let byte = slot_to_wait_on(std::process::id(), turn);
        ofd_lock(&file, libc::F_OFD_SETLKW, libc::F_WRLCK, byte).ok()?;
    }
    Some(ReflinkSlot { _file: file })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn private_marks() {
        use_private_marks();
    }

    /// A create's mark is seen by a clone while the create holds it, and not after; the
    /// test reads it from a descriptor of its own, as another process would.
    #[test]
    fn a_clone_sees_a_create_while_it_runs() {
        private_marks();
        let dir = tempfile::tempdir().unwrap();
        assert!(
            !a_create_is_in_flight(dir.path()),
            "no mark file, no create"
        );
        let mark = mark_create_in_flight(dir.path()).unwrap();
        let second = mark_create_in_flight(dir.path()).unwrap();
        assert!(a_create_is_in_flight(dir.path()));
        drop(mark);
        assert!(
            a_create_is_in_flight(dir.path()),
            "the second create still runs"
        );
        drop(second);
        assert!(!a_create_is_in_flight(dir.path()));
    }

    /// A create's mark dies with its process, SIGKILL included.
    #[test]
    fn a_killed_creates_mark_is_gone() {
        private_marks();
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let path = std::ffi::CString::new(mark_path(dir.path()).as_os_str().as_bytes()).unwrap();
        // SAFETY: a zeroed flock is valid; it is built before the fork, so the child
        // allocates nothing.
        let mut lock: libc::flock = unsafe { std::mem::zeroed() };
        lock.l_type = libc::F_RDLCK as _;
        lock.l_whence = libc::SEEK_SET as _;
        lock.l_len = 1;
        // SAFETY: the child makes only async-signal-safe calls (open, fcntl, pause).
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            unsafe {
                let fd = libc::open(path.as_ptr(), libc::O_RDWR | libc::O_CREAT, 0o666);
                if fd < 0 || libc::fcntl(fd, libc::F_OFD_SETLK, &mut lock as *mut libc::flock) != 0
                {
                    libc::_exit(1);
                }
                loop {
                    libc::pause();
                }
            }
        }
        // Killed and reaped on every way out of the test, a failed assertion included.
        struct Reap(libc::pid_t);
        impl Drop for Reap {
            fn drop(&mut self) {
                unsafe {
                    libc::kill(self.0, libc::SIGKILL);
                    libc::waitpid(self.0, std::ptr::null_mut(), 0);
                }
            }
        }
        let child = Reap(pid);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        while !a_create_is_in_flight(dir.path()) {
            let status = "exited";
            // SAFETY: `pid` is this test's child; WNOHANG does not wait.
            // WNOWAIT leaves an exited child a zombie, so `Reap` never signals a freed pid.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let rc = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            let gone = rc == 0 && unsafe { info.si_pid() } == pid;
            assert!(!gone, "the child could not take the mark (status {status})");
            assert!(
                std::time::Instant::now() < deadline,
                "the child never marked a create"
            );
            std::thread::yield_now();
        }
        drop(child);
        assert!(!a_create_is_in_flight(dir.path()));
    }

    /// The slots: REFLINK_SLOTS can be held at once, the next one is refused, a dropped one
    /// is free again, and none of them reads as a create in flight.
    #[test]
    fn reflink_slots_are_counted_and_are_not_creates() {
        private_marks();
        let dir = tempfile::tempdir().unwrap();
        let mut held: Vec<_> = (0..REFLINK_SLOTS)
            .map(|_| take_reflink_slot(dir.path()).expect("a free slot"))
            .collect();
        assert!(
            take_reflink_slot(dir.path()).is_none(),
            "every slot is held"
        );
        assert!(!a_create_is_in_flight(dir.path()));
        held.pop();
        assert!(take_reflink_slot(dir.path()).is_some());
    }

    /// Every snapshot create marks itself in flight before it stages anything: the
    /// Firecracker create, the Cloud Hypervisor create and the disk-only create.
    #[test]
    fn every_snapshot_create_marks_itself_in_flight() {
        let common = include_str!("../commands/common.rs");
        for create in [
            "pub async fn create_snapshot_core(",
            "pub async fn create_snapshot_ch(",
            "async fn create_disk_only_snapshot_core(",
        ] {
            let body = &common[common.find(create).unwrap_or_else(|| panic!("no {create}"))..];
            let body = &body[..body.find("\n}\n").unwrap()];
            let marked = body
                .find("let _create_in_flight = mark_create_in_flight(")
                .unwrap_or_else(|| panic!("{create} does not mark itself in flight"));
            // The first step that dirties the store: a stale directory's removal, the
            // staging record or the staging directory's clearing.
            let first = [
                "remove_snapshot_dir(",
                "record_snapshot_staging(",
                "clear_staging(",
            ]
            .iter()
            .filter_map(|step| body.find(step))
            .min()
            .expect("the create stages");
            assert!(
                marked < first,
                "{create} marks itself after it touches the store"
            );
        }
    }

    /// A mark file made on a filesystem every mark of which is the same file: two directories
    /// of snapshots with one filesystem id share a mark and its slots, and one with none keeps
    /// its own file inside it.
    #[test]
    fn marks_are_per_filesystem_when_there_is_a_filesystem_id() {
        let marks = Path::new("/m");
        let id = Some([0xab; 16]);
        assert_eq!(
            mark_path_in(Path::new("/a/snapshots"), marks, id),
            mark_path_in(Path::new("/b/snapshots"), marks, id),
        );
        assert_ne!(
            mark_path_in(Path::new("/a"), marks, id),
            mark_path_in(Path::new("/a"), marks, Some([0xcd; 16])),
        );
        assert_eq!(
            mark_path_in(Path::new("/a"), marks, None),
            Path::new("/a/+creates-in-flight.lock")
        );
        assert_ne!(
            mark_path_in(Path::new("/a"), marks, None),
            mark_path_in(Path::new("/b"), marks, None)
        );
    }

    /// Where a store's snapshots directory is on btrfs, a create in one data directory is
    /// seen by a clone of another on the same filesystem.
    #[test]
    fn a_create_in_another_data_directory_on_the_filesystem_is_seen() {
        let Ok(root) = tempfile::tempdir_in("/mnt/fcvm-btrfs") else {
            panic!("no temp dir on the btrfs store, which every host that runs these tests has");
        };
        private_marks();
        let (one, two) = (root.path().join("one"), root.path().join("two"));
        std::fs::create_dir_all(&one).unwrap();
        std::fs::create_dir_all(&two).unwrap();
        assert!(filesystem_id(&one).is_some(), "the store is not btrfs here");
        assert!(!a_create_is_in_flight(&two));
        let create = mark_create_in_flight(&one).unwrap();
        assert!(
            a_create_is_in_flight(&two),
            "a create in another data directory on the same filesystem was not seen"
        );
        drop(create);
        assert!(!a_create_is_in_flight(&two));
        // the slots are the filesystem's too
        let held: Vec<_> = (0..REFLINK_SLOTS)
            .map(|_| take_reflink_slot(&one).expect("a free slot"))
            .collect();
        assert!(
            take_reflink_slot(&two).is_none(),
            "every slot of the filesystem is held"
        );
        drop(held);
    }

    /// Holds a directory's inode lock until dropped, as a snapshot create's subvolume snapshot
    /// holds the lock of the directory it is made in across its transaction commit. A thread
    /// lists the directory (`getdents64`) into a page registered with a userfaultfd that
    /// answers nothing: readdir holds the directory's lock while it copies entries out, and
    /// the copy waits on the page's fault. The lock is held from the moment the fault event
    /// can be read, so no clock decides whether it is.
    struct HeldDirectoryLock {
        uffd: userfaultfd::Uffd,
        page: *mut libc::c_void,
        len: usize,
        lister: Option<std::thread::JoinHandle<i64>>,
    }

    impl HeldDirectoryLock {
        fn hold(dir: &Path) -> Self {
            // SAFETY: sysconf has no preconditions.
            let len = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
            // SAFETY: a fresh anonymous mapping, unmapped in Drop after the lister is joined.
            let page = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            assert_ne!(page, libc::MAP_FAILED, "mapping the listing's page");
            // Faults the kernel takes on the page (getdents64's copy) must reach the
            // userfaultfd, so it is not user-mode-only: this needs /dev/userfaultfd or
            // vm.unprivileged_userfaultfd=1, which every test host has (snapshot restores do).
            let uffd = userfaultfd::UffdBuilder::new()
                .close_on_exec(true)
                .non_blocking(false)
                .user_mode_only(false)
                .create()
                .expect("creating a userfaultfd that takes kernel faults");
            uffd.register(page, len).expect("registering the page");
            let handle = std::fs::File::open(dir).expect("opening the directory to list it");
            let address = page as usize;
            let lister = std::thread::spawn(move || {
                use std::os::fd::AsRawFd;
                // SAFETY: the page is mapped until this thread is joined.
                unsafe {
                    libc::syscall(
                        libc::SYS_getdents64,
                        handle.as_raw_fd(),
                        address as *mut libc::c_void,
                        len,
                    )
                }
            });
            match uffd.read_event().expect("reading the listing's fault") {
                Some(userfaultfd::Event::Pagefault { .. }) => {}
                other => panic!("the listing did not fault on its page: {other:?}"),
            }
            Self {
                uffd,
                page,
                len,
                lister: Some(lister),
            }
        }
    }

    impl Drop for HeldDirectoryLock {
        fn drop(&mut self) {
            // SAFETY: the range is the registered page; zeros answer the fault and wake it.
            let _ = unsafe { self.uffd.zeropage(self.page, self.len, true) };
            if let Some(lister) = self.lister.take() {
                let listed = lister.join().expect("the lister panicked");
                if !std::thread::panicking() {
                    assert!(
                        listed > 0,
                        "the listing failed after its fault was answered"
                    );
                }
            }
            // SAFETY: the lister has returned, so nothing uses the page.
            unsafe { libc::munmap(self.page, self.len) };
        }
    }

    /// A clone's checks of the mark (and a create's marking) return while the directory of
    /// snapshots is locked, as a sleep's subvolume snapshot locks it across a transaction
    /// commit. Opening that directory to ask for its filesystem's UUID waited for the lock in
    /// `btrfs_opendir` (`btrfs_get_dir_last_index`), so every clone's disk step waited out a
    /// create's commit (#2338).
    #[test]
    fn the_mark_is_read_while_the_snapshots_directory_is_locked() {
        let Ok(root) = tempfile::tempdir_in("/mnt/fcvm-btrfs") else {
            panic!("no temp dir on the btrfs store, which every host that runs these tests has");
        };
        private_marks();
        let snapshots = root.path().join("snapshots");
        std::fs::create_dir(&snapshots).unwrap();
        assert!(
            filesystem_id(&snapshots).is_some(),
            "the store is not btrfs here"
        );
        let held = HeldDirectoryLock::hold(&snapshots);
        let (sender, results) = std::sync::mpsc::channel();
        let dir = snapshots.clone();
        let checker = std::thread::spawn(move || {
            let create = mark_create_in_flight(&dir);
            let seen = a_create_is_in_flight(&dir);
            let slot = take_reflink_slot(&dir);
            let _ = sender.send((create.is_ok(), seen, slot.is_some()));
        });
        // A hang guard, not a timing assumption: on main the checks wait until the lock is
        // given back, which only `held`'s drop does.
        let outcome = results.recv_timeout(std::time::Duration::from_secs(120));
        drop(held);
        checker.join().unwrap();
        let (marked, seen, slot) = outcome
            .expect("the mark checks waited 120 s on the locked directory of snapshots (#2338)");
        assert!(
            marked && seen && slot,
            "marked {marked}, seen {seen}, slot {slot}"
        );
    }

    /// The directory the filesystem id is asked of is the parent of the directory of
    /// snapshots on one mount, and the directory itself when the parent is unknown.
    #[test]
    fn the_filesystem_id_is_asked_of_the_parent_on_its_mount() {
        let root = tempfile::tempdir().unwrap();
        let snapshots = root.path().join("snapshots");
        std::fs::create_dir(&snapshots).unwrap();
        assert_eq!(directory_to_ask(&snapshots), root.path());
        assert_eq!(
            directory_to_ask(Path::new("snapshots")),
            Path::new("snapshots")
        );
        let missing = root.path().join("missing");
        assert_eq!(directory_to_ask(&missing), missing.as_path());
        // /proc is a mount of its own on every Linux host: its parent is another filesystem
        assert_eq!(directory_to_ask(Path::new("/proc")), Path::new("/proc"));
    }

    /// The mark file does not exist at its path until it has its final mode: it is staged
    /// under another name and linked, so no other user can open it read-only (and then take
    /// no slot) in between, and it ends up readable and writable whatever the umask.
    #[test]
    fn the_mark_file_appears_with_its_final_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mark.lock");
        // SAFETY: umask only changes this process's mask; it is put back below.
        let before = unsafe { libc::umask(0o077) };
        let mut seen_before_link = None;
        let made = make_mark_file_with(&path, || {
            seen_before_link = Some(path.exists());
        });
        unsafe { libc::umask(before) };
        made.unwrap();
        assert_eq!(
            seen_before_link,
            Some(false),
            "the file was at its path before its mode was set"
        );
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o666);
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            1,
            "the staged name is gone"
        );
        // a second maker finds it there and leaves it
        make_mark_file(&path).unwrap();
    }

    /// Fresh processes (counter 0) queued behind full slots wait on all of the slots, not on
    /// one: consecutive process ids cover every slot's byte.
    #[test]
    fn waiters_of_separate_processes_spread_over_the_slots() {
        let bytes: std::collections::BTreeSet<u64> = (1000..1000 + REFLINK_SLOTS as u32)
            .map(|pid| slot_to_wait_on(pid, 0))
            .collect();
        assert_eq!(bytes, (1..=REFLINK_SLOTS).collect());
    }

    /// The mark directory's mode is changed through a descriptor opened with O_NOFOLLOW, never
    /// through its path again after a check (a link swapped in between would be changed).
    #[test]
    fn the_mark_directory_is_changed_through_a_nofollow_descriptor() {
        let source = include_str!("creates_in_flight.rs");
        let body = &source[source.find("fn ensure_mark_dir(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(body.contains("O_NOFOLLOW") && body.contains("O_DIRECTORY"));
        assert!(body.contains("handle.set_permissions("));
        assert!(
            !body.contains("std::fs::set_permissions("),
            "the path is changed by name"
        );
    }

    /// A symlinked mark directory is refused and its target is left alone.
    #[test]
    fn a_symlinked_mark_directory_is_refused() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = dir.path().join("marks");
        symlink(&target, &link).unwrap();
        assert!(ensure_mark_dir(&link).is_err());
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o755, "the link's target was changed");
        let fresh = dir.path().join("fresh");
        ensure_mark_dir(&fresh).unwrap();
        assert_eq!(
            std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o7777,
            0o1777
        );
    }

    /// Waiting for a reflink slot never lets more than REFLINK_SLOTS holders at once, and
    /// every waiter gets one.
    #[test]
    fn waiting_for_a_reflink_slot_is_bounded_by_the_slots() {
        private_marks();
        use std::sync::atomic::{AtomicU64, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let (active, most) = (AtomicU64::new(0), AtomicU64::new(0));
        std::thread::scope(|scope| {
            for _ in 0..(REFLINK_SLOTS * 3) {
                scope.spawn(|| {
                    let slot = wait_reflink_slot(dir.path()).expect("a slot");
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    most.fetch_max(now, Ordering::SeqCst);
                    for _ in 0..50 {
                        std::thread::yield_now();
                    }
                    active.fetch_sub(1, Ordering::SeqCst);
                    drop(slot);
                });
            }
        });
        assert!(most.load(Ordering::SeqCst) <= REFLINK_SLOTS);
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }

    /// The mark file's name is never a snapshot's or a snapshot sibling's.
    #[test]
    fn the_mark_file_is_no_snapshots_file() {
        let name = mark_path(Path::new("s"));
        let name = name.file_name().unwrap().to_str().unwrap();
        let stem = name.strip_suffix(".lock").unwrap();
        assert!(crate::storage::validate_snapshot_name(stem).is_err());
        assert!(crate::storage::validate_snapshot_name(name).is_err());
    }
}
