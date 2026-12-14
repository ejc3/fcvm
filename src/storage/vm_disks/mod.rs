//! The VM disk store: every VM's own disks, under `<data_dir>/vm-disks`.
//!
//! A VM's disk directory is `vm-disks/<bucket>/<vm_id>`, its disks in `disks/` there. The
//! rest of fcvm uses [`VmDiskStore`] and nothing else of this module:
//!
//! - [`VmDiskStore::take`] gives a starting VM its disks (`crate::commands`' start paths).
//! - [`VmDiskStore::retire`] takes a stopped VM's disks away (teardown, and reclaim's undo
//!   and orphan removal).
//! - [`VmDiskStore::reclaim`] deletes what earlier retires left (the reclaim sweep).
//! - [`VmDiskStore::is_internal`] names what a scanner of `vm-disks` must skip.
//! - [`VmDiskStore::serve_owner`] keeps disk directories of a snapshot made ahead of time
//!   while `snapshot serve` runs, so its clones' starts make none (`pool`).
//!
//! How a retired directory is deleted (a trash in each bucket, one drain lock per user,
//! one subvolume delete per entry or file by file where the kernel refuses it) is private to
//! the module, as are the filesystem operations themselves ([`ops::SubvolumeOps`]).

mod ops;
mod pool;
mod trash;

use crate::storage::disk::Made;
use anyhow::Context;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The name the store keeps for its own directory in `vm-disks`.
const POOL_DIR: &str = ".pool";

/// The prefix of a retired disk directory's name in a bucket: `.trash-<vm id>`.
const TRASH_PREFIX: &str = ".trash-";

/// The prefix of a staging name of [`POOL_DIR`] in `vm-disks`: `.trash-pool-` and 32
/// lowercase hex digits.
const POOL_STAGING_PREFIX: &str = ".trash-pool-";

/// The VM id in `name` when it is a retired disk directory's name, `.trash-<vm id>`.
pub(crate) fn retired_vm_id(name: &OsStr) -> Option<&str> {
    name.to_str()?
        .strip_prefix(TRASH_PREFIX)
        .filter(|id| crate::reclaim::is_vm_id(id))
}

/// Whether `name` is a pool entry the trash took: `.trash-` and the entry's name without its
/// dot ([`pool::is_entry_name`]).
pub(crate) fn trashed_pool_entry(name: &OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_prefix(TRASH_PREFIX))
        .is_some_and(|rest| pool::is_entry_name(OsStr::new(&format!(".{rest}"))))
}

/// Whether `name` is a staging name of [`POOL_DIR`].
fn is_pool_staging(name: &OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_prefix(POOL_STAGING_PREFIX))
        .is_some_and(|hex| {
            hex.len() == 32
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}

/// One store of VM disks: `<data_dir>/vm-disks`, acted on for one user.
pub struct VmDiskStore {
    data_dir: PathBuf,
    uid: u32,
    ops: Arc<dyn ops::SubvolumeOps>,
}

/// A started VM's disks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmDisk {
    /// The VM's root disk, `disks/rootfs.raw` in its disk directory.
    pub rootfs: PathBuf,
    /// How its disks were made.
    pub origin: Origin,
}

/// How [`VmDiskStore::take`] made a VM's disks. No caller matches on it; they log
/// [`Origin::name`], whose match is exhaustive, so a variant added later is a compile error
/// there until it is named. (`#[non_exhaustive]` would change nothing inside this crate.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// One subvolume snapshot of the snapshot's disk subvolume.
    Snapshot,
    /// A reflink copy of the source disk.
    Reflink,
    /// A disk directory the store's pool made ahead of time.
    Pooled,
    /// A disk directory the pool's owner made for this start when none was ready.
    Queued,
}

impl Origin {
    /// The name logs and metrics carry.
    pub fn name(self) -> &'static str {
        match self {
            Origin::Snapshot => "snapshot",
            Origin::Reflink => "reflink",
            Origin::Pooled => "pooled",
            Origin::Queued => "queued",
        }
    }
}

/// What [`VmDiskStore::reclaim`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reclaimed {
    /// Retired disk directories deleted.
    pub deleted: usize,
    /// Retired disk directories that could not be deleted yet, or that another drain or the
    /// cap left: the next retire or reclaim gets to them.
    pub left: usize,
    /// Marked buckets that could not be listed: what they hold is not known, and the next
    /// retire or reclaim reads them again.
    pub unread: usize,
    /// The marks could not be read, so which buckets hold retired directories is not known:
    /// the next retire or reclaim reads them again.
    pub marks_unread: bool,
}

/// What a `snapshot serve` asks the store to keep ready: disk directories made from
/// `source`, the snapshot's root disk (the path its clones pass to [`VmDiskStore::take`]).
pub struct Demand {
    source: PathBuf,
    depth: usize,
}

impl Demand {
    /// `depth` disk directories of `source` kept ready, spread over the store's buckets
    /// (at least one in each); 0 keeps none.
    pub fn new(source: &Path, depth: usize) -> Self {
        Self {
            source: source.to_path_buf(),
            depth,
        }
    }
}

