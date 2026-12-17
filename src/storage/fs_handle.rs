//! Open a descriptor for an ioctl that is filesystem-wide, without opening a directory that
//! concurrent snapshot creates hold locked.
//!
//! Opening a directory on btrfs (`btrfs_opendir` -> `btrfs_get_dir_last_index`) takes its inode
//! lock exclusively. Every snapshot create makes its subvolume snapshots in the directory of
//! snapshots and holds that lock across their transaction commit, so a process that opens
//! `snapshots/` waits out another create's commit (#2338 for the create-in-flight mark, #2366
//! for the cleaner's request after a sleep deletes a generation). `BTRFS_IOC_FS_INFO` and
//! `BTRFS_IOC_SUBVOL_SYNC_WAIT` answer for the whole filesystem on any descriptor of it, so a
//! caller that has a path inside a directory of snapshots asks [`open_for_filesystem_ioctl`]
//! for the descriptor.

use std::path::Path;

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

/// A descriptor on the filesystem that holds `path`, for an ioctl that answers for the whole
/// filesystem: the one of [`directory_to_ask`]. Errors as `File::open` does.
pub fn open_for_filesystem_ioctl(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(directory_to_ask(path))
}

#[cfg(test)]
pub(crate) mod testing {
    use std::path::Path;

    /// Holds a directory's inode lock until dropped, as a snapshot create's subvolume snapshot
    /// holds the lock of the directory it is made in across its transaction commit. A thread
    /// lists the directory (`getdents64`) into a page registered with a userfaultfd that
    /// answers nothing: readdir holds the directory's lock while it copies entries out, and
    /// the copy waits on the page's fault. The lock is held from the moment the fault event
    /// can be read, so no clock decides whether it is.
    pub(crate) struct HeldDirectoryLock {
        uffd: userfaultfd::Uffd,
        page: *mut libc::c_void,
        len: usize,
        lister: Option<std::thread::JoinHandle<i64>>,
    }

    impl HeldDirectoryLock {
        pub(crate) fn hold(dir: &Path) -> Self {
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
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// Every caller on the create, sleep and wake path that needs a descriptor on the store's
    /// filesystem returns while the directory of snapshots is locked, as a sleep's subvolume
    /// snapshot locks it across a transaction commit (#2338, #2366). A caller that opens
    /// `snapshots/` waits for the lock in `btrfs_opendir` until the guard is dropped.
    #[test]
    fn every_caller_returns_while_the_snapshots_directory_is_locked() {
        let Ok(root) = tempfile::tempdir_in("/mnt/fcvm-btrfs") else {
            panic!("no temp dir on the btrfs store, which every host that runs these tests has");
        };
        let snapshots = root.path().join("snapshots");
        std::fs::create_dir(&snapshots).unwrap();
        let lock_dir = tempfile::tempdir_in(root.path()).unwrap();
        type Caller = Box<dyn FnOnce(&Path, &Path) -> bool + Send>;
        let callers: Vec<(&str, Caller)> = vec![
            (
                "fs_handle::open_for_filesystem_ioctl",
                Box::new(|snapshots, _| open_for_filesystem_ioctl(snapshots).is_ok()),
            ),
            (
                "cleaner::ask (the sleep's request after it deletes a generation)",
                Box::new(|snapshots, lock_dir| {
                    // nothing queued returns None before the helper; one queued by another
                    // test starts a harmless process
                    let _ = crate::storage::cleaner::ask(snapshots, lock_dir, || {
                        std::process::Command::new("/bin/true")
                    });
                    true
                }),
            ),
        ];
        for (name, caller) in callers {
            let held = testing::HeldDirectoryLock::hold(&snapshots);
            let (sender, results) = std::sync::mpsc::channel();
            let (dir, locks) = (snapshots.clone(), lock_dir.path().to_path_buf());
            let thread = std::thread::spawn(move || {
                let _ = sender.send(caller(&dir, &locks));
            });
            // A hang guard, not a timing assumption: a caller that opens the directory waits
            // until the lock is given back, which only `held`'s drop does.
            let outcome = results.recv_timeout(std::time::Duration::from_secs(120));
            drop(held);
            thread.join().unwrap();
            assert_eq!(
                outcome,
                Ok(true),
                "{name} waited 120 s on the locked directory of snapshots, or failed"
            );
        }
    }
}
