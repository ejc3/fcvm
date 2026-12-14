//! The trash: retired disk directories, and the drain that deletes them.
//!
//! Teardown renames `vm-disks/<b>/<vm_id>` to `.trash-<vm_id>` in the same bucket and drains
//! if no drain runs on the store. A drain deletes this user's entries in the marked buckets:
//! each entry's `disks/` with one subvolume delete where the kernel allows it, then the rest
//! of the entry, then one wake of the btrfs cleaner.
//!
//! The invariant: every trash entry's bucket is marked (byte `<b>` of
//! `vm-disks/.pool/pending-<uid>` set) from before the entry exists until a listing, taken
//! while no retire into that bucket is in flight, shows the bucket holds none of this user's
//! trash. So a drain needs only the marked buckets, and no kill, failure or race leaves an
//! entry nothing will drain:
//!
//! - A retire holds byte `<b>` shared (an OFD read lock), sets it, renames, and lets it go.
//!   It does not rename when the hold or the mark fails, and removes in place instead. A
//!   kill at any point leaves a mark with no entry, which the next drain clears, or an entry
//!   with its mark.
//! - A mark is a write nothing syncs, so a host crash can lose it while keeping the rename
//!   after it. This user's first reclaim of a boot marks every bucket before it drains
//!   (`.pool/boot-<uid>` records the boot it did that on).
//! - A drain deletes a marked bucket's entries holding no byte lock. To clear the mark it
//!   owns the byte (an OFD write lock, taken without waiting), lists the bucket again, and
//!   clears the byte only when that listing succeeded and shows none of this user's trash.
//!   A byte a retire holds, a listing that fails, an entry it could not delete and a clear
//!   that fails all keep the mark for a later drain.
//!
//! One drain runs at a time for each user of a store: a drainer holds
//! `vm-disks/.pool/phase-<uid>.lock` exclusively, taken without waiting, and a teardown that
//! finds it held returns with its entry left to the holder. The lock is the user's own, so
//! the holder is a drain that reads this user's marks, and no file in `.pool` is made or
//! opened by two users. Drains of two users may delete at the same time: each deletes only
//! its own user's entries and clears only its own user's marks, and the kernel serialises
//! their subvolume deletes on the filesystem's `subvol_sem` itself.
//!
//! Teardown reads the 256-byte mark file and the marked buckets, never every bucket: a listing
//! of every bucket on every stop would read an entry per VM alive, under the bucket locks
//! every start's `mkdir` needs. Setting a byte is a write to a file that exists.
//!
//! No entry of a user is stranded by that user's busy lock: after the holder lets the drain
//! lock go it reads the marks again and takes the lock again if a bucket it did not leave on
//! purpose is marked. A teardown whose try failed marked before its try, and its try failed
//! while the lock was held, so its mark is there when the holder reads after its release. A
//! bucket a retire held while the holder drained is taken again only once that retire has let
//! it go, because until then the retire's own try of the drain lock is still to come, so every
//! retire tries the drain after it let the byte go, whether its rename ran, its mark failed or
//! its entry was gone. A holder stops after [`MAX_ENTRIES`] entries and leaves the rest of the
//! marks set.

use super::ops::{Destroyed, SubvolumeOps};
use super::{POOL_DIR, POOL_STAGING_PREFIX, TRASH_PREFIX as PREFIX};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use tracing::debug;

/// The most entries one drain deletes, so a teardown under a steady stream of others does not
/// spend its life deleting theirs.
pub(super) const MAX_ENTRIES: usize = 1024;

/// The most entries one drain fails to delete in one bucket before it leaves the bucket
/// marked for the next drain, so a bucket of entries that keep failing does not use the
/// budget of [`MAX_ENTRIES`] meant for every bucket.
const MAX_FAILURES_PER_BUCKET: usize = 16;

/// The number of buckets (`crate::store_buckets`), one mark byte each.
const BUCKETS: usize = 256;

/// Whether `name`, in bucket `index`, is a name the trash gives: `.trash-<vm id>` for a VM
/// id whose bucket is `index` ([`super::retired_vm_id`]), or `.trash-` and a pool entry's
/// name without its dot ([`super::trashed_pool_entry`]). `VmDiskStore::is_internal` shares
/// the grammar.
fn is_trash_name(index: usize, name: &OsStr) -> bool {
    super::retired_vm_id(name).is_some_and(|id| in_bucket(id, index))
        || super::trashed_pool_entry(name)
}

/// Whether `vm_id` is a VM id whose bucket is `index`.
fn in_bucket(vm_id: &str, index: usize) -> bool {
    crate::reclaim::is_vm_id(vm_id) && crate::paths::vm_bucket(vm_id) == format!("{index:02x}")
}

/// The name of `uid`'s drain lock in `.pool`.
fn lock_name(uid: u32) -> String {
    format!("phase-{uid}.lock")
}

/// What one drain did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Drained {
    pub subvolumes: usize,
    pub files: usize,
    /// Entries that could not be deleted, a destroy that found no entry the listing showed
    /// included; they stay for the next drain.
    pub kept: usize,
    /// Marked buckets that could not be listed: what they hold is not known.
    pub unread: usize,
    /// The drain lock was held by another drain, or could not be taken, on one of this
    /// drain's tries: the buckets it did not finish are left to that drain or the next.
    pub busy: bool,
    /// The drain stopped at [`MAX_ENTRIES`]: entries may be left.
    pub full: bool,
    /// The mark file could not be read: which buckets hold trash is not known.
    pub marks_unread: bool,
}

impl Drained {
    fn deleted(&self) -> usize {
        self.subvolumes + self.files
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

/// What [`Trash::clear_if_empty`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Proof {
    /// None of this user's trash: the mark is cleared.
    Cleared,
    /// An entry this drain could not delete.
    Kept,
    /// Only entries renamed in after the deletes listed the bucket.
    New,
    /// The listing failed.
    Unread,
    /// A retire holds the byte: it marked and has not let go.
    Busy,
    /// The byte could not be owned or cleared.
    Stuck,
}

/// One user's drain lock and marks, opened.
pub(super) struct Trash<'a> {
    ops: &'a dyn SubvolumeOps,
    vm_disks: PathBuf,
    uid: u32,
    lock: std::fs::File,
    pending: std::fs::File,
}

impl<'a> Trash<'a> {
    /// Open (making them when missing) `vm-disks/.pool` (mode 1777, like `/tmp`: every user
    /// of the store keeps a file there), `phase-<uid>.lock`, and `pending-<uid>`. Fails when
    /// this process is not `uid`, which leaves the caller to remove in place.
    pub fn open(ops: &'a dyn SubvolumeOps, vm_disks: &Path, uid: u32) -> std::io::Result<Self> {
        if crate::utils::effective_uid() != uid {
            return Err(std::io::Error::other(
                "the trash of another user is that user's to drain",
            ));
        }
        let pool = pool_dir(ops, vm_disks)?;
        // The lock is opened for writing only to make it; a read descriptor takes a flock.
        let lock = open_in(&pool, &lock_name(uid), false, 0o600)
            .or_else(|_| open_in(&pool, &lock_name(uid), true, 0o600))?;
        let pending = open_in(&pool, &format!("pending-{uid}"), true, 0o600)?;
        // In a directory every user may write, a file named for this user may be another's:
        // their lock held for ever, or their marks.
        if lock.metadata()?.uid() != uid || pending.metadata()?.uid() != uid {
            return Err(std::io::Error::other(
                "the drain lock or the pending marks belong to another user",
            ));
        }
        Ok(Self {
            ops,
            vm_disks: vm_disks.to_path_buf(),
            uid,
            lock,
            pending,
        })
    }

