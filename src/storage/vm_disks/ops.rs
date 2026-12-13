//! The filesystem operations the store makes on its trash, behind one trait: the real ones,
//! and in tests a fake that records an event log the store's invariants are asserted on.

use std::ffi::OsStr;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use tracing::{info, warn};

/// How [`SubvolumeOps::destroy`] got rid of a trash entry's `disks/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Destroyed {
    /// One subvolume delete.
    Subvolume,
    /// File by file: no `disks/` subvolume, or the kernel refused the delete.
    Files,
}

/// One entry of a listed directory.
#[derive(Debug, Clone)]
pub(super) struct Listed {
    pub name: std::ffi::OsString,
    pub uid: u32,
    pub is_dir: bool,
}

pub(super) trait SubvolumeOps: Send + Sync {
    /// Rename `from` to `to`, never replacing an entry at `to`.
    fn rename_noreplace(&self, from: &Path, to: &Path) -> std::io::Result<()>;
    /// The entries of `dir`, without following links.
    fn list(&self, dir: &Path) -> std::io::Result<Vec<Listed>>;
    /// Delete the trash entry `entry`: its `disks/` with one subvolume delete where the
    /// kernel allows it, then the rest file by file.
    fn destroy(&self, entry: &Path) -> std::io::Result<Destroyed>;
    /// Ask the btrfs cleaner to reclaim the subvolumes deleted under `path` now.
    fn wake_cleaner(&self, path: &Path);
    /// Set byte `index` of the trash's mark file `marks` (`.pool/pending-<uid>`).
    fn write_mark(&self, marks: &std::fs::File, index: usize) -> std::io::Result<()>;
}

/// The real operations.
pub(super) struct RealOps;

/// The subdirectory of a disk directory that is a subvolume on a store that can make them.
pub(super) const DISKS: &str = "disks";

/// Set once the first refused subvolume delete has been logged.
static REFUSAL_LOGGED: AtomicBool = AtomicBool::new(false);

impl SubvolumeOps for RealOps {
    fn rename_noreplace(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        let cstr = |path: &Path| {
            std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()))
                .map_err(std::io::Error::other)
        };
        let (from, to) = (cstr(from)?, cstr(to)?);
        // SAFETY: two NUL-terminated paths that outlive the call.
        let renamed = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if renamed == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    fn list(&self, dir: &Path) -> std::io::Result<Vec<Listed>> {
        let mut listed = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            // An entry renamed or deleted since the read is not there; any other failure
            // leaves the listing incomplete, which is an error, not an entry less.
            let meta = match std::fs::symlink_metadata(entry.path()) {
                Ok(meta) => meta,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            listed.push(Listed {
                name: entry.file_name(),
                uid: meta.uid(),
                is_dir: meta.is_dir(),
            });
        }
        Ok(listed)
    }

    fn destroy(&self, entry: &Path) -> std::io::Result<Destroyed> {
        crate::storage::disk_dir::make_removable(entry);
        let how = match crate::storage::disk::destroy_subvolume_blocking(entry, OsStr::new(DISKS)) {
            Ok(()) => Destroyed::Subvolume,
            Err(error) => {
                match error.raw_os_error() {
                    // Not a subvolume, not btrfs, no `disks/`: the unlink path is the only one.
                    Some(libc::EINVAL | libc::ENOTTY | libc::EOPNOTSUPP | libc::ENOENT) => {}
                    Some(libc::EPERM | libc::EACCES) => {
                        if !REFUSAL_LOGGED.swap(true, Ordering::Relaxed) {
                            let store = entry
                                .ancestors()
                                .nth(3)
                                .map(|p| p.display().to_string())
                                .unwrap_or_default();
                            warn!(dir = %entry.display(), %error,
                                "the kernel refused a subvolume delete, so disk directories are deleted file by file, \
                                 about 900 a second at most; remount the store with `mount -o remount,user_subvol_rm_allowed {store}` \
                                 to delete each with one ioctl");
                        }
                    }
                    _ => {
                        info!(dir = %entry.display(), %error, "subvolume delete failed; deleting file by file");
                    }
                }
                Destroyed::Files
            }
        };
        std::fs::remove_dir_all(entry).map(|()| how)
    }

    fn wake_cleaner(&self, path: &Path) {
        crate::storage::cleaner::drop_deleted_subvolumes(path);
    }

    fn write_mark(&self, marks: &std::fs::File, index: usize) -> std::io::Result<()> {
        use std::os::unix::fs::FileExt;
        marks.write_all_at(&[1], index as u64)
    }
}

