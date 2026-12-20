//! The VM disk store: every VM's own disks, under `<data_dir>/vm-disks`.
//!
//! A VM's disk directory is `vm-disks/<bucket>/<vm_id>`, its disks in `disks/` there. The
//! rest of fcvm uses [`VmDiskStore`] and nothing else of this module:
//!
//! - [`VmDiskStore::take`] gives a starting VM its disks (`crate::commands`' start paths).
//! - [`VmDiskStore::retire`] takes a stopped VM's disks away (teardown, and reclaim's undo
//!   and orphan removal).
//! - [`VmDiskStore::reclaim`] deletes what earlier retires left (the reclaim sweep).
//! - [`ReadyDisk`] is the disk that a hold of a snapshot has ready for the next `take`.
//! - [`VmDiskStore::is_internal`] names what a scanner of `vm-disks` must skip.
//!
//! A retire removes the VM's disk directory in place, as teardown always has, so nothing is
//! left for a reclaim. How a retired directory is deleted is private to the module.

mod ready;

pub(crate) use ready::ReadyDisk;

use crate::storage::disk::Made;
use anyhow::Context;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// The directory in a VM's disk directory that holds its disks.
const DISKS: &str = "disks";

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
    /// A reflink copy that a hold of the snapshot had made before ([`ready`]).
    Ready,
}

impl Origin {
    /// The name logs and metrics carry.
    pub fn name(self) -> &'static str {
        match self {
            Origin::Snapshot => "snapshot",
            Origin::Reflink => "reflink",
            Origin::Ready => "ready",
        }
    }
}

/// What [`VmDiskStore::reclaim`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reclaimed {
    /// Retired disk directories deleted.
    pub deleted: usize,
    /// Retired disk directories that could not be deleted yet: the next retire or reclaim
    /// gets to them.
    pub left: usize,
    /// Places that could not be read: what they hold is not known, and the next retire or
    /// reclaim reads them again.
    pub unread: usize,
}

impl VmDiskStore {
    /// The store under `data_dir`, acted on for user `uid`. Opening does no I/O.
    ///
    /// `uid` is whose disk directories the store retires and reclaims. Every caller but the
    /// reclaim sweep passes this process's effective uid ([`crate::utils::effective_uid`]);
    /// the sweep passes the uid it reclaims for. Retiring in place is the same for every
    /// user, so nothing here reads it yet.
    pub fn open(data_dir: &Path, uid: u32) -> Self {
        let _ = uid;
        Self {
            data_dir: data_dir.to_path_buf(),
        }
    }

    /// Give VM `vm_id` its own copy-on-write disks in its disk directory, made from `source`,
    /// a disk image. `source` may be any path; when it is in a snapshot's disk subvolume the
    /// disks are one subvolume snapshot of that subvolume ([`Origin::Snapshot`]), and which
    /// subvolume that is, and whether it is still the one `source` was taken from, is this
    /// module's to establish, not the caller's. Otherwise, and when the snapshot is refused
    /// (a store that is not btrfs, or btrfs behind a FUSE map), the disk is reflinked
    /// ([`Origin::Reflink`]). A disk already there (a retried start) is returned as it is.
    ///
    /// Errors: no space, `source` missing, a reflink refused. The disk directory itself is the
    /// caller's to have made (`crate::paths::create_vm_disk_dir`). A `source` that is still
    /// arriving (`crate::storage::arrival`) is refused: this is the disk of a VM that boots, and
    /// only a restore checks that its VMM waits for the missing pieces.
    pub async fn take(&self, vm_id: &str, source: &Path) -> anyhow::Result<VmDisk> {
        crate::storage::arrival::ensure_whole(source, "boot a VM on it")?;
        self.take_with(vm_id, source, true, None, None).await
    }

    /// The disk of a VM restored from memory: like [`Self::take`], passing the snapshot's
    /// precomputed disk extent count (from `config.json`) so small-disk reflinks skip
    /// clone-time FIEMAP queries. A disk that is still arriving is moved to the VM. `ready_of` is
    /// the generation whose disk `source` is, when a hold keeps its memory: the VM then gets the
    /// copy that the hold has ready, if there is one ([`ready`]).
    pub async fn take_with_extents(
        &self,
        vm_id: &str,
        source: &Path,
        known_extents: Option<u64>,
        ready_of: Option<uuid::Uuid>,
    ) -> anyhow::Result<VmDisk> {
        self.take_with(vm_id, source, true, known_extents, ready_of)
            .await
    }

    /// Like [`Self::take`], but executes blocking disk operations inline on the
    /// calling thread instead of spawning Tokio blocking-pool threads.
    ///
    /// Intended for sequential single-VM restore paths (pooled-namespace and
    /// routed clones) where no other async task runs concurrently with disk
    /// creation.
    pub async fn take_inline(&self, vm_id: &str, source: &Path) -> anyhow::Result<VmDisk> {
        self.take_with(vm_id, source, false, None, None).await
    }

    /// Like [`Self::take_inline`], passing the snapshot's precomputed disk extent count.
    pub async fn take_inline_with_extents(
        &self,
        vm_id: &str,
        source: &Path,
        known_extents: Option<u64>,
        ready_of: Option<uuid::Uuid>,
    ) -> anyhow::Result<VmDisk> {
        self.take_with(vm_id, source, false, known_extents, ready_of)
            .await
    }

