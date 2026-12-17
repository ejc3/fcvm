//! Giving a restored VM the snapshot's own disk file instead of a copy of it
//! (`snapshot run --take-cached-disk`).
//!
//! A VM's disk is a copy-on-write copy of its snapshot's: the same blocks under a new inode.
//! Linux caches a file by its inode, so what an import left in the page cache serves reads of
//! the snapshot's file and none of the VM's. Here the two files trade names once the copy is
//! made and before the VM starts: the VM gets the cached file, and the snapshot keeps the
//! copy, which nothing has written to.
//!
//! The trade is one `renameat2(RENAME_EXCHANGE)`. Killed on either side of it, fcvm leaves a
//! snapshot whose disk has the same bytes. Another command that has the snapshot's file open
//! would read what the VM writes from then on, so the trade happens only under the
//! exclusive lock on the snapshot. Every reader of the disk holds that lock shared.

use anyhow::{ensure, Context, Result};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use tracing::{info, warn};

/// What a restore needs to take its snapshot's disk file.
#[derive(Debug)]
pub struct CachedDisk {
    /// The snapshot's lock, held shared: a second descriptor of the restore's own, so the
    /// lock is held until both are closed. `take` closes this one, because the restore gives
    /// the lock back while its VM runs.
    lock: Mutex<Option<File>>,
    config_path: PathBuf,
    /// `config.json` as the restore read it.
    config: Vec<u8>,
}

impl CachedDisk {
    /// `lock` is the lock on the snapshot in `snapshot_dir` that this restore holds shared.
    pub fn new(lock: &File, snapshot_dir: &Path) -> Result<Self> {
        let config_path = snapshot_dir.join("config.json");
        Ok(Self {
            lock: Mutex::new(Some(
                lock.try_clone()
                    .context("duplicating the snapshot's lock")?,
            )),
            config: std::fs::read(&config_path)
                .with_context(|| format!("reading {}", config_path.display()))?,
            config_path,
        })
    }

    /// Trade `base`, the snapshot's disk, for `disk`, the copy of it that a VM which has not
    /// started is to run on. When the trade is refused, the VM keeps its copy and a warning
    /// says why. An error means the snapshot was replaced meanwhile. Works once, and can wait
    /// for a command that is replacing the snapshot, so not on a thread that runs tasks.
    pub fn take(&self, base: &Path, disk: &Path) -> Result<bool> {
        let lock = self
            .lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .context("the snapshot's disk was asked for twice")?;
        let refused = match self.refusal(&lock, base, disk) {
            Ok(refused) => refused,
            Err(error) => Some(format!("{error:#}")),
        };
        // Changing the kind of an flock lets it go for a moment, so another command can
        // have had the snapshot since.
        flock(&lock, libc::LOCK_SH).context("locking the snapshot again")?;
        self.ensure_unchanged()?;
        match refused {
            None => {
                info!(disk = %disk.display(), "the VM runs on the snapshot's own disk file");
                Ok(true)
            }
            Some(why) => {
                warn!(
                    disk = %disk.display(),
                    why,
                    "the VM runs on a copy of the snapshot's disk, with nothing of it in memory"
                );
                Ok(false)
            }
        }
    }

    /// Trades the two files, or says why not.
    fn refusal(&self, lock: &File, base: &Path, disk: &Path) -> Result<Option<String>> {
        let (ours, theirs) = (std::fs::metadata(disk)?, std::fs::metadata(base)?);
        if (ours.uid(), ours.gid()) != (theirs.uid(), theirs.gid()) {
            return Ok(Some("another user owns the snapshot's disk".to_string()));
        }
        std::fs::set_permissions(disk, theirs.permissions())?;
        if let Err(error) = flock(lock, libc::LOCK_EX | libc::LOCK_NB) {
            if error.kind() == std::io::ErrorKind::WouldBlock {
                return Ok(Some("another command is using the snapshot".to_string()));
            }
            return Err(error).context("locking the snapshot");
        }
        self.ensure_unchanged()?;
        exchange(base, disk)?;
        Ok(None)
    }

    fn ensure_unchanged(&self) -> Result<()> {
        ensure!(
            std::fs::read(&self.config_path).is_ok_and(|now| now == self.config),
            "the snapshot was replaced or deleted while this restore started ({})",
            self.config_path.display()
        );
        Ok(())
    }
}