/// A held [`Demand`]. Dropping it ends the demand; what the store made for it is deleted
/// later, by the store's owner or the next [`VmDiskStore::reclaim`].
pub struct OwnerGuard {
    #[cfg_attr(not(test), allow(dead_code))]
    inner: Option<pool::Guard>,
}

impl VmDiskStore {
    /// The store under `data_dir`, acted on for user `uid`. Opening does no I/O.
    ///
    /// `uid` is whose disk directories the store retires and reclaims. Every caller but the
    /// reclaim sweep passes this process's effective uid ([`crate::utils::effective_uid`]);
    /// the sweep passes the uid it reclaims for. A store opened for a uid other than this
    /// process's removes what it retires in place and reclaims nothing: another user's trash
    /// is that user's to drain.
    pub fn open(data_dir: &Path, uid: u32) -> Self {
        Self {
            data_dir: data_dir.to_path_buf(),
            uid,
            ops: Arc::new(ops::RealOps),
        }
    }

    #[cfg(test)]
    fn with_ops(data_dir: &Path, uid: u32, ops: Arc<dyn ops::SubvolumeOps>) -> Self {
        Self {
            data_dir: data_dir.to_path_buf(),
            uid,
            ops,
        }
    }

    fn vm_disks(&self) -> PathBuf {
        self.data_dir.join("vm-disks")
    }

    /// Give VM `vm_id` its own copy-on-write disks in its disk directory, made from `source`,
    /// a disk image. When `source` is the root disk of a snapshot that a `snapshot serve`
    /// keeps a pool for ([`VmDiskStore::serve_owner`]), the disk directory is one made ahead
    /// of time ([`Origin::Pooled`]), or one the pool's owner makes for this start when none is
    /// ready ([`Origin::Queued`]); either was snapshotted from that same generation of
    /// `source`. Otherwise, when `source` is in a snapshot's disk subvolume the disks are one
    /// subvolume snapshot of that subvolume ([`Origin::Snapshot`]), and when the snapshot is
    /// refused (a store that is not btrfs, or btrfs behind a FUSE map) the disk is reflinked
    /// ([`Origin::Reflink`]). A disk already there (a retried start) is returned as it is.
    ///
    /// Errors: no space, `source` missing, a reflink refused. The disk directory itself is the
    /// caller's to have made (`crate::paths::create_vm_disk_dir`), empty.
    pub async fn take(&self, vm_id: &str, source: &Path) -> anyhow::Result<VmDisk> {
        let dir = self.disk_dir(vm_id)?;
        let disks = dir.join(ops::DISKS);
        let lent = {
            let (ops, vm_disks, uid) = (self.ops.clone(), self.vm_disks(), self.uid);
            let (vm_dir, source) = (dir.clone(), source.to_path_buf());
            let bucket = Self::bucket(vm_id)?;
            tokio::task::spawn_blocking(move || {
                pool::lend(ops.as_ref(), &vm_disks, uid, bucket, &vm_dir, &source)
            })
            .await
            .context("the pool lend task")?
        };
        match lent {
            pool::Lent::Pooled | pool::Lent::Queued => {
                return Ok(VmDisk {
                    rootfs: disks.join("rootfs.raw"),
                    origin: if lent == pool::Lent::Pooled {
                        Origin::Pooled
                    } else {
                        Origin::Queued
                    },
                })
            }
            pool::Lent::Inline(Some(reason)) => {
                tracing::info!(
                    vm_id,
                    reason,
                    "no pooled disk directory; making the disks inline"
                );
            }
            pool::Lent::Inline(None) => {}
        }
        let (rootfs, made) = crate::storage::disk::DiskManager::new(
            vm_id.to_string(),
            source.to_path_buf(),
            disks.clone(),
        )
        .create_cow_disk()
        .await?;
        let origin = match made {
            Made::Snapshot => Origin::Snapshot,
            Made::Reflink => Origin::Reflink,
            // An earlier attempt made it: it is a snapshot only if its `disks/` was
            // snapshotted from the source's disk subvolume. A reflink's `disks/` is a
            // subvolume too (one created empty), so being a subvolume says nothing.
            Made::Present => {
                let source_dir = source.parent().map(Path::to_path_buf);
                let snapshot = tokio::task::spawn_blocking(move || {
                    let ids = crate::storage::disk::subvolume_ids;
                    source_dir.is_some_and(|dir| {
                        crate::storage::disk::is_btrfs_subvolume(&disks)
                            && matches!(
                                (ids(&disks), ids(&dir)),
                                (Ok(made), Ok(from)) if made.parent_uuid == from.uuid
                            )
                    })
                })
                .await
                .context("the disk origin task")?;
                if snapshot {
                    Origin::Snapshot
                } else {
                    Origin::Reflink
                }
            }
        };
        Ok(VmDisk { rootfs, origin })
    }

