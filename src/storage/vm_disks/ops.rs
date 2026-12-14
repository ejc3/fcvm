//! The filesystem operations the store makes on its trash, behind one trait: the real ones,
//! and in tests a fake that records an event log the store's invariants are asserted on.

use std::ffi::OsStr;
use std::os::fd::AsRawFd;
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
    /// `path` itself, without following a link.
    fn stat(&self, path: &Path) -> std::io::Result<Listed>;
    /// Delete the trash entry `entry`: its `disks/` with one subvolume delete where the
    /// kernel allows it, then the rest file by file.
    fn destroy(&self, entry: &Path) -> std::io::Result<Destroyed>;
    /// Ask the btrfs cleaner to reclaim the subvolumes deleted under `path` now.
    fn wake_cleaner(&self, path: &Path);
    /// Set byte `index` of the trash's mark file `marks` (`.pool/pending-<uid>`).
    fn write_mark(&self, marks: &std::fs::File, index: usize) -> std::io::Result<()>;
    /// Read the mark file `marks` into `bytes` from its start, retrying a read a signal
    /// interrupted. Returns how many bytes it held (a file shorter than `bytes` has no marks
    /// past its end).
    fn read_marks(&self, marks: &std::fs::File, bytes: &mut [u8]) -> std::io::Result<usize>;
    /// Clear byte `index` of `marks`.
    fn clear_mark(&self, marks: &std::fs::File, index: usize) -> std::io::Result<()>;
    /// Hold byte `index` of `marks` shared: an OFD read lock (`F_OFD_SETLKW`), which waits
    /// only while a drain owns the byte. A retire holds it from before its mark until after
    /// its rename.
    fn hold_mark(&self, marks: &std::fs::File, index: usize) -> std::io::Result<()>;
    /// Own byte `index` of `marks` without waiting: an OFD write lock (`F_OFD_SETLK`). False
    /// while a retire holds it.
    fn try_own_mark(&self, marks: &std::fs::File, index: usize) -> std::io::Result<bool>;
    /// Let go of byte `index` of `marks`, held or owned.
    fn release_mark(&self, marks: &std::fs::File, index: usize);
    /// This boot's id (`/proc/sys/kernel/random/boot_id`).
    fn boot_id(&self) -> std::io::Result<String>;
    /// Take `lock` exclusively (`flock`) without waiting. False when another holds it.
    fn try_flock(&self, lock: &std::fs::File) -> std::io::Result<bool>;
    /// The UUID of `dir` when it is a subvolume this process may snapshot into a disk it
    /// owns (a pool source); `None` otherwise.
    fn source_uuid(&self, dir: &Path) -> Option<[u8; 16]>;
    /// Make `dest`, which must not exist, a subvolume snapshot of `src`.
    fn snapshot(&self, src: &Path, dest: &Path) -> std::io::Result<()>;
    /// The UUID of the subvolume `dir`'s subvolume was snapshotted from.
    fn parent_uuid(&self, dir: &Path) -> std::io::Result<[u8; 16]>;
    /// Rename `from` to `to`, replacing `to` only when it is an empty directory.
    fn rename_over_empty(&self, from: &Path, to: &Path) -> std::io::Result<()>;
}