    /// Mark bucket `index` pending.
    pub fn mark(&self, index: usize) -> std::io::Result<()> {
        self.ops.write_mark(&self.pending, index)
    }

    /// Move `entry`, in bucket `bucket`, to `trash_name` beside it, with the bucket marked
    /// from before the entry exists. The byte is held from before the mark until after the
    /// rename, so no drain can prove the bucket empty between the two, and a kill anywhere
    /// leaves an entry with its mark or a mark with no entry. A failed hold or mark returns
    /// before the rename, so on any error but `NotFound` (`entry` was gone) `entry` is where it
    /// was, for the caller to remove in place.
    ///
    /// The caller tries the drain after `put`, whatever it returned: a drain that found the
    /// byte held left the bucket to the holder's own try of the drain lock.
    pub fn put(&self, bucket: usize, entry: &Path, trash_name: &OsStr) -> std::io::Result<()> {
        self.ops.hold_mark(&self.pending, bucket)?;
        let put = self.mark(bucket).and_then(|()| {
            self.ops
                .rename_noreplace(entry, &entry.with_file_name(trash_name))
        });
        self.ops.release_mark(&self.pending, bucket);
        put
    }

    /// The marked buckets; None when the mark file cannot be read.
    pub fn marked(&self) -> Option<Vec<usize>> {
        let mut bytes = [0u8; BUCKETS];
        let read = match self.ops.read_marks(&self.pending, &mut bytes) {
            Ok(read) => read,
            Err(error) => {
                debug!(vm_disks = %self.vm_disks.display(), %error,
                    "cannot read the trash's marks; leaving them for the next drain");
                return None;
            }
        };
        bytes[read..].fill(0);
        Some((0..BUCKETS).filter(|&index| bytes[index] != 0).collect())
    }

    /// On this user's first reclaim of a boot, mark every bucket. A mark is a write nothing
    /// syncs, and the rename after it may reach the disk while it does not, so after a host
    /// crash an entry can be in the trash with its bucket unmarked. Every bucket is marked,
    /// the marks are synced, and only then is the boot recorded (`.pool/boot-<uid>`), so a
    /// crash before the record marks every bucket again on the next reclaim. A boot id that
    /// cannot be read marks every bucket and records nothing.
    fn mark_all_on_a_new_boot(&self) {
        let pool = self.vm_disks.join(POOL_DIR);
        let name = format!("boot-{}", self.uid);
        let boot = self.ops.boot_id().ok();
        let recorded = open_in(&pool, &name, false, 0o600).ok().and_then(|file| {
            let mut bytes = [0u8; 64];
            let read = file.read_at(&mut bytes, 0).ok()?;
            String::from_utf8(bytes[..read].to_vec()).ok()
        });
        if boot.is_some() && recorded == boot {
            return;
        }
        for index in 0..BUCKETS {
            if let Err(error) = self.mark(index) {
                debug!(vm_disks = %self.vm_disks.display(), %error,
                    "cannot mark every bucket of the trash on a new boot");
                return;
            }
        }
        let Some(boot) = boot else {
            return;
        };
        let recorded = self.pending.sync_data().and_then(|()| {
            let file = open_in(&pool, &name, true, 0o600)?;
            if file.metadata()?.uid() != self.uid {
                return Err(std::io::Error::other(
                    "the boot record belongs to another user",
                ));
            }
            file.set_len(0)?;
            file.write_all_at(boot.as_bytes(), 0)?;
            file.sync_data()
        });
        if let Err(error) = recorded {
            debug!(vm_disks = %self.vm_disks.display(), %error,
                "cannot record the boot the trash was marked on; the next reclaim marks again");
        }
    }

    /// Take this user's drain lock without waiting. False when another drain holds it.
    fn try_lock(&self) -> std::io::Result<bool> {
        self.ops.try_flock(&self.lock)
    }