    /// Keep disk directories of `demand`'s source made ahead of time in this store while the
    /// returned guard lives, for [`VmDiskStore::take`] to lend. One process per store and
    /// user, elected among the holders, makes them and deletes what lost its demand; no
    /// subvolume is made while the store deletes one. Does nothing (and is no error) when
    /// the source cannot be pooled: not a snapshot's `disk/disk.raw` in a subvolume this
    /// user may snapshot, a depth of 0, or a store opened for another user.
    ///
    /// Errors when the store's `.pool` cannot be used for a source that can be pooled.
    pub fn serve_owner(&self, demand: Demand) -> anyhow::Result<OwnerGuard> {
        let inner = pool::serve(
            self.ops.clone(),
            &self.vm_disks(),
            self.uid,
            &demand.source,
            demand.depth,
        )
        .with_context(|| format!("keeping a disk pool in {}", self.vm_disks().display()))?;
        Ok(OwnerGuard { inner })
    }

    fn bucket(vm_id: &str) -> anyhow::Result<usize> {
        usize::from_str_radix(&crate::paths::vm_bucket(vm_id), 16)
            .context("a VM's bucket is two hex digits")
    }

    /// Take VM `vm_id`'s disk directory away: it leaves its name at once, and is deleted by
    /// this call or a later retire or reclaim. At most one deletion runs on the store at a
    /// time; this call does not wait for one another process runs.
    ///
    /// On a store without subvolumes, or where the kernel refuses a rootless subvolume delete
    /// (a store mounted without `user_subvol_rm_allowed`), disk directories are deleted file
    /// by file, and the remount that lifts it is logged once. Where the store's `.pool` cannot
    /// be used (or the store is another user's), the directory is removed in place.
    ///
    /// Errors only when the directory can be neither moved nor removed. A directory already
    /// gone is not an error, and a failed deletion is never one: what it left goes later.
    pub async fn retire(&self, vm_id: &str) -> anyhow::Result<()> {
        let dir = self.disk_dir(vm_id)?;
        let bucket = Self::bucket(vm_id)?;
        let (ops, vm_disks, uid) = (self.ops.clone(), self.vm_disks(), self.uid);
        let path = dir.clone();
        tokio::task::spawn_blocking(move || {
            trash::retire(ops.as_ref(), &vm_disks, uid, bucket, &path, &|| ())
        })
        .await
        .context("the retire task")?
        .with_context(|| format!("removing VM directory {}", dir.display()))
    }

    /// Delete what earlier retires of this user left, in the buckets a retire marked. Every
    /// retired directory's bucket is marked until a drain proves it empty, so no reclaim
    /// reads every bucket. Returns at once when another deletion runs on the store. When no
    /// pool owner runs for this user and one left disk directories made ahead of time (its
    /// process was killed), those are retired and deleted too.
    pub async fn reclaim(&self) -> Reclaimed {
        let (ops, vm_disks, uid) = (self.ops.clone(), self.vm_disks(), self.uid);
        tokio::task::spawn_blocking(move || {
            if vm_disks.is_dir() {
                pool::reclaim_orphans(ops.as_ref(), &vm_disks, uid);
            }
            let done = trash::reclaim(ops.as_ref(), &vm_disks, uid);
            Reclaimed {
                deleted: done.subvolumes + done.files,
                left: done.kept + usize::from(done.busy || done.full),
                unread: done.unread,
                marks_unread: done.marks_unread,
            }
        })
        .await
        .unwrap_or_default()
    }

    /// Whether `name`, an entry of `vm-disks` or of one of its buckets, is one of the names
    /// the store keeps for itself: `.pool`, a retired disk directory (`.trash-vm-` and 32
    /// lowercase hex digits), a staging name of `.pool` (`.trash-pool-` and 32 lowercase hex
    /// digits), a pool entry ([`pool::is_entry_name`]) and a pool entry the trash took
    /// (`.trash-` and the entry's name without its dot). Every scanner of `vm-disks` skips the
    /// directories this accepts; any other name, dot names and other `.trash-` names
    /// included, may be something a VM was given (a `--disk` under `vm-disks`).
    pub fn is_internal(name: &OsStr) -> bool {
        name == OsStr::new(POOL_DIR)
            || retired_vm_id(name).is_some()
            || is_pool_staging(name)
            || trashed_pool_entry(name)
            || pool::is_entry_name(name)
    }

    /// VM `vm_id`'s disk directory in this store.
    fn disk_dir(&self, vm_id: &str) -> anyhow::Result<PathBuf> {
        anyhow::ensure!(
            !matches!(vm_id, "" | "." | "..")
                && !vm_id.contains('/')
                && !Self::is_internal(OsStr::new(vm_id)),
            "{vm_id:?} is not a VM id"
        );
        Ok(crate::paths::vm_disk_dir_under(&self.data_dir, vm_id))
    }
}

#[cfg(test)]
mod tests {
    use super::ops::fake::FakeOps;
    use super::*;

    const ID_A: &str = "vm-0123456789abcdef0123456789abcdef";

    fn euid() -> u32 {
        crate::utils::effective_uid()
    }

    /// Another VM id in `id`'s bucket (`same`) or in another one.
    fn another_id(id: &str, same: bool) -> String {
        let bucket = crate::paths::vm_bucket(id);
        (0u64..)
            .map(|n| format!("vm-{n:032x}"))
            .find(|other| other != id && (crate::paths::vm_bucket(other) == bucket) == same)
            .unwrap()
    }