fn flock(file: &File, how: libc::c_int) -> std::io::Result<()> {
    loop {
        // SAFETY: a call on an open descriptor, with no memory passed.
        if unsafe { libc::flock(file.as_raw_fd(), how) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Swap what two paths name, in one step.
fn exchange(one: &Path, other: &Path) -> Result<()> {
    let c = |path: &Path| std::ffi::CString::new(path.as_os_str().as_bytes());
    let (a, b) = (c(one)?, c(other)?);
    // SAFETY: two NUL-terminated paths that outlive the call.
    let done = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if done == 0 {
        return Ok(());
    }
    // EXDEV: btrfs renames no file from one subvolume to another.
    Err(std::io::Error::last_os_error())
        .with_context(|| format!("exchanging {} and {}", one.display(), other.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A snapshot `s` with a disk, and a VM's copy of that disk.
    struct Fixture {
        dir: tempfile::TempDir,
        base: PathBuf,
        disk: PathBuf,
        lock: File,
    }

    const BYTES: &[u8] = b"the snapshot's disk";

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        crate::paths::ensure_dir(dir.path().join("s/disk")).unwrap();
        crate::paths::ensure_dir(dir.path().join("vm")).unwrap();
        let base = dir.path().join("s/disk/disk.raw");
        let disk = dir.path().join("vm/rootfs.raw");
        std::fs::write(dir.path().join("s/config.json"), "{\"name\":\"s\"}").unwrap();
        std::fs::write(&base, BYTES).unwrap();
        std::fs::write(&disk, BYTES).unwrap();
        let lock = reader(dir.path());
        Fixture {
            dir,
            base,
            disk,
            lock,
        }
    }

    /// The lock on `s` in `dir`, held shared, as every reader of its disk holds it.
    fn reader(dir: &Path) -> File {
        let lock = crate::utils::open_shared_lock_file(&dir.join("s.lock")).unwrap();
        lock.try_lock_shared().unwrap();
        lock
    }

    fn inode(path: &Path) -> u64 {
        std::fs::metadata(path).unwrap().ino()
    }

    #[test]
    fn the_vm_gets_the_snapshots_file_and_the_snapshot_a_file_the_vm_never_writes() {
        use std::os::unix::fs::PermissionsExt;
        let f = fixture();
        std::fs::set_permissions(&f.base, std::fs::Permissions::from_mode(0o640)).unwrap();
        let (cached, copy) = (inode(&f.base), inode(&f.disk));
        let cached_disk = CachedDisk::new(&f.lock, &f.dir.path().join("s")).unwrap();
        assert!(cached_disk.take(&f.base, &f.disk).unwrap());
        assert_eq!((inode(&f.disk), inode(&f.base)), (cached, copy));
        std::fs::write(&f.disk, b"written by the VM").unwrap();
        assert_eq!(std::fs::read(&f.base).unwrap(), BYTES);
        assert_eq!(
            std::fs::metadata(&f.base).unwrap().mode() & 0o777,
            0o640,
            "the snapshot's disk has another mode than before"
        );
        // The restore still has the snapshot shared: others may read it, none may replace it.
        reader(f.dir.path());
        let creator = crate::utils::open_shared_lock_file(&f.dir.path().join("s.lock")).unwrap();
        assert!(creator.try_lock().is_err(), "the restore lost its lock");
    }

    /// A second restore of the snapshot, or an export, that has its disk open would read
    /// what the VM writes.
    #[test]
    fn a_disk_that_another_command_may_be_reading_is_not_taken() {
        let f = fixture();
        let other = reader(f.dir.path());
        let cached = inode(&f.base);
        let cached_disk = CachedDisk::new(&f.lock, &f.dir.path().join("s")).unwrap();
        assert!(!cached_disk.take(&f.base, &f.disk).unwrap());
        assert_eq!(
            inode(&f.base),
            cached,
            "the VM took a file that is being read"
        );
        drop(other);
        let creator = crate::utils::open_shared_lock_file(&f.dir.path().join("s.lock")).unwrap();
        assert!(creator.try_lock().is_err(), "the restore lost its lock");
        let cached_disk = CachedDisk::new(&f.lock, &f.dir.path().join("s")).unwrap();
        assert!(cached_disk.take(&f.base, &f.disk).unwrap());
    }

    /// The restore keeps its `CachedDisk` as long as the VM runs, and gives the snapshot's
    /// lock back much earlier. A create or a delete of the snapshot can then have it.
    #[test]
    fn a_restore_that_gave_the_lock_back_does_not_hold_it_for_as_long_as_its_vm_runs() {
        let f = fixture();
        let cached_disk = CachedDisk::new(&f.lock, &f.dir.path().join("s")).unwrap();
        assert!(cached_disk.take(&f.base, &f.disk).unwrap());
        drop(f.lock);
        let creator = crate::utils::open_shared_lock_file(&f.dir.path().join("s.lock")).unwrap();
        assert!(
            creator.try_lock().is_ok(),
            "the snapshot stays locked while the VM runs"
        );
        drop(cached_disk);
    }

    /// A create that gets the lock while its kind changes replaces the directory. The
    /// restore has read the old one's config.
    #[test]
    fn a_snapshot_that_was_replaced_meanwhile_fails_the_restore() {
        let f = fixture();
        let cached = inode(&f.base);
        let cached_disk = CachedDisk::new(&f.lock, &f.dir.path().join("s")).unwrap();
        std::fs::write(f.dir.path().join("s/config.json"), "{\"name\":\"s2\"}").unwrap();
        let error = cached_disk.take(&f.base, &f.disk).unwrap_err();
        assert!(format!("{error:#}").contains("replaced"), "{error:#}");
        assert_eq!(inode(&f.base), cached, "took the new snapshot's disk");
    }

    /// A store that cannot trade the files, such as btrfs with the two in different
    /// subvolumes, leaves the VM its copy.
    #[test]
    fn a_refused_exchange_leaves_both_files_as_they_were() {
        let f = fixture();
        let Ok(elsewhere) = tempfile::tempdir_in("/dev/shm") else {
            panic!("no /dev/shm to hold a file on another filesystem");
        };
        let disk = elsewhere.path().join("rootfs.raw");
        std::fs::write(&disk, BYTES).unwrap();
        let before = (inode(&f.base), inode(&disk));
        let cached_disk = CachedDisk::new(&f.lock, &f.dir.path().join("s")).unwrap();
        assert!(!cached_disk.take(&f.base, &disk).unwrap());
        assert_eq!((inode(&f.base), inode(&disk)), before);
    }
}