#[cfg(test)]
pub(super) mod fake {
    //! A fake whose rename and list are the real ones on a temporary directory, and whose
    //! destroy removes the entry file by file, logging when each destroy begins and ends.
    //! A test may hold the first destroy open until it lets it go.

    use super::*;
    use std::path::PathBuf;
    use std::sync::{mpsc, Mutex};

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Event {
        Begin(PathBuf),
        End(PathBuf),
        Wake,
    }

    #[derive(Default)]
    pub struct FakeOps {
        pub log: Mutex<Vec<Event>>,
        /// When set, the first destroy tells `.0` it began and waits on `.1`.
        pub hold: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
        /// Entries whose destroy fails with EBUSY.
        pub refuse: Mutex<Vec<PathBuf>>,
        /// An entry whose destroy panics after it began, as a drainer killed mid-delete
        /// stops: nothing after it runs, and its flock goes with it.
        pub kill: Mutex<Option<PathBuf>>,
        /// An entry whose destroy panics after the entry is gone, as a drainer killed
        /// between its last delete and clearing the bucket's mark stops.
        pub kill_after: Mutex<Option<PathBuf>>,
        /// `(dir, n)`: the listing of `dir` after `n` more listings of it fails with EIO, once.
        pub fail_list: Mutex<Option<(PathBuf, usize)>>,
        /// Destroys that failed.
        pub failures: std::sync::atomic::AtomicUsize,
        /// Every bucket mark fails while set.
        pub fail_mark: AtomicBool,
    }

    impl FakeOps {
        pub fn events(&self) -> Vec<Event> {
            self.log.lock().unwrap().clone()
        }

        /// The model invariant: a reclaim in which no destroy failed leaves no trash entry
        /// of this user in `vm_disks`. `failures_before` is [`FakeOps::failures`] read before
        /// the reclaim.
        pub fn assert_no_trash_outlives_a_clean_reclaim(
            &self,
            vm_disks: &Path,
            failures_before: usize,
        ) {
            if self.failures.load(std::sync::atomic::Ordering::SeqCst) != failures_before {
                return;
            }
            let mut left = Vec::new();
            for bucket in std::fs::read_dir(vm_disks).into_iter().flatten().flatten() {
                for entry in std::fs::read_dir(bucket.path())
                    .into_iter()
                    .flatten()
                    .flatten()
                {
                    if entry.file_name().to_string_lossy().starts_with(".trash-") {
                        left.push(entry.path());
                    }
                }
            }
            assert!(
                left.is_empty(),
                "trash outlived a reclaim in which no destroy failed: {left:?}"
            );
        }

        pub fn destroyed(&self) -> Vec<PathBuf> {
            self.events()
                .into_iter()
                .filter_map(|event| match event {
                    Event::End(path) => Some(path),
                    _ => None,
                })
                .collect()
        }

        /// The model invariant: destroys never overlap, so at most one destroy batch is
        /// open on the store at a time.
        pub fn assert_one_destroy_at_a_time(&self) {
            let mut open = 0usize;
            for event in self.events() {
                match event {
                    Event::Begin(_) => {
                        open += 1;
                        assert!(open <= 1, "two destroys overlapped: {:?}", self.events());
                    }
                    Event::End(_) => open -= 1,
                    Event::Wake => {}
                }
            }
        }
    }