/// Apply an OFD lock of `kind` (`F_RDLCK`, `F_WRLCK`, `F_UNLCK`) to byte `index` of `file`,
/// waiting for a conflicting holder when `wait`. False when it did not wait and the byte was
/// held. An OFD lock belongs to the open file description, so two opens of the mark file
/// conflict in one process too, and the kernel drops it when the description's last
/// descriptor closes, a kill included.
fn ofd_lock(
    file: &std::fs::File,
    index: usize,
    kind: libc::c_int,
    wait: bool,
) -> std::io::Result<bool> {
    // SAFETY: `flock` is a plain C struct; zero is a valid value of every field.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = kind as _;
    lock.l_whence = libc::SEEK_SET as _;
    lock.l_start = index as _;
    lock.l_len = 1;
    let command = if wait {
        libc::F_OFD_SETLKW
    } else {
        libc::F_OFD_SETLK
    };
    loop {
        // SAFETY: fcntl on a descriptor `file` owns, with a lock description that outlives
        // the call. OFD locks need `l_pid` zero, which `zeroed` set.
        if unsafe { libc::fcntl(file.as_raw_fd(), command, &lock) } == 0 {
            return Ok(true);
        }
        let error = std::io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) if wait => continue,
            Some(libc::EAGAIN | libc::EACCES) if !wait => return Ok(false),
            _ => return Err(error),
        }
    }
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

    fn stat(&self, path: &Path) -> std::io::Result<Listed> {
        let meta = std::fs::symlink_metadata(path)?;
        Ok(Listed {
            name: path.file_name().unwrap_or_default().to_os_string(),
            uid: meta.uid(),
            is_dir: meta.is_dir(),
        })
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

    fn read_marks(&self, marks: &std::fs::File, bytes: &mut [u8]) -> std::io::Result<usize> {
        use std::os::unix::fs::FileExt;
        loop {
            match marks.read_at(bytes, 0) {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                read => return read,
            }
        }
    }

    fn clear_mark(&self, marks: &std::fs::File, index: usize) -> std::io::Result<()> {
        use std::os::unix::fs::FileExt;
        marks.write_all_at(&[0], index as u64)
    }

    fn hold_mark(&self, marks: &std::fs::File, index: usize) -> std::io::Result<()> {
        ofd_lock(marks, index, libc::F_RDLCK as _, true).map(|_| ())
    }

    fn try_own_mark(&self, marks: &std::fs::File, index: usize) -> std::io::Result<bool> {
        ofd_lock(marks, index, libc::F_WRLCK as _, false)
    }

    fn release_mark(&self, marks: &std::fs::File, index: usize) {
        let _ = ofd_lock(marks, index, libc::F_UNLCK as _, false);
    }

    fn try_flock(&self, lock: &std::fs::File) -> std::io::Result<bool> {
        // SAFETY: flock on a descriptor the caller owns.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(true);
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
            Ok(false)
        } else {
            Err(error)
        }
    }

    fn boot_id(&self) -> std::io::Result<String> {
        Ok(std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?
            .trim()
            .to_string())
    }

    fn source_uuid(&self, dir: &Path) -> Option<[u8; 16]> {
        (crate::storage::disk::is_btrfs_subvolume(dir)
            && crate::storage::disk::can_own_subvolume_snapshot_of(dir))
        .then(|| crate::storage::disk::subvolume_ids(dir).ok())
        .flatten()
        .map(|ids| ids.uuid)
    }

    fn snapshot(&self, src: &Path, dest: &Path) -> std::io::Result<()> {
        crate::storage::disk::snapshot_subvolume_blocking(src, dest)
    }

    fn parent_uuid(&self, dir: &Path) -> std::io::Result<[u8; 16]> {
        crate::storage::disk::subvolume_ids(dir).map(|ids| ids.parent_uuid)
    }

    fn rename_over_empty(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        std::fs::rename(from, to)
    }
}

#[cfg(test)]
pub(super) mod fake {
    //! A fake whose rename, list, marks and mark locks are the real ones on a temporary
    //! directory, and whose destroy removes the entry file by file, logging when each destroy
    //! begins and ends. A test may hold the first destroy open until it lets it go, stop or
    //! kill a retire at its rename, and fail a mark or a clear.
    //!
    //! With [`FakeOps::model`] set, every operation checks the trash's invariant after it
    //! ran: every trash entry's bucket is marked. The operations that change the trash or the
    //! marks run one at a time with that check, so it sees one state, not a mix of two.
    //!
    //! A fake subvolume is a directory holding [`ID_FILE`]: its own UUID and the UUID it was
    //! snapshotted from, in hex. A snapshot copies the source's files and logs when it
    //! begins and ends.

