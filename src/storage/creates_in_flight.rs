//! Whether a snapshot create is running on a store, so a clone can tell when a subvolume
//! snapshot of its disk directory will wait behind a slow transaction commit.
//!
//! A subvolume snapshot ends in a transaction commit, and a commit writes out everything the
//! filesystem has dirtied since the last one and waits for the commit before it. With nothing
//! else writing, that is cheaper than a reflink of the disk (#2252). A snapshot create
//! dirties a great deal (its staging subvolume snapshot, the memory diff written into a file
//! that shares its parent's extents, the deletion of the generation it replaces), so a clone
//! that starts while one runs waits out the create's commits: in `potatobench burst`, K wakes
//! beside K sleeps, the clone's disk step took 33 to 40 ms at the median and 75 to 86 ms at
//! p90, against 12 and 16 ms for a reflink of the same disk (#2301).
//!
//! Every snapshot create holds a read lock (an open file description lock, which the kernel
//! drops when the process dies) on the first byte of one file in the directory that holds the
//! snapshots ([`CreateInFlight`]). A clone tests that byte without taking it
//! ([`a_create_is_in_flight`]), and takes one of the file's [`REFLINK_SLOTS`] reflink slots
//! (a write lock on one of the bytes after it, [`take_reflink_slot`]) while it reflinks, so at
//! most that many clones reflink at once: reflinks run one after another on the tree the
//! clones land in, and a ninth waits less as a subvolume snapshot.

use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

/// The most clones of one store that reflink their disk at once.
pub const REFLINK_SLOTS: u64 = 8;

/// The mark file of the snapshots directory `snapshots_dir`. `+` is not a character of a
/// snapshot name, so the name is never a snapshot's or one of its sibling files'.
pub fn mark_path(snapshots_dir: &Path) -> PathBuf {
    snapshots_dir.join("+creates-in-flight.lock")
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

/// The mark file, made readable and writable by every user when this call makes it, as the
/// store's other lock files are: root's creates and a user's clones share a store.
fn open_mark(snapshots_dir: &Path, create: bool) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let path = mark_path(snapshots_dir);
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
    {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && create => {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o666)
                .open(&path)?;
            let _ = file.set_permissions(std::fs::Permissions::from_mode(0o666));
            Ok(file)
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            std::fs::OpenOptions::new().read(true).open(&path)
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A create's mark is seen by a clone while the create holds it, and not after; the
    /// test reads it from a descriptor of its own, as another process would.
    #[test]
    fn a_clone_sees_a_create_while_it_runs() {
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
                libc::fcntl(fd, libc::F_OFD_SETLK, &mut lock as *mut libc::flock);
                loop {
                    libc::pause();
                }
            }
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        while !a_create_is_in_flight(dir.path()) {
            assert!(
                std::time::Instant::now() < deadline,
                "the child never marked a create"
            );
            std::thread::yield_now();
        }
        unsafe {
            libc::kill(pid, libc::SIGKILL);
            libc::waitpid(pid, std::ptr::null_mut(), 0);
        }
        assert!(!a_create_is_in_flight(dir.path()));
    }

    /// The slots: REFLINK_SLOTS can be held at once, the next one is refused, a dropped one
    /// is free again, and none of them reads as a create in flight.
    #[test]
    fn reflink_slots_are_counted_and_are_not_creates() {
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