    impl SubvolumeOps for FakeOps {
        fn rename_noreplace(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            RealOps.rename_noreplace(from, to)
        }

        fn list(&self, dir: &Path) -> std::io::Result<Vec<Listed>> {
            let mut fail = self.fail_list.lock().unwrap();
            if let Some((failing, n)) = fail.as_mut() {
                if failing == dir {
                    if *n == 0 {
                        *fail = None;
                        return Err(std::io::Error::from_raw_os_error(libc::EIO));
                    }
                    *n -= 1;
                }
            }
            drop(fail);
            RealOps.list(dir)
        }

        fn destroy(&self, entry: &Path) -> std::io::Result<Destroyed> {
            self.log
                .lock()
                .unwrap()
                .push(Event::Begin(entry.to_path_buf()));
            let held = self.hold.lock().unwrap().take();
            if let Some((began, wait)) = held {
                began.send(()).unwrap();
                wait.recv().unwrap();
            }
            if self.kill.lock().unwrap().as_deref() == Some(entry) {
                panic!("killed while destroying {}", entry.display());
            }
            let result = if self.refuse.lock().unwrap().iter().any(|p| p == entry) {
                self.failures
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err(std::io::Error::from_raw_os_error(libc::EBUSY))
            } else {
                std::fs::remove_dir_all(entry).map(|()| Destroyed::Files)
            };
            self.log
                .lock()
                .unwrap()
                .push(Event::End(entry.to_path_buf()));
            if self.kill_after.lock().unwrap().as_deref() == Some(entry) {
                panic!("killed after destroying {}", entry.display());
            }
            result
        }

        fn wake_cleaner(&self, _: &Path) {
            self.log.lock().unwrap().push(Event::Wake);
        }

        fn write_mark(&self, marks: &std::fs::File, index: usize) -> std::io::Result<()> {
            if self.fail_mark.load(Ordering::SeqCst) {
                return Err(std::io::Error::from_raw_os_error(libc::ENOSPC));
            }
            RealOps.write_mark(marks, index)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A temporary directory on the btrfs store.
    fn btrfs_tempdir() -> tempfile::TempDir {
        let dir = tempfile::tempdir_in("/mnt/fcvm-btrfs").expect("temp dir on the btrfs store");
        assert_eq!(
            nix::sys::statfs::statfs(dir.path())
                .unwrap()
                .filesystem_type(),
            nix::sys::statfs::BTRFS_SUPER_MAGIC,
            "/mnt/fcvm-btrfs is not btrfs here, so this test would not cover a subvolume"
        );
        dir
    }

    /// Whether the filesystem holding `path` is mounted with `option` (a super option, from
    /// the longest mount point that holds it).
    fn mount_has_option(path: &Path, option: &str) -> bool {
        let info = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
        info.lines()
            .filter_map(|line| {
                let fields: Vec<&str> = line.split(' ').collect();
                let point = Path::new(fields.get(4)?);
                let super_options = line.split(" - ").nth(1)?.split(' ').nth(2)?;
                path.starts_with(point)
                    .then(|| (point.as_os_str().len(), super_options.to_string()))
            })
            .max_by_key(|(len, _)| *len)
            .is_some_and(|(_, options)| options.split(',').any(|o| o == option))
    }

    /// Whether the kernel's subvolume delete takes its privileged path. `btrfs_ioctl_snap_destroy`
    /// asks `capable(CAP_SYS_ADMIN)`, which is answered in the initial user namespace: root in a
    /// container's user namespace (the privileged container lanes) is uid 0 and is not capable
    /// there, so it gets the unprivileged path (`user_subvol_rm_allowed` and write access).
    /// The initial user namespace's inode number is fixed (`PROC_USER_INIT_INO`).
    fn capable_sys_admin_in_the_initial_user_namespace() -> bool {
        const PROC_USER_INIT_INO: u64 = 0xEFFF_FFFD;
        const CAP_SYS_ADMIN: u32 = 21;
        let initial = std::fs::read_link("/proc/self/ns/user")
            .is_ok_and(|ns| ns.as_os_str() == format!("user:[{PROC_USER_INIT_INO}]").as_str());
        let effective = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|status| {
                status
                    .lines()
                    .find_map(|line| line.strip_prefix("CapEff:"))
                    .and_then(|hex| u64::from_str_radix(hex.trim(), 16).ok())
            })
            .expect("CapEff in /proc/self/status");
        initial && effective & (1 << CAP_SYS_ADMIN) != 0
    }