    async fn take_with(
        &self,
        vm_id: &str,
        source: &Path,
        offload_blocking: bool,
        known_extents: Option<u64>,
        ready_of: Option<uuid::Uuid>,
    ) -> anyhow::Result<VmDisk> {
        let dir = self.disk_dir(vm_id)?;
        let disks = dir.join(DISKS);
        if let Some(of) = ready_of {
            let rootfs = disks.join("rootfs.raw");
            let vm_disks = self.data_dir.join("vm-disks");
            let took = match rootfs.exists() {
                true => Ok(false),
                false => ready::take(&vm_disks, of, &rootfs).await,
            };
            match took {
                Ok(true) => {
                    let origin = Origin::Ready;
                    return Ok(VmDisk { rootfs, origin });
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(error = %format!("{error:#}"), "copying the disk: no ready one")
                }
            }
        }
        let (rootfs, made) = crate::storage::disk::DiskManager::new(
            vm_id.to_string(),
            source.to_path_buf(),
            disks.clone(),
        )
        .with_inline_blocking(!offload_blocking)
        .with_known_extents(known_extents)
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
                let check_snapshot = move || {
                    let ids = crate::storage::disk::subvolume_ids;
                    source_dir.is_some_and(|dir| {
                        crate::storage::disk::is_btrfs_subvolume(&disks)
                            && matches!(
                                (ids(&disks), ids(&dir)),
                                (Ok(made), Ok(from)) if made.parent_uuid == from.uuid
                            )
                    })
                };
                let snapshot = if offload_blocking {
                    tokio::task::spawn_blocking(check_snapshot)
                        .await
                        .context("the disk origin task")?
                } else {
                    check_snapshot()
                };
                if snapshot {
                    Origin::Snapshot
                } else {
                    Origin::Reflink
                }
            }
        };
        Ok(VmDisk { rootfs, origin })
    }

    /// Take VM `vm_id`'s disk directory away: removed in place, as teardown always has, with
    /// owner write given back to any directory that lost it first
    /// ([`crate::storage::disk_dir::make_removable`]).
    ///
    /// Errors when the directory cannot be removed. A directory already gone is not an error.
    pub async fn retire(&self, vm_id: &str) -> anyhow::Result<()> {
        let dir = self.disk_dir(vm_id)?;
        crate::storage::disk_dir::make_removable(&dir);
        match std::fs::remove_dir_all(&dir) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
        .with_context(|| format!("removing VM directory {}", dir.display()))
    }

    /// Delete what earlier retires of this user left. A retire removes in place and leaves
    /// nothing, so this deletes nothing.
    pub async fn reclaim(&self) -> Reclaimed {
        Reclaimed::default()
    }

    /// Whether `name`, an entry of `vm-disks` or of one of its buckets, is one of the names
    /// the store keeps for itself, exactly: `.pool`, a retired disk directory
    /// (`.trash-vm-` and 32 lowercase hex digits) and a staging name of `.pool`
    /// (`.trash-pool-` and 32 lowercase hex digits). Every scanner of `vm-disks` skips the
    /// directories this accepts; any other name, dot names and other `.trash-` names
    /// included, may be something a VM was given (a `--disk` under `vm-disks`).
    pub fn is_internal(name: &OsStr) -> bool {
        name == OsStr::new(POOL_DIR) || retired_vm_id(name).is_some() || is_pool_staging(name)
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
    use super::*;

    const ID_A: &str = "vm-0123456789abcdef0123456789abcdef";

    fn euid() -> u32 {
        crate::utils::effective_uid()
    }

    /// The disk directory of `id` under `data`, with a disk and a log, as a start leaves it.
    fn started(data: &Path, id: &str) -> PathBuf {
        let dir = crate::paths::vm_disk_dir_under(data, id);
        std::fs::create_dir_all(dir.join("disks")).unwrap();
        std::fs::write(dir.join("disks").join("rootfs.raw"), b"disk").unwrap();
        std::fs::write(dir.join("console.log"), b"log").unwrap();
        dir
    }

    #[tokio::test]
    async fn retiring_removes_the_directory() {
        let root = tempfile::tempdir().unwrap();
        let store = VmDiskStore::open(root.path(), euid());
        let dir = started(root.path(), ID_A);
        store.retire(ID_A).await.unwrap();
        assert!(!dir.exists());
        assert!(
            dir.parent().unwrap().exists(),
            "the bucket went with the directory"
        );
        // Gone already: not an error.
        store.retire(ID_A).await.unwrap();
        assert_eq!(store.reclaim().await, Reclaimed::default());
    }

    #[tokio::test]
    async fn an_id_that_is_no_vm_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let store = VmDiskStore::open(root.path(), euid());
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

    /// A VM that boots on a disk still arriving would read zeros for what is missing: its VMM was
    /// never asked whether it waits. Nothing is moved, so a restore can still take the disk.
    #[tokio::test]
    async fn a_boot_does_not_take_a_disk_that_is_still_arriving() {
        let root = tempfile::tempdir().unwrap();
        let store = VmDiskStore::open(root.path(), euid());
        let source = root.path().join("disk.raw");
        std::fs::write(&source, "disk").unwrap();
        std::fs::write(crate::storage::arrival::table_of(&source), "table").unwrap();
        let error = store.take(ID_A, &source).await.unwrap_err().to_string();
        assert!(error.contains("still arriving"), "{error}");
        assert!(source.exists());
        store
            .take_with_extents(ID_A, &source, None, None)
            .await
            .expect("a restore takes it");
        assert!(!source.exists());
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
        std::fs::create_dir_all(crate::paths::vm_disk_dir_under(root.path(), ID_A).join(DISKS))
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

    #[test]
    fn the_store_names_its_own_entries_internal() {
        for internal in [
            ".pool",
            ".trash-vm-0123456789abcdef0123456789abcdef",
            ".trash-pool-0123456789abcdef0123456789abcdef",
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
        ] {
            assert!(!VmDiskStore::is_internal(OsStr::new(vm)), "{vm}");
        }
    }
}
