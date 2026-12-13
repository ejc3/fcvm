//! The trash: retired disk directories, and the drain that deletes them.
//!
//! Teardown renames `vm-disks/<b>/<vm_id>` to `.trash-<vm_id>` in the same bucket, sets byte
//! `<b>` of `vm-disks/.pool/pending-<uid>`, and drains if no drain runs on the store. A drain
//! deletes this user's entries in the marked buckets: each entry's `disks/` with one
//! subvolume delete where the kernel allows it, then the rest of the entry, then one wake of
//! the btrfs cleaner.
//!
//! One drain runs at a time on a store, because the subvolume lock (`subvol_sem`) is one per
//! filesystem: a drainer holds `vm-disks/.pool/phase.lock` exclusively, taken without waiting,
//! and a teardown that finds it held returns with its entry left to the holder.
//!
//! Teardown reads the 256-byte mark file and the marked buckets, never every bucket: a listing
//! of every bucket on every stop would read an entry per VM alive, under the bucket locks
//! every start's `mkdir` needs. Setting a byte is a write to a file that exists.
//!
//! No entry is stranded by a busy lock: a drainer clears a bucket's byte before it lists that
//! bucket, and after it lets the lock go it reads the bytes again and takes the lock again if
//! any is set. A teardown whose try failed set its byte after its rename and before its try,
//! and its try failed while the lock was held. If the holder cleared that byte afterwards, its
//! listing of the bucket came later still and found the entry; if not, the byte is still set
//! when the holder reads them after its release. A holder stops after [`MAX_ENTRIES`] entries
//! and leaves the byte of every bucket it did not finish set.
//!
//! A mark is cleared only on proof that its bucket holds none of this user's trash: a listing
//! taken after the deletes, that succeeded and shows no entry (a bucket that is not there
//! holds none). The holder sets the bucket's byte of `.pool/inflight-<uid>` before it clears
//! the pending byte, and clears it only on that proof, so every other outcome keeps the mark:
//! a kill, an entry it could not delete, a listing that failed before or after the deletes,
//! a drain stopped at [`MAX_ENTRIES`]. Every drain reads an in-flight byte as a mark. Only the
//! lock holder writes in-flight bytes.
//!
//! A process killed between its rename and its mark leaves an entry no byte names. The first
//! reclaim of a boot drains every bucket and records the boot id in `.pool/scanned-<uid>` only
//! on the same proof for every bucket, so a holder killed during that drain, or a bucket it
//! could not read, leaves the next reclaim to scan again.

use super::ops::{Destroyed, SubvolumeOps};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use tracing::debug;

/// The name prefix of a retired disk directory, `.trash-<vm_id>`.
pub(super) const PREFIX: &str = ".trash-";

/// The directory in `vm-disks` that holds the store-wide lock and each user's marks.
pub(super) const POOL_DIR: &str = ".pool";

/// The most entries one drain deletes, so a teardown under a steady stream of others does not
/// spend its life deleting theirs.
pub(super) const MAX_ENTRIES: usize = 1024;

/// The number of buckets (`crate::store_buckets`), one pending byte each.
const BUCKETS: usize = 256;

/// Whether `name` is a retired disk directory's name.
fn is_trash_name(name: &OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_prefix(PREFIX))
        .is_some_and(|rest| !rest.is_empty())
}

/// What one drain did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Drained {
    pub subvolumes: usize,
    pub files: usize,
    /// Entries that could not be deleted; they stay for the next drain.
    pub kept: usize,
    /// Another drain held the store's lock, so this one deleted nothing.
    pub busy: bool,
    /// The drain stopped at [`MAX_ENTRIES`], or could not clear a mark: entries may be left.
    pub full: bool,
}

impl Drained {
    fn deleted(&self) -> usize {
        self.subvolumes + self.files
    }

    fn add(&mut self, other: Drained) {
        self.subvolumes += other.subvolumes;
        self.files += other.files;
        self.kept += other.kept;
        self.busy |= other.busy;
        self.full |= other.full;
    }
}