    /// A trash entry's `disks/` subvolume, a snapshot holding a file, is deleted whole by one
    /// `BTRFS_IOC_SNAP_DESTROY_V2` where the kernel lets this process delete subvolumes
    /// (CAP_SYS_ADMIN in the initial user namespace, or a store mounted with
    /// user_subvol_rm_allowed), and file by file where it refuses; either way the entry is gone.
    #[tokio::test]
    async fn a_trash_entrys_subvolume_is_destroyed_by_the_ioctl_where_allowed() {
        let root = btrfs_tempdir();
        let source = root.path().join("source");
        crate::storage::disk::create_dir_or_subvolume(&source)
            .await
            .unwrap();
        assert!(crate::storage::disk::is_btrfs_subvolume(&source));
        std::fs::write(source.join("disk.raw"), b"disk").unwrap();
        let entry = root.path().join(".trash-vm-x");
        std::fs::create_dir(&entry).unwrap();
        crate::storage::disk::snapshot_subvolume(&source, &entry.join(DISKS))
            .await
            .unwrap();
        std::fs::write(entry.join("console.log"), b"log").unwrap();
        let allowed = capable_sys_admin_in_the_initial_user_namespace()
            || mount_has_option(root.path(), "user_subvol_rm_allowed");
        let how = RealOps.destroy(&entry).unwrap();
        assert!(!entry.exists());
        assert_eq!(
            how == Destroyed::Subvolume,
            allowed,
            "allowed={allowed}, deleted as {how:?}"
        );
        if allowed {
            let refused =
                crate::storage::disk::destroy_subvolume_blocking(root.path(), OsStr::new("gone"))
                    .unwrap_err();
            assert_eq!(refused.raw_os_error(), Some(libc::ENOENT));
        }
        crate::storage::disk::remove_snapshot_dir(&source)
            .await
            .unwrap();
    }

    /// The rename never replaces: a second rename onto the same name is refused and both
    /// directories stay.
    #[test]
    fn the_rename_never_replaces_an_entry() {
        let root = tempfile::tempdir().unwrap();
        let (a, b, to) = (
            root.path().join("a"),
            root.path().join("b"),
            root.path().join("to"),
        );
        for dir in [&a, &b] {
            std::fs::create_dir(dir).unwrap();
        }
        RealOps.rename_noreplace(&a, &to).unwrap();
        let refused = RealOps.rename_noreplace(&b, &to).unwrap_err();
        assert_eq!(refused.raw_os_error(), Some(libc::EEXIST));
        assert!(b.exists() && to.exists());
    }

    /// Without a `disks/` subvolume (or on a filesystem that is not btrfs) the entry is
    /// deleted file by file, even one whose directories lack owner write.
    #[test]
    fn an_entry_without_a_subvolume_is_deleted_file_by_file() {
        let root = tempfile::tempdir().unwrap();
        let entry = root.path().join(".trash-vm-x");
        std::fs::create_dir_all(entry.join(DISKS)).unwrap();
        std::fs::write(entry.join(DISKS).join("rootfs.raw"), b"disk").unwrap();
        std::fs::set_permissions(
            entry.join(DISKS),
            std::os::unix::fs::PermissionsExt::from_mode(0o500),
        )
        .unwrap();
        assert_eq!(RealOps.destroy(&entry).unwrap(), Destroyed::Files);
        assert!(!entry.exists());
    }
}