    /// The disk directory of `id` under `data`, with a disk and a log, as a start leaves it.
    fn started(data: &Path, id: &str) -> PathBuf {
        let dir = crate::paths::vm_disk_dir_under(data, id);
        std::fs::create_dir_all(dir.join("disks")).unwrap();
        std::fs::write(dir.join("disks").join("rootfs.raw"), b"disk").unwrap();
        std::fs::write(dir.join("console.log"), b"log").unwrap();
        dir
    }

    fn fake(data: &Path) -> (Arc<FakeOps>, VmDiskStore) {
        let ops = Arc::new(FakeOps::default());
        let store = VmDiskStore::with_ops(data, euid(), ops.clone());
        (ops, store)
    }

    /// Nothing under `vm-disks` but the store's own entries and the buckets.
    /// What the buckets hold but the pool's ready entries: VM directories and trash.
    fn left_but_pool_entries(data: &Path) -> Vec<PathBuf> {
        let mut left = Vec::new();
        for bucket in std::fs::read_dir(data.join("vm-disks")).unwrap().flatten() {
            if VmDiskStore::is_internal(&bucket.file_name()) {
                continue;
            }
            for entry in std::fs::read_dir(bucket.path()).unwrap().flatten() {
                if !entry.file_name().to_string_lossy().starts_with(".pool-") {
                    left.push(entry.path());
                }
            }
        }
        left
    }

    #[tokio::test]
    async fn retiring_takes_the_directory_away_and_deletes_it() {
        let root = tempfile::tempdir().unwrap();
        let (ops, store) = fake(root.path());
        let dir = started(root.path(), ID_A);
        store.retire(ID_A).await.unwrap();
        assert!(!dir.exists());
        assert_eq!(ops.destroyed().len(), 1, "{:?}", ops.events());
        assert!(left_but_pool_entries(root.path()).is_empty());
        // Gone already: not an error.
        store.retire(ID_A).await.unwrap();
    }