    /// Take this user's drain lock, waiting for a drain that holds it (the pool's refill).
    pub fn lock_wait(&self) -> std::io::Result<()> {
        loop {
            // SAFETY: flock on a descriptor `self` owns.
            if unsafe { libc::flock(self.lock.as_raw_fd(), libc::LOCK_EX) } == 0 {
                return Ok(());
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    pub fn unlock(&self) {
        // SAFETY: flock on a descriptor `self` owns.
        unsafe { libc::flock(self.lock.as_raw_fd(), libc::LOCK_UN) };
    }

    /// Drain the marked buckets (see the module documentation), calling `before_release`
    /// each time just before the lock is let go (a test's hook).
    pub fn drain(&self, before_release: &dyn Fn()) -> Drained {
        let mut done = Drained::default();
        let mut kept = HashSet::new();
        // Buckets this drain leaves marked on purpose (an entry it could not delete, a
        // listing that failed, a mark it could not own or clear): the next drain reads them.
        let mut left = HashSet::new();
        loop {
            match self.try_lock() {
                Ok(true) => {}
                // On any try, the first or one after a release: the marked buckets are left to
                // the holder, or to the next drain, and may hold entries.
                Ok(false) => {
                    done.busy = true;
                    break;
                }
                Err(error) => {
                    debug!(vm_disks = %self.vm_disks.display(), %error,
                        "cannot take the trash drain lock; leaving the trash for the next drain");
                    done.busy = true;
                    break;
                }
            }
            let held = self.drain_marked(&mut done, &mut kept, &mut left);
            before_release();
            self.unlock();
            // A bucket marked while the lock was held is read here, after the release. A
            // bucket a retire held is read again only once the retire let it go: until then
            // its own try of the lock is still to come.
            if done.full || done.marks_unread {
                break;
            }
            let Some(marked) = self.marked() else {
                done.marks_unread = true;
                break;
            };
            if !marked
                .into_iter()
                .filter(|index| !left.contains(index))
                .any(|index| !held.contains(&index) || self.let_go(index))
            {
                break;
            }
        }
        self.finish(&done);
        done
    }

    /// Under the lock: delete each marked bucket's entries, then clear its mark on proof
    /// that it holds none of this user's trash. Returns the buckets a retire held.
    fn drain_marked(
        &self,
        done: &mut Drained,
        kept: &mut HashSet<PathBuf>,
        left: &mut HashSet<usize>,
    ) -> HashSet<usize> {
        let mut held = HashSet::new();
        loop {
            let Some(marked) = self.marked() else {
                done.marks_unread = true;
                return held;
            };
            let marked: Vec<usize> = marked
                .into_iter()
                .filter(|index| !left.contains(index) && !held.contains(index))
                .collect();
            if marked.is_empty() {
                return held;
            }
            for index in marked {
                match self.delete_in(index, done, kept) {
                    Deleted::Full => return held,
                    Deleted::Unread => {
                        done.unread += 1;
                        left.insert(index);
                        continue;
                    }
                    Deleted::All => {}
                }
                match self.clear_if_empty(index, kept) {
                    // Cleared, or renamed in after the deletes: still marked, so the next
                    // pass deletes it.
                    Proof::Cleared | Proof::New => {}
                    Proof::Busy => {
                        held.insert(index);
                    }
                    Proof::Unread => {
                        done.unread += 1;
                        left.insert(index);
                    }
                    Proof::Kept | Proof::Stuck => {
                        left.insert(index);
                    }
                }
            }
        }
    }

    /// Own bucket `index`'s byte without waiting, list the bucket, clear the byte if the
    /// listing shows none of this user's trash, and let the byte go.
    fn clear_if_empty(&self, index: usize, kept: &HashSet<PathBuf>) -> Proof {
        match self.ops.try_own_mark(&self.pending, index) {
            Ok(true) => {}
            Ok(false) => return Proof::Busy,
            Err(error) => {
                debug!(vm_disks = %self.vm_disks.display(), %error, index,
                    "cannot lock a trash mark; leaving it for the next drain");
                return Proof::Stuck;
            }
        }
        let proof = match self.list(index) {
            None => Proof::Unread,
            Some(entries) if entries.iter().any(|entry| kept.contains(entry)) => Proof::Kept,
            Some(entries) if !entries.is_empty() => Proof::New,
            Some(_) => match self.ops.clear_mark(&self.pending, index) {
                Ok(()) => Proof::Cleared,
                Err(error) => {
                    debug!(vm_disks = %self.vm_disks.display(), %error, index,
                        "cannot clear a trash mark; leaving it for the next drain");
                    Proof::Stuck
                }
            },
        };
        self.ops.release_mark(&self.pending, index);
        proof
    }

    /// Whether no retire holds bucket `index`'s byte now.
    fn let_go(&self, index: usize) -> bool {
        match self.ops.try_own_mark(&self.pending, index) {
            Ok(true) => {
                self.ops.release_mark(&self.pending, index);
                true
            }
            _ => false,
        }
    }

    /// Delete this user's entries in bucket `index`, but those in `kept`.
    fn delete_in(&self, index: usize, done: &mut Drained, kept: &mut HashSet<PathBuf>) -> Deleted {
        let Some(entries) = self.list(index) else {
            return Deleted::Unread;
        };
        let entries: Vec<PathBuf> = entries
            .into_iter()
            .filter(|entry| !kept.contains(entry))
            .collect();
        let mut failures = 0;
        for entry in entries {
            if failures >= MAX_FAILURES_PER_BUCKET {
                // The proof listing shows what this drain kept, so the bucket stays marked.
                break;
            }
            if done.deleted() + done.kept >= MAX_ENTRIES {
                done.full = true;
                return Deleted::Full;
            }
            match self.ops.destroy(&entry) {
                Ok(Destroyed::Subvolume) => done.subvolumes += 1,
                Ok(Destroyed::Files) => done.files += 1,
                // A destroy that found no entry the listing showed is not tried again in this
                // drain: were it, a proof listing that still shows the entry would send the
                // drain round again without end. It is kept like a refused one, and the next
                // drain lists it again.
                Err(error) => {
                    debug!(dir = %entry.display(), %error, "cannot delete a disk directory in the trash yet");
                    failures += 1;
                    done.kept += 1;
                    kept.insert(entry);
                }
            }
        }
        Deleted::All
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

    /// This user's trash entries in bucket `index`; None when it cannot be read. A bucket
    /// that is not there holds none.
    fn list(&self, index: usize) -> Option<Vec<PathBuf>> {
        let bucket = self.vm_disks.join(format!("{index:02x}"));
        let bucket = bucket.as_path();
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
                .filter(|entry| {
                    entry.is_dir && entry.uid == self.uid && is_trash_name(index, &entry.name)
                })
                .map(|entry| bucket.join(entry.name))
                .collect(),
        )
    }
}

/// Make `pool`, `vm-disks/.pool`, under a staging name, give it its mode, and publish it with
/// a rename that never replaces: no opener sees a `.pool` it cannot use, and a kill before the
/// rename leaves no `.pool` at all (an empty staging directory named
/// `.trash-pool-<uuid>`, one of the store's names, which every scanner of `vm-disks` skips).
/// A random name, not a pid, so a staging directory a killed opener left never takes the
/// name of a later one. Another opener's `.pool` published first wins.
fn publish_pool(ops: &dyn SubvolumeOps, vm_disks: &Path, pool: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let staging = vm_disks.join(format!(
        "{POOL_STAGING_PREFIX}{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::DirBuilder::new().create(&staging)?;
    let published = std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o1777))
        .and_then(|()| ops.rename_noreplace(&staging, pool));
    match published {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_dir(&staging);
            match error.kind() {
                std::io::ErrorKind::AlreadyExists => Ok(()),
                _ => Err(error),
            }
        }
    }
}

/// `vm-disks/.pool`, published when missing (mode 1777, like `/tmp`: every user of the store
/// keeps a file there).
pub(super) fn pool_dir(ops: &dyn SubvolumeOps, vm_disks: &Path) -> std::io::Result<PathBuf> {
    let pool = vm_disks.join(POOL_DIR);
    // A mkdir locks `vm-disks` for writing even when `.pool` exists, so look first.
    if std::fs::symlink_metadata(&pool).is_err() {
        publish_pool(ops, vm_disks, &pool)?;
    }
    Ok(pool)
}

/// The trash name of the store's own entry `name` (`.pool-...` becomes `.trash-pool-...`).
pub(super) fn trash_name_of(name: &OsStr) -> std::ffi::OsString {
    let mut trash_name = std::ffi::OsString::from(PREFIX);
    trash_name.push(OsStr::from_bytes(
        name.as_encoded_bytes()
            .strip_prefix(b".")
            .unwrap_or(name.as_encoded_bytes()),
    ));
    trash_name
}

/// Open `pool/name` without following a link, without O_CREAT first (an open that may create
/// locks `pool` for writing, and the file exists after the first use), and only as a regular
/// file of one link: a FIFO or device planted there, or a second link to someone else's file,
/// is not ours.
pub(super) fn open_in(
    pool: &Path,
    name: &str,
    write: bool,
    mode: u32,
) -> std::io::Result<std::fs::File> {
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

/// Retire `disk_dir`, the disk directory in bucket `bucket` of `vm_disks`: hold the bucket's
/// mark, set it, rename the directory into the bucket's trash, let the mark go, and drain if
/// no drain runs on the store. Removed in place when it is not a directory of `uid`'s named by
/// a VM id of the bucket, when the trash cannot be used (another user's store, a `.pool` that
/// cannot be opened), when the mark cannot be held or set, or when the rename fails. A missing
/// directory is not an error.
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
    match ops.stat(disk_dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        // Only a directory of this user's goes to the trash: a drain lists only those, so a
        // link, a file or another user's directory there would stay in the trash for good.
        Ok(found) if !found.is_dir || found.uid != uid => return remove_in_place(disk_dir),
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
    // Only a VM's disk directory, named by a VM id of its bucket, goes to the trash: a drain
    // deletes no other name there, so any other would stay in the trash for good.
    let Some(name) = disk_dir
        .file_name()
        .filter(|name| name.to_str().is_some_and(|id| in_bucket(id, bucket)))
    else {
        return remove_in_place(disk_dir);
    };
    let mut trash_name = std::ffi::OsString::from(PREFIX);
    trash_name.push(name);
    let retired = match trash.put(bucket, disk_dir, &trash_name) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            debug!(dir = %disk_dir.display(), %error,
                "cannot move a disk directory to the trash; removing it in place");
            remove_in_place(disk_dir)
        }
    };
    // On every exit of `put`: a drain that found the byte held left the bucket to this try.
    let drained = trash.drain(before_release);
    if drained.kept > 0 {
        debug!(vm_disks = %vm_disks.display(), kept = drained.kept,
            "disk directories left in the trash for the next drain");
    }
    retired
}

pub(super) fn remove_in_place(dir: &Path) -> std::io::Result<()> {
    crate::storage::disk_dir::make_removable(dir);
    match std::fs::remove_dir_all(dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Drain `uid`'s trash in `vm_disks`: the marked buckets. Does nothing when the trash cannot
/// be opened.
pub(super) fn reclaim(ops: &dyn SubvolumeOps, vm_disks: &Path, uid: u32) -> Drained {
    if !vm_disks.is_dir() {
        return Drained::default();
    }
    match Trash::open(ops, vm_disks, uid) {
        Ok(trash) => {
            trash.mark_all_on_a_new_boot();
            trash.drain(&|| ())
        }
        Err(error) => {
            debug!(vm_disks = %vm_disks.display(), %error, "cannot use the store's trash");
            Drained::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::ops::fake::FakeOps;
    use super::*;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;

    fn euid() -> u32 {
        nix::unistd::geteuid().as_raw()
    }

    /// The first `n` VM ids (`vm-` and 32 hex digits) whose bucket is `bucket`.
    fn ids_in(bucket: usize, n: usize) -> Vec<String> {
        let name = format!("{bucket:02x}");
        (0u64..)
            .map(|k| format!("vm-{k:032x}"))
            .filter(|id| crate::paths::vm_bucket(id) == name)
            .take(n)
            .collect()
    }

    /// A VM id whose bucket is `bucket`.
    fn id_in(bucket: usize) -> String {
        ids_in(bucket, 1).remove(0)
    }

    /// The trash name of VM `id`'s disk directory.
    fn trashed(id: &str) -> String {
        format!("{PREFIX}{id}")
    }

    fn entry(vm_disks: &Path, bucket: usize, name: &str) -> PathBuf {
        let path = vm_disks.join(format!("{bucket:02x}")).join(name);
        std::fs::create_dir_all(path.join("disks")).unwrap();
        path
    }

    /// A store with a model of its trash: every operation checks that every trash entry's
    /// bucket is marked.
    fn modelled() -> (tempfile::TempDir, PathBuf, FakeOps) {
        let root = tempfile::tempdir().unwrap();
        let vm_disks = root.path().join("vm-disks");
        std::fs::create_dir_all(&vm_disks).unwrap();
        let ops = FakeOps::default();
        ops.model(&vm_disks);
        (root, vm_disks, ops)
    }

    /// The holder of the lock reads the marks again after it lets the lock go: a teardown
    /// that renamed and marked after the holder's last read under the lock, and found the
    /// lock held, has its entry deleted by the holder, in the same bucket or another.
    fn an_entry_marked_while_the_lock_is_held_is_drained_after_the_release(same: bool) {
        let (_root, vm_disks, ops) = modelled();
        let first = entry(&vm_disks, 0x3c, &id_in(0x3c));
        let second_bucket = if same { 0x3c } else { 0xa0 };
        let second_id = ids_in(second_bucket, 2).pop().unwrap();
        let second = entry(&vm_disks, second_bucket, &second_id);
        let (began, holding) = mpsc::channel::<()>();
        let (release, wait) = mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let ops = &ops;
            let vm_disks = &vm_disks;
            let first = &first;
            let holder = scope.spawn(move || {
                let once = std::sync::atomic::AtomicBool::new(true);
                let hold = || {
                    if once.swap(false, Ordering::SeqCst) {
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
            .join(trashed(&second_id));
        assert!(
            !left.exists(),
            "an entry marked while the drain held the lock was left in the trash"
        );
        ops.assert_one_destroy_at_a_time();
        ops.assert_every_entry_was_marked();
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
        let (_root, vm_disks, ops) = modelled();
        let trash = Trash::open(&ops, &vm_disks, euid()).unwrap();
        trash.mark(0).unwrap();
        for id in ids_in(0, MAX_ENTRIES + 3) {
            entry(&vm_disks, 0, &trashed(&id));
        }
        let drained = trash.drain(&|| ());
        assert_eq!(drained.files, MAX_ENTRIES);
        assert!(drained.full);
        assert_eq!(
            trash.marked().unwrap(),
            vec![0],
            "a bucket left unfinished lost its mark"
        );
        assert_eq!(trash.drain(&|| ()).files, 3);
        assert!(trash.marked().unwrap().is_empty());
        ops.assert_every_entry_was_marked();
    }

    /// Codex's P1 on #2539: a retire killed after its rename and before the end of its
    /// retire, after a reclaim this boot, leaves its entry to the next reclaim. The bucket
    /// was marked before the rename, so the kill leaves the entry with its mark.
    ///
    /// RED BEFORE THE FIX: the mark came after the rename, so the killed retire left an
    /// entry no byte named, and a reclaim after this boot's full scan read only the marks.
    #[test]
    fn a_retire_killed_after_its_rename_leaves_its_entry_to_the_next_reclaim() {
        let (_root, vm_disks, ops) = modelled();
        reclaim(&ops, &vm_disks, euid());
        let id = id_in(0x3c);
        let disk_dir = entry(&vm_disks, 0x3c, &id);
        ops.kill_after_rename.store(true, Ordering::SeqCst);
        let killed = std::thread::scope(|scope| {
            scope
                .spawn(|| retire(&ops, &vm_disks, euid(), 0x3c, &disk_dir, &|| ()))
                .join()
                .is_err()
        });
        ops.kill_after_rename.store(false, Ordering::SeqCst);
        let trashed = vm_disks.join("3c").join(trashed(&id));
        assert!(
            killed && trashed.exists(),
            "the retire was not killed in the trash"
        );
        assert_eq!(
            Trash::open(&ops, &vm_disks, euid())
                .unwrap()
                .marked()
                .unwrap(),
            vec![0x3c],
            "a killed retire left its entry unmarked"
        );
        reclaim(&ops, &vm_disks, euid());
        assert!(
            !trashed.exists(),
            "a reclaim after the kill left the retired directory"
        );
        ops.assert_every_entry_was_marked();
    }

    /// A drain that runs while a retire into the same bucket has marked and not yet renamed
    /// finds the byte held, keeps the mark, and does not wait for the retire. The retire,
    /// killed after its rename, leaves its entry marked, and the next reclaim drains it.
    ///
    /// RED BEFORE THE FIX: a drain could clear a bucket between a retire's mark and its
    /// rename, and a retire killed after its rename left an entry no byte named.
    #[test]
    fn a_drain_beside_a_retire_into_the_same_bucket_keeps_its_mark() {
        let (_root, vm_disks, ops) = modelled();
        reclaim(&ops, &vm_disks, euid());
        let id = id_in(0x3c);
        let disk_dir = entry(&vm_disks, 0x3c, &id);
        let (stopped, at_rename) = mpsc::channel::<()>();
        let (go, wait) = mpsc::channel::<()>();
        *ops.pause_rename.lock().unwrap() = Some((stopped, wait));
        let (busy, held) = mpsc::channel::<usize>();
        *ops.busy.lock().unwrap() = Some(busy);
        ops.kill_after_rename.store(true, Ordering::SeqCst);
        let trashed = vm_disks.join("3c").join(trashed(&id));
        std::thread::scope(|scope| {
            let retiring = scope.spawn(|| retire(&ops, &vm_disks, euid(), 0x3c, &disk_dir, &|| ()));
            at_rename
                .recv_timeout(std::time::Duration::from_secs(120))
                .expect("the retire reached its rename");
            let drained = reclaim(&ops, &vm_disks, euid());
            let found_held = held.try_recv() == Ok(0x3c);
            go.send(()).unwrap();
            assert!(retiring.join().is_err(), "the retire was not killed");
            assert!(
                found_held,
                "the drain did not find the retire's byte held: {drained:?}"
            );
        });
        assert!(trashed.exists(), "the retire did not reach the trash");
        assert_eq!(
            Trash::open(&ops, &vm_disks, euid())
                .unwrap()
                .marked()
                .unwrap(),
            vec![0x3c],
            "the drain cleared a mark a retire held"
        );
        reclaim(&ops, &vm_disks, euid());
        assert!(
            !trashed.exists(),
            "the retired directory outlived a reclaim"
        );
        ops.assert_every_entry_was_marked();
    }

    /// A retire whose mark fails does not rename: an entry no byte names could not be found
    /// by a drain, so the directory is removed in place.
    ///
    /// RED BEFORE THE FIX: the directory was renamed into the trash first, so a failed mark
    /// left an entry only a full scan of the store could find.
    #[test]
    fn a_retire_whose_mark_fails_removes_its_directory_in_place() {
        let (_root, vm_disks, ops) = modelled();
        let id = id_in(0x3c);
        let disk_dir = entry(&vm_disks, 0x3c, &id);
        ops.fail_mark.store(true, Ordering::SeqCst);
        retire(&ops, &vm_disks, euid(), 0x3c, &disk_dir, &|| ()).unwrap();
        ops.fail_mark.store(false, Ordering::SeqCst);
        assert!(!disk_dir.exists(), "the directory stayed at its name");
        assert!(
            !vm_disks.join("3c").join(trashed(&id)).exists(),
            "a retire whose mark failed left an unmarked entry in the trash"
        );
        ops.assert_every_entry_was_marked();
    }

    /// A retire whose mark fails still tries the drain after it lets the byte go: a drain
    /// that found the byte held left the bucket, with another retire's entry in it, to this
    /// retire's try.
    ///
    /// RED BEFORE THE FIX: a retire whose hold, mark or rename failed removed its directory in
    /// place and returned without trying the drain.
    #[test]
    fn a_retire_whose_mark_fails_still_drains_its_bucket() {
        let (_root, vm_disks, ops) = modelled();
        let [id, other_id]: [String; 2] = ids_in(0x3c, 2).try_into().unwrap();
        // An entry whose retire found the drain lock held: marked, in the trash.
        let trash = Trash::open(&ops, &vm_disks, euid()).unwrap();
        trash.mark(0x3c).unwrap();
        let other = entry(&vm_disks, 0x3c, &trashed(&other_id));
        let disk_dir = entry(&vm_disks, 0x3c, &id);
        ops.fail_mark.store(true, Ordering::SeqCst);
        retire(&ops, &vm_disks, euid(), 0x3c, &disk_dir, &|| ()).unwrap();
        ops.fail_mark.store(false, Ordering::SeqCst);
        assert!(!disk_dir.exists(), "the directory stayed at its name");
        assert!(
            !other.exists(),
            "a retire whose mark failed left its bucket's other entry to no drain"
        );
        ops.assert_every_entry_was_marked();
    }

    /// Another user's drain holding its lock does not stop this user's retire from draining:
    /// that drain reads only its own user's marks, so it would never delete this entry.
    ///
    /// RED BEFORE THE FIX: one `phase.lock` served every user of the store, so a retire beside
    /// another user's drain left its entry to a drain that could not read its marks. (Its
    /// creation also raced across users: the loser of the create got EACCES, and the
    /// creator's umask could make it 0600.)
    #[test]
    fn a_retire_beside_another_users_drain_drains_its_own_trash() {
        let (_root, vm_disks, ops) = modelled();
        Trash::open(&ops, &vm_disks, euid()).unwrap();
        let pool = vm_disks.join(POOL_DIR);
        let others = open_in(&pool, &lock_name(euid().wrapping_add(1)), true, 0o600).unwrap();
        // SAFETY: flock on a descriptor this test owns.
        let held = unsafe { libc::flock(others.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(held, 0, "{}", std::io::Error::last_os_error());
        let id = id_in(0x3c);
        let disk_dir = entry(&vm_disks, 0x3c, &id);
        retire(&ops, &vm_disks, euid(), 0x3c, &disk_dir, &|| ()).unwrap();
        assert!(
            !vm_disks.join("3c").join(trashed(&id)).exists(),
            "a retire beside another user's drain left its entry to a drain that cannot read it"
        );
        drop(others);
        ops.assert_every_entry_was_marked();
    }

    /// A mark file that cannot be read is reported as an unread reclaim, not as an empty one,
    /// and its marks stay for the next reclaim.
    ///
    /// RED BEFORE THE FIX: a failed read of the marks read as no marks, so the reclaim
    /// reported nothing left while the trash held an entry.
    #[test]
    fn a_reclaim_that_cannot_read_its_marks_says_so() {
        let (_root, vm_disks, ops) = modelled();
        let id = id_in(0x3c);
        let disk_dir = entry(&vm_disks, 0x3c, &id);
        let trash = Trash::open(&ops, &vm_disks, euid()).unwrap();
        trash
            .put(0x3c, &disk_dir, OsStr::new(&trashed(&id)))
            .unwrap();
        ops.fail_read_marks.store(true, Ordering::SeqCst);
        let done = reclaim(&ops, &vm_disks, euid());
        ops.fail_read_marks.store(false, Ordering::SeqCst);
        assert!(
            done.marks_unread,
            "a reclaim that could not read its marks read as empty: {done:?}"
        );
        let left = vm_disks.join("3c").join(trashed(&id));
        assert!(left.exists(), "the entry went without its marks read");
        let done = reclaim(&ops, &vm_disks, euid());
        assert!(!done.marks_unread && !left.exists(), "{done:?}");
        ops.assert_every_entry_was_marked();
    }

    /// An entry whose mark a host crash lost (the mark is a write nothing synced, while the
    /// rename it preceded reached the disk) is deleted by the first reclaim of the next boot.
    ///
    /// RED BEFORE THE FIX: a reclaim read only the marks, so the entry stayed until another
    /// retire happened to mark its bucket.
    #[test]
    fn an_entry_whose_mark_a_crash_lost_is_drained_on_the_next_boot() {
        let root = tempfile::tempdir().unwrap();
        let vm_disks = root.path().join("vm-disks");
        std::fs::create_dir_all(&vm_disks).unwrap();
        let ops = FakeOps::default();
        reclaim(&ops, &vm_disks, euid());
        let id = id_in(0x3c);
        let disk_dir = entry(&vm_disks, 0x3c, &id);
        Trash::open(&ops, &vm_disks, euid())
            .unwrap()
            .put(0x3c, &disk_dir, OsStr::new(&trashed(&id)))
            .unwrap();
        ops.crash(&vm_disks);
        let left = vm_disks.join("3c").join(trashed(&id));
        assert!(left.exists(), "the crash took the entry");
        reclaim(&ops, &vm_disks, euid());
        assert!(
            !left.exists(),
            "an entry whose mark a crash lost outlived the next boot's first reclaim"
        );
    }

    /// Only the first reclaim of a boot lists every bucket: the next lists none but the
    /// marked ones, here none.
    #[test]
    fn only_the_first_reclaim_of_a_boot_lists_every_bucket() {
        let (_root, vm_disks, ops) = modelled();
        let lists = || ops.lists.load(Ordering::SeqCst);
        reclaim(&ops, &vm_disks, euid());
        assert_eq!(lists(), 2 * BUCKETS, "the first reclaim of a boot");
        reclaim(&ops, &vm_disks, euid());
        assert_eq!(
            lists(),
            2 * BUCKETS,
            "a second reclaim of the boot listed buckets"
        );
        ops.crash(&vm_disks);
        reclaim(&ops, &vm_disks, euid());
        assert_eq!(lists(), 4 * BUCKETS, "the first reclaim of the next boot");
        ops.assert_every_entry_was_marked();
    }

    /// A drain that finds the lock held when it tries again (a retire marked while it held
    /// the lock, and another drain took the lock after its release) leaves the bucket to that
    /// drain and says so.
    ///
    /// RED BEFORE THE FIX: only a held lock on the first try counted, so this drain reported
    /// nothing left while an entry was.
    #[test]
    fn a_drain_that_finds_the_lock_held_on_a_later_try_says_so() {
        let (_root, vm_disks, ops) = modelled();
        let trash = Trash::open(&ops, &vm_disks, euid()).unwrap();
        let (first, second) = (id_in(0x3c), id_in(0x3d));
        trash.mark(0x3c).unwrap();
        entry(&vm_disks, 0x3c, &trashed(&first));
        *ops.busy_lock_after.lock().unwrap() = Some(1);
        let once = std::sync::atomic::AtomicBool::new(true);
        let later = vm_disks.join("3d").join(trashed(&second));
        let retired_meanwhile = || {
            if once.swap(false, Ordering::SeqCst) {
                trash.mark(0x3d).unwrap();
                std::fs::create_dir_all(later.join("disks")).unwrap();
            }
        };
        let done = trash.drain(&retired_meanwhile);
        assert!(later.exists(), "the entry left to the other drain went");
        assert!(
            done.busy,
            "a drain that found the lock held on its second try said nothing was left: {done:?}"
        );
        ops.assert_every_entry_was_marked();
    }

    /// A destroy that answers NotFound for an entry the listing still shows is tried once:
    /// the entry is kept and the bucket stays marked for the next drain.
    ///
    /// RED BEFORE THE FIX: NotFound was not counted, the proof listing showed the entry as
    /// renamed in since, and the drain tried it again without end under the lock.
    #[test]
    fn a_destroy_that_finds_no_entry_the_listing_shows_is_tried_once() {
        let (_root, vm_disks, ops) = modelled();
        let trash = Trash::open(&ops, &vm_disks, euid()).unwrap();
        trash.mark(0x3c).unwrap();
        let ghost = entry(&vm_disks, 0x3c, &trashed(&id_in(0x3c)));
        ops.vanish.lock().unwrap().push(ghost.clone());
        let done = trash.drain(&|| ());
        let tries = ops
            .events()
            .iter()
            .filter(|event| **event == super::super::ops::fake::Event::Begin(ghost.clone()))
            .count();
        assert_eq!(
            tries, 1,
            "the drain tried the entry {tries} times: {done:?}"
        );
        assert_eq!(done.kept, 1, "{done:?}");
        assert_eq!(trash.marked().unwrap(), vec![0x3c]);
        ops.assert_every_entry_was_marked();
    }

    /// A bucket whose entries all fail to delete does not use a drain's whole budget: a
    /// later bucket's entry is deleted in the same drain.
    ///
    /// RED BEFORE THE FIX: each failure counted toward [`MAX_ENTRIES`], so a bucket of that
    /// many failing entries, the first marked, ended every drain before any later bucket.
    #[test]
    fn a_bucket_of_failing_entries_does_not_starve_a_later_one() {
        let (_root, vm_disks, ops) = modelled();
        let trash = Trash::open(&ops, &vm_disks, euid()).unwrap();
        trash.mark(0).unwrap();
        trash.mark(1).unwrap();
        let failing: Vec<PathBuf> = ids_in(0, MAX_ENTRIES + 1)
            .iter()
            .map(|id| entry(&vm_disks, 0, &trashed(id)))
            .collect();
        ops.refuse.lock().unwrap().extend(failing.iter().cloned());
        let later = entry(&vm_disks, 1, &trashed(&id_in(1)));
        let done = trash.drain(&|| ());
        assert!(
            !later.exists(),
            "a bucket of failing entries kept the drain from a later bucket: {done:?}"
        );
        assert!(failing.iter().all(|entry| entry.exists()));
        assert_eq!(trash.marked().unwrap(), vec![0], "{done:?}");
        ops.assert_every_entry_was_marked();
    }

    /// A drain that cannot clear a mark ends, and leaves the mark for the next drain.
    ///
    /// RED BEFORE THE FIX: a failed clear left the bucket marked and the drain read it
    /// again, listing it under the lock for as long as the clear kept failing.
    #[test]
    fn a_drain_that_cannot_clear_a_mark_ends_and_keeps_it() {
        let (_root, vm_disks, ops) = modelled();
        let trash = Trash::open(&ops, &vm_disks, euid()).unwrap();
        trash.mark(0x3c).unwrap();
        let stuck = entry(&vm_disks, 0x3c, &trashed(&id_in(0x3c)));
        ops.fail_clear.store(true, Ordering::SeqCst);
        let (sent, ended) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| sent.send(trash.drain(&|| ())).unwrap());
            let drained = ended.recv_timeout(std::time::Duration::from_secs(120));
            // Let a drain that did not end finish before failing, so the scope can join it.
            ops.fail_clear.store(false, Ordering::SeqCst);
            let drained = drained.expect("a drain whose clear fails ended within 120 s");
            assert_eq!(drained.files, 1);
        });
        assert!(!stuck.exists());
        assert_eq!(
            trash.marked().unwrap(),
            vec![0x3c],
            "a mark that was not cleared was lost"
        );
        trash.drain(&|| ());
        assert!(trash.marked().unwrap().is_empty());
        ops.assert_every_entry_was_marked();
    }

    /// One reclaim tries each entry once, and counts an entry it could not delete once,
    /// across every pass it makes.
    ///
    /// RED BEFORE THE FIX: a boot's scan and the drain after it each had their own budget
    /// and kept set, so an entry the scan could not delete was tried again and counted twice.
    #[test]
    fn a_reclaim_tries_and_counts_each_entry_once() {
        let (_root, vm_disks, ops) = modelled();
        let trash = Trash::open(&ops, &vm_disks, euid()).unwrap();
        trash.mark(0x3c).unwrap();
        trash.mark(0x3d).unwrap();
        let stuck = entry(&vm_disks, 0x3c, &trashed(&id_in(0x3c)));
        for id in ids_in(0x3d, MAX_ENTRIES - 1) {
            entry(&vm_disks, 0x3d, &trashed(&id));
        }
        ops.refuse.lock().unwrap().push(stuck.clone());
        let drained = reclaim(&ops, &vm_disks, euid());
        assert_eq!(
            (drained.files, drained.kept),
            (MAX_ENTRIES - 1, 1),
            "{drained:?}"
        );
        let tries = ops
            .events()
            .iter()
            .filter(|event| **event == super::super::ops::fake::Event::Begin(stuck.clone()))
            .count();
        assert_eq!(tries, 1, "one reclaim tried an entry {tries} times");
        ops.assert_every_entry_was_marked();
    }

    /// `.pool` is made under a staging name, given its mode, and published: an opener killed
    /// before the publish leaves no `.pool`, and the next opener makes one every user of the
    /// store can keep a file in.
    ///
    /// RED BEFORE THE FIX: `.pool` was made at its name and given its mode after, so a kill
    /// between the two left a `.pool` of the default mode that no later opener repaired.
    #[test]
    fn a_pool_is_published_with_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let (_root, vm_disks, ops) = modelled();
        ops.kill_publish.store(true, Ordering::SeqCst);
        let killed = std::thread::scope(|scope| {
            scope
                .spawn(|| Trash::open(&ops, &vm_disks, euid()).map(|_| ()))
                .join()
                .is_err()
        });
        ops.kill_publish.store(false, Ordering::SeqCst);
        assert!(
            killed,
            "the opener was not killed before it published the pool"
        );
        let pool = vm_disks.join(POOL_DIR);
        assert!(
            !pool.exists(),
            "a pool was at its name before it was published"
        );
        // RED BEFORE THE FIX: the staging name was `.trash-pool-<pid>-<n>`, which is not
        // one of the store's names, so every scanner of `vm-disks` counted it as a VM's.
        for left in std::fs::read_dir(&vm_disks).unwrap().flatten() {
            assert!(
                super::super::VmDiskStore::is_internal(&left.file_name()),
                "a killed publish left {:?}, which is not one of the store's names",
                left.file_name()
            );
        }
        Trash::open(&ops, &vm_disks, euid()).unwrap();
        let mode = std::fs::metadata(&pool).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o1777, "the published pool has mode {mode:o}");
    }

    /// A staging name a killed opener left does not stop the pool's publish, whatever pid
    /// that opener had.
    ///
    /// RED BEFORE THE FIX: the staging name was `.trash-pool-<pid>-<n>`, counted from 0 in
    /// each process, so the leftover of a killed opener whose pid this process reuses made
    /// every publish fail with EEXIST, and the store removed every disk directory in place.
    #[test]
    fn a_staging_name_a_killed_opener_left_is_passed_over() {
        use std::os::unix::fs::PermissionsExt;
        let (_root, vm_disks, ops) = modelled();
        for n in 0..4096 {
            std::fs::create_dir(
                vm_disks.join(format!("{POOL_STAGING_PREFIX}{}-{n}", std::process::id())),
            )
            .unwrap();
        }
        let opened = Trash::open(&ops, &vm_disks, euid());
        assert!(
            opened.is_ok(),
            "a staging name a killed opener left stopped the publish: {:?}",
            opened.err()
        );
        let mode = std::fs::metadata(vm_disks.join(POOL_DIR))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(mode, 0o1777, "the published pool has mode {mode:o}");
    }

    #[test]
    fn an_entry_that_cannot_be_deleted_stays_and_ends_the_drain() {
        let (_root, vm_disks, ops) = modelled();
        let trash = Trash::open(&ops, &vm_disks, euid()).unwrap();
        trash.mark(0x3c).unwrap();
        let stuck = entry(&vm_disks, 0x3c, &trashed(&id_in(0x3c)));
        ops.refuse.lock().unwrap().push(stuck.clone());
        let drained = trash.drain(&|| ());
        assert_eq!(drained.kept, 1);
        assert_eq!(
            ops.events().len(),
            2,
            "the drain retried an entry it could not delete"
        );
        assert!(stuck.exists());
        ops.assert_every_entry_was_marked();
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

    /// The model invariant over every place a drain can fail or stop: one drain of a marked
    /// bucket holding one trash entry hits `fault`, the bucket is still marked after it, and
    /// then a reclaim in which nothing fails leaves no trash.
    fn no_trash_outlives_a_clean_reclaim_after(fault: Fault) {
        let (_root, vm_disks, ops) = modelled();
        let trash = Trash::open(&ops, &vm_disks, euid()).unwrap();
        trash.mark(0x3c).unwrap();
        let stuck = entry(&vm_disks, 0x3c, &trashed(&id_in(0x3c)));
        let bucket = vm_disks.join("3c");
        match fault {
            Fault::FirstList => *ops.fail_list.lock().unwrap() = Some((bucket, 0)),
            Fault::FinalList => *ops.fail_list.lock().unwrap() = Some((bucket, 1)),
            Fault::Destroy => ops.refuse.lock().unwrap().push(stuck.clone()),
            Fault::KillIn => *ops.kill.lock().unwrap() = Some(stuck.clone()),
            Fault::KillAfter => *ops.kill_after.lock().unwrap() = Some(stuck.clone()),
        }
        let (killed, unread) = std::thread::scope(|scope| {
            match scope.spawn(|| reclaim(&ops, &vm_disks, euid())).join() {
                Ok(drained) => (false, drained.unread),
                Err(_) => (true, 0),
            }
        });
        let fired = match fault {
            Fault::FirstList | Fault::FinalList => ops.fail_list.lock().unwrap().is_none(),
            Fault::Destroy => ops.failures.load(Ordering::SeqCst) >= 1,
            Fault::KillIn | Fault::KillAfter => killed,
        };
        assert!(fired, "{fault:?} did not happen in the drain");
        if matches!(fault, Fault::FirstList | Fault::FinalList) {
            assert_eq!(
                unread, 1,
                "a bucket the drain could not list was reported as read"
            );
        }
        // The retry state, before the recovery: the bucket is still marked whether or not
        // its entry is gone.
        assert_eq!(
            trash.marked().unwrap(),
            vec![0x3c],
            "{fault:?} left the bucket unmarked"
        );
        *ops.fail_list.lock().unwrap() = None;
        ops.refuse.lock().unwrap().clear();
        *ops.kill.lock().unwrap() = None;
        *ops.kill_after.lock().unwrap() = None;
        let failures = ops.failures.load(Ordering::SeqCst);
        reclaim(&ops, &vm_disks, euid());
        ops.assert_no_trash_outlives_a_clean_reclaim(&vm_disks, failures);
        assert!(
            trash.marked().unwrap().is_empty(),
            "a clean reclaim left a mark"
        );
        ops.assert_every_entry_was_marked();
    }

    #[test]
    fn a_drain_whose_listing_fails_keeps_its_bucket_marked() {
        no_trash_outlives_a_clean_reclaim_after(Fault::FirstList);
    }

    #[test]
    fn a_destroy_that_fails_once_is_retried_by_the_next_reclaim() {
        no_trash_outlives_a_clean_reclaim_after(Fault::Destroy);
    }

    #[test]
    fn a_drain_whose_proof_listing_fails_keeps_its_bucket_marked() {
        no_trash_outlives_a_clean_reclaim_after(Fault::FinalList);
    }

    #[test]
    fn a_drain_killed_mid_delete_leaves_its_bucket_to_the_next_reclaim() {
        no_trash_outlives_a_clean_reclaim_after(Fault::KillIn);
    }

    #[test]
    fn a_drain_killed_after_its_deletes_keeps_its_bucket_marked() {
        no_trash_outlives_a_clean_reclaim_after(Fault::KillAfter);
    }

    /// A retire whose disk directory is a link removes the link in place, and leaves what it
    /// pointed to alone.
    ///
    /// RED BEFORE THE FIX: the link was renamed into the trash, where a drain lists only
    /// directories, so the drain cleared the bucket's mark and the link stayed for good.
    #[test]
    fn a_retire_of_a_link_removes_the_link_in_place() {
        let (root, vm_disks, ops) = modelled();
        let target = root.path().join("elsewhere");
        std::fs::create_dir_all(target.join("disks")).unwrap();
        let id = id_in(0x3c);
        std::fs::create_dir_all(vm_disks.join("3c")).unwrap();
        let disk_dir = vm_disks.join("3c").join(&id);
        std::os::unix::fs::symlink(&target, &disk_dir).unwrap();
        retire(&ops, &vm_disks, euid(), 0x3c, &disk_dir, &|| ()).unwrap();
        let left = vm_disks.join("3c").join(trashed(&id));
        assert!(
            std::fs::symlink_metadata(&left).is_err(),
            "the link stayed in the trash at {}",
            left.display()
        );
        assert!(std::fs::symlink_metadata(&disk_dir).is_err());
        assert!(target.join("disks").is_dir(), "the link's target went");
        ops.assert_every_entry_was_marked();
    }

    /// A retire of another user's disk directory (root tearing down a user's VM) removes it
    /// in place.
    ///
    /// RED BEFORE THE FIX: it was renamed into this user's trash, where a drain lists only
    /// this user's entries, so the drain cleared the bucket's mark over it and it stayed for
    /// good.
    #[test]
    fn a_retire_of_another_users_directory_removes_it_in_place() {
        let (_root, vm_disks, ops) = modelled();
        let id = id_in(0x3c);
        ops.foreign.lock().unwrap().push(id.clone());
        let disk_dir = entry(&vm_disks, 0x3c, &id);
        retire(&ops, &vm_disks, euid(), 0x3c, &disk_dir, &|| ()).unwrap();
        assert!(!disk_dir.exists(), "the directory stayed at its name");
        assert!(
            !vm_disks.join("3c").join(trashed(&id)).exists(),
            "another user's directory stayed in this user's trash"
        );
        ops.assert_every_entry_was_marked();
    }

    /// A directory that is not named by a VM id of its bucket is removed in place, not moved
    /// to the trash, where no drain would delete it.
    #[test]
    fn a_retire_of_a_directory_named_by_no_vm_id_of_its_bucket_removes_it_in_place() {
        let (_root, vm_disks, ops) = modelled();
        for name in ["vm-x".to_string(), id_in(0x3d)] {
            let disk_dir = entry(&vm_disks, 0x3c, &name);
            retire(&ops, &vm_disks, euid(), 0x3c, &disk_dir, &|| ()).unwrap();
            assert!(!disk_dir.exists(), "{name} stayed at its name");
            assert!(
                !vm_disks.join("3c").join(format!("{PREFIX}{name}")).exists(),
                "{name} went to the trash"
            );
        }
        assert!(ops.destroyed().is_empty(), "{:?}", ops.events());
        ops.assert_every_entry_was_marked();
    }

    /// A drain deletes a bucket's entries named `.trash-<vm id>` for a VM id of that bucket,
    /// and no other: not a live VM's directory, and not another name that begins `.trash-`
    /// (a directory a VM was given, or a retired directory named for another bucket's VM).
    ///
    /// RED BEFORE THE FIX: the drain took every `.trash-` name in a marked bucket for a
    /// retired disk directory and deleted it.
    #[test]
    fn the_drain_deletes_no_other_name() {
        let root = tempfile::tempdir().unwrap();
        let vm_disks = root.path().join("vm-disks");
        let ops = FakeOps::default();
        let live = entry(&vm_disks, 0x3c, &id_in(0x3c));
        let others = [
            ".pool-1000-0123456789abcdef-0".to_string(),
            ".trash-mine".to_string(),
            ".trash-vm-x".to_string(),
            trashed(&id_in(0x3d)),
            format!("{}0", trashed(&id_in(0x3c))),
        ]
        .map(|name| entry(&vm_disks, 0x3c, &name));
        let trash = Trash::open(&ops, &vm_disks, euid()).unwrap();
        trash.mark(0x3c).unwrap();
        assert_eq!(trash.drain(&|| ()), Drained::default());
        assert!(live.exists());
        for other in &others {
            assert!(other.exists(), "the drain deleted {}", other.display());
        }
        assert!(ops.events().is_empty(), "{:?}", ops.events());
    }
}