/// How [`Trash::delete_in`] left a bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Deleted {
    /// It tried every entry it listed.
    All,
    /// [`MAX_ENTRIES`] stopped it.
    Full,
    /// The bucket could not be listed.
    Unread,
}

/// What a listing taken after the deletes shows of a bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Proof {
    /// None of this user's trash: the only outcome that clears a mark.
    Empty,
    /// An entry this drain could not delete.
    Kept,
    /// Only entries renamed in after the deletes listed the bucket.
    New,
    /// The listing failed.
    Unread,
}

/// The store-wide lock and one user's marks, opened.
pub(super) struct Trash<'a> {
    ops: &'a dyn SubvolumeOps,
    vm_disks: PathBuf,
    uid: u32,
    lock: std::fs::File,
    pending: std::fs::File,
    inflight: std::fs::File,
}

impl<'a> Trash<'a> {
    /// Open (making them when missing) `vm-disks/.pool` (mode 1777, like `/tmp`: every user
    /// of the store keeps a file there), its `phase.lock`, and `pending-<uid>`. Fails when
    /// this process is not `uid`, which leaves the caller to remove in place.
    pub fn open(ops: &'a dyn SubvolumeOps, vm_disks: &Path, uid: u32) -> std::io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        if crate::utils::effective_uid() != uid {
            return Err(std::io::Error::other(
                "the trash of another user is that user's to drain",
            ));
        }
        let pool = vm_disks.join(POOL_DIR);
        // A mkdir locks `vm-disks` for writing even when `.pool` exists, so look first.
        if std::fs::symlink_metadata(&pool).is_err() {
            match std::fs::DirBuilder::new().create(&pool) {
                Ok(()) => std::fs::set_permissions(&pool, std::fs::Permissions::from_mode(0o1777))?,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        // The lock is opened for writing only to make it; a read descriptor takes a flock.
        let lock = open_in(&pool, "phase.lock", false, 0o644)
            .or_else(|_| open_in(&pool, "phase.lock", true, 0o644))?;
        let pending = open_in(&pool, &format!("pending-{uid}"), true, 0o600)?;
        let inflight = open_in(&pool, &format!("inflight-{uid}"), true, 0o600)?;
        if pending.metadata()?.uid() != uid || inflight.metadata()?.uid() != uid {
            return Err(std::io::Error::other(
                "the pending marks belong to another user",
            ));
        }
        Ok(Self {
            ops,
            vm_disks: vm_disks.to_path_buf(),
            uid,
            lock,
            pending,
            inflight,
        })
    }

    /// Mark bucket `index` pending.
    pub fn mark(&self, index: usize) -> std::io::Result<()> {
        self.ops.write_mark(&self.pending, index)
    }

    /// Forget that this boot's full scan ran, so the next reclaim scans every bucket again:
    /// what a mark that failed leaves unnamed. An unlink needs no free space.
    fn forget_scan(&self) {
        match std::fs::remove_file(self.scanned_path()) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                debug!(vm_disks = %self.vm_disks.display(), %error,
                    "cannot forget the trash scan of this boot");
            }
            _ => {}
        }
    }

    /// The buckets marked pending, or in flight in a drain that did not finish them.
    pub fn marked(&self) -> Vec<usize> {
        let read = |file: &std::fs::File| {
            let mut bytes = [0u8; BUCKETS];
            let read = file.read_at(&mut bytes, 0).unwrap_or(0);
            bytes[read..].fill(0);
            bytes
        };
        let (pending, inflight) = (read(&self.pending), read(&self.inflight));
        (0..BUCKETS)
            .filter(|&index| pending[index] != 0 || inflight[index] != 0)
            .collect()
    }

    /// Take the store's drain lock without waiting. False when another drain holds it.
    fn try_lock(&self) -> std::io::Result<bool> {
        // SAFETY: flock on a descriptor `self` owns.
        if unsafe { libc::flock(self.lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(true);
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
            Ok(false)
        } else {
            Err(error)
        }
    }

    fn unlock(&self) {
        // SAFETY: flock on a descriptor `self` owns.
        unsafe { libc::flock(self.lock.as_raw_fd(), libc::LOCK_UN) };
    }

    /// Drain the marked buckets (see the module documentation), calling `before_release`
    /// each time just before the lock is let go (a test's hook).
    pub fn drain(&self, before_release: &dyn Fn()) -> Drained {
        let mut done = Drained::default();
        let mut kept = HashSet::new();
        // Buckets marked again for an entry this drain could not delete: this drain does not
        // read them again, the next one does.
        let mut kept_in = HashSet::new();
        let mut first = true;
        loop {
            match self.try_lock() {
                Ok(true) => {}
                Ok(false) => {
                    done.busy = first;
                    break;
                }
                Err(error) => {
                    debug!(vm_disks = %self.vm_disks.display(), %error,
                        "cannot take the trash drain lock; leaving the trash for the next drain");
                    break;
                }
            }
            first = false;
            self.drain_marked(&mut done, &mut kept, &mut kept_in);
            before_release();
            self.unlock();
            // A bucket marked while the lock was held is read here, after the release.
            if done.full || self.marked().iter().all(|index| kept_in.contains(index)) {
                break;
            }
        }
        self.finish(&done);
        done
    }

    /// Under the lock: for each marked bucket, set its in-flight byte, clear its pending
    /// byte, delete its entries, and clear the in-flight byte only when a listing taken after
    /// the deletes shows the bucket holds none of this user's trash. A bucket whose entries
    /// this drain could not delete or list stays marked and is not read again by this drain.
    fn drain_marked(
        &self,
        done: &mut Drained,
        kept: &mut HashSet<PathBuf>,
        kept_in: &mut HashSet<usize>,
    ) {
        loop {
            let marked: Vec<usize> = self
                .marked()
                .into_iter()
                .filter(|index| !kept_in.contains(index))
                .collect();
            if marked.is_empty() {
                return;
            }
            for &index in &marked {
                // A mark that cannot be cleared would be read again for ever; leave the rest
                // to the next drain.
                if self.inflight.write_all_at(&[1], index as u64).is_err()
                    || self.pending.write_all_at(&[0], index as u64).is_err()
                {
                    done.full = true;
                    return;
                }
                // The in-flight byte goes only on proof that the bucket holds no trash.
                match self.delete_in(index, done, kept) {
                    Deleted::Full => return,
                    Deleted::Unread => {
                        kept_in.insert(index);
                        continue;
                    }
                    Deleted::All => {}
                }
                match self.proof(index, kept) {
                    Proof::Empty => {
                        let _ = self.inflight.write_all_at(&[0], index as u64);
                    }
                    Proof::Kept | Proof::Unread => {
                        kept_in.insert(index);
                    }
                    // Renamed in while this drain held the lock: still marked, so the next
                    // pass deletes it.
                    Proof::New => {}
                }
            }
        }
    }

    /// Delete this user's entries in bucket `index`, but those in `kept`.
    fn delete_in(&self, index: usize, done: &mut Drained, kept: &mut HashSet<PathBuf>) -> Deleted {
        let bucket = self.vm_disks.join(format!("{index:02x}"));
        let Some(entries) = self.list(&bucket) else {
            return Deleted::Unread;
        };
        let entries: Vec<PathBuf> = entries
            .into_iter()
            .filter(|entry| !kept.contains(entry))
            .collect();
        for entry in entries {
            if done.deleted() + done.kept >= MAX_ENTRIES {
                done.full = true;
                return Deleted::Full;
            }
            match self.ops.destroy(&entry) {
                Ok(Destroyed::Subvolume) => done.subvolumes += 1,
                Ok(Destroyed::Files) => done.files += 1,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    debug!(dir = %entry.display(), %error, "cannot delete a disk directory in the trash yet");
                    done.kept += 1;
                    kept.insert(entry);
                }
            }
        }
        Deleted::All
    }

    /// What a fresh listing of bucket `index` shows of this user's trash. A bucket that is
    /// not there holds none.
    fn proof(&self, index: usize, kept: &HashSet<PathBuf>) -> Proof {
        let bucket = self.vm_disks.join(format!("{index:02x}"));
        match self.list(&bucket) {
            None => Proof::Unread,
            Some(entries) if entries.is_empty() => Proof::Empty,
            Some(entries) if entries.iter().any(|entry| kept.contains(entry)) => Proof::Kept,
            Some(_) => Proof::New,
        }
    }

    /// Under the lock, every bucket, then the marked ones. Clears no mark it did not drain,
    /// and marks every bucket it did not prove empty. Records `boot_id` as scanned only when
    /// a listing after the deletes proved every bucket holds none of this user's trash.
    pub fn drain_every_bucket(&self, boot_id: &str) -> Drained {
        let mut done = Drained::default();
        match self.try_lock() {
            Ok(true) => {}
            Ok(false) => {
                done.busy = true;
                return done;
            }
            Err(_) => return done,
        }
        let mut kept = HashSet::new();
        let mut proven = true;
        for index in 0..BUCKETS {
            let deleted = self.delete_in(index, &mut done, &mut kept);
            let empty = deleted == Deleted::All && self.proof(index, &kept) == Proof::Empty;
            if !empty {
                let _ = self.mark(index);
                proven = false;
            }
            if deleted == Deleted::Full {
                break;
            }
        }
        if proven {
            if let Err(error) = self.record_scanned(boot_id) {
                debug!(vm_disks = %self.vm_disks.display(), %error,
                    "cannot record the trash scan of this boot; the next reclaim scans again");
            }
        }
        self.unlock();
        self.finish(&done);
        if !done.full {
            done.add(self.drain(&|| ()));
        }
        done
    }

    /// Whether this user's trash on this store was scanned in boot `boot_id`.
    pub fn scanned_in(&self, boot_id: &str) -> bool {
        std::fs::read_to_string(self.scanned_path()).is_ok_and(|seen| seen.trim() == boot_id)
    }

    fn scanned_path(&self) -> PathBuf {
        self.vm_disks
            .join(POOL_DIR)
            .join(format!("scanned-{}", self.uid))
    }

    fn record_scanned(&self, boot_id: &str) -> std::io::Result<()> {
        let pool = self.vm_disks.join(POOL_DIR);
        let file = open_in(&pool, &format!("scanned-{}", self.uid), true, 0o600)?;
        file.set_len(0)?;
        file.write_all_at(boot_id.as_bytes(), 0)
    }

    fn finish(&self, done: &Drained) {
        if done.subvolumes > 0 {
            self.ops.wake_cleaner(&self.vm_disks);
        }
        if done.deleted() > 0 {
            debug!(vm_disks = %self.vm_disks.display(), subvolumes = done.subvolumes,
                files = done.files, kept = done.kept, "drained the trash");
        }
    }

    /// This user's trash entries in `bucket`; None when it cannot be read. A bucket that is
    /// not there holds none.
    fn list(&self, bucket: &Path) -> Option<Vec<PathBuf>> {
        let entries = match self.ops.list(bucket) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
            Err(error) => {
                debug!(bucket = %bucket.display(), %error, "cannot list a bucket of the trash");
                return None;
            }
        };
        Some(
            entries
                .into_iter()
                .filter(|entry| entry.is_dir && entry.uid == self.uid && is_trash_name(&entry.name))
                .map(|entry| bucket.join(entry.name))
                .collect(),
        )
    }
}