    #[tokio::test]
    async fn an_id_that_is_no_vm_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let (_, store) = fake(root.path());
        for bad in [
            "",
            ".",
            "..",
            ".pool",
            ".trash-vm-0123456789abcdef0123456789abcdef",
            "a/b",
        ] {
            assert!(store.retire(bad).await.is_err(), "{bad:?}");
            assert!(store.take(bad, root.path()).await.is_err(), "{bad:?}");
        }
    }

    /// Two retires at once, in one bucket or two: the second returns without deleting
    /// anything while the first deletes, and the first deletes the second's directory too.
    async fn two_retires_at_once(same_bucket: bool) {
        let root = tempfile::tempdir().unwrap();
        let (ops, store) = fake(root.path());
        let other = another_id(ID_A, same_bucket);
        let (a, b) = (started(root.path(), ID_A), started(root.path(), &other));
        let (began, holding) = std::sync::mpsc::channel::<()>();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        *ops.hold.lock().unwrap() = Some((began, wait));
        let first = {
            let store = VmDiskStore::with_ops(root.path(), euid(), ops.clone());
            tokio::spawn(async move { store.retire(ID_A).await })
        };
        tokio::task::spawn_blocking(move || holding.recv().unwrap())
            .await
            .unwrap();
        let before = ops.events().len();
        store.retire(&other).await.unwrap();
        assert_eq!(
            ops.events().len(),
            before,
            "a second destroyer ran beside the first (same bucket: {same_bucket})"
        );
        assert!(
            !b.exists(),
            "the second retire left the directory at its name"
        );
        release.send(()).unwrap();
        first.await.unwrap().unwrap();
        assert!(!a.exists());
        assert!(
            left_but_pool_entries(root.path()).is_empty(),
            "a retired directory was left (same bucket: {same_bucket})"
        );
        ops.assert_one_destroy_at_a_time();
    }

    /// A clone whose subvolume snapshot is refused (here its `disks/` is already there, as
    /// on a retried start) reflinks its disk into a subvolume created empty, and that is a
    /// reflink, both when it is made and when a retried start finds it in place.
    #[tokio::test]
    async fn a_refused_snapshot_is_reported_as_a_reflink() {
        let root = tempfile::tempdir_in("/mnt/fcvm-btrfs").expect("temp dir on the btrfs store");
        crate::storage::creates_in_flight::use_private_marks();
        let base_dir = root.path().join("snapshots").join("snap").join("disk");
        crate::storage::disk::create_dir_or_subvolume(&base_dir)
            .await
            .unwrap();
        assert!(
            crate::storage::disk::is_btrfs_subvolume(&base_dir),
            "the source's disk directory is not a subvolume, so no snapshot would be tried"
        );
        let base = base_dir.join("disk.raw");
        std::fs::write(&base, [0x5a; 8192]).unwrap();
        let store = VmDiskStore::open(root.path(), euid());
        std::fs::create_dir_all(
            crate::paths::vm_disk_dir_under(root.path(), ID_A).join(ops::DISKS),
        )
        .unwrap();
        let made = store.take(ID_A, &base).await.unwrap();
        let again = store.take(ID_A, &base).await.unwrap();
        store.retire(ID_A).await.unwrap();
        crate::storage::disk::remove_snapshot_dir(&base_dir)
            .await
            .unwrap();
        assert_eq!(
            made.origin,
            Origin::Reflink,
            "the refused snapshot's reflink"
        );
        assert_eq!(again.origin, Origin::Reflink, "the retried start's disk");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_retires_in_one_bucket_one_deletes_and_one_returns_at_once() {
        two_retires_at_once(true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_retires_in_two_buckets_one_deletes_and_one_returns_at_once() {
        two_retires_at_once(false).await;
    }

    /// The model invariant under load: many retires across buckets at once never overlap
    /// two destroys, and with one reclaim after them nothing is left.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn many_retires_at_once_never_overlap_two_destroys() {
        let root = tempfile::tempdir().unwrap();
        let (ops, _) = fake(root.path());
        let ids: Vec<String> = (0u64..200).map(|n| format!("vm-{n:032x}")).collect();
        for id in &ids {
            started(root.path(), id);
        }
        let mut tasks = Vec::new();
        for id in ids.clone() {
            let store = VmDiskStore::with_ops(root.path(), euid(), ops.clone());
            tasks.push(tokio::spawn(async move { store.retire(&id).await }));
        }
        for task in tasks {
            task.await.unwrap().unwrap();
        }
        VmDiskStore::with_ops(root.path(), euid(), ops.clone())
            .reclaim()
            .await;
        ops.assert_one_destroy_at_a_time();
        assert!(left_but_pool_entries(root.path()).is_empty());
        assert_eq!(ops.destroyed().len(), ids.len());
    }

    /// A store opened for another user removes what it retires in place and reclaims nothing.
    #[tokio::test]
    async fn a_store_of_another_user_removes_in_place() {
        let root = tempfile::tempdir().unwrap();
        let ops = Arc::new(FakeOps::default());
        let store = VmDiskStore::with_ops(root.path(), euid().wrapping_add(1), ops.clone());
        let dir = started(root.path(), ID_A);
        store.retire(ID_A).await.unwrap();
        assert!(!dir.exists());
        assert!(ops.events().is_empty());
        assert!(!root.path().join("vm-disks").join(".pool").exists());
        assert_eq!(store.reclaim().await, Reclaimed::default());
    }

    // The pool: a snapshot's root disk in a fake `disk/` subvolume, and the store's view of it.

    fn pool_source(data: &Path) -> (PathBuf, pool::Src) {
        let disk = data.join("snapshots").join("snap").join("disk");
        let src = ops::fake::make_subvolume(&disk);
        std::fs::write(disk.join(pool::ROOT_NAME), b"disk").unwrap();
        (disk.join(pool::ROOT_NAME), src)
    }

    /// A demand file for one entry per bucket of `src`, as a serve writes it, with no serve
    /// holding it: what a start reads its share from.
    fn demand_file(data: &Path, src: &pool::Src) {
        let pool = trash::pool_dir(&ops::RealOps, &data.join("vm-disks")).unwrap();
        std::fs::write(
            pool.join(format!("want-{}-{}", euid(), hex(src))),
            format!("{:020}\n", 1),
        )
        .unwrap();
    }

    /// The empty disk directory a start makes before it takes its disks.
    fn empty_vm_dir(data: &Path, id: &str) -> PathBuf {
        let dir = crate::paths::vm_disk_dir_under(data, id);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The pool entries (`.pool-*`, half-made ones included) in every bucket.
    fn pool_entries(data: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let Ok(buckets) = std::fs::read_dir(data.join("vm-disks")) else {
            return found;
        };
        for bucket in buckets.flatten() {
            if VmDiskStore::is_internal(&bucket.file_name()) {
                continue;
            }
            for entry in std::fs::read_dir(bucket.path()).unwrap().flatten() {
                if entry.file_name().to_string_lossy().starts_with(".pool-") {
                    found.push(entry.path());
                }
            }
        }
        found
    }

    fn owner(guard: &OwnerGuard) -> &pool::Guard {
        guard.inner.as_ref().expect("the source can be pooled")
    }

    /// The model invariant on a lent disk: it was snapshotted from the source asked for.
    fn assert_from(ops: &FakeOps, disk: &VmDisk, src: pool::Src) {
        let disks = disk.rootfs.parent().unwrap();
        assert_eq!(
            ops::SubvolumeOps::parent_uuid(ops, disks).unwrap(),
            src,
            "{} was not snapshotted from the source",
            disks.display()
        );
        assert!(disk.rootfs.is_file());
    }

    /// The start path makes no subvolume when an entry is ready: every snapshot the fake saw
    /// was the owner's, into a half-made entry.
    fn assert_only_the_owner_snapshots(ops: &FakeOps) {
        for event in ops.events() {
            if let ops::fake::Event::SnapBegin(dest) = event {
                let parent = dest.parent().unwrap().file_name().unwrap();
                assert!(
                    parent.to_string_lossy().starts_with(".pool-tmp-"),
                    "a snapshot outside the owner's batch: {}",
                    dest.display()
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_start_takes_a_ready_entry_and_makes_no_subvolume() {
        let root = tempfile::tempdir().unwrap();
        let (ops, store) = fake(root.path());
        let (source, src) = pool_source(root.path());
        let guard = store.serve_owner(Demand::new(&source, 256)).unwrap();
        owner(&guard).wait_passes(1);
        assert_eq!(
            pool_entries(root.path()).len(),
            256,
            "one entry in each bucket"
        );
        empty_vm_dir(root.path(), ID_A);
        let disk = store.take(ID_A, &source).await.unwrap();
        assert_eq!(disk.origin, Origin::Pooled);
        assert_from(&ops, &disk, src);
        assert_only_the_owner_snapshots(&ops);
        drop(guard);
    }

    /// Two starts in one bucket and one entry, with no owner: the rename is the claim, so one
    /// start gets the entry and the other does not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_starts_for_one_entry_one_takes_it() {
        let root = tempfile::tempdir().unwrap();
        let (ops, _) = fake(root.path());
        let (source, src) = pool_source(root.path());
        let other = another_id(ID_A, true);
        let bucket = crate::paths::vm_disk_dir_under(root.path(), ID_A)
            .parent()
            .unwrap()
            .to_path_buf();
        std::fs::create_dir_all(&bucket).unwrap();
        let entry = bucket.join(format!(".pool-{}-{}-0", euid(), hex(&src)));
        std::fs::create_dir(&entry).unwrap();
        ops::SubvolumeOps::snapshot(ops.as_ref(), source.parent().unwrap(), &entry.join("disks"))
            .unwrap();
        std::fs::rename(entry.join("disks/disk.raw"), entry.join("disks/rootfs.raw")).unwrap();
        demand_file(root.path(), &src);
        empty_vm_dir(root.path(), ID_A);
        empty_vm_dir(root.path(), &other);
        let takes = [ID_A.to_string(), other].map(|id| {
            let store = VmDiskStore::with_ops(root.path(), euid(), ops.clone());
            let source = source.clone();
            tokio::spawn(async move { store.take(&id, &source).await })
        });
        let mut pooled = 0;
        for take in takes {
            if let Ok(Ok(disk)) = take.await {
                if disk.origin == Origin::Pooled {
                    assert_from(&ops, &disk, src);
                    pooled += 1;
                }
            }
        }
        assert_eq!(pooled, 1, "one entry was lent {pooled} times");
    }

    fn hex(src: &pool::Src) -> String {
        src.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// An entry named for the source but snapshotted from another subvolume (a refill that
    /// raced a new generation) is never lent, and goes to the trash.
    #[tokio::test]
    async fn an_entry_not_snapshotted_from_the_source_is_never_lent() {
        let root = tempfile::tempdir().unwrap();
        let (ops, store) = fake(root.path());
        let (source, src) = pool_source(root.path());
        let stranger = root.path().join("snapshots").join("other").join("disk");
        ops::fake::make_subvolume(&stranger);
        std::fs::write(stranger.join(pool::ROOT_NAME), b"other").unwrap();
        let vm_dir = empty_vm_dir(root.path(), ID_A);
        let entry = vm_dir
            .parent()
            .unwrap()
            .join(format!(".pool-{}-{}-0", euid(), hex(&src)));
        std::fs::create_dir(&entry).unwrap();
        ops::SubvolumeOps::snapshot(ops.as_ref(), &stranger, &entry.join("disks")).unwrap();
        std::fs::rename(entry.join("disks/disk.raw"), entry.join("disks/rootfs.raw")).unwrap();
        demand_file(root.path(), &src);
        let taken = store.take(ID_A, &source).await;
        assert!(
            !taken
                .as_ref()
                .is_ok_and(|disk| disk.origin == Origin::Pooled),
            "an entry of another source was lent: {taken:?}"
        );
        assert!(!entry.exists(), "the wrong entry stayed in the pool");
        assert!(pool_entries(root.path()).is_empty());
        // RED BEFORE THE FIX (P12): the pool trashed the entry under a name outside the
        // drain's grammar, so no drain deleted it.
        let trashed = entry.with_file_name(trash::trash_name_of(entry.file_name().unwrap()));
        assert!(
            !trashed.exists(),
            "the entry a lend trashed was left to no drain: {}",
            trashed.display()
        );
    }

    /// A start that finds no ready entry asks the owner, which makes one for it: the start
    /// itself makes no subvolume.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_start_with_no_ready_entry_gets_one_the_owner_makes() {
        let root = tempfile::tempdir().unwrap();
        let (ops, store) = fake(root.path());
        let (source, src) = pool_source(root.path());
        let guard = store.serve_owner(Demand::new(&source, 1)).unwrap();
        owner(&guard).wait_passes(1);
        let vm_dir = empty_vm_dir(root.path(), ID_A);
        // Take the bucket's entry away behind the owner's back, so it counts the bucket full.
        for entry in pool_entries(root.path()) {
            if entry.parent() == vm_dir.parent() {
                std::fs::remove_dir_all(entry).unwrap();
            }
        }
        let disk = store.take(ID_A, &source).await.unwrap();
        assert_eq!(disk.origin, Origin::Queued);
        assert_from(&ops, &disk, src);
        assert_only_the_owner_snapshots(&ops);
        drop(guard);
    }

    /// A refill and a destroy never overlap: a retire while the owner's batch makes a
    /// snapshot leaves its directory to the owner's drain instead of destroying beside it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_refill_and_a_destroy_never_overlap() {
        let root = tempfile::tempdir().unwrap();
        let (ops, store) = fake(root.path());
        let (source, _) = pool_source(root.path());
        let dir = started(root.path(), ID_A);
        let (began, holding) = std::sync::mpsc::channel::<()>();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        *ops.hold_snapshot.lock().unwrap() = Some((began, wait));
        let guard = store.serve_owner(Demand::new(&source, 1)).unwrap();
        tokio::task::spawn_blocking(move || holding.recv().unwrap())
            .await
            .unwrap();
        store.retire(ID_A).await.unwrap();
        assert!(!dir.exists());
        let destroyed_beside = !ops.destroyed().is_empty();
        release.send(()).unwrap();
        owner(&guard).wait_passes(1);
        assert!(!destroyed_beside, "a destroy ran while a snapshot was made");
        ops.assert_refill_and_destroy_never_overlap();
        assert!(
            left_but_pool_entries(root.path()).is_empty(),
            "the owner's drain left the retired directory"
        );
        drop(guard);
    }

    /// The entries of a source whose `disk/` is replaced (a new generation, a new UUID) are
    /// deleted at the owner's next pass, and none is made for the old source again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_entries_of_a_replaced_source_are_deleted() {
        let root = tempfile::tempdir().unwrap();
        let (ops, store) = fake(root.path());
        let (source, _) = pool_source(root.path());
        let guard = store.serve_owner(Demand::new(&source, 256)).unwrap();
        owner(&guard).wait_passes(1);
        assert_eq!(pool_entries(root.path()).len(), 256);
        ops::fake::make_subvolume(source.parent().unwrap());
        owner(&guard).wait_passes(2);
        assert!(
            pool_entries(root.path()).is_empty(),
            "entries of the replaced source survived: {:?}",
            pool_entries(root.path())
        );
        assert_eq!(ops.destroyed().len(), 256);
        ops.assert_refill_and_destroy_never_overlap();
        drop(guard);
    }

    /// Dropping the last guard of a source ends its demand: the owner deletes its entries on
    /// its own thread, and leaves no marker for reclaim.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dropping_the_guard_deletes_its_entries() {
        let root = tempfile::tempdir().unwrap();
        let (ops, store) = fake(root.path());
        let (source, _) = pool_source(root.path());
        let guard = store.serve_owner(Demand::new(&source, 256)).unwrap();
        owner(&guard).wait_passes(1);
        let ended = owner(&guard).ended();
        drop(guard);
        ended.wait();
        assert!(pool_entries(root.path()).is_empty());
        assert_eq!(ops.destroyed().len(), 256);
        assert!(!root
            .path()
            .join(format!("vm-disks/.pool/pooled-{}", euid()))
            .exists());
        ops.assert_refill_and_destroy_never_overlap();
    }

    /// A reclaim with no owner deletes what a killed owner left, named by its marker, and
    /// marks each entry's bucket before the entry enters the trash.
    #[tokio::test]
    async fn reclaim_deletes_what_a_killed_owner_left() {
        let root = tempfile::tempdir().unwrap();
        let (ops, store) = fake(root.path());
        let (source, src) = pool_source(root.path());
        let vm_dir = empty_vm_dir(root.path(), ID_A);
        let entry = vm_dir
            .parent()
            .unwrap()
            .join(format!(".pool-{}-{}-0", euid(), hex(&src)));
        std::fs::create_dir(&entry).unwrap();
        ops::SubvolumeOps::snapshot(ops.as_ref(), source.parent().unwrap(), &entry.join("disks"))
            .unwrap();
        let pool = trash::pool_dir(ops.as_ref(), &root.path().join("vm-disks")).unwrap();
        std::fs::write(pool.join(format!("pooled-{}", euid())), b"").unwrap();
        ops.model(&root.path().join("vm-disks"));
        store.reclaim().await;
        assert!(
            pool_entries(root.path()).is_empty(),
            "the orphan entry was left"
        );
        assert!(!pool.join(format!("pooled-{}", euid())).exists());
        ops.assert_every_entry_was_marked();
    }

    /// A new owner deletes a half-made entry a killed owner left.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_new_owner_deletes_a_half_made_entry() {
        let root = tempfile::tempdir().unwrap();
        let (_, store) = fake(root.path());
        let (source, _) = pool_source(root.path());
        let bucket = root.path().join("vm-disks").join("07");
        let half = bucket.join(format!(".pool-tmp-{}-0", euid()));
        std::fs::create_dir_all(half.join("disks")).unwrap();
        let guard = store.serve_owner(Demand::new(&source, 256)).unwrap();
        owner(&guard).wait_passes(1);
        assert!(!half.exists());
        assert!(!bucket
            .join(format!(".trash-pool-tmp-{}-0", euid()))
            .exists());
        drop(guard);
    }

    /// A bucket the owner cannot list keeps the count it had: the refill does not read the
    /// failure as an empty bucket and make its entries again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_bucket_that_cannot_be_counted_is_not_filled_again() {
        let root = tempfile::tempdir().unwrap();
        let (ops, store) = fake(root.path());
        let (source, _) = pool_source(root.path());
        let guard = store.serve_owner(Demand::new(&source, 256)).unwrap();
        owner(&guard).wait_passes(1);
        let vm_disks = root.path().join("vm-disks");
        let bucket = vm_disks.join("3c");
        let in_bucket = || {
            pool_entries(root.path())
                .into_iter()
                .filter(|entry| entry.parent() == Some(bucket.as_path()))
                .count()
        };
        assert_eq!(in_bucket(), 1);
        *ops.fail_list.lock().unwrap() = Some((bucket.clone(), 0));
        let passes = owner(&guard).passes();
        pool::wake(
            &trash::pool_dir(ops.as_ref(), &vm_disks).unwrap(),
            euid(),
            0x3c,
        );
        owner(&guard).wait_passes(passes + 2);
        assert!(
            ops.fail_list.lock().unwrap().is_none(),
            "the owner did not count the bucket again"
        );
        assert_eq!(in_bucket(), 1, "the refill made the bucket's entry again");
        drop(guard);
    }

    /// A source that is not a snapshot's root disk in a subvolume starts no owner.
    #[test]
    fn a_source_that_cannot_be_pooled_starts_no_owner() {
        let root = tempfile::tempdir().unwrap();
        let (_, store) = fake(root.path());
        let plain = root.path().join("layer2.raw");
        std::fs::write(&plain, b"disk").unwrap();
        assert!(store
            .serve_owner(Demand::new(&plain, 256))
            .unwrap()
            .inner
            .is_none());
        let (source, _) = pool_source(root.path());
        assert!(store
            .serve_owner(Demand::new(&source, 0))
            .unwrap()
            .inner
            .is_none());
    }

    #[test]
    fn the_store_names_its_own_entries_internal() {
        for internal in [
            ".pool",
            ".trash-vm-0123456789abcdef0123456789abcdef",
            ".trash-pool-0123456789abcdef0123456789abcdef",
            ".pool-1000-0123456789abcdef0123456789abcdef-0",
            ".pool-0-0123456789abcdef0123456789abcdef-127",
            ".pool-tmp-1000-0123456789abcdef",
            ".trash-pool-1000-0123456789abcdef0123456789abcdef-3",
            ".trash-pool-tmp-1000-0123456789abcdef",
        ] {
            assert!(VmDiskStore::is_internal(OsStr::new(internal)), "{internal}");
        }
        // RED BEFORE THE FIX: every `.trash-` name was the store's own, so a directory a VM
        // was given under such a name was hidden from it and from every census.
        for vm in [
            ID_A,
            "3c",
            "vm-lockpair",
            ".mydisks",
            ".poolx",
            ".trash",
            ".trash-",
            ".trash-x",
            ".trash-mine",
            ".trash-vm-x",
            ".trash-vm-0123456789ABCDEF0123456789ABCDEF",
            ".trash-pool-1-2",
            ".trash-pool-0123456789abcdef0123456789abcdef0",
            // RED BEFORE THE FIX (P11): every `.pool-` name was the store's own.
            ".pool-",
            ".pool-mine",
            ".pool-1000-0123-0",
            ".pool-01000-0123456789abcdef0123456789abcdef-0",
            ".pool-1000-0123456789abcdef0123456789abcdef-128",
            ".pool-1000-0123456789abcdef0123456789abcdef-01",
            ".pool-1000-0123456789ABCDEF0123456789ABCDEF-0",
            ".pool-tmp-1000-0",
            ".pool-tmp-1000-0123456789abcdef0",
            ".trash-pool-1000-0123-0",
        ] {
            assert!(!VmDiskStore::is_internal(OsStr::new(vm)), "{vm}");
        }
    }

    /// The weekly cleanup, which cannot call [`VmDiskStore::is_internal`], removes the trash.
    /// (The teardown census keeps the same rule as `is_internal`, pinned by its own fixture,
    /// `test_only_the_stores_own_names_are_skipped`.)
    #[test]
    fn the_weekly_cleanup_removes_the_trash() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let weekly = std::fs::read_to_string(root.join(".github/workflows/weekly.yml")).unwrap();
        assert!(
            weekly.contains(&format!("/mnt/fcvm-btrfs/vm-disks/*/{}*", TRASH_PREFIX)),
            "weekly.yml no longer removes the trash"
        );
        assert!(
            weekly.contains("/mnt/fcvm-btrfs/vm-disks/*/.pool-*"),
            "weekly.yml no longer removes the pool's entries"
        );
    }
}