    use super::*;
    use std::path::PathBuf;
    use std::sync::{mpsc, Mutex};

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Event {
        Begin(PathBuf),
        End(PathBuf),
        Wake,
        SnapBegin(PathBuf),
        SnapEnd(PathBuf),
    }

    /// The file that makes a directory a fake subvolume.
    pub const ID_FILE: &str = ".fake-subvolume";

    /// Make `dir` a fake subvolume with a fresh UUID, and return it.
    pub fn make_subvolume(dir: &Path) -> [u8; 16] {
        crate::paths::ensure_dir(dir).unwrap();
        let uuid = *uuid::Uuid::new_v4().as_bytes();
        write_ids(dir, uuid, [0; 16]);
        uuid
    }

    fn write_ids(dir: &Path, uuid: [u8; 16], parent: [u8; 16]) {
        std::fs::write(
            dir.join(ID_FILE),
            format!("{} {}", hex(&uuid), hex(&parent)),
        )
        .unwrap();
    }

    fn hex(bytes: &[u8; 16]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn read_ids(dir: &Path) -> std::io::Result<([u8; 16], [u8; 16])> {
        let text = std::fs::read_to_string(dir.join(ID_FILE))?;
        let parse = |field: &str| -> std::io::Result<[u8; 16]> {
            let mut out = [0u8; 16];
            for (at, byte) in out.iter_mut().enumerate() {
                *byte = field
                    .get(at * 2..at * 2 + 2)
                    .and_then(|pair| u8::from_str_radix(pair, 16).ok())
                    .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EINVAL))?;
            }
            Ok(out)
        };
        let mut fields = text.split(' ');
        Ok((
            parse(fields.next().unwrap_or(""))?,
            parse(fields.next().unwrap_or(""))?,
        ))
    }

    #[derive(Default)]
    pub struct FakeOps {
        pub log: Mutex<Vec<Event>>,
        /// When set, the first destroy tells `.0` it began and waits on `.1`.
        pub hold: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
        /// Entries whose destroy fails with EBUSY.
        pub refuse: Mutex<Vec<PathBuf>>,
        /// Entries whose destroy answers ENOENT while the entry stays (a listing shows it):
        /// after 100 such answers, EIO, so a drain that would try for ever ends.
        pub vanish: Mutex<Vec<PathBuf>>,
        /// ENOENT answers given for [`FakeOps::vanish`].
        pub vanished: std::sync::atomic::AtomicUsize,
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
        /// Every clear of a mark fails while set.
        pub fail_clear: AtomicBool,
        /// Every read of the mark file fails with EIO while set.
        pub fail_read_marks: AtomicBool,
        /// When set, the next rename into the trash tells `.0` it is about to run and waits
        /// on `.1`: a retire stopped between its mark and its rename.
        pub pause_rename: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
        /// A rename into the trash panics after it ran while set, as a retire killed between
        /// its rename and the end of its retire stops.
        pub kill_after_rename: AtomicBool,
        /// A rename that would publish `.pool` panics before it runs while set, as an opener
        /// killed between making the pool and publishing it stops.
        pub kill_publish: AtomicBool,
        /// VM ids whose disk directory (`<id>`, or `.trash-<id>` once retired) [`FakeOps::stat`]
        /// and [`FakeOps::list`] report as another user's: what a root teardown of a user's
        /// VM sees.
        pub foreign: Mutex<Vec<String>>,
        /// The boot the fake reports; [`FakeOps::crash`] starts the next.
        pub boot: std::sync::atomic::AtomicU64,
        /// `Some(n)`: the drain lock is taken `n` more times, and then reported held.
        pub busy_lock_after: Mutex<Option<usize>>,
        /// Bucket listings made.
        pub lists: std::sync::atomic::AtomicUsize,
        /// Told once each time a drain finds a mark held by a retire.
        pub busy: Mutex<Option<mpsc::Sender<usize>>>,
        /// The store whose trash the model check reads; None checks nothing.
        pub model: Mutex<Option<PathBuf>>,
        /// What the model check found, one line per violation.
        pub violations: Mutex<Vec<String>>,
        /// Serialises the operations that change the trash or the marks with the model check.
        world: Mutex<()>,
        /// When set, the first snapshot tells `.0` it began and waits on `.1`.
        pub hold_snapshot: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
    }

    impl FakeOps {
        /// `listed`, with the owner a user other than this one when it names a foreign VM.
        fn owned(&self, mut listed: Listed) -> Listed {
            let name = listed.name.to_string_lossy();
            let id = name.strip_prefix(".trash-").unwrap_or(&name);
            if self
                .foreign
                .lock()
                .unwrap()
                .iter()
                .any(|foreign| foreign == id)
            {
                listed.uid = listed.uid.wrapping_add(1);
            }
            listed
        }

        /// The host loses power and boots again: every mark written since the mark file was
        /// last synced is lost (no mark of a retire is synced, so every mark of this user is),
        /// while every rename stays, and the boot id changes.
        pub fn crash(&self, vm_disks: &Path) {
            let uid = nix::unistd::geteuid().as_raw();
            let marks = vm_disks.join(".pool").join(format!("pending-{uid}"));
            let len = std::fs::metadata(&marks)
                .map(|meta| meta.len())
                .unwrap_or(0);
            std::fs::write(&marks, vec![0u8; len as usize]).unwrap();
            self.boot.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }

        pub fn events(&self) -> Vec<Event> {
            self.log.lock().unwrap().clone()
        }

        /// Check the invariant on `vm_disks` after every operation from now on.
        pub fn model(&self, vm_disks: &Path) {
            *self.model.lock().unwrap() = Some(vm_disks.to_path_buf());
        }

        /// The model invariant held at every operation since [`FakeOps::model`].
        pub fn assert_every_entry_was_marked(&self) {
            let violations = self.violations.lock().unwrap();
            assert!(
                violations.is_empty(),
                "a trash entry's bucket was unmarked: {violations:?}"
            );
        }

        /// Run `op` as one step of the world, then check the invariant: every trash entry
        /// of this user (`.trash-<vm id>` directories in their VM's bucket) has its bucket's
        /// byte set in `.pool/pending-<uid>`.
        fn step<T>(&self, what: &str, op: impl FnOnce() -> T) -> T {
            let _world = self
                .world
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let done = op();
            let Some(vm_disks) = self.model.lock().unwrap().clone() else {
                return done;
            };
            let uid = nix::unistd::geteuid().as_raw();
            let marks = std::fs::read(vm_disks.join(".pool").join(format!("pending-{uid}")))
                .unwrap_or_default();
            for bucket in std::fs::read_dir(&vm_disks).into_iter().flatten().flatten() {
                let name = bucket.file_name();
                let Some(index) = name
                    .to_str()
                    .filter(|name| name.len() == 2)
                    .and_then(|name| usize::from_str_radix(name, 16).ok())
                else {
                    continue;
                };
                for entry in std::fs::read_dir(bucket.path())
                    .into_iter()
                    .flatten()
                    .flatten()
                {
                    let trash = (super::super::retired_vm_id(&entry.file_name())
                        .is_some_and(|id| crate::paths::vm_bucket(id) == format!("{index:02x}"))
                        || super::super::trashed_pool_entry(&entry.file_name()))
                        && entry.file_type().is_ok_and(|kind| kind.is_dir());
                    if trash && marks.get(index) != Some(&1) {
                        self.violations.lock().unwrap().push(format!(
                            "after {what}: {} with bucket {index:02x} unmarked",
                            entry.path().display()
                        ));
                    }
                }
            }
            done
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
                    _ => {}
                }
            }
        }

        /// The model invariant of the pool: no snapshot is made while a destroy runs, and no
        /// destroy runs while a snapshot is made (the refill and destroy phases alternate).
        pub fn assert_refill_and_destroy_never_overlap(&self) {
            let (mut destroys, mut snapshots) = (0usize, 0usize);
            for event in self.events() {
                match event {
                    Event::Begin(_) => destroys += 1,
                    Event::End(_) => destroys -= 1,
                    Event::SnapBegin(_) => snapshots += 1,
                    Event::SnapEnd(_) => snapshots -= 1,
                    Event::Wake => {}
                }
                assert!(
                    destroys == 0 || snapshots == 0,
                    "a snapshot and a destroy overlapped: {:?}",
                    self.events()
                );
            }
        }
    }

    impl SubvolumeOps for FakeOps {
        fn rename_noreplace(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            let name = to
                .file_name()
                .map(|name| name.to_string_lossy().into_owned());
            let into_trash = name
                .as_deref()
                .is_some_and(|name| name.starts_with(".trash-"));
            if name.as_deref() == Some(".pool") && self.kill_publish.load(Ordering::SeqCst) {
                panic!("killed before publishing {}", to.display());
            }
            if into_trash {
                let paused = self.pause_rename.lock().unwrap().take();
                if let Some((stopped, wait)) = paused {
                    stopped.send(()).unwrap();
                    wait.recv().unwrap();
                }
            }
            let renamed = self.step("a rename", || RealOps.rename_noreplace(from, to));
            if into_trash && renamed.is_ok() && self.kill_after_rename.load(Ordering::SeqCst) {
                panic!("killed after renaming {} into the trash", from.display());
            }
            renamed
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
            self.lists.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(RealOps
                .list(dir)?
                .into_iter()
                .map(|listed| self.owned(listed))
                .collect())
        }

        fn stat(&self, path: &Path) -> std::io::Result<Listed> {
            Ok(self.owned(RealOps.stat(path)?))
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
            let result = if self.vanish.lock().unwrap().iter().any(|p| p == entry) {
                if self
                    .vanished
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    < 100
                {
                    Err(std::io::Error::from_raw_os_error(libc::ENOENT))
                } else {
                    self.failures
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Err(std::io::Error::from_raw_os_error(libc::EIO))
                }
            } else if self.refuse.lock().unwrap().iter().any(|p| p == entry) {
                self.failures
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err(std::io::Error::from_raw_os_error(libc::EBUSY))
            } else {
                self.step("a destroy", || {
                    std::fs::remove_dir_all(entry).map(|()| Destroyed::Files)
                })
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
            self.step("a mark", || RealOps.write_mark(marks, index))
        }

        fn read_marks(&self, marks: &std::fs::File, bytes: &mut [u8]) -> std::io::Result<usize> {
            if self.fail_read_marks.load(Ordering::SeqCst) {
                return Err(std::io::Error::from_raw_os_error(libc::EIO));
            }
            RealOps.read_marks(marks, bytes)
        }

        fn clear_mark(&self, marks: &std::fs::File, index: usize) -> std::io::Result<()> {
            if self.fail_clear.load(Ordering::SeqCst) {
                return Err(std::io::Error::from_raw_os_error(libc::EIO));
            }
            self.step("a clear", || RealOps.clear_mark(marks, index))
        }

        fn hold_mark(&self, marks: &std::fs::File, index: usize) -> std::io::Result<()> {
            // Waits outside the world: the owner it waits on needs the world to finish.
            RealOps.hold_mark(marks, index)?;
            self.step("a hold", || ());
            Ok(())
        }

        fn try_own_mark(&self, marks: &std::fs::File, index: usize) -> std::io::Result<bool> {
            let owned = self.step("an own", || RealOps.try_own_mark(marks, index))?;
            if !owned {
                if let Some(busy) = self.busy.lock().unwrap().as_ref() {
                    let _ = busy.send(index);
                }
            }
            Ok(owned)
        }

        fn release_mark(&self, marks: &std::fs::File, index: usize) {
            self.step("a release", || RealOps.release_mark(marks, index))
        }

        fn try_flock(&self, lock: &std::fs::File) -> std::io::Result<bool> {
            if let Some(n) = self.busy_lock_after.lock().unwrap().as_mut() {
                if *n == 0 {
                    return Ok(false);
                }
                *n -= 1;
            }
            RealOps.try_flock(lock)
        }

        fn boot_id(&self) -> std::io::Result<String> {
            Ok(format!(
                "boot-{}",
                self.boot.load(std::sync::atomic::Ordering::SeqCst)
            ))
        }

        fn source_uuid(&self, dir: &Path) -> Option<[u8; 16]> {
            read_ids(dir).ok().map(|(uuid, _)| uuid)
        }

        fn snapshot(&self, src: &Path, dest: &Path) -> std::io::Result<()> {
            self.log
                .lock()
                .unwrap()
                .push(Event::SnapBegin(dest.to_path_buf()));
            let held = self.hold_snapshot.lock().unwrap().take();
            if let Some((began, wait)) = held {
                began.send(()).unwrap();
                wait.recv().unwrap();
            }
            let result = (|| {
                let (uuid, _) = read_ids(src)?;
                std::fs::create_dir(dest)?;
                for entry in std::fs::read_dir(src)? {
                    let entry = entry?;
                    if entry.file_name() != ID_FILE && entry.file_type()?.is_file() {
                        std::fs::copy(entry.path(), dest.join(entry.file_name()))?;
                    }
                }
                write_ids(dest, *uuid::Uuid::new_v4().as_bytes(), uuid);
                Ok(())
            })();
            self.log
                .lock()
                .unwrap()
                .push(Event::SnapEnd(dest.to_path_buf()));
            result
        }

        fn parent_uuid(&self, dir: &Path) -> std::io::Result<[u8; 16]> {
            read_ids(dir).map(|(_, parent)| parent)
        }

        fn rename_over_empty(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            RealOps.rename_over_empty(from, to)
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

    /// A subvolume this process made is a pool source, and a snapshot of it names it as its
    /// parent (`source_uuid`, `snapshot`, `parent_uuid` on a real btrfs store).
    #[tokio::test]
    async fn a_snapshot_names_its_source_as_its_parent() {
        let root = btrfs_tempdir();
        let source = root.path().join("disk");
        crate::storage::disk::create_dir_or_subvolume(&source)
            .await
            .unwrap();
        std::fs::write(source.join("disk.raw"), b"disk").unwrap();
        let uuid = RealOps
            .source_uuid(&source)
            .expect("a subvolume this process made");
        assert!(
            RealOps.source_uuid(root.path()).is_none(),
            "a plain directory"
        );
        let dest = root.path().join("copy");
        RealOps.snapshot(&source, &dest).unwrap();
        assert_eq!(RealOps.parent_uuid(&dest).unwrap(), uuid);
        assert_eq!(std::fs::read(dest.join("disk.raw")).unwrap(), b"disk");
        for dir in [&dest, &source] {
            crate::storage::disk::remove_snapshot_dir(dir)
                .await
                .unwrap();
        }
    }

    /// A lend's rename replaces the empty directory a start made, and never a full one.
    #[test]
    fn a_rename_replaces_an_empty_directory_only() {
        let root = tempfile::tempdir().unwrap();
        let (entry, other, empty) = (
            root.path().join(".pool-x"),
            root.path().join(".pool-y"),
            root.path().join("vm"),
        );
        for dir in [&entry, &other, &empty] {
            std::fs::create_dir(dir).unwrap();
        }
        std::fs::write(entry.join("rootfs.raw"), b"disk").unwrap();
        std::fs::write(other.join("rootfs.raw"), b"other").unwrap();
        RealOps.rename_over_empty(&entry, &empty).unwrap();
        assert_eq!(std::fs::read(empty.join("rootfs.raw")).unwrap(), b"disk");
        let refused = RealOps.rename_over_empty(&other, &empty).unwrap_err();
        assert!(
            matches!(refused.raw_os_error(), Some(libc::ENOTEMPTY | libc::EEXIST)),
            "{refused}"
        );
        assert!(other.exists());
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