/// Open `pool/name` without following a link, without O_CREAT first (an open that may create
/// locks `pool` for writing, and the file exists after the first use), and only as a regular
/// file of one link: a FIFO or device planted there, or a second link to someone else's file,
/// is not ours.
fn open_in(pool: &Path, name: &str, write: bool, mode: u32) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = pool.join(name);
    let with = |create: bool| {
        std::fs::OpenOptions::new()
            .read(true)
            .write(write)
            .create(create)
            .truncate(false)
            .mode(mode)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(&path)
    };
    let file = with(false).or_else(|error| match error.kind() {
        std::io::ErrorKind::NotFound if write => with(true),
        _ => Err(error),
    })?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() || meta.nlink() != 1 {
        return Err(std::io::Error::other(format!(
            "{} is not a file of one link",
            path.display()
        )));
    }
    Ok(file)
}

/// Retire `disk_dir`, the disk directory in bucket `bucket` of `vm_disks`: rename it into the
/// bucket's trash, mark the bucket, and drain if no drain runs on the store. Removed in place
/// when the trash cannot be used (another user's directory, a `.pool` that cannot be opened)
/// or the rename fails. A missing directory is not an error.
pub(super) fn retire(
    ops: &dyn SubvolumeOps,
    vm_disks: &Path,
    uid: u32,
    bucket: usize,
    disk_dir: &Path,
    before_release: &dyn Fn(),
) -> std::io::Result<()> {
    // A VM that never had a disk directory leaves nothing to retire, and its teardown writes
    // nothing on the store (`a_vm_owner_writes_nothing_on_the_store`): opening the trash
    // would make `.pool/`. A directory that goes between this check and the rename is
    // handled there.
    match std::fs::symlink_metadata(disk_dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        _ => {}
    }
    let trash = match Trash::open(ops, vm_disks, uid) {
        Ok(trash) => trash,
        Err(error) => {
            debug!(vm_disks = %vm_disks.display(), %error,
                "cannot use the store's trash; removing the disk directory in place");
            return remove_in_place(disk_dir);
        }
    };
    let Some(name) = disk_dir.file_name() else {
        return remove_in_place(disk_dir);
    };
    let mut trash_name = std::ffi::OsString::from(PREFIX);
    trash_name.push(name);
    match ops.rename_noreplace(disk_dir, &disk_dir.with_file_name(trash_name)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            debug!(dir = %disk_dir.display(), %error,
                "cannot move a disk directory to the trash; removing it in place");
            return remove_in_place(disk_dir);
        }
    }
    if let Err(error) = trash.mark(bucket) {
        debug!(vm_disks = %vm_disks.display(), %error,
            "cannot mark the bucket's trash; the next reclaim scans every bucket");
        trash.forget_scan();
    }
    let drained = trash.drain(before_release);
    if drained.kept > 0 {
        debug!(vm_disks = %vm_disks.display(), kept = drained.kept,
            "disk directories left in the trash for the next drain");
    }
    Ok(())
}

fn remove_in_place(dir: &Path) -> std::io::Result<()> {
    crate::storage::disk_dir::make_removable(dir);
    match std::fs::remove_dir_all(dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Drain `uid`'s trash in `vm_disks`: every bucket on the first call of boot `boot_id`, the
/// marked buckets after that. Does nothing when the trash cannot be opened.
pub(super) fn reclaim(
    ops: &dyn SubvolumeOps,
    vm_disks: &Path,
    uid: u32,
    boot_id: Option<&str>,
) -> Drained {
    if !vm_disks.is_dir() {
        return Drained::default();
    }
    let trash = match Trash::open(ops, vm_disks, uid) {
        Ok(trash) => trash,
        Err(error) => {
            debug!(vm_disks = %vm_disks.display(), %error, "cannot use the store's trash");
            return Drained::default();
        }
    };
    match boot_id {
        Some(boot_id) if !trash.scanned_in(boot_id) => trash.drain_every_bucket(boot_id),
        _ => trash.drain(&|| ()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::ops::fake::FakeOps;
    use super::*;
    use std::sync::mpsc;

    fn euid() -> u32 {
        nix::unistd::geteuid().as_raw()
    }

    fn entry(vm_disks: &Path, bucket: usize, name: &str) -> PathBuf {
        let path = vm_disks.join(format!("{bucket:02x}")).join(name);
        std::fs::create_dir_all(path.join("disks")).unwrap();
        path
    }

    /// The holder of the lock reads the marks again after it lets the lock go: a teardown
    /// that renamed and marked after the holder's last read under the lock, and found the
    /// lock held, has its entry deleted by the holder, in the same bucket or another.
    fn an_entry_marked_while_the_lock_is_held_is_drained_after_the_release(same: bool) {
        let root = tempfile::tempdir().unwrap();
        let vm_disks = root.path().join("vm-disks");
        let ops = FakeOps::default();
        let first = entry(&vm_disks, 0x3c, "vm-first");
        let second_bucket = if same { 0x3c } else { 0xa0 };
        let second = entry(&vm_disks, second_bucket, "vm-second");
        let (began, holding) = mpsc::channel::<()>();
        let (release, wait) = mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let ops = &ops;
            let vm_disks = &vm_disks;
            let first = &first;
            let holder = scope.spawn(move || {
                let once = std::sync::atomic::AtomicBool::new(true);
                let hold = || {
                    if once.swap(false, std::sync::atomic::Ordering::SeqCst) {
                        began.send(()).unwrap();
                        wait.recv().unwrap();
                    }
                };
                retire(ops, vm_disks, euid(), 0x3c, first, &hold).unwrap();
            });
            holding.recv().unwrap();
            let before = ops.events().len();
            retire(ops, vm_disks, euid(), second_bucket, &second, &|| ()).unwrap();
            let ran_beside = ops.events().len() - before;
            // Let the holder go before asserting, so a failure ends the test rather than
            // leaving the scope waiting on a holder that waits on us.
            release.send(()).unwrap();
            holder.join().unwrap();
            assert_eq!(
                ran_beside, 0,
                "a second destroyer ran while the first held the lock"
            );
        });
        let left = vm_disks
            .join(format!("{second_bucket:02x}"))
            .join(".trash-vm-second");
        assert!(
            !left.exists(),
            "an entry marked while the drain held the lock was left in the trash"
        );
        ops.assert_one_destroy_at_a_time();
    }

    #[test]
    fn an_entry_marked_in_the_same_bucket_while_the_lock_is_held_is_drained() {
        an_entry_marked_while_the_lock_is_held_is_drained_after_the_release(true);
    }

    #[test]
    fn an_entry_marked_in_another_bucket_while_the_lock_is_held_is_drained() {
        an_entry_marked_while_the_lock_is_held_is_drained_after_the_release(false);
    }

    #[test]
    fn a_drain_stops_after_its_entries_and_leaves_the_bucket_marked() {
        let root = tempfile::tempdir().unwrap();
        let vm_disks = root.path().join("vm-disks");
        let ops = FakeOps::default();
        for i in 0..MAX_ENTRIES + 3 {
            entry(&vm_disks, 0, &format!("{PREFIX}{i}"));
        }
        let trash = Trash::open(&ops, &vm_disks, euid()).unwrap();
        trash.mark(0).unwrap();
        let drained = trash.drain(&|| ());
        assert_eq!(drained.files, MAX_ENTRIES);
        assert!(drained.full);
        assert_eq!(
            trash.marked(),
            vec![0],
            "a bucket left unfinished was not marked again"
        );
        assert_eq!(trash.drain(&|| ()).files, 3);
        assert!(trash.marked().is_empty());
    }

    /// The first reclaim of a boot drains every bucket and records the boot; a later one
    /// reads only the marks. A scan stopped at the cap records nothing, so the next reclaim
    /// scans again.
    #[test]
    fn the_first_reclaim_of_a_boot_scans_every_bucket_once() {
        let root = tempfile::tempdir().unwrap();
        let vm_disks = root.path().join("vm-disks");
        let ops = FakeOps::default();
        std::fs::create_dir_all(&vm_disks).unwrap();
        let unmarked = entry(&vm_disks, 0x77, ".trash-vm-killed");
        assert_eq!(reclaim(&ops, &vm_disks, euid(), Some("boot-a")).files, 1);
        assert!(!unmarked.exists());
        let later = entry(&vm_disks, 0x77, ".trash-vm-killed-later");
        assert_eq!(
            reclaim(&ops, &vm_disks, euid(), Some("boot-a")),
            Drained::default(),
            "a later reclaim of the same boot read a bucket no teardown marked"
        );
        assert!(later.exists());
        assert_eq!(reclaim(&ops, &vm_disks, euid(), Some("boot-b")).files, 1);

        for i in 0..MAX_ENTRIES + 1 {
            entry(&vm_disks, 0x10, &format!("{PREFIX}{i}"));
        }
        let capped = reclaim(&ops, &vm_disks, euid(), Some("boot-c"));
        assert!(capped.full);
        let trash = Trash::open(&ops, &vm_disks, euid()).unwrap();
        assert!(
            !trash.scanned_in("boot-c"),
            "a scan stopped at the cap was recorded as done"
        );
        reclaim(&ops, &vm_disks, euid(), Some("boot-c"));
        assert!(trash.scanned_in("boot-c"));
        ops.assert_one_destroy_at_a_time();
    }

    /// A retire whose mark failed leaves its entry named by no byte. The next reclaim of the
    /// same boot scans every bucket again and deletes it.
    ///
    /// RED BEFORE THE FIX: the scan of the boot stood, so the entry stayed until the next boot.
    #[test]
    fn a_retire_whose_mark_failed_is_drained_by_the_next_reclaim() {
        let root = tempfile::tempdir().unwrap();
        let vm_disks = root.path().join("vm-disks");
        let ops = FakeOps::default();
        std::fs::create_dir_all(&vm_disks).unwrap();
        reclaim(&ops, &vm_disks, euid(), Some("boot-a"));
        let disk_dir = vm_disks.join("3c").join("vm-x");
        std::fs::create_dir_all(disk_dir.join("disks")).unwrap();
        ops.fail_mark
            .store(true, std::sync::atomic::Ordering::SeqCst);
        retire(&ops, &vm_disks, euid(), 0x3c, &disk_dir, &|| ()).unwrap();
        ops.fail_mark
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let trashed = vm_disks.join("3c").join(".trash-vm-x");
        assert!(trashed.exists(), "the retire did not reach the trash");
        reclaim(&ops, &vm_disks, euid(), Some("boot-a"));
        assert!(
            !trashed.exists(),
            "a retire whose mark failed stayed in the trash after a reclaim"
        );
    }

    #[test]
    fn an_entry_that_cannot_be_deleted_stays_and_ends_the_drain() {
        let root = tempfile::tempdir().unwrap();
        let vm_disks = root.path().join("vm-disks");
        let ops = FakeOps::default();
        let stuck = entry(&vm_disks, 0x3c, ".trash-vm-stuck");
        ops.refuse.lock().unwrap().push(stuck.clone());
        let trash = Trash::open(&ops, &vm_disks, euid()).unwrap();
        trash.mark(0x3c).unwrap();
        let drained = trash.drain(&|| ());
        assert_eq!(drained.kept, 1);
        assert_eq!(
            ops.events().len(),
            2,
            "the drain retried an entry it could not delete"
        );
        assert!(stuck.exists());
    }

    /// Where a drain of a bucket can fail or stop.
    #[derive(Debug, Clone, Copy)]
    enum Fault {
        /// The listing before the deletes fails.
        FirstList,
        /// The destroy of the entry fails.
        Destroy,
        /// The listing after the deletes, the proof, fails.
        FinalList,
        /// The drainer is killed while it destroys the entry.
        KillIn,
        /// The drainer is killed after the entry is gone, before it clears the mark.
        KillAfter,
    }

    /// The model invariant over every place a drain can fail or stop: one drain of a bucket
    /// holding one trash entry hits `fault`, and then a reclaim in which nothing fails leaves
    /// no trash. With `scan` the faulted drain is a boot's first scan, otherwise a drain of
    /// the marked buckets after this boot's scan.
    fn no_trash_outlives_a_clean_reclaim_after(fault: Fault, scan: bool) {
        let root = tempfile::tempdir().unwrap();
        let vm_disks = root.path().join("vm-disks");
        let ops = FakeOps::default();
        std::fs::create_dir_all(&vm_disks).unwrap();
        reclaim(&ops, &vm_disks, euid(), Some("boot-1"));
        assert!(Trash::open(&ops, &vm_disks, euid())
            .unwrap()
            .scanned_in("boot-1"));
        let stuck = entry(&vm_disks, 0x3c, ".trash-vm-x");
        let bucket = vm_disks.join("3c");
        match fault {
            Fault::FirstList => *ops.fail_list.lock().unwrap() = Some((bucket, 0)),
            Fault::FinalList => *ops.fail_list.lock().unwrap() = Some((bucket, 1)),
            Fault::Destroy => ops.refuse.lock().unwrap().push(stuck.clone()),
            Fault::KillIn => *ops.kill.lock().unwrap() = Some(stuck.clone()),
            Fault::KillAfter => *ops.kill_after.lock().unwrap() = Some(stuck.clone()),
        }
        let boot = if scan { "boot-2" } else { "boot-1" };
        let killed = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    if !scan {
                        Trash::open(&ops, &vm_disks, euid())
                            .unwrap()
                            .mark(0x3c)
                            .unwrap();
                    }
                    reclaim(&ops, &vm_disks, euid(), Some(boot));
                })
                .join()
                .is_err()
        });
        let fired = match fault {
            Fault::FirstList | Fault::FinalList => ops.fail_list.lock().unwrap().is_none(),
            Fault::Destroy => ops.failures.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            Fault::KillIn | Fault::KillAfter => killed,
        };
        assert!(fired, "{fault:?} did not happen in the drain");
        *ops.fail_list.lock().unwrap() = None;
        ops.refuse.lock().unwrap().clear();
        *ops.kill.lock().unwrap() = None;
        *ops.kill_after.lock().unwrap() = None;
        let failures = ops.failures.load(std::sync::atomic::Ordering::SeqCst);
        reclaim(&ops, &vm_disks, euid(), Some(boot));
        ops.assert_no_trash_outlives_a_clean_reclaim(&vm_disks, failures);
    }

    #[test]
    fn a_drain_whose_listing_fails_keeps_its_bucket_marked() {
        no_trash_outlives_a_clean_reclaim_after(Fault::FirstList, false);
    }

    #[test]
    fn a_destroy_that_fails_once_is_retried_by_the_next_reclaim() {
        no_trash_outlives_a_clean_reclaim_after(Fault::Destroy, false);
    }

    #[test]
    fn a_drain_whose_proof_listing_fails_keeps_its_bucket_marked() {
        no_trash_outlives_a_clean_reclaim_after(Fault::FinalList, false);
    }

    #[test]
    fn a_drain_killed_mid_delete_leaves_its_bucket_to_the_next_reclaim() {
        no_trash_outlives_a_clean_reclaim_after(Fault::KillIn, false);
    }

    #[test]
    fn a_drain_killed_after_its_deletes_keeps_its_bucket_marked() {
        no_trash_outlives_a_clean_reclaim_after(Fault::KillAfter, false);
    }

    #[test]
    fn a_scan_whose_listing_fails_is_not_recorded() {
        no_trash_outlives_a_clean_reclaim_after(Fault::FirstList, true);
    }

    #[test]
    fn a_scan_whose_destroy_fails_leaves_its_bucket_marked() {
        no_trash_outlives_a_clean_reclaim_after(Fault::Destroy, true);
    }

    #[test]
    fn a_scan_whose_proof_listing_fails_is_not_recorded() {
        no_trash_outlives_a_clean_reclaim_after(Fault::FinalList, true);
    }

    #[test]
    fn a_scan_killed_mid_delete_is_done_again() {
        no_trash_outlives_a_clean_reclaim_after(Fault::KillIn, true);
    }

    #[test]
    fn a_scan_killed_after_its_deletes_is_done_again() {
        no_trash_outlives_a_clean_reclaim_after(Fault::KillAfter, true);
    }

    #[test]
    fn the_drain_deletes_no_other_name() {
        let root = tempfile::tempdir().unwrap();
        let vm_disks = root.path().join("vm-disks");
        let ops = FakeOps::default();
        let live = entry(&vm_disks, 0x3c, "vm-live");
        let pool = entry(&vm_disks, 0x3c, ".pool-1000-0123456789abcdef-0");
        let trash = Trash::open(&ops, &vm_disks, euid()).unwrap();
        trash.mark(0x3c).unwrap();
        assert_eq!(trash.drain(&|| ()), Drained::default());
        assert!(live.exists() && pool.exists());
        assert!(ops.events().is_empty());
    }
}
