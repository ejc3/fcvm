//! The store of `--pmem` images: one immutable copy of each image generation under
//! `<data_dir>/pmem`, which is the file Firecracker maps.
//!
//! A VM, a snapshot or a clone never maps the image the user named. `podman run` copies
//! it here first, and every VM and snapshot of that generation maps the copy, so a later
//! write to the user's file reaches none of them and the next run copies the new
//! generation.
//!
//! An entry is `<data_dir>/pmem/<64 hex>.img`, named by sha256 over a domain tag, the uid it
//! belongs to and the digest of the image's bytes (`content_digest`), so two paths that hold
//! the same bytes, and an image touched without changing a byte, map one entry and get one
//! snapshot key. The uid keeps two users of one data_dir from publishing under one name an
//! entry only one of them can use. An entry appears only through `link(temp, entry)` and is
//! never replaced, renamed, linked again or opened for writing; it is mode 0400 and owned by
//! the invoking user. A run uses an entry, one it publishes or finds and one a snapshot it
//! restores names, only when the entry belongs to the run's own uid or, under sudo, to the
//! invoking user with that user's group or the run's (`check_entry_owner`): those are the
//! owners whose mode 0400 file Firecracker can open inside a VM's holder namespace, under
//! sudo too. Any other entry (in a data_dir two users share, the other user's) is refused
//! instead of handed to Firecracker. Nothing deletes entries yet.
//!
//! Hashing reads every data block of the image, so the store also keeps
//! `<data_dir>/pmem/<64 hex>.source`, a symlink named by sha256 over a domain tag, the uid,
//! the image's canonical path and its identity from `fstat` (inode, length, modification and
//! change time, `storage::pmem::image_identity`), pointing at the entry that holds those
//! bytes. A run whose image still has a recorded identity uses that entry without reading
//! the image. A symlink is replaced, never edited, and one that points at a missing entry is
//! ignored.
//!
//! A copy is published only if it is consistent. Ingest takes a read lease on the image
//! (`F_SETLEASE`, `F_RDLCK`) before it reads the identity, hashes and copies, and checks the
//! lease after. The kernel refuses the lease while any process has the image open for
//! writing, a writable shared mapping included, and breaks it when one opens it, so a copy
//! is published only if no process could write the image while it was hashed and copied.
//! Every write needs such an open, so this holds whatever the timestamp granularity. A
//! writer that opens the image meanwhile waits for the copy to finish, up to the kernel's
//! lease break time (`/proc/sys/fs/lease-break-time`, 45 s by default), after which the
//! kernel removes the lease and the check refuses the copy. The kernel grants a lease only
//! to the image's owner or a process with `CAP_LEASE` (root, so a run under sudo), and only
//! on a filesystem that supports leases. Without one the image is copied only from a
//! filesystem that cannot write it (squashfs, iso9660, erofs, cramfs, romfs); anything else
//! is refused with what to do instead.
//!
//! A recorded identity stands for the bytes only while every write to the image changes it.
//! A write after the lease changes the change time unless it lands in the same timestamp
//! tick as the image's last change, which a kernel or filesystem without multigrain
//! timestamps allows. So the symlink is recorded only when the image's change time is at
//! least `IDENTITY_SETTLE` (2 s, above every Linux filesystem's change-time granularity)
//! older than the coarse realtime clock read while the lease is held: any later write gets
//! a change time at least that clock's value truncated to the granularity, so it cannot
//! repeat the recorded one. An image changed more recently is copied and used, and the next
//! run hashes it again. Setting the realtime clock back by about 2 s or more can let a
//! later write repeat a recorded change time; nothing in the store detects that.
//!
//! `snapshot import` publishes an entry from the bytes an archive carries, with no image on
//! this host to read them from (`begin_stream_ingest`). The bytes are written into a temp
//! under the same lock, hashed with the same digest as they arrive, and published by the
//! same steps, so the entry is the one a `--pmem` run of those bytes by the same user would
//! have published. There is no image whose identity could be recorded, so no source symlink
//! is made, and the first run of such an image on this host hashes it and finds the entry.
//!
//! fcvm refuses an image on tmpfs, ramfs and hugetlbfs, where a write through a shared
//! mapping changes no timestamp, on FUSE, NFS, SMB and 9p, where the kernel serves the size
//! and times from a cache that a write through another mount or client need not update and
//! a lease does not reach another client, and on overlayfs, whose statfs type does not name
//! the layer that holds the file, which can be tmpfs or a network filesystem. Those are the
//! filesystems it recognizes; an image on another one with the same problem (Ceph, AFS,
//! Lustre, GPFS) is copied, and a write by another client can be missed.
//!
//! The store is per data_dir, like the snapshots that will reference its entries: flock
//! is authoritative only within one kernel, and assets_dir is shared across nesting
//! levels over fuse-pipe. Ingest holds `.lock` shared from creating its temp until it
//! removes it, so a collector that takes it exclusively can remove `tmp/*` safely. An
//! ingest that is killed leaves its temp in `tmp/`, and the next sweep removes it
//! (`collect_abandoned_temps`); nothing removes entries yet.
//!
//! A run opens the store directory and `tmp` once, refusing a symlink or another file in
//! place of either, and reaches everything it creates, links, removes or locks there
//! through those descriptors. Under sudo, root works in a directory a user owns, where a
//! name can be replaced between two lookups of a path, so a path would let that user send
//! root's writes and ownership changes anywhere. A run hands the invoking user only the
//! directories and the lock file it created itself, and a directory only after checking
//! through its descriptor that it is still the one the run's mkdirat made. Under sudo a new
//! directory is made under a temporary name and renamed onto its own only once fstat shows
//! it belongs to the invoking user with its final mode, so a rootless run of that user never
//! finds one that root still owns.

use anyhow::{anyhow, bail, ensure, Context, Result};
use nix::errno::Errno;
use nix::fcntl::{AtFlags, Flock, FlockArg, OFlag, RenameFlags};
use nix::sys::stat::Mode;
use nix::sys::statfs::FsType;
use nix::unistd::{UnlinkatFlags, User};
use sha2::{Digest, Sha256};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use tracing::{debug, info, warn};

use crate::state::types::PmemDevice;
use crate::storage::inode_flags::match_nodatacow;
#[cfg(test)]
use crate::storage::inode_flags::{inode_flags, set_inode_flags, FS_NOCOW_FL};

/// Domain tag hashed ahead of an entry's owner and content digest, so a change to how
/// entries are named changes every name.
const ENTRY_DOMAIN: &[u8] = b"fcvm-pmem-content-v1";

/// Domain tag hashed ahead of a source symlink's owner, path and identity.
const SOURCE_DOMAIN: &[u8] = b"fcvm-pmem-source-v1";

/// Domain tag of `content_digest`.
const CONTENT_DOMAIN: &[u8] = b"fcvm-pmem-bytes-v1";

/// How much older than the coarse realtime clock an image's change time must be for its
/// identity to be recorded (module doc). Every Linux filesystem keeps change times at a
/// granularity of at most this.
const IDENTITY_SETTLE: std::time::Duration = std::time::Duration::from_secs(2);

/// `content_digest` hashes the image in segments of this many bytes, in parallel.
const HASH_SEGMENT: u64 = 64 << 20;

/// At most this many threads hash one image.
const HASH_THREADS: usize = 8;

/// `F_SETSIG` from linux/fcntl.h, which libc exports only for some targets.
const F_SETSIG: libc::c_int = 10;

/// The signal the kernel sends ingest when a writer breaks its lease. The default, SIGIO,
/// terminates the process. SIGURG is ignored unless a handler is installed, and ingest
/// learns of a break from `F_GETLEASE`, not from the signal.
const LEASE_BREAK_SIGNAL: libc::c_int = libc::SIGURG;

/// Filesystems with no write path, statfs magic and name: an image on one is copied without
/// a lease when the kernel grants none.
const READ_ONLY_FILESYSTEMS: &[(FsType, &str)] = &[
    (FsType(0x7371_7368), "squashfs"),
    (FsType(0x9660), "iso9660"),
    (FsType(0xe0f5_e1e2), "erofs"),
    (FsType(0x28cd_3d45), "cramfs"),
    (FsType(0x7275), "romfs"),
];

/// Mode of every published entry: the owner reads it, nobody writes it. Firecracker opens
/// a read-only pmem file without write access and maps it PROT_READ, so read is all it
/// needs; a private image stays private on the shared default data_dir.
const ENTRY_MODE: u32 = 0o400;

/// Mode a store directory is created with. Only its owner can write it, so nobody else can
/// have moved a directory with this mode into place, and the umask's group and other bits
/// do not change it. `finish_created_dir` then gives it the mode a plain mkdir would.
const CREATED_DIR_MODE: u32 = 0o700;

/// The setgid bit, which a directory inherits from a setgid parent.
const SETGID: u32 = libc::S_ISGID;

/// Statfs magics from linux/magic.h that libc does not export.
const RAMFS_MAGIC: FsType = FsType(0x8584_58f6);
const SMB2_MAGIC_NUMBER: FsType = FsType(0xfe53_4d42);
const CIFS_MAGIC_NUMBER: FsType = FsType(0xff53_4d42);
const V9FS_MAGIC: FsType = FsType(0x0102_1997);

/// A write through a shared mapping changes no timestamp on these, even after an fsync.
const MEMORY_REASON: &str =
    "a write through a shared mapping there changes no timestamp, even after an fsync";
/// The kernel serves a FUSE file's size and times from what it cached, and keeps the
/// change time of a regular file local: fcvm's own writeback-cache mounts keep the size
/// and modification time a guest first saw.
const FUSE_REASON: &str = "the kernel serves a FUSE file's size and times from its cache, so \
                           a write through another mount or by the filesystem's server need \
                           not change them";
/// A network client caches attributes, so another client's write can be invisible.
const NETWORK_REASON: &str = "a client caches the file's attributes, so a write by another \
                              client need not change the size and times fcvm reads";
/// statfs on an overlayfs file reports overlayfs, so fcvm cannot check the layer under it.
const OVERLAY_REASON: &str = "statfs reports overlayfs, not the layer that holds the file, \
                              and that layer can be tmpfs or a network filesystem";

/// Filesystems fcvm recognizes whose timestamps cannot show it a write to an image, or that
/// hide the filesystem that holds it: statfs magic, name and why. FUSE_SUPER_MAGIC also
/// covers fuseblk and virtiofs. Others with the same problem (Ceph, AFS, Lustre, GPFS) are
/// not listed and pass.
const UNVERIFIABLE_FILESYSTEMS: &[(FsType, &str, &str)] = &[
    (nix::sys::statfs::TMPFS_MAGIC, "tmpfs", MEMORY_REASON),
    (RAMFS_MAGIC, "ramfs", MEMORY_REASON),
    (
        nix::sys::statfs::HUGETLBFS_MAGIC,
        "hugetlbfs",
        MEMORY_REASON,
    ),
    (nix::sys::statfs::FUSE_SUPER_MAGIC, "FUSE", FUSE_REASON),
    (nix::sys::statfs::NFS_SUPER_MAGIC, "NFS", NETWORK_REASON),
    (nix::sys::statfs::SMB_SUPER_MAGIC, "SMB", NETWORK_REASON),
    (SMB2_MAGIC_NUMBER, "SMB2", NETWORK_REASON),
    (CIFS_MAGIC_NUMBER, "CIFS", NETWORK_REASON),
    (V9FS_MAGIC, "9p", NETWORK_REASON),
    (
        nix::sys::statfs::OVERLAYFS_SUPER_MAGIC,
        "overlayfs",
        OVERLAY_REASON,
    ),
];

/// How a temp got the image's bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CopyMethod {
    /// FICLONE: the entry shares the source's extents until the source is rewritten.
    Reflink,
    /// pread/pwrite over the source's data runs, so holes stay holes.
    Bytes,
}

/// The pmem image store of one data_dir.
#[derive(Debug)]
pub struct PmemStore {
    /// `<data_dir>/pmem`, canonical, so an entry is recognized by its parent directory
    /// whatever symlinks the configured data_dir goes through.
    dir: PathBuf,
    /// The store directory, opened without following a symlink.
    pmem: File,
    /// `tmp` under the store directory, opened the same way.
    tmp: File,
    /// The user who ran fcvm under sudo: what the store creates is handed to them, and this
    /// run can use their entries (`check_entry_owner`).
    invoker: Option<User>,
}

impl PmemStore {
    /// Open the store under `data_dir`, creating it and its `tmp` directory if needed and
    /// refusing a symlink or another file in place of either, and a directory that took the
    /// place of one it created. A directory that was already there is used as it is and
    /// keeps its owner.
    ///
    /// Run as root under sudo, it hands the directories it creates to the invoking user, as
    /// the other stores do, so a later rootless run of that user can still create its temps
    /// there. Each is made under a temporary name, checked, given its final mode and handed
    /// over, and renamed onto its own name only once fstat shows it is the invoker's; the
    /// store directory gets its `tmp` before that. A rootless run racing this one therefore
    /// finds either nothing or a directory it can use. When another run publishes a
    /// directory first, this run removes its own and opens that one, and it removes its own
    /// too when any other step fails, unless the directory fails the check or cannot be
    /// opened. A crash in between leaves an empty directory
    /// under the temporary name, which nothing removes.
    ///
    /// Each directory it opens, one it creates or publishes and one it finds, is synced into
    /// the directory that holds it before it returns, so a host crash cannot remove the store,
    /// or its `tmp`, while a snapshot that names an entry in it survives. A directory another
    /// run made a moment earlier may not be synced yet.
    ///
    /// The rename uses RENAME_NOREPLACE, which the Linux NFS client refuses with EINVAL and a
    /// FUSE server without RENAME2 cannot do, and the hand-over needs a filesystem where root
    /// can chown. Where either is missing, a run under sudo cannot create the store: one run
    /// without sudo, with the same data_dir, creates its directories in place, and later runs
    /// under sudo use them. Root without a sudo invoker makes them for the owner of the data
    /// directory (`make_for_owner`). Any other run without sudo hands nothing over and
    /// creates the directories at their own names.
    pub fn open(data_dir: &Path) -> Result<Self> {
        Self::open_with(data_dir, crate::setup::sudo_invoker(), CreateSteps::REAL)
    }

    /// `open` for the sudo invoker `invoker`, calling `steps` while it creates directories.
    fn open_with(data_dir: &Path, invoker: Option<&User>, steps: CreateSteps<'_>) -> Result<Self> {
        crate::paths::ensure_data_dir(data_dir)
            .with_context(|| format!("creating data directory {}", data_dir.display()))?;
        let data = open_data_dir(data_dir)?
            .with_context(|| format!("data directory {} vanished", data_dir.display()))?;
        let pmem_path = data_dir.join("pmem");
        if invoker.is_none() {
            make_for_owner(&data, "pmem", &pmem_path)?;
        }
        // A store directory this call creates gets its tmp before it is published.
        let (pmem, _) =
            open_or_create_dir(&data, "pmem", &pmem_path, invoker, steps, |pmem, at| {
                open_or_create_dir(pmem, "tmp", &at.join("tmp"), invoker, steps, leave_empty)
                    .map(drop)
            })?;
        // tmp is opened by name either way: a store directory this call did not create can
        // still lack it, because another run created that directory in place and has not
        // made its tmp yet.
        let tmp_path = pmem_path.join("tmp");
        if invoker.is_none() {
            make_for_owner(&pmem, "tmp", &tmp_path)?;
        }
        let (tmp, _) = open_or_create_dir(&pmem, "tmp", &tmp_path, invoker, steps, leave_empty)?;
        let dir = canonical_store_dir(data_dir, &pmem, Some(&tmp))?;
        Ok(Self {
            dir,
            pmem,
            tmp,
            invoker: invoker.cloned(),
        })
    }

    /// The canonical path of the store directory under `data_dir`, or `None` when there is
    /// none. Creates nothing, so a restore check leaves a data_dir without a store as it
    /// found it. A symlink or another file in its place is refused, as `open` refuses it.
    pub fn existing_dir(data_dir: &Path) -> Result<Option<PathBuf>> {
        let Some(data) = open_data_dir(data_dir)? else {
            return Ok(None);
        };
        let Some(pmem) = open_existing_dir(&data, "pmem", &data_dir.join("pmem"))? else {
            return Ok(None);
        };
        canonical_store_dir(data_dir, &pmem, None).map(Some)
    }

    /// The store directory, canonical.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The uid a store entry this run publishes belongs to: the sudo invoker's, to whom it is
    /// handed, or this run's real uid. It is part of every name, so two users of one data_dir
    /// never publish under one name an entry only one of them can use.
    fn owner(&self) -> u32 {
        owner_of_run(self.invoker.as_ref())
    }

    /// The name of the entry that holds the bytes whose digest is `digest` (`content_digest`).
    fn entry_name(&self, digest: &[u8; 32]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(ENTRY_DOMAIN);
        hasher.update(self.owner().to_le_bytes());
        hasher.update(digest);
        format!("{}.img", hex::encode(hasher.finalize()))
    }

    /// The name of the symlink that records which entry holds the image at `source` (a
    /// canonical path) while it has the identity `identity` (`storage::pmem::image_identity`).
    fn source_name(&self, source: &Path, identity: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(SOURCE_DOMAIN);
        hasher.update(self.owner().to_le_bytes());
        hasher.update(source.as_os_str().as_bytes());
        hasher.update([0u8]);
        hasher.update(identity.as_bytes());
        format!("{}.source", hex::encode(hasher.finalize()))
    }

    /// Whether `path` names an entry of this store (`is_entry_of`).
    pub fn is_entry(&self, path: &Path) -> bool {
        is_entry_of(&self.dir, path)
    }

    /// The path Firecracker is given for `device`: its store entry. Anything outside the
    /// store is refused, so a VM never maps the file the user named.
    pub fn attach_path(&self, device: &PmemDevice) -> Result<PathBuf> {
        let path = PathBuf::from(&device.path);
        ensure!(
            self.is_entry(&path),
            "refusing to attach pmem image {} (from {}, mounted at {}): it is not an entry of \
             the pmem image store {}",
            device.path,
            device.source,
            device.mount_path,
            self.dir.display()
        );
        Ok(path)
    }

    /// Check that an existing entry is what this store publishes: a regular file, mode
    /// 0400, of the image's length, owned by a user whose entry Firecracker can open
    /// (`check_entry_owner`), and readable by this process. Anything else is refused and
    /// left alone, since a snapshot may name that inode. An entry another user published
    /// under a shared data_dir is refused here, under sudo too: root could read it, but
    /// Firecracker in a VM's holder namespace could not.
    pub fn check_entry(&self, entry: &Path, len: Option<u64>) -> Result<std::fs::Metadata> {
        check_entry_in(&self.dir, self.invoker.as_ref(), entry, len)
    }

    /// Return the entry holding the image at `source` (a canonical path) as it is now. An
    /// image whose identity a source symlink records maps that entry without being read.
    /// Any other is hashed and, unless an entry already holds its bytes, copied into the
    /// store, both under a read lease (module doc). The store directory is synced before the
    /// entry is returned, one this run published or one it found, so a host crash cannot
    /// remove an entry a VM or a snapshot of this run names.
    pub fn ingest(&self, source: &Path) -> Result<PathBuf> {
        self.ingest_with(source, || Ok(()), &sync_parent, &coarse_realtime)
    }

    /// `ingest`, running `after_copy` once the image is hashed and copied (or its entry
    /// found), before the lease is checked, syncing the store directory through `sync`
    /// (`SyncStep`) and reading the coarse realtime clock through `clock`.
    fn ingest_with(
        &self,
        source: &Path,
        after_copy: impl FnOnce() -> Result<()>,
        sync: SyncStep<'_>,
        clock: &dyn Fn() -> std::time::Duration,
    ) -> Result<PathBuf> {
        let started = std::time::Instant::now();
        // O_NONBLOCK keeps a FIFO named by mistake from blocking the open; it has no
        // effect on a regular file, and anything else is refused below.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(source)
            .with_context(|| format!("opening --pmem image {}", source.display()))?;
        refuse_unverifiable_filesystem(&file, source)?;
        let seen = file
            .metadata()
            .with_context(|| format!("reading --pmem image {}", source.display()))?;
        crate::storage::pmem::check_image_metadata(&seen, source)?;
        if let Some(entry) = self.find_by_identity(source, &seen)? {
            // Another run links an entry before it syncs the store directory, so the name
            // found here need not survive a crash yet.
            make_name_durable(sync, &self.pmem, &entry)?;
            info!(
                source = %source.display(),
                entry = %entry.display(),
                "using the pmem store's copy of this image, found by its file identity"
            );
            return Ok(entry);
        }

        let lease = ReadLease::take(&file, source)?;
        let before = file
            .metadata()
            .with_context(|| format!("reading --pmem image {}", source.display()))?;
        crate::storage::pmem::check_image_metadata(&before, source)?;
        let identity = crate::storage::pmem::image_identity(&before);
        let hashing = std::time::Instant::now();
        let digest = content_digest(&file, before.len())
            .with_context(|| format!("hashing --pmem image {}", source.display()))?;
        let hash_ms = hashing.elapsed().as_millis() as u64;
        let name = self.entry_name(&digest);
        let entry = self.dir.join(&name);
        let _lock = self.lock_shared()?;
        let copied = if std::fs::symlink_metadata(&entry).is_ok() {
            self.check_entry(&entry, Some(before.len()))?;
            None
        } else {
            let temp = TempFile::create(&self.tmp, &self.dir.join("tmp"))?;
            let method = copy_image(&file, &temp.file, before.len()).with_context(|| {
                format!(
                    "copying --pmem image {} into {}",
                    source.display(),
                    temp.path.display()
                )
            })?;
            Some((temp, method))
        };
        after_copy()?;
        // Any write from here on gets a change time no earlier than this reading, truncated.
        let now = clock();
        if let Some(lease) = &lease {
            lease.check(source)?;
        }
        let after = file
            .metadata()
            .with_context(|| format!("reading --pmem image {}", source.display()))?;
        let identity_after = crate::storage::pmem::image_identity(&after);
        ensure!(
            identity_after == identity,
            "--pmem image {} changed while fcvm copied it (inode:length:mtime:ctime {identity} \
             then, {identity_after} now); stop changing it and run again",
            source.display()
        );
        drop(lease);

        let method = match copied {
            Some((temp, method)) => {
                self.publish(&temp, &name, &entry, before.len())?;
                make_name_durable(sync, &self.pmem, &entry)?;
                drop(temp);
                Some(method)
            }
            None => {
                make_name_durable(sync, &self.pmem, &entry)?;
                None
            }
        };
        let index = identity_is_settled(&before, now).then(|| {
            let index = self.source_name(source, &identity);
            match self.record_source(&index, &name) {
                Ok(()) => Some(self.dir.join(index)),
                Err(error) => {
                    warn!(
                        source = %source.display(),
                        entry = %entry.display(),
                        error = format!("{error:#}"),
                        "could not record which pmem store entry holds this image; the next \
                         run hashes it again"
                    );
                    None
                }
            }
        });
        let index = index.flatten();
        if index.is_none() {
            debug!(
                source = %source.display(),
                "the image changed too recently for its identity to stand for its bytes, so \
                 the next run hashes it again"
            );
        }
        let allocated = std::fs::metadata(&entry)
            .map(|m| m.blocks() * 512)
            .unwrap_or(0);
        let index = index
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        match method {
            Some(method) => info!(
                source = %source.display(),
                entry = %entry.display(),
                index = %index,
                method = ?method,
                bytes = before.len(),
                allocated,
                hash_ms,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "copied --pmem image into the pmem store"
            ),
            None => info!(
                source = %source.display(),
                entry = %entry.display(),
                index = %index,
                bytes = before.len(),
                hash_ms,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "using the pmem store's copy of these bytes"
            ),
        }
        Ok(entry)
    }

    /// The entry a source symlink records for `source` with the identity of `metadata`, or
    /// `None` when there is no symlink or its entry is gone. A symlink that points at
    /// anything but an entry name is refused, and so is an entry `check_entry` refuses.
    fn find_by_identity(
        &self,
        source: &Path,
        metadata: &std::fs::Metadata,
    ) -> Result<Option<PathBuf>> {
        let identity = crate::storage::pmem::image_identity(metadata);
        let name = self.source_name(source, &identity);
        let index = self.dir.join(&name);
        let target = match nix::fcntl::readlinkat(&self.pmem, name.as_str()) {
            Ok(target) => target,
            Err(Errno::ENOENT) => return Ok(None),
            Err(Errno::EINVAL) => bail!(
                "{} is not a symlink, so fcvm did not make it; remove it and run again",
                index.display()
            ),
            Err(errno) => {
                return Err(errno).with_context(|| format!("reading {}", index.display()))
            }
        };
        let entry = self.dir.join(&target);
        ensure!(
            self.is_entry(&entry),
            "{} points at {target:?}, which is not an entry of the pmem image store {}, so fcvm \
             did not make it; remove it and run again",
            index.display(),
            self.dir.display()
        );
        match std::fs::symlink_metadata(&entry) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("reading pmem store entry {}", entry.display()))
            }
        }
        self.check_entry(&entry, Some(metadata.len()))?;
        Ok(Some(entry))
    }

    /// Point the source symlink `index` at the entry `entry_name`, replacing any symlink
    /// there. The symlink is made in `tmp` and renamed into place, so a reader finds the old
    /// target or the new one. The caller holds `.lock` shared, so a collector does not remove
    /// it from `tmp` meanwhile. Under sudo it stays root's: handing a name over takes a
    /// chown by name in a directory the invoker can write, which the invoker could point at
    /// another file, and the invoker reads root's symlink as well as their own.
    fn record_source(&self, index: &str, entry_name: &str) -> Result<()> {
        let temp = format!("{}.source", uuid::Uuid::new_v4().simple());
        let temp_path = self.dir.join("tmp").join(&temp);
        nix::unistd::symlinkat(entry_name, &self.tmp, temp.as_str())
            .with_context(|| format!("creating {}", temp_path.display()))?;
        if let Err(errno) = nix::fcntl::renameat(&self.tmp, temp.as_str(), &self.pmem, index) {
            let _ = nix::unistd::unlinkat(&self.tmp, temp.as_str(), UnlinkatFlags::NoRemoveDir);
            return Err(errno).with_context(|| {
                format!(
                    "renaming {} onto {}",
                    temp_path.display(),
                    self.dir.join(index).display()
                )
            });
        }
        Ok(())
    }

    /// Publish the temp `temp`, holding a copy of `len` bytes, as the entry `name` at `entry`:
    /// make it read-only, hand it to the invoker, sync it and link it into place. When another
    /// run published those bytes first, its inode is used and never replaced.
    fn publish(&self, temp: &TempFile<'_>, name: &str, entry: &Path, len: u64) -> Result<()> {
        let out = &temp.file;
        out.set_permissions(std::fs::Permissions::from_mode(ENTRY_MODE))
            .with_context(|| format!("making {} read-only", temp.path.display()))?;
        crate::setup::give_store_fd_to(out, &temp.path, self.invoker.as_ref());
        out.sync_all()
            .with_context(|| format!("syncing {}", temp.path.display()))?;
        match nix::unistd::linkat(
            &self.tmp,
            temp.name.as_str(),
            &self.pmem,
            name,
            AtFlags::empty(),
        ) {
            Ok(()) => Ok(()),
            // The caller's sync makes the other run's name durable, which that run may not
            // have done yet.
            Err(Errno::EEXIST) => self.check_entry(entry, Some(len)).map(drop),
            Err(errno) => Err(errno).with_context(|| format!("publishing {}", entry.display())),
        }
    }

    /// Hold `.lock` shared. Ingest holds it from creating its temp until it removes it.
    fn lock_shared(&self) -> Result<Flock<File>> {
        let path = self.dir.join(".lock");
        let (file, created) = open_lock(&self.pmem, &path)?;
        if created {
            crate::setup::give_store_fd_to(&file, &path, self.invoker.as_ref());
        }
        Flock::lock(file, FlockArg::LockShared)
            .map_err(|(_, errno)| errno)
            .with_context(|| format!("locking {}", path.display()))
    }

    /// Start an entry of `len` bytes whose bytes arrive as a stream, with no image on this
    /// host to copy them from (`snapshot import`). The caller gives the pieces to
    /// [`StreamIngest::write_at`] and ends with [`StreamIngest::finish_as`] and
    /// [`PmemStore::publish_staged`].
    ///
    /// The temp and the lock are `ingest`'s: a temp under `tmp/`, made with `.lock` held
    /// shared, which is held until the temp is removed. A stream that is dropped removes its
    /// temp, and one whose process is killed leaves it to `collect_abandoned_temps`.
    pub(crate) fn begin_stream_ingest(&self, len: u64) -> Result<StreamIngest<'_>> {
        ensure!(
            len > 0 && len.is_multiple_of(crate::storage::pmem::PMEM_ALIGNMENT),
            "a pmem image is a non-empty multiple of 2 MiB, and this one is {len} bytes"
        );
        let lock = self.lock_shared()?;
        let temp = TempFile::create(&self.tmp, &self.dir.join("tmp"))?;
        Ok(StreamIngest {
            store: self,
            temp,
            _lock: lock,
            len,
            digest: StreamDigest::new(len),
        })
    }

    /// Publish a staged entry as `ingest` publishes a copy: read-only, handed to the invoker,
    /// synced, linked into place, and the store directory synced. When another run published
    /// those bytes first, its inode is kept and the staged copy is removed.
    pub(crate) fn publish_staged(&self, staged: StagedEntry<'_>) -> Result<PublishedEntry> {
        let staged_inode = staged
            .temp
            .file
            .metadata()
            .with_context(|| format!("reading {}", staged.temp.path.display()))?
            .ino();
        self.publish(&staged.temp, &staged.name, &staged.entry, staged.len)?;
        make_name_durable(&sync_parent, &self.pmem, &staged.entry)?;
        let metadata = self.check_entry(&staged.entry, Some(staged.len))?;
        let linked = metadata.ino() == staged_inode;
        if linked {
            info!(
                entry = %staged.entry.display(),
                bytes = staged.len,
                allocated = metadata.blocks() * 512,
                "published a pmem store entry from a snapshot archive"
            );
        } else {
            info!(
                entry = %staged.entry.display(),
                "using the pmem store's copy of these bytes, which another run published \
                 while the archive was read"
            );
        }
        Ok(PublishedEntry {
            path: staged.entry.clone(),
            linked,
        })
    }
}

/// The uid a run with the sudo invoker `invoker` publishes store entries for: the
/// invoker's, or the run's real uid.
fn owner_of_run(invoker: Option<&User>) -> u32 {
    invoker.map_or_else(|| nix::unistd::getuid().as_raw(), |user| user.uid.as_raw())
}

/// The uid this process publishes store entries for (`PmemStore::owner`), without a store.
pub(crate) fn run_owner() -> u32 {
    owner_of_run(crate::setup::sudo_invoker())
}

/// An entry whose bytes arrive as a stream (`PmemStore::begin_stream_ingest`).
pub(crate) struct StreamIngest<'a> {
    store: &'a PmemStore,
    temp: TempFile<'a>,
    /// `.lock`, shared, from before the temp was created until it is removed.
    _lock: Flock<File>,
    len: u64,
    digest: StreamDigest,
}

impl<'a> StreamIngest<'a> {
    /// The piece `bytes` of the image at `offset`. Pieces come in file order, and what
    /// lies between two of them is a hole. All-zero 4 KiB blocks are left unwritten, as the
    /// byte copy of `ingest` leaves them.
    pub(crate) fn write_at(&mut self, offset: u64, bytes: &[u8]) -> Result<()> {
        ensure!(
            offset
                .checked_add(bytes.len() as u64)
                .is_some_and(|end| end <= self.len),
            "{} bytes at offset {offset} end past the image's {} bytes",
            bytes.len(),
            self.len
        );
        self.digest.piece(offset, bytes)?;
        write_nonzero_blocks(&self.temp.file, bytes, offset)
            .with_context(|| format!("writing {}", self.temp.path.display()))
    }

    /// End the stream. The bytes name an entry (`PmemStore::entry_name`: the owner's uid and
    /// their digest), and it has to be `expected`, the path the snapshot recorded: Firecracker
    /// reopens that path and nothing can point it elsewhere. Another name means the archive's
    /// bytes are not the recorded entry's, or the entry was named for another uid than the
    /// one this run publishes for, and the stream is dropped with its temp.
    pub(crate) fn finish_as(self, expected: &Path) -> Result<StagedEntry<'a>> {
        self.temp
            .file
            .set_len(self.len)
            .with_context(|| format!("setting the length of {}", self.temp.path.display()))?;
        let name = self.store.entry_name(&self.digest.finish());
        let entry = self.store.dir.join(&name);
        ensure!(
            entry == expected,
            "the pmem image the archive carries for {} is the store entry {} when uid {} \
             publishes it: a store entry's name is a digest of the uid it belongs to and of \
             its bytes, so the bytes are not the ones the snapshot mapped, or the snapshot's \
             entry belongs to another uid. A snapshot's pmem images import only for the uid \
             that owns them on the exporting host",
            expected.display(),
            entry.display(),
            self.store.owner()
        );
        Ok(StagedEntry {
            temp: self.temp,
            _lock: self._lock,
            name,
            entry,
            len: self.len,
        })
    }
}

/// What `PmemStore::publish_staged` left under an entry's name.
pub(crate) struct PublishedEntry {
    pub(crate) path: PathBuf,
    /// Whether the staged copy got the name. `false` when another run had published the
    /// same bytes first, whose file is the entry.
    pub(crate) linked: bool,
}

/// A whole entry in its temp, named and not yet published (`StreamIngest::finish_as`).
/// Dropping it removes the temp.
pub(crate) struct StagedEntry<'a> {
    temp: TempFile<'a>,
    _lock: Flock<File>,
    name: String,
    entry: PathBuf,
    len: u64,
}

/// `PmemStore::check_entry` for the entry `entry` of the store directory `store_dir`, in a
/// run with the sudo invoker `invoker`.
fn check_entry_in(
    store_dir: &Path,
    invoker: Option<&User>,
    entry: &Path,
    len: Option<u64>,
) -> Result<std::fs::Metadata> {
    let metadata = std::fs::symlink_metadata(entry)
        .with_context(|| format!("reading pmem store entry {}", entry.display()))?;
    let mode = metadata.permissions().mode() & 0o7777;
    ensure!(
        metadata.is_file() && mode == ENTRY_MODE && len.is_none_or(|len| metadata.len() == len),
        "pmem store entry {} is not a mode 0400 regular file{}, so fcvm did not publish \
         it; remove it and run again",
        entry.display(),
        len.map(|len| format!(" of {len} bytes"))
            .unwrap_or_default()
    );
    crate::storage::pmem::check_image_metadata(&metadata, entry)?;
    check_entry_owner(
        entry,
        (metadata.uid(), metadata.gid()),
        store_dir,
        RunIds::of_run(invoker),
    )?;
    let euid = nix::unistd::geteuid().as_raw();
    if let Err(errno) = nix::unistd::faccessat(
        nix::fcntl::AT_FDCWD,
        entry,
        nix::unistd::AccessFlags::R_OK,
        AtFlags::AT_EACCESS | AtFlags::AT_SYMLINK_NOFOLLOW,
    ) {
        return Err(errno).with_context(|| {
            format!(
                "checking that uid {euid} can read pmem store entry {}",
                entry.display()
            )
        });
    }
    Ok(metadata)
}

/// `PmemStore::check_entry` for an entry that is already in the store directory
/// `store_dir`, without opening the store, which would create its `tmp` where that is
/// missing: `snapshot import` asks this before it has written anything.
pub(crate) fn check_existing_entry(
    store_dir: &Path,
    entry: &Path,
    len: u64,
) -> Result<std::fs::Metadata> {
    check_entry_in(store_dir, crate::setup::sudo_invoker(), entry, Some(len))
}

/// The canonical path the store directory under `data_dir` has, or will have once a run
/// creates it. Creates nothing. A symlink or another file in the store's place is refused,
/// as `PmemStore::open` refuses it.
pub(crate) fn store_dir_under(data_dir: &Path) -> Result<PathBuf> {
    if let Some(dir) = PmemStore::existing_dir(data_dir)? {
        return Ok(dir);
    }
    let data_dir = match data_dir.canonicalize() {
        Ok(canonical) => canonical,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => data_dir.to_path_buf(),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("resolving data directory {}", data_dir.display()))
        }
    };
    Ok(data_dir.join("pmem"))
}

/// Remove the temps that ingests killed before they finished left in the store's `tmp`
/// under `data_dir`, and return how many. An ingest holds `.lock` shared from creating
/// its temp until it removes it, and the kernel releases it however the ingest's process
/// dies, so with `.lock` held exclusively every temp is abandoned. Never waits: while an
/// ingest runs this removes nothing. Creates nothing, and reaches every name through the
/// store's descriptors, as the store's own operations do.
pub fn collect_abandoned_temps(data_dir: &Path) -> Result<usize> {
    let Some(data) = open_data_dir(data_dir)? else {
        return Ok(0);
    };
    let pmem_path = data_dir.join("pmem");
    let Some(pmem) = open_existing_dir(&data, "pmem", &pmem_path)? else {
        return Ok(0);
    };
    let tmp_path = pmem_path.join("tmp");
    let Some(tmp) = open_existing_dir(&pmem, "tmp", &tmp_path)? else {
        return Ok(0);
    };
    let lock_path = pmem_path.join(".lock");
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    let lock = match nix::fcntl::openat(&pmem, ".lock", flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        // No ingest has ever taken it, so none made a temp.
        Err(Errno::ENOENT) => return Ok(0),
        Err(errno) => {
            return Err(errno).with_context(|| format!("opening {}", lock_path.display()))
        }
    };
    let _held = match Flock::lock(lock, FlockArg::LockExclusiveNonblock) {
        Ok(held) => held,
        Err((_, Errno::EWOULDBLOCK)) => return Ok(0),
        Err((_, errno)) => {
            return Err(errno).with_context(|| format!("locking {}", lock_path.display()))
        }
    };
    let mut removed = 0;
    for name in entries(&tmp, &tmp_path)? {
        let name = name?;
        match nix::unistd::unlinkat(&tmp, name.as_os_str(), UnlinkatFlags::NoRemoveDir) {
            Ok(()) => removed += 1,
            Err(Errno::ENOENT) => {}
            Err(errno) => {
                return Err(errno)
                    .with_context(|| format!("removing {}", tmp_path.join(&name).display()))
            }
        }
    }
    Ok(removed)
}

/// Whether `path` names an entry of the store directory `dir`: its parent is `dir` and its
/// name is 64 lowercase hex digits and `.img`. Compared as written, so callers pass
/// canonical paths.
pub fn is_entry_of(dir: &Path, path: &Path) -> bool {
    path.parent() == Some(dir)
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".img"))
            .is_some_and(|hex| {
                hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            })
}

/// The ids that decide which store entries a run can use: the run's real uid and gid, which
/// a VM's holder namespace maps at 0, and in a root run the users it maps beside itself
/// (`commands::common::namespace_users`): the sudo invoker's uid and gid, and the data
/// directory's owner's when that is neither root nor the invoker.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RunIds {
    pub(crate) own: (u32, u32),
    pub(crate) invoker: Option<(u32, u32)>,
    pub(crate) store_owner: Option<(u32, u32)>,
}

impl RunIds {
    /// This process's real uid and gid, with the sudo invoker `invoker`.
    pub(crate) fn of_run(invoker: Option<&User>) -> Self {
        let own = (
            nix::unistd::getuid().as_raw(),
            nix::unistd::getgid().as_raw(),
        );
        let invoker = invoker.map(|user| (user.uid.as_raw(), user.gid.as_raw()));
        let store_owner = crate::commands::common::mapped_users(own.0)
            .into_iter()
            .find(|user| Some(*user) != invoker);
        Self {
            own,
            invoker,
            store_owner,
        }
    }

    /// The users the holder maps beside the run's own ids, in the holder's order.
    fn mapped(&self) -> Vec<(u32, u32)> {
        self.invoker.into_iter().chain(self.store_owner).collect()
    }
}

/// Refuse the store entry `entry`, owned by `owner` (uid, gid), unless Firecracker in a VM of
/// the run `run` can open it (`entry_owner_is_mapped`). Publishing, finding and restoring an
/// entry all ask here, so they cannot disagree. `store_dir` names the store in messages. The
/// message says why: the invoker's entry with a group the namespace does not map, root's
/// entry in a run without root, another user's entry in a root run without a sudo invoker,
/// or another user's entry.
pub(crate) fn check_entry_owner(
    entry: &Path,
    owner: (u32, u32),
    store_dir: &Path,
    run: RunIds,
) -> Result<()> {
    if entry_owner_is_mapped(owner, run.own, &run.mapped()) {
        return Ok(());
    }
    let (owner_uid, owner_gid) = owner;
    let (uid, gid) = run.own;
    let mapped = run.mapped();
    if mapped.iter().any(|(id, _)| *id == owner_uid) {
        let groups = std::iter::once(gid)
            .chain(mapped.iter().map(|(_, id)| *id))
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let whose = if run.invoker.is_some_and(|(id, _)| id == owner_uid) {
            "the sudo invoker"
        } else {
            "the data directory's owner"
        };
        bail!(
            "pmem store entry {} belongs to {whose}, uid {owner_uid}, with gid {owner_gid}: \
             Firecracker in a VM's namespace can open that user's entry only with one of the \
             groups the namespace maps ({groups}). A setgid directory or a run under another \
             group gave it this one; use a data_dir of your own without setgid directories \
             (FCVM_DATA_DIR or paths.data_dir)",
            entry.display()
        );
    }
    if owner_uid == 0 {
        bail!(
            "pmem store entry {} belongs to root, so Firecracker as uid {uid} could not open \
             it: a run as root published it and did not hand it to a sudo invoker (it had \
             none, or the hand-over failed, which fcvm only logs). Remove it and run again",
            entry.display()
        );
    }
    if uid == 0 && mapped.is_empty() {
        bail!(
            "uid 0 cannot use pmem store entry {}, which belongs to uid {owner_uid}: this run \
             as root has no sudo invoker (SUDO_USER is unset), so a VM's holder namespace maps \
             only root, where Firecracker cannot open another user's mode 0400 file. Run fcvm \
             as uid {owner_uid}, under sudo or without it",
            entry.display()
        );
    }
    bail!(
        "uid {uid} cannot use pmem store entry {}, which belongs to uid {owner_uid}: the pmem \
         image store {} under this data_dir holds another user's copies, which Firecracker \
         could not open. Use a data_dir of your own (FCVM_DATA_DIR or paths.data_dir)",
        entry.display(),
        store_dir.display()
    );
}

/// Whether Firecracker can open a mode 0400 store entry owned by `owner` (uid, gid) in a run
/// whose real uid and gid are `own`, whose holder maps the users `mapped` (uid, gid) beside
/// them.
///
/// Firecracker runs as the run's uid, so an entry of that uid is readable through its owner
/// bits whatever its group. Any other owner needs the capability that overrides file
/// permissions, which inside a VM's holder namespace applies only to a file whose uid and gid
/// the namespace maps. The rule asks the holder's own maps (`holder_maps_id` in
/// commands/common.rs), the entry's uid against the uid map and its gid against the gid map.
/// A root run's holder maps the run's ids, the invoker's and the store owner's, so an entry
/// of one of them is readable only with a group the namespace maps, and a run that maps
/// nobody beside itself can use only its own entries. A bridged root run starts Firecracker in no user namespace, where
/// root could read any entry; the rule is the same there, so a run can use an entry in every
/// network mode or in none.
pub(crate) fn entry_owner_is_mapped(
    owner: (u32, u32),
    own: (u32, u32),
    mapped: &[(u32, u32)],
) -> bool {
    use crate::commands::common::holder_maps_id;
    let (uid, gid) = owner;
    let uids: Vec<u32> = mapped.iter().map(|(id, _)| *id).collect();
    let gids: Vec<u32> = mapped.iter().map(|(_, id)| *id).collect();
    uid == own.0 || (holder_maps_id(own.0, &uids, uid) && holder_maps_id(own.1, &gids, gid))
}

/// Flags that open a store directory: only a directory, and never through a symlink.
fn directory_flags() -> OFlag {
    OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC
}

/// Open the configured data_dir, following symlinks in its path, or `None` when it does
/// not exist.
fn open_data_dir(data_dir: &Path) -> Result<Option<File>> {
    match nix::fcntl::open(
        data_dir,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => Ok(Some(File::from(fd))),
        Err(Errno::ENOENT) => Ok(None),
        Err(errno) => {
            Err(errno).with_context(|| format!("opening data directory {}", data_dir.display()))
        }
    }
}

/// Open the directory `name` under `parent`, or `None` when nothing is there. A symlink or
/// another file there is refused. `path` names it in messages.
fn open_existing_dir(parent: &File, name: &str, path: &Path) -> Result<Option<File>> {
    match nix::fcntl::openat(parent, name, directory_flags(), Mode::empty()) {
        Ok(fd) => Ok(Some(File::from(fd))),
        Err(Errno::ENOENT) => Ok(None),
        Err(Errno::ELOOP | Errno::ENOTDIR) => bail!(
            "{} is not a directory (a symlink or another file is there); the pmem image \
             store is made of directories fcvm creates, so remove it and run again",
            path.display()
        ),
        Err(errno) => Err(errno).with_context(|| format!("opening {}", path.display())),
    }
}

/// What `PmemStore::open_with` calls while it creates the store's directories, so a test can
/// look at what is visible then, act as another process, or make a step fail.
#[derive(Clone, Copy)]
struct CreateSteps<'a> {
    /// Called with the path of a directory mkdirat just made, before the run opens it.
    created: &'a dyn Fn(&Path),
    /// Gives a directory this run made, at the path given, its final mode.
    set_mode: &'a dyn Fn(&File, &Path, u32) -> std::io::Result<()>,
    /// Hands a directory this run made, at the path given, to the sudo invoker.
    hand_over: &'a dyn Fn(&File, &Path, &User),
    /// Called with a name's path just before a directory that is checked, populated, has its
    /// final mode and belongs to the invoker is renamed onto that name.
    publishing: &'a dyn Fn(&Path),
    /// Syncs the directory that holds a store directory this run opened, created or found.
    sync_parent: SyncStep<'a>,
}

impl CreateSteps<'static> {
    /// The steps `PmemStore::open` passes: no hooks, and the real mode change and hand-over.
    const REAL: Self = Self {
        created: &ignore_path,
        set_mode: &set_dir_mode,
        hand_over: &hand_dir_to,
        publishing: &ignore_path,
        sync_parent: &sync_parent,
    };
}

fn ignore_path(_: &Path) {}

/// Syncs the directory given, which holds the path given, so that name survives a host
/// crash: `sync_parent`, except in tests. A sync guards against a crash between the name
/// appearing and the directory reaching the disk, which a unit test cannot cause, so the
/// tests pass a step that records each call and check which directories were synced, when,
/// and that a failed sync fails the run.
type SyncStep<'a> = &'a dyn Fn(&File, &Path) -> std::io::Result<()>;

/// fsync the directory `parent`, so the name `child` it holds survives a host crash.
fn sync_parent(parent: &File, _child: &Path) -> std::io::Result<()> {
    parent.sync_all()
}

/// Make the name `child` durable in the directory `parent` that holds it, through `sync`,
/// before anything relies on it: a VM that maps an entry, or a snapshot whose metadata names
/// one, must not outlive the name in a host crash.
fn make_name_durable(sync: SyncStep<'_>, parent: &File, child: &Path) -> Result<()> {
    sync(parent, child)
        .with_context(|| format!("syncing the directory that holds {}", child.display()))
}

/// Give the directory `dir` the mode `mode`.
fn set_dir_mode(dir: &File, _: &Path, mode: u32) -> std::io::Result<()> {
    dir.set_permissions(std::fs::Permissions::from_mode(mode))
}

/// Hand the directory `dir`, at `path`, to `invoker`. A failure is only logged
/// (`setup::give_store_fd_to`); `hand_over_new_dir` checks the result.
fn hand_dir_to(dir: &File, path: &Path, invoker: &User) {
    crate::setup::give_store_fd_to(dir, path, Some(invoker));
}

/// The `populate` of a directory that holds nothing when it is published.
fn leave_empty(_: &File, _: &Path) -> Result<()> {
    Ok(())
}

/// Open the directory `name` under `parent`, creating it first if it is absent, and report
/// whether this call created it, so only a directory the run created is handed back. A
/// symlink or another file there is refused, and so is a directory that took the place of
/// the one this call created (`finish_created_dir`). `populate` runs on a directory this call
/// created, with the path it has then, before the directory is returned.
///
/// The directory is synced into `parent` before it is returned, whether this call created it
/// or found it (`make_name_durable`), so a host crash cannot remove it once the run has put
/// anything in it. A found one needs the sync too: the run that made it syncs `parent` only
/// after the name appears there, and may not have done so yet.
///
/// With a sudo `invoker` the directory is made under a temporary name and published at
/// `name` only once it belongs to the invoker (`open_or_publish_dir`). When another run
/// publishes `name` first, that directory is opened instead and reported as not created.
/// Without one it is made at `name` (`create_dir_in_place`).
fn open_or_create_dir(
    parent: &File,
    name: &str,
    path: &Path,
    invoker: Option<&User>,
    steps: CreateSteps<'_>,
    populate: impl FnOnce(&File, &Path) -> Result<()>,
) -> Result<(File, bool)> {
    let (dir, created) = match invoker {
        Some(invoker) => open_or_publish_dir(parent, name, path, invoker, steps, populate)?,
        None => create_dir_in_place(parent, name, path, steps, populate)?,
    };
    make_name_durable(steps.sync_parent, parent, path)?;
    Ok((dir, created))
}

/// Make the directory `name` under `parent`, when it is missing, for the owner of `parent`,
/// when this process is root and the owner is not (`storage::handover::make_dir_for`), so
/// that the owner of a store can use it whoever ran first. A directory that cannot be handed
/// over is logged and left for the caller to make in place.
fn make_for_owner(parent: &File, name: &str, path: &Path) -> Result<()> {
    let Some(heir) = crate::storage::handover::heir_in(&parent.metadata()?) else {
        return Ok(());
    };
    if open_existing_dir(parent, name, path)?.is_none() {
        if let Err(error) =
            crate::storage::handover::make_dir_for(parent, OsStr::new(name), path, heir)
        {
            warn!(
                dir = %path.display(),
                error = %format!("{error:#}"),
                "cannot make a pmem store directory for the owner of the data directory"
            );
        }
    }
    Ok(())
}

/// `open_or_create_dir` for the sudo invoker `invoker`: open the directory at `name`, or
/// publish a new one there (`publish_new_dir`), or open the one another run published there
/// first.
fn open_or_publish_dir(
    parent: &File,
    name: &str,
    path: &Path,
    invoker: &User,
    steps: CreateSteps<'_>,
    populate: impl FnOnce(&File, &Path) -> Result<()>,
) -> Result<(File, bool)> {
    if let Some(dir) = open_existing_dir(parent, name, path)? {
        return Ok((dir, false));
    }
    if let Some(dir) = publish_new_dir(parent, name, path, invoker, steps, populate)? {
        return Ok((dir, true));
    }
    let dir = open_existing_dir(parent, name, path)?
        .with_context(|| format!("{} was removed while fcvm opened it", path.display()))?;
    Ok((dir, false))
}

/// `open_or_create_dir` without an invoker: mkdirat at `name`, then open it. Nothing is
/// handed back, so a directory put at the name in between is used as found
/// (`finish_created_dir` without its check).
fn create_dir_in_place(
    parent: &File,
    name: &str,
    path: &Path,
    steps: CreateSteps<'_>,
    populate: impl FnOnce(&File, &Path) -> Result<()>,
) -> Result<(File, bool)> {
    let mode = Mode::from_bits_truncate(CREATED_DIR_MODE);
    let created = match nix::sys::stat::mkdirat(parent, name, mode) {
        Ok(()) => true,
        Err(Errno::EEXIST) => false,
        Err(errno) => return Err(errno).with_context(|| format!("creating {}", path.display())),
    };
    if created {
        (steps.created)(path);
    }
    let dir = open_existing_dir(parent, name, path)?
        .with_context(|| format!("{} was removed while fcvm opened it", path.display()))?;
    if created {
        finish_created_dir(parent, &dir, path, false, steps).map_err(FinishError::into_error)?;
        populate(&dir, path)?;
    }
    Ok((dir, created))
}

/// Create the directory `name` under `parent` for the sudo invoker `invoker` and publish it,
/// or return `None` when another run published `name` first.
///
/// The directory is made under a temporary name next to `name`, checked
/// (`finish_created_dir`), populated, handed to the invoker and checked to be theirs
/// (`hand_over_new_dir`), and only then renamed onto `name` with RENAME_NOREPLACE, which never
/// replaces what another run published (`rename_new_dir`). A rootless run of the invoker
/// therefore never finds a directory at `name` that root still owns with mode 0700, which it
/// could neither open nor write. The descriptor returned is of the directory this run made;
/// `canonical_store_dir` refuses the store if another directory took its name meanwhile.
///
/// A directory this run made and did not publish is removed again (`discard_unpublished_dir`),
/// whichever step failed, reading the umask and the fstat included. One that fails the check,
/// or that cannot be opened, is left as it was found: it may not be the one this run made.
fn publish_new_dir(
    parent: &File,
    name: &str,
    path: &Path,
    invoker: &User,
    steps: CreateSteps<'_>,
    populate: impl FnOnce(&File, &Path) -> Result<()>,
) -> Result<Option<File>> {
    let temp_name = format!(".{name}-creating-{}", uuid::Uuid::new_v4().simple());
    let temp_path = path.with_file_name(&temp_name);
    let mode = Mode::from_bits_truncate(CREATED_DIR_MODE);
    nix::sys::stat::mkdirat(parent, temp_name.as_str(), mode)
        .with_context(|| format!("creating {}", temp_path.display()))?;
    (steps.created)(&temp_path);
    let dir = open_existing_dir(parent, &temp_name, &temp_path)?
        .with_context(|| format!("{} was removed while fcvm created it", temp_path.display()))?;
    let published = match finish_created_dir(parent, &dir, &temp_path, true, steps) {
        Err(FinishError::NotCreated(error)) => return Err(error),
        Err(FinishError::Failed(error)) => Err(error),
        Ok(()) => populate(&dir, &temp_path)
            .and_then(|()| hand_over_new_dir(&dir, &temp_path, path, invoker, steps))
            .and_then(|()| {
                (steps.publishing)(path);
                rename_new_dir(parent, &temp_name, &temp_path, name, path)
            }),
    };
    match published {
        Ok(true) => Ok(Some(dir)),
        Ok(false) => {
            discard_unpublished_dir(parent, &temp_name, &dir, &temp_path);
            Ok(None)
        }
        Err(error) => {
            discard_unpublished_dir(parent, &temp_name, &dir, &temp_path);
            Err(error)
        }
    }
}

/// Hand the directory `dir`, made at `temp_path` to be published at `path`, to the sudo
/// invoker, then check through the descriptor that it is theirs. A failed chown is only
/// logged, and a directory published while root still owns it with mode 0700 would keep
/// every rootless run of the invoker out of the store.
fn hand_over_new_dir(
    dir: &File,
    temp_path: &Path,
    path: &Path,
    invoker: &User,
    steps: CreateSteps<'_>,
) -> Result<()> {
    (steps.hand_over)(dir, temp_path, invoker);
    let metadata = dir
        .metadata()
        .with_context(|| format!("reading {}", temp_path.display()))?;
    let wanted = (invoker.uid.as_raw(), invoker.gid.as_raw());
    ensure!(
        (metadata.uid(), metadata.gid()) == wanted,
        "could not hand {} to the sudo invoker {} (uid {}, gid {}): it still belongs to uid \
         {}, gid {}, so fcvm did not publish it as {}. Where root cannot chown, a run under \
         sudo cannot create the pmem image store: one run without sudo, with the same \
         data_dir, creates it in place, and later runs under sudo use it",
        temp_path.display(),
        invoker.name,
        wanted.0,
        wanted.1,
        metadata.uid(),
        metadata.gid(),
        path.display()
    );
    Ok(())
}

/// Rename the directory `temp_name` under `parent` onto `name` without replacing anything,
/// and report whether it was renamed: `false` when another run published `name` first.
/// `temp_path` and `path` name the two in messages.
fn rename_new_dir(
    parent: &File,
    temp_name: &str,
    temp_path: &Path,
    name: &str,
    path: &Path,
) -> Result<bool> {
    match nix::fcntl::renameat2(
        parent,
        temp_name,
        parent,
        name,
        RenameFlags::RENAME_NOREPLACE,
    ) {
        Ok(()) => Ok(true),
        Err(Errno::EEXIST) => Ok(false),
        Err(Errno::EINVAL) => Err(anyhow!(
            "cannot create {}: its filesystem refuses a rename that does not replace \
             (RENAME_NOREPLACE; the Linux NFS client and a FUSE server without RENAME2 do), \
             which fcvm needs to create the pmem image store under sudo. One run without sudo, \
             with the same data_dir, creates the store in place, and later runs under sudo use \
             it",
            path.display()
        )),
        Err(errno) => Err(errno)
            .with_context(|| format!("renaming {} onto {}", temp_path.display(), path.display())),
    }
}

/// Remove the directory `name` under `parent`, which `dir` holds and this run made but did not
/// publish, with the directories `populate` made in it. Only empty directories are removed. A
/// failure is logged and leaves the directory, which nothing removes later.
fn discard_unpublished_dir(parent: &File, name: &str, dir: &File, path: &Path) {
    let removed = (|| -> Result<()> {
        for child in entries(dir, path)? {
            let child = child?;
            nix::unistd::unlinkat(dir, child.as_os_str(), UnlinkatFlags::RemoveDir)
                .with_context(|| format!("removing {}", path.join(&child).display()))?;
        }
        nix::unistd::unlinkat(parent, name, UnlinkatFlags::RemoveDir)
            .with_context(|| format!("removing {}", path.display()))
    })();
    if let Err(error) = removed {
        warn!(
            dir = %path.display(),
            error = format!("{error:#}"),
            "could not remove a pmem store directory this run did not publish"
        );
    }
}

/// Check that `dir`, opened at the name `parent`'s mkdirat just created, is still the
/// directory that mkdirat made, then give it the mode a plain mkdir gives: 0777 less the
/// umask, and the setgid bit if it inherited one.
///
/// Between the mkdirat and the open, whoever owns `parent` can put another directory at
/// the name. Under sudo that is the invoking user, and the run would hand them, as one it
/// created, any directory they can write but do not own, such as another user's shared
/// sticky directory. The directory mkdirat made is owned by the effective uid, has the
/// effective gid or the parent's (a setgid parent or a grpid mount gives the parent's),
/// has `CREATED_DIR_MODE` less the umask, a setgid bit only under a setgid parent, and no
/// entries. Anything else is refused.
///
/// The check runs only with `verify`, which `publish_new_dir` sets: it hands the directory
/// to the sudo invoker. `create_dir_in_place` runs without an invoker, where nothing is
/// chowned, so a directory put there in between grants nobody anything, and a filesystem
/// that gives a new directory another owner (fuse-pipe in a nested guest, NFS with
/// root_squash) keeps working.
///
/// A directory that fails the check is `FinishError::NotCreated`. Failing to read the umask,
/// the directory, its parent or its entries, or to set the mode through `steps.set_mode`, is
/// `FinishError::Failed`.
fn finish_created_dir(
    parent: &File,
    dir: &File,
    path: &Path,
    verify: bool,
    steps: CreateSteps<'_>,
) -> std::result::Result<(), FinishError> {
    let changed = |why: String| {
        FinishError::NotCreated(anyhow!(
            "{} changed while fcvm created it: {why}. fcvm has not used it or handed it to \
             anyone; find out what put it there before running again",
            path.display()
        ))
    };
    let umask = crate::utils::process_umask().map_err(FinishError::Failed)?;
    let metadata = dir
        .metadata()
        .with_context(|| format!("reading {}", path.display()))
        .map_err(FinishError::Failed)?;
    let mode = metadata.mode() & 0o7777;
    if verify {
        let parent_metadata = parent
            .metadata()
            .with_context(|| format!("reading the parent of {}", path.display()))
            .map_err(FinishError::Failed)?;
        let euid = nix::unistd::geteuid().as_raw();
        if metadata.uid() != euid {
            return Err(changed(format!(
                "it is owned by uid {}, not {euid}",
                metadata.uid()
            )));
        }
        let egid = nix::unistd::getegid().as_raw();
        if metadata.gid() != egid && metadata.gid() != parent_metadata.gid() {
            return Err(changed(format!(
                "its group is gid {}, neither {egid} nor its parent's {}",
                metadata.gid(),
                parent_metadata.gid()
            )));
        }
        let expected = CREATED_DIR_MODE & !umask;
        let setgid_allowed = parent_metadata.mode() & SETGID;
        if mode & !SETGID != expected || mode & SETGID & !setgid_allowed != 0 {
            return Err(changed(format!(
                "its mode is {mode:04o}, not the {expected:04o} fcvm created it with"
            )));
        }
        let first = entries(dir, path)
            .and_then(|mut listing| listing.next().transpose())
            .map_err(FinishError::Failed)?;
        if let Some(entry) = first {
            return Err(changed(format!("it holds {entry:?}")));
        }
    }
    let final_mode = (0o777 & !umask) | (mode & SETGID);
    (steps.set_mode)(dir, path, final_mode)
        .with_context(|| format!("setting the mode of {} to {final_mode:04o}", path.display()))
        .map_err(FinishError::Failed)
}

/// Why `finish_created_dir` failed.
enum FinishError {
    /// The directory at the name is not the one mkdirat made, so the run leaves it as found.
    NotCreated(anyhow::Error),
    /// Reading the umask, the directory, its parent or its entries, or setting its mode,
    /// failed.
    Failed(anyhow::Error),
}

impl FinishError {
    fn into_error(self) -> anyhow::Error {
        match self {
            Self::NotCreated(error) | Self::Failed(error) => error,
        }
    }
}

/// The entries of the directory `dir` other than `.` and `..`, read as they are needed
/// through a new descriptor of the same directory, so the listing is of the directory this
/// run holds.
fn entries<'a>(dir: &File, path: &'a Path) -> Result<impl Iterator<Item = Result<OsString>> + 'a> {
    let listing = nix::dir::Dir::openat(dir, ".", directory_flags(), Mode::empty())
        .with_context(|| format!("opening {} to list it", path.display()))?;
    Ok(listing.into_iter().filter_map(move |entry| match entry {
        Ok(entry) => {
            let name = entry.file_name().to_bytes();
            (name != b"." && name != b"..").then(|| Ok(OsStr::from_bytes(name).to_owned()))
        }
        Err(errno) => Some(Err(errno).with_context(|| format!("listing {}", path.display()))),
    }))
}

/// The canonical path of the store directory `pmem`, opened under `data_dir`. The path is
/// checked against the descriptor, so it names the directory this run holds, and so is the
/// path of its `tmp` when the descriptor `tmp` is given.
fn canonical_store_dir(data_dir: &Path, pmem: &File, tmp: Option<&File>) -> Result<PathBuf> {
    let dir = data_dir
        .canonicalize()
        .with_context(|| format!("resolving data directory {}", data_dir.display()))?
        .join("pmem");
    check_held(&dir, pmem, "the pmem image store")?;
    if let Some(tmp) = tmp {
        check_held(
            &dir.join("tmp"),
            tmp,
            "the pmem image store's temp directory",
        )?;
    }
    Ok(dir)
}

/// Check that `path`, not followed if it is a symlink, is the directory `held`. `what` names
/// it in messages.
fn check_held(path: &Path, held: &File, what: &str) -> Result<()> {
    let at_path = std::fs::symlink_metadata(path)
        .with_context(|| format!("reading {what} {}", path.display()))?;
    let held = held
        .metadata()
        .with_context(|| format!("reading {what} {}", path.display()))?;
    ensure!(
        (at_path.dev(), at_path.ino()) == (held.dev(), held.ino()),
        "{what} {} was replaced while fcvm opened it; run again",
        path.display()
    );
    Ok(())
}

/// Open `.lock` in the store directory `dir`, creating it if it is absent, and report
/// whether this call created it. Only a lock this call created is handed back: one that was
/// already there can be a hard link to a file its planter does not own. Anything but a
/// regular file is refused, and O_NONBLOCK keeps a FIFO from blocking the open.
fn open_lock(dir: &File, path: &Path) -> Result<(File, bool)> {
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    let (fd, created) = match nix::fcntl::openat(
        dir,
        ".lock",
        flags | OFlag::O_CREAT | OFlag::O_EXCL,
        Mode::from_bits_truncate(0o644),
    ) {
        Ok(fd) => (fd, true),
        Err(Errno::EEXIST) => {
            let fd = nix::fcntl::openat(dir, ".lock", flags, Mode::empty())
                .with_context(|| format!("opening {}", path.display()))?;
            (fd, false)
        }
        Err(errno) => return Err(errno).with_context(|| format!("creating {}", path.display())),
    };
    let file = File::from(fd);
    let metadata = file
        .metadata()
        .with_context(|| format!("reading {}", path.display()))?;
    ensure!(
        metadata.is_file(),
        "{} is not a regular file; remove it and run again",
        path.display()
    );
    Ok((file, created))
}

/// A temp under `tmp/`, created and removed through the store's descriptor for `tmp`.
/// After publication its name is a second link to the entry, and removing it leaves the
/// entry.
struct TempFile<'a> {
    dir: &'a File,
    name: String,
    /// The temp's path, for messages.
    path: PathBuf,
    file: File,
}

impl<'a> TempFile<'a> {
    /// Create a new temp, mode 0600, in `dir`, whose path is `dir_path`.
    fn create(dir: &'a File, dir_path: &Path) -> Result<Self> {
        let name = uuid::Uuid::new_v4().simple().to_string();
        let path = dir_path.join(&name);
        let fd = nix::fcntl::openat(
            dir,
            name.as_str(),
            OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )
        .with_context(|| format!("creating {}", path.display()))?;
        Ok(Self {
            dir,
            name,
            path,
            file: File::from(fd),
        })
    }
}

impl Drop for TempFile<'_> {
    fn drop(&mut self) {
        let removed =
            nix::unistd::unlinkat(self.dir, self.name.as_str(), UnlinkatFlags::NoRemoveDir);
        if let Err(error) = removed {
            warn!(temp = %self.path.display(), %error, "could not remove pmem store temp");
        }
    }
}

/// Refuse an image on one of the filesystems in `UNVERIFIABLE_FILESYSTEMS`, whose
/// timestamps cannot show fcvm a write, so the store could not tell a torn copy or a new
/// generation.
fn refuse_unverifiable_filesystem(file: &File, source: &Path) -> Result<()> {
    let kind = nix::sys::statfs::fstatfs(file)
        .with_context(|| {
            format!(
                "reading the filesystem of --pmem image {}",
                source.display()
            )
        })?
        .filesystem_type();
    let Some((name, reason)) = unverifiable_filesystem(kind) else {
        return Ok(());
    };
    bail!(
        "--pmem image {} is on {name}, where fcvm cannot tell whether its copy is consistent: \
         {reason}. Copy the image to a local disk filesystem and pass that copy.",
        source.display()
    )
}

/// The name of the filesystem of type `kind` (statfs `f_type`) and why its timestamps
/// cannot show fcvm a write to an image, when it is in `UNVERIFIABLE_FILESYSTEMS`.
pub fn unverifiable_filesystem(kind: FsType) -> Option<(&'static str, &'static str)> {
    UNVERIFIABLE_FILESYSTEMS
        .iter()
        .find(|(magic, _, _)| *magic == kind)
        .map(|(_, name, reason)| (*name, *reason))
}

/// The directory the tests put source images under: /mnt/fcvm-btrfs, which every test
/// environment mounts. The system temp directory can be tmpfs or overlayfs (the CI
/// container's /tmp is overlayfs), where the store refuses an image. Panics unless the store
/// accepts the directory's filesystem, so a wrong environment fails here and not as a refusal
/// in the middle of a test.
#[cfg(test)]
pub(crate) fn test_image_dir() -> &'static Path {
    let dir = Path::new("/mnt/fcvm-btrfs");
    let kind = nix::sys::statfs::statfs(dir)
        .unwrap_or_else(|error| panic!("statfs {}: {error}", dir.display()))
        .filesystem_type();
    if let Some((name, _)) = unverifiable_filesystem(kind) {
        panic!(
            "{} is on {name}, where the pmem store refuses an image",
            dir.display()
        );
    }
    dir
}

/// A read lease (`F_SETLEASE`, `F_RDLCK`) on an image, held while it is hashed and copied
/// and released when dropped (module doc).
struct ReadLease<'a> {
    file: &'a File,
}

impl<'a> ReadLease<'a> {
    /// Take a read lease on `file`, the image at `source`. `None` when the kernel grants none
    /// but the image's filesystem cannot write it (`READ_ONLY_FILESYSTEMS`). An image that a
    /// process has open for writing is refused, and so is one on which the kernel grants no
    /// lease, with what to do instead.
    fn take(file: &'a File, source: &Path) -> Result<Option<Self>> {
        // SAFETY: fcntl on a descriptor `file` keeps open.
        if unsafe { libc::fcntl(file.as_raw_fd(), F_SETSIG, LEASE_BREAK_SIGNAL) } != 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| {
                format!(
                    "setting the lease break signal of --pmem image {}",
                    source.display()
                )
            });
        }
        // SAFETY: as above.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLEASE, libc::F_RDLCK) } == 0 {
            return Ok(Some(Self { file }));
        }
        let error = std::io::Error::last_os_error();
        let kind = nix::sys::statfs::fstatfs(file)
            .ok()
            .map(|statfs| statfs.filesystem_type());
        match lease_refusal(error.raw_os_error(), kind) {
            LeaseRefusal::Fallback(name) => {
                debug!(
                    source = %source.display(),
                    filesystem = name,
                    %error,
                    "copying a --pmem image without a read lease: its filesystem cannot write it"
                );
                Ok(None)
            }
            LeaseRefusal::OpenForWriting => bail!(
                "--pmem image {} is open for writing in a process (through a descriptor or a \
                 writable shared mapping), which could change it while fcvm copies it; close it \
                 there and run again",
                source.display()
            ),
            LeaseRefusal::NotOwner => {
                let owner = file.metadata().map(|m| m.uid().to_string()).ok();
                bail!(
                    "fcvm copies --pmem image {} under a read lease, so that no process can \
                     write it during the copy, and the kernel grants one only to the image's \
                     owner (uid {}) or a process with CAP_LEASE. Run fcvm as that user or under \
                     sudo, or pass a copy you own (cp --reflink=auto)",
                    source.display(),
                    owner.as_deref().unwrap_or("unknown")
                )
            }
            LeaseRefusal::Unsupported => bail!(
                "fcvm copies --pmem image {} under a read lease, so that no process can write \
                 it during the copy, and the kernel grants none there: its filesystem has no \
                 leases, or fs.leases-enable is 0. Copy the image to a local disk filesystem \
                 and pass that copy",
                source.display()
            ),
            LeaseRefusal::Failed => Err(error).with_context(|| {
                format!("taking a read lease on --pmem image {}", source.display())
            }),
        }
    }

    /// Refuse the copy unless the lease is still held: a process that opened the image for
    /// writing since it was taken starts a lease break, and the kernel removes the lease
    /// once the break time passes, and either way `F_GETLEASE` no longer reports `F_RDLCK`.
    fn check(&self, source: &Path) -> Result<()> {
        // SAFETY: fcntl on a descriptor `self.file` keeps open.
        let state = unsafe { libc::fcntl(self.file.as_raw_fd(), libc::F_GETLEASE) };
        if state < 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| {
                format!(
                    "reading the read lease on --pmem image {}",
                    source.display()
                )
            });
        }
        ensure!(
            state == libc::F_RDLCK,
            "--pmem image {} was opened for writing while fcvm copied it, so the copy need \
             not match any one version of it; stop writing it and run again",
            source.display()
        );
        Ok(())
    }
}

impl Drop for ReadLease<'_> {
    fn drop(&mut self) {
        // SAFETY: fcntl on a descriptor `self.file` keeps open. Closing the descriptor would
        // release the lease too; this lets a waiting writer go as soon as the check is done.
        unsafe { libc::fcntl(self.file.as_raw_fd(), libc::F_SETLEASE, libc::F_UNLCK) };
    }
}

/// Whether `file` is open a second time, here or in another process, other than through a duplicate
/// of this descriptor: the kernel grants no write lease then (EAGAIN). Where it grants none for
/// another reason, nobody can say, and this is false.
pub(crate) fn is_open_elsewhere(file: &File) -> bool {
    let fd = file.as_raw_fd();
    // SAFETY: fcntl on a descriptor `file` keeps open. The lease is given back at once. Whoever opens
    // the file in between waits for that, and its signal is one that is ignored.
    unsafe {
        if libc::fcntl(fd, F_SETSIG, LEASE_BREAK_SIGNAL) != 0 {
            return false;
        }
        if libc::fcntl(fd, libc::F_SETLEASE, libc::F_WRLCK) == 0 {
            libc::fcntl(fd, libc::F_SETLEASE, libc::F_UNLCK);
            return false;
        }
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EAGAIN)
}

/// What a refused `F_SETLEASE` means for the copy.
#[derive(Debug, PartialEq, Eq)]
enum LeaseRefusal {
    /// The filesystem named cannot write the image, so it is copied without a lease.
    Fallback(&'static str),
    /// EAGAIN: a process has the image open for writing.
    OpenForWriting,
    /// EACCES or EPERM: neither the image's owner nor CAP_LEASE.
    NotOwner,
    /// EINVAL: no leases on this filesystem, or none at all.
    Unsupported,
    /// Any other error.
    Failed,
}

/// Classify a refused `F_SETLEASE`, with `errno` and the image's filesystem type `kind`.
fn lease_refusal(errno: Option<i32>, kind: Option<FsType>) -> LeaseRefusal {
    if errno == Some(libc::EAGAIN) {
        return LeaseRefusal::OpenForWriting;
    }
    let read_only = kind.and_then(|kind| {
        READ_ONLY_FILESYSTEMS
            .iter()
            .find(|(magic, _)| *magic == kind)
            .map(|(_, name)| *name)
    });
    match (errno, read_only) {
        (Some(libc::EACCES | libc::EPERM | libc::EINVAL), Some(name)) => {
            LeaseRefusal::Fallback(name)
        }
        (Some(libc::EACCES | libc::EPERM), None) => LeaseRefusal::NotOwner,
        (Some(libc::EINVAL), None) => LeaseRefusal::Unsupported,
        _ => LeaseRefusal::Failed,
    }
}

/// CLOCK_REALTIME_COARSE as time since the epoch: the clock a filesystem without
/// multigrain timestamps takes a change time from. Zero if it cannot be read, so nothing is
/// recorded.
fn coarse_realtime() -> std::time::Duration {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes one timespec to `now`, which outlives the call.
    if unsafe { libc::clock_gettime(libc::CLOCK_REALTIME_COARSE, &mut now) } != 0 {
        return std::time::Duration::ZERO;
    }
    std::time::Duration::new(now.tv_sec.max(0) as u64, now.tv_nsec as u32)
}

/// Whether the change time in `metadata` is old enough that a later write cannot get the same one
/// ([`identity_is_settled`] as of now).
pub(crate) fn is_settled(metadata: &std::fs::Metadata) -> bool {
    identity_is_settled(metadata, coarse_realtime())
}

/// Whether the identity in `metadata` can stand for the image's bytes once the lease ends,
/// `now` being the coarse realtime clock read while it was held: its change time is at least
/// `IDENTITY_SETTLE` older (module doc).
fn identity_is_settled(metadata: &std::fs::Metadata, now: std::time::Duration) -> bool {
    let Ok(seconds) = u64::try_from(metadata.ctime()) else {
        return false;
    };
    let changed = std::time::Duration::new(seconds, metadata.ctime_nsec() as u32);
    changed + IDENTITY_SETTLE <= now
}

/// The digest of the first `len` bytes of `file` that names its store entry. It depends on
/// the bytes alone, not on which ranges are holes: sha256 over a domain tag, the length and
/// the sha256 of each `HASH_SEGMENT`, which covers each 4 KiB block holding a non-zero byte
/// as its offset and its bytes. Holes are skipped with SEEK_DATA, and up to `HASH_THREADS`
/// threads hash the segments.
fn content_digest(file: &File, len: u64) -> Result<[u8; 32]> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let segments = len.div_ceil(HASH_SEGMENT) as usize;
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(HASH_THREADS)
        .min(segments)
        .max(1);
    let next = AtomicUsize::new(0);
    let mut digests = vec![[0u8; 32]; segments];
    std::thread::scope(|scope| -> Result<()> {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| -> Result<Vec<(usize, [u8; 32])>> {
                    let mut buffer = vec![0u8; 1 << 20];
                    let mut done = Vec::new();
                    loop {
                        let segment = next.fetch_add(1, Ordering::Relaxed);
                        if segment >= segments {
                            return Ok(done);
                        }
                        let start = segment as u64 * HASH_SEGMENT;
                        let end = (start + HASH_SEGMENT).min(len);
                        done.push((segment, segment_digest(file, start, end, &mut buffer)?));
                    }
                })
            })
            .collect();
        for worker in workers {
            let done = worker
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;
            for (segment, digest) in done {
                digests[segment] = digest;
            }
        }
        Ok(())
    })?;
    let mut hasher = Sha256::new();
    hasher.update(CONTENT_DOMAIN);
    hasher.update(len.to_le_bytes());
    for digest in &digests {
        hasher.update(digest);
    }
    Ok(hasher.finalize().into())
}

/// The sha256 of the 4 KiB blocks in `start..end` of `file` that hold a non-zero byte, each
/// as its offset and its bytes, read through `buffer`. `start` and `end` are 4 KiB aligned. A
/// data run is widened to whole blocks and never hashes a block twice, so a filesystem whose
/// runs are not block aligned gives the digest one whose runs are.
fn segment_digest(file: &File, start: u64, end: u64, buffer: &mut [u8]) -> Result<[u8; 32]> {
    const BLOCK: u64 = ZERO_BLOCK as u64;
    let mut hasher = Sha256::new();
    let mut hashed = start;
    for_each_data_run(file, start, end, |data, hole| {
        let mut position = (data / BLOCK * BLOCK).max(hashed);
        let stop = hole.div_ceil(BLOCK).saturating_mul(BLOCK).min(end);
        while position < stop {
            let chunk = ((stop - position) as usize).min(buffer.len());
            file.read_exact_at(&mut buffer[..chunk], position)
                .with_context(|| format!("reading at {position}"))?;
            for (index, block) in buffer[..chunk].chunks(ZERO_BLOCK).enumerate() {
                if !is_zero(block) {
                    hasher.update((position + (index * ZERO_BLOCK) as u64).to_le_bytes());
                    hasher.update(block);
                }
            }
            position += chunk as u64;
        }
        hashed = hashed.max(stop);
        Ok(())
    })?;
    Ok(hasher.finalize().into())
}

/// `content_digest` of an image whose bytes arrive in file order, pieces at any offsets with
/// holes between them, as a snapshot archive carries a file. It gives the digest
/// `content_digest` gives for a file holding those bytes: a segment's digest covers the
/// 4 KiB blocks that hold a non-zero byte, whatever was a hole.
struct StreamDigest {
    len: u64,
    /// The digest of the whole: the domain, the length, and the digest of every finished
    /// segment, in order. A finished segment's digest is fed to it at once, so nothing
    /// here grows with the length the stream claims.
    whole: Sha256,
    /// How many segments are finished.
    finished: u64,
    /// The digest of the segment after those, which holds `block_at`.
    segment: Sha256,
    /// A block that pieces cover in part, zeros where none has.
    block: [u8; ZERO_BLOCK],
    /// The offset of the block the last piece ended in.
    block_at: u64,
    /// Whether `block` holds bytes that are not hashed yet.
    gathered: bool,
    /// The end of the last piece, which no later piece may start before.
    at: u64,
}

impl StreamDigest {
    fn new(len: u64) -> Self {
        let mut whole = Sha256::new();
        whole.update(CONTENT_DOMAIN);
        whole.update(len.to_le_bytes());
        Self {
            len,
            whole,
            finished: 0,
            segment: Sha256::new(),
            block: [0; ZERO_BLOCK],
            block_at: 0,
            gathered: false,
            at: 0,
        }
    }

    /// One whole block at `at`: hashed with its offset unless it is all zero.
    fn hash_block(segment: &mut Sha256, at: u64, block: &[u8]) {
        if !is_zero(block) {
            segment.update(at.to_le_bytes());
            segment.update(block);
        }
    }

    /// Leave the block the last piece ended in for the block at `next`: hash what was
    /// gathered of the first, and finish every segment that ends at or before `next`.
    fn move_to(&mut self, next: u64) {
        if self.gathered {
            Self::hash_block(&mut self.segment, self.block_at, &self.block);
            self.block = [0; ZERO_BLOCK];
            self.gathered = false;
        }
        self.block_at = next;
        let total = self.len.div_ceil(HASH_SEGMENT);
        while self.finished < (next / HASH_SEGMENT).min(total) {
            let finished = std::mem::replace(&mut self.segment, Sha256::new());
            self.whole.update(finished.finalize());
            self.finished += 1;
        }
    }

    fn piece(&mut self, offset: u64, bytes: &[u8]) -> Result<()> {
        const BLOCK: u64 = ZERO_BLOCK as u64;
        ensure!(
            offset >= self.at,
            "a piece at offset {offset} follows one that ended at {}",
            self.at
        );
        let mut offset = offset;
        let mut bytes = bytes;
        while !bytes.is_empty() {
            let block_at = offset / BLOCK * BLOCK;
            if block_at != self.block_at {
                self.move_to(block_at);
            }
            let within = (offset - block_at) as usize;
            if within == 0 && bytes.len() >= ZERO_BLOCK {
                // A whole block, hashed where it is. Pieces come in order, so nothing of
                // this block was gathered before.
                Self::hash_block(&mut self.segment, block_at, &bytes[..ZERO_BLOCK]);
                offset += BLOCK;
                bytes = &bytes[ZERO_BLOCK..];
                continue;
            }
            let count = bytes.len().min(ZERO_BLOCK - within);
            self.block[within..within + count].copy_from_slice(&bytes[..count]);
            self.gathered = true;
            offset += count as u64;
            bytes = &bytes[count..];
        }
        self.at = offset;
        Ok(())
    }

    fn finish(mut self) -> [u8; 32] {
        // Past the last block: what was gathered is hashed and every segment finished.
        self.move_to(self.len.div_ceil(HASH_SEGMENT) * HASH_SEGMENT);
        self.whole.finalize().into()
    }
}

/// Whether `bytes` are all zero, 16 at a time where it can.
pub(super) fn is_zero(bytes: &[u8]) -> bool {
    let (words, rest) = bytes.as_chunks::<16>();
    words.iter().all(|word| u128::from_ne_bytes(*word) == 0) && rest.iter().all(|byte| *byte == 0)
}

/// Call `each` with the start and end of every data run of `file` in `start..end`, clipped to
/// it, in order (SEEK_DATA, SEEK_HOLE).
fn for_each_data_run(
    file: &File,
    start: u64,
    end: u64,
    mut each: impl FnMut(u64, u64) -> Result<()>,
) -> Result<()> {
    let mut offset = start;
    while offset < end {
        let Some(data) = seek(file, offset, libc::SEEK_DATA)? else {
            break;
        };
        if data >= end {
            break;
        }
        let hole = seek(file, data, libc::SEEK_HOLE)?.unwrap_or(end).min(end);
        each(data, hole)?;
        offset = hole;
    }
    Ok(())
}

/// Give `dst` the bytes of `src`, `len` long: FICLONE when the filesystem can share the
/// extents, otherwise a copy of the data runs.
pub(crate) fn copy_image(src: &File, dst: &File, len: u64) -> Result<CopyMethod> {
    let mut result = ficlone(src, dst);
    // btrfs refuses a clone between a nodatacow file and a copy-on-write one with EINVAL.
    // The temp is still empty, so it can take the source's flag and the clone run again.
    if matches!(&result, Err(error) if error.raw_os_error() == Some(libc::EINVAL))
        && match_nodatacow(src, dst)
    {
        result = ficlone(src, dst);
    }
    let Err(error) = result else {
        return Ok(CopyMethod::Reflink);
    };
    match error.raw_os_error() {
        // Another filesystem, or one that cannot clone these files.
        Some(libc::EXDEV | libc::EOPNOTSUPP | libc::EINVAL | libc::ENOTTY) => {}
        _ => return Err(error).context("FICLONE"),
    }
    copy_data_runs(src, dst, len)?;
    Ok(CopyMethod::Bytes)
}

/// FICLONE `src` into `dst`.
pub(crate) fn ficlone(src: &File, dst: &File) -> std::io::Result<()> {
    // SAFETY: both descriptors are open for the duration of the call.
    let rc = unsafe { libc::ioctl(dst.as_raw_fd(), libc::FICLONE as _, src.as_raw_fd()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Copy the data runs of `src` into `dst` at the same offsets with pread and pwrite, then
/// set the length, so holes stay holes. All-zero 4 KiB blocks inside a run are not written
/// either, so the copy stays sparse when the source reports every block as data.
/// copy_file_range is not used: it returns EXDEV between two superblocks, which is the case
/// this exists for.
pub(crate) fn copy_data_runs(src: &File, dst: &File, len: u64) -> Result<()> {
    let mut buffer = vec![0u8; 1 << 20];
    for_each_data_run(src, 0, len, |data, hole| {
        let mut position = data;
        while position < hole {
            let chunk = ((hole - position) as usize).min(buffer.len());
            src.read_exact_at(&mut buffer[..chunk], position)
                .with_context(|| format!("reading at {position}"))?;
            write_nonzero_blocks(dst, &buffer[..chunk], position)?;
            position += chunk as u64;
        }
        Ok(())
    })?;
    dst.set_len(len).context("setting the copy's length")?;
    Ok(())
}

/// The unit in which the byte copy looks for all-zero blocks to leave unwritten.
const ZERO_BLOCK: usize = 4096;

/// Write the blocks of `data`, which belongs at `offset`, that hold a non-zero byte, one
/// write per run of them. An all-zero block is left unwritten: the temp starts empty, so it
/// reads back as zeros once `set_len` gives the copy its length.
fn write_nonzero_blocks(dst: &File, data: &[u8], offset: u64) -> Result<()> {
    let mut run: Option<usize> = None;
    for (index, block) in data.chunks(ZERO_BLOCK).enumerate() {
        let start = index * ZERO_BLOCK;
        let zero = is_zero(block);
        match (zero, run) {
            (false, None) => run = Some(start),
            (true, Some(first)) => {
                write_run(dst, &data[first..start], offset + first as u64)?;
                run = None;
            }
            _ => {}
        }
    }
    if let Some(first) = run {
        write_run(dst, &data[first..], offset + first as u64)?;
    }
    Ok(())
}

fn write_run(dst: &File, bytes: &[u8], offset: u64) -> Result<()> {
    dst.write_all_at(bytes, offset)
        .with_context(|| format!("writing at {offset}"))
}

/// lseek with SEEK_DATA or SEEK_HOLE; `None` when no data follows `offset` (ENXIO).
fn seek(file: &File, offset: u64, whence: libc::c_int) -> Result<Option<u64>> {
    // SAFETY: lseek on an open descriptor.
    let position = unsafe { libc::lseek(file.as_raw_fd(), offset as libc::off_t, whence) };
    if position >= 0 {
        return Ok(Some(position as u64));
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ENXIO) {
        return Ok(None);
    }
    Err(error).with_context(|| format!("lseek to {offset}"))
}

#[cfg(test)]
mod collect_tests {
    use super::*;

    /// #1186: an ingest killed after it created its temp leaves it in `tmp/`. A collector
    /// leaves it while any ingest holds the store's lock, and removes it once none does.
    #[test]
    fn a_killed_ingests_temp_is_collected_once_no_ingest_runs() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(collect_abandoned_temps(root.path()).unwrap(), 0);
        let store = PmemStore::open(root.path()).unwrap();
        let ingest = store.lock_shared().unwrap();
        let temp = root.path().join("pmem/tmp/killed-ingest.tmp");
        std::fs::write(&temp, b"partial copy").unwrap();
        assert_eq!(collect_abandoned_temps(root.path()).unwrap(), 0);
        assert!(
            temp.exists(),
            "a temp was removed while an ingest held the lock"
        );
        // What the kernel does when the ingest's process dies.
        drop(ingest);
        assert_eq!(collect_abandoned_temps(root.path()).unwrap(), 1);
        assert!(!temp.exists());
        assert!(root.path().join("pmem/tmp").is_dir());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::sys::statfs::{statfs, TMPFS_MAGIC};
    use nix::unistd::{Gid, Uid};
    use std::cell::RefCell;

    const MIB: u64 = 1024 * 1024;

    /// A user with these ids, to pass as the sudo invoker. Handing a directory to it is an
    /// fchown, which needs no passwd entry.
    fn user(uid: u32, gid: u32) -> User {
        User {
            name: format!("fixture-{uid}"),
            passwd: std::ffi::CString::new("x").unwrap(),
            uid: Uid::from_raw(uid),
            gid: Gid::from_raw(gid),
            gecos: std::ffi::CString::default(),
            dir: PathBuf::from("/nonexistent"),
            shell: PathBuf::from("/bin/false"),
        }
    }

    /// The user this test runs as, as the invoker: handing a directory to it changes nothing
    /// a test checks, so the sudo path runs without root.
    fn this_user() -> User {
        user(
            nix::unistd::geteuid().as_raw(),
            nix::unistd::getegid().as_raw(),
        )
    }

    /// The names in the directory `dir`, sorted.
    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn random(len: usize) -> Vec<u8> {
        use rand::Rng;
        let mut bytes = vec![0u8; len];
        rand::rng().fill_bytes(&mut bytes);
        bytes
    }

    fn fs_type(path: &Path) -> FsType {
        statfs(path).unwrap().filesystem_type()
    }

    fn dev(path: &Path) -> u64 {
        std::fs::metadata(path).unwrap().dev()
    }

    /// A `len` byte image under `dir` whose first MiB is random and the rest a hole.
    fn image_in(dir: &Path, len: u64) -> PathBuf {
        let path = dir.join("image.ext4");
        let file = File::create(&path).unwrap();
        file.set_len(len).unwrap();
        file.write_all_at(&random(MIB as usize), 0).unwrap();
        path.canonicalize().unwrap()
    }

    /// The store's entries and temps.
    fn contents(store: &PmemStore) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let list = |dir: &Path| {
            let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            paths.sort();
            paths
        };
        let entries = list(store.dir())
            .into_iter()
            .filter(|path| store.is_entry(path))
            .collect();
        (entries, list(&store.dir().join("tmp")))
    }

    /// The copy from another filesystem keeps the image's holes. copy_file_range returns
    /// EXDEV between two superblocks, so a fallback built on it fails here.
    #[test]
    fn the_byte_copy_keeps_holes_from_dev_shm_into_the_data_dir() {
        let shm = tempfile::tempdir_in("/dev/shm").unwrap();
        assert_eq!(
            fs_type(shm.path()),
            TMPFS_MAGIC,
            "/dev/shm is not tmpfs here, so this test would not copy across filesystems"
        );
        let data = tempfile::tempdir().unwrap();
        assert_ne!(
            dev(shm.path()),
            dev(data.path()),
            "the source and the copy must be on different filesystems"
        );
        const LEN: u64 = 256 * MIB;
        let source = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(shm.path().join("image"))
            .unwrap();
        source.set_len(LEN).unwrap();
        let (first, second) = (random(MIB as usize), random(MIB as usize));
        source.write_all_at(&first, 0).unwrap();
        source.write_all_at(&second, 128 * MIB).unwrap();
        let copy = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(data.path().join("copy"))
            .unwrap();

        let method = copy_image(&source, &copy, LEN).expect("copying from /dev/shm");
        assert_eq!(method, CopyMethod::Bytes);
        copy.sync_all().unwrap();
        let metadata = copy.metadata().unwrap();
        assert_eq!(metadata.len(), LEN);
        let mut read = vec![0u8; MIB as usize];
        copy.read_exact_at(&mut read, 0).unwrap();
        assert!(read == first, "the first data run differs");
        copy.read_exact_at(&mut read, 128 * MIB).unwrap();
        assert!(read == second, "the second data run differs");
        copy.read_exact_at(&mut read, 64 * MIB).unwrap();
        assert!(read.iter().all(|byte| *byte == 0), "a hole reads non-zero");
        let allocated = metadata.blocks() * 512;
        assert!(
            allocated < 4 * MIB,
            "the copy allocates {allocated} bytes for 2 MiB of data in a {LEN} byte image"
        );
    }

    /// A nodatacow (`chattr +C`) source on the store's btrfs is still cloned: btrfs refuses
    /// a clone between a nodatacow file and a copy-on-write one, so the temp has to get the
    /// flag while it is empty.
    #[test]
    fn a_nodatacow_source_on_the_same_btrfs_is_cloned() {
        let dir = tempfile::tempdir_in("/mnt/fcvm-btrfs").expect("temp dir on the btrfs store");
        assert_eq!(
            fs_type(dir.path()),
            nix::sys::statfs::BTRFS_SUPER_MAGIC,
            "/mnt/fcvm-btrfs is not btrfs here, so this test would not cover a clone"
        );
        let source = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.path().join("image"))
            .unwrap();
        let flags = inode_flags(&source).expect("btrfs has inode flags");
        set_inode_flags(&source, flags | FS_NOCOW_FL).expect("chattr +C on an empty file");
        assert_ne!(inode_flags(&source).unwrap() & FS_NOCOW_FL, 0);
        const LEN: u64 = 4 * MIB;
        source.set_len(LEN).unwrap();
        let bytes = random(MIB as usize);
        source.write_all_at(&bytes, 0).unwrap();
        let copy = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.path().join("copy"))
            .unwrap();

        let method = copy_image(&source, &copy, LEN).unwrap();
        assert_eq!(
            method,
            CopyMethod::Reflink,
            "the nodatacow source was copied byte by byte"
        );
        let mut read = vec![0u8; MIB as usize];
        copy.read_exact_at(&mut read, 0).unwrap();
        assert!(read == bytes, "the clone differs");
        assert_eq!(copy.metadata().unwrap().len(), LEN);
    }

    /// The listed filesystems, whose timestamps cannot show a write to an image, are refused
    /// by their statfs magic from linux/magic.h, and local disk filesystems are accepted.
    /// FUSE covers fuseblk and virtiofs, which report the same magic. overlayfs is refused
    /// because statfs on it does not name the layer that holds the file.
    #[test]
    fn the_listed_filesystems_are_refused_and_local_disks_accepted() {
        for (magic, name) in [
            (0x0102_1994, "tmpfs"),
            (0x8584_58f6, "ramfs"),
            (0x9584_58f6, "hugetlbfs"),
            (0x6573_5546, "FUSE"),
            (0x6969, "NFS"),
            (0x517b, "SMB"),
            (0xfe53_4d42, "SMB2"),
            (0xff53_4d42, "CIFS"),
            (0x0102_1997, "9p"),
            (0x794c_7630, "overlayfs"),
        ] {
            assert_eq!(
                unverifiable_filesystem(FsType(magic)).map(|(name, _)| name),
                Some(name),
                "{name} ({magic:#x})"
            );
        }
        for (magic, name) in [
            (0xef53, "ext4"),
            (0x9123_683e, "btrfs"),
            (0x5846_5342, "XFS"),
        ] {
            assert_eq!(
                unverifiable_filesystem(FsType(magic)),
                None,
                "{name} ({magic:#x}) was refused"
            );
        }
    }

    /// An image on tmpfs is refused before anything is copied.
    #[test]
    fn a_tmpfs_source_is_refused() {
        let shm = tempfile::tempdir_in("/dev/shm").unwrap();
        assert_eq!(
            fs_type(shm.path()),
            TMPFS_MAGIC,
            "/dev/shm is not tmpfs here, so this test would not exercise the refusal"
        );
        let source = image_in(shm.path(), 2 * MIB);
        let data = tempfile::tempdir().unwrap();
        let store = PmemStore::open(data.path()).unwrap();
        let error = format!(
            "{:#}",
            store
                .ingest(&source)
                .expect_err("an image on tmpfs was copied")
        );
        assert!(error.contains("is on tmpfs"), "{error}");
        assert_eq!(contents(&store), (vec![], vec![]));
    }

    /// #1096: a process that opens the image for writing while it is copied makes the ingest
    /// refuse. Every write starts with such an open, and a write in the same timestamp tick
    /// as the copy keeps the image's identity, so comparing the identity before and after
    /// the copy cannot see it. The writer here opens with O_NONBLOCK, as a writer that will
    /// not wait for the copy to finish does. Afterwards nothing delays a writer.
    #[test]
    fn a_writer_that_opens_the_image_during_the_copy_is_refused() {
        let disk = tempfile::tempdir_in(test_image_dir()).unwrap();
        let data = tempfile::tempdir().unwrap();
        let source = image_in(disk.path(), 2 * MIB);
        let store = PmemStore::open(data.path()).unwrap();
        let result = store.ingest_with(
            &source,
            || match File::options()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&source)
            {
                Ok(_) => Ok(()),
                Err(error) if error.raw_os_error() == Some(libc::EWOULDBLOCK) => Ok(()),
                Err(error) => Err(error.into()),
            },
            &sync_parent,
            &coarse_realtime,
        );
        let error = format!(
            "{:#}",
            result.expect_err("a copy was published although a writer opened the image during it")
        );
        assert!(error.contains("opened for writing"), "{error}");
        assert_eq!(contents(&store), (vec![], vec![]));
        let started = std::time::Instant::now();
        File::options().write(true).open(&source).unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "a writer waited {:?} after the ingest returned",
            started.elapsed()
        );
    }

    /// #1096: an image that a process holds open for writing, through a descriptor or a
    /// writable shared mapping whose descriptor it closed, is refused before anything is
    /// copied: that process can write it during the copy without moving its identity.
    #[test]
    fn an_image_open_for_writing_is_refused() {
        let disk = tempfile::tempdir_in(test_image_dir()).unwrap();
        let data = tempfile::tempdir().unwrap();
        let store = PmemStore::open(data.path()).unwrap();
        let source = image_in(disk.path(), 2 * MIB);
        let writer = File::options().write(true).open(&source).unwrap();
        let error = format!(
            "{:#}",
            store
                .ingest(&source)
                .expect_err("an image open for writing was copied")
        );
        assert!(error.contains("open for writing"), "{error}");
        drop(writer);
        let file = File::options()
            .read(true)
            .write(true)
            .open(&source)
            .unwrap();
        // SAFETY: the test owns the image and nothing truncates it while it is mapped.
        let map = unsafe { memmap2::MmapMut::map_mut(&file).unwrap() };
        drop(file);
        let error = format!(
            "{:#}",
            store
                .ingest(&source)
                .expect_err("an image mapped writable was copied")
        );
        assert!(error.contains("open for writing"), "{error}");
        assert_eq!(contents(&store), (vec![], vec![]));
        drop(map);
        store
            .ingest(&source)
            .expect("the image was refused after its writers went away");
    }

    /// The source symlinks under the store directory, with their targets.
    fn sources(store: &PmemStore) -> Vec<(PathBuf, PathBuf)> {
        let mut found: Vec<(PathBuf, PathBuf)> = std::fs::read_dir(store.dir())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension() == Some(OsStr::new("source")))
            .map(|path| {
                let target = std::fs::read_link(&path).unwrap();
                (path, target)
            })
            .collect();
        found.sort();
        found
    }

    /// A clock this far ahead of the realtime clock, so an image made by the test counts as
    /// unchanged for `IDENTITY_SETTLE`.
    fn settled_clock() -> std::time::Duration {
        coarse_realtime() + std::time::Duration::from_secs(60)
    }

    /// An image whose identity is recorded is found by it without a lease, so a process that
    /// holds it open for writing (and has not written) does not stop the run, and maps the
    /// entry that holds its bytes. A write changes the identity, and the image is hashed and
    /// leased again.
    #[test]
    fn an_unchanged_image_is_found_by_its_identity_without_reading_it() {
        let disk = tempfile::tempdir_in(test_image_dir()).unwrap();
        let data = tempfile::tempdir().unwrap();
        let source = image_in(disk.path(), 2 * MIB);
        let store = PmemStore::open(data.path()).unwrap();
        let entry = store
            .ingest_with(&source, || Ok(()), &sync_parent, &settled_clock)
            .unwrap();
        let recorded = sources(&store);
        assert_eq!(recorded.len(), 1, "{recorded:?}");
        assert_eq!(recorded[0].1, PathBuf::from(entry.file_name().unwrap()));
        assert_eq!(contents(&store).1, Vec::<PathBuf>::new(), "a temp was left");

        let writer = File::options().write(true).open(&source).unwrap();
        assert_eq!(
            store
                .ingest(&source)
                .expect("the recorded identity was not used"),
            entry
        );
        // The settled clock is fake, so make the write land in a later tick than the image's
        // last change, as the real clock guarantees for a recorded identity. The image is on
        // btrfs, which keeps nanoseconds.
        let metadata = std::fs::metadata(&source).unwrap();
        let changed =
            std::time::Duration::new(metadata.ctime() as u64, metadata.ctime_nsec() as u32);
        while coarse_realtime() <= changed + std::time::Duration::from_millis(20) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let mut first = [0u8];
        File::open(&source)
            .unwrap()
            .read_exact_at(&mut first, 0)
            .unwrap();
        writer.write_all_at(&[!first[0]], 0).unwrap();
        let error = format!(
            "{:#}",
            store
                .ingest(&source)
                .expect_err("a recorded identity was used after a write changed the image")
        );
        assert!(error.contains("open for writing"), "{error}");
        drop(writer);
        let changed = store.ingest(&source).unwrap();
        assert_ne!(changed, entry, "a changed image mapped the old entry");
    }

    /// The identity of an image changed less than `IDENTITY_SETTLE` before the lease was
    /// checked is not recorded: a later write in the same timestamp tick would keep it.
    #[test]
    fn an_image_changed_within_the_settle_time_records_no_identity() {
        let disk = tempfile::tempdir_in(test_image_dir()).unwrap();
        let data = tempfile::tempdir().unwrap();
        let source = image_in(disk.path(), 2 * MIB);
        let store = PmemStore::open(data.path()).unwrap();
        let metadata = std::fs::metadata(&source).unwrap();
        let changed =
            std::time::Duration::new(metadata.ctime() as u64, metadata.ctime_nsec() as u32);
        let edge = changed + IDENTITY_SETTLE;
        assert!(identity_is_settled(&metadata, edge));
        assert!(!identity_is_settled(
            &metadata,
            edge - std::time::Duration::from_nanos(1)
        ));
        let clock = || edge - std::time::Duration::from_nanos(1);
        store
            .ingest_with(&source, || Ok(()), &sync_parent, &clock)
            .unwrap();
        assert_eq!(sources(&store), vec![], "a fresh identity was recorded");
    }

    /// Two images with the same bytes have one digest whichever ranges are holes and however
    /// the filesystem reports its data runs, across a segment boundary too, and one changed
    /// byte gives another digest.
    #[test]
    fn the_content_digest_names_the_bytes_not_how_they_are_stored() {
        const LEN: u64 = HASH_SEGMENT + 2 * MIB;
        let mut bytes = vec![0u8; LEN as usize];
        let around = (HASH_SEGMENT - 6 * 4096) as usize;
        bytes[around..around + 12 * 4096].copy_from_slice(&random(12 * 4096));
        bytes[..4096].copy_from_slice(&random(4096));
        let disk = tempfile::tempdir_in(test_image_dir()).unwrap();
        let sparse = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(disk.path().join("sparse"))
            .unwrap();
        sparse.set_len(LEN).unwrap();
        sparse.write_all_at(&bytes[..4096], 0).unwrap();
        sparse
            .write_all_at(&bytes[around..around + 12 * 4096], around as u64)
            .unwrap();
        // Written in full beside the sparse one. Not in /dev/shm: a container's is 64 MiB by
        // default, less than this image, and the write failed with ENOSPC there.
        let full = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(disk.path().join("full"))
            .unwrap();
        full.write_all_at(&bytes, 0).unwrap();
        assert_eq!(
            seek(&full, 0, libc::SEEK_HOLE).unwrap(),
            Some(LEN),
            "the second image has holes, so this test would not compare two layouts"
        );
        let digest = content_digest(&sparse, LEN).unwrap();
        assert_eq!(content_digest(&full, LEN).unwrap(), digest);
        full.write_all_at(&[1], LEN - 1).unwrap();
        assert_ne!(content_digest(&full, LEN).unwrap(), digest);
    }

    /// A refused lease is fatal unless the image's filesystem cannot write it, and an image
    /// open for writing is refused there too.
    #[test]
    fn a_refused_lease_falls_back_only_on_a_filesystem_that_cannot_write() {
        let squashfs = Some(FsType(0x7371_7368));
        let btrfs = Some(nix::sys::statfs::BTRFS_SUPER_MAGIC);
        for errno in [libc::EACCES, libc::EPERM, libc::EINVAL] {
            assert_eq!(
                lease_refusal(Some(errno), squashfs),
                LeaseRefusal::Fallback("squashfs")
            );
        }
        assert_eq!(
            lease_refusal(Some(libc::EAGAIN), squashfs),
            LeaseRefusal::OpenForWriting
        );
        assert_eq!(
            lease_refusal(Some(libc::EAGAIN), btrfs),
            LeaseRefusal::OpenForWriting
        );
        assert_eq!(
            lease_refusal(Some(libc::EACCES), btrfs),
            LeaseRefusal::NotOwner
        );
        assert_eq!(
            lease_refusal(Some(libc::EPERM), None),
            LeaseRefusal::NotOwner
        );
        assert_eq!(
            lease_refusal(Some(libc::EINVAL), btrfs),
            LeaseRefusal::Unsupported
        );
        assert_eq!(
            lease_refusal(Some(libc::ENOLCK), squashfs),
            LeaseRefusal::Failed
        );
    }

    /// Entries are mode 0400, so their owner cannot open one for writing either.
    #[test]
    fn entries_are_read_only_for_their_owner() {
        let disk = tempfile::tempdir_in(test_image_dir()).unwrap();
        let data = tempfile::tempdir().unwrap();
        let source = image_in(disk.path(), 2 * MIB);
        let store = PmemStore::open(data.path()).unwrap();
        let entry = store.ingest(&source).unwrap();
        let mode = std::fs::metadata(&entry).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o400, "{} has mode {mode:o}", entry.display());
        if !nix::unistd::geteuid().is_root() {
            let error = File::options()
                .read(true)
                .write(true)
                .open(&entry)
                .expect_err("the owner opened an entry for writing");
            assert_eq!(error.raw_os_error(), Some(libc::EACCES), "{error}");
        }
    }

    /// When another run publishes the same generation while this one copies, this run uses
    /// that entry: publication never replaces an inode a VM or snapshot may already name.
    #[test]
    fn a_racing_publication_keeps_the_first_inode() {
        let disk = tempfile::tempdir_in(test_image_dir()).unwrap();
        let data = tempfile::tempdir().unwrap();
        let source = image_in(disk.path(), 2 * MIB);
        let store = PmemStore::open(data.path()).unwrap();
        let mut first = None;
        let entry = store
            .ingest_with(
                &source,
                || {
                    let published = store.ingest(&source)?;
                    first = Some(std::fs::metadata(&published)?.ino());
                    Ok(())
                },
                &sync_parent,
                &coarse_realtime,
            )
            .unwrap();
        let first = first.expect("the racing ingest did not run");
        assert_eq!(
            std::fs::metadata(&entry).unwrap().ino(),
            first,
            "publication replaced the entry the other run published"
        );
        assert_eq!(contents(&store), (vec![entry], vec![]));
    }

    /// In a data_dir two users share, the entry of a generation can belong to the other user,
    /// whose mode 0400 keeps this one's Firecracker from opening it. Ingest refuses it rather
    /// than hand Firecracker a path it cannot open. Only root can give a file away, so
    /// `podman unshare` hands the entry to this user's first subordinate uid. A root run is
    /// refused the same entry, though root itself could read it;
    /// `a_root_run_refuses_an_entry_another_user_owns` covers that by giving the entry away
    /// with chown, so this test runs only without root.
    #[test]
    fn an_entry_another_user_owns_is_refused() {
        if nix::unistd::geteuid().is_root() {
            eprintln!("skipping: a_root_run_refuses_an_entry_another_user_owns covers root");
            return;
        }
        let disk = tempfile::tempdir_in(test_image_dir()).unwrap();
        let data = tempfile::tempdir().unwrap();
        let source = image_in(disk.path(), 2 * MIB);
        let store = PmemStore::open(data.path()).unwrap();
        let entry = store.ingest(&source).unwrap();
        let status = std::process::Command::new("podman")
            .args(["unshare", "chown", "1:1"])
            .arg(&entry)
            .status()
            .expect("running podman unshare");
        assert!(
            status.success(),
            "podman unshare chown {} failed: {status}",
            entry.display()
        );
        let owner = std::fs::metadata(&entry).unwrap().uid();
        assert_ne!(
            owner,
            nix::unistd::geteuid().as_raw(),
            "{} still belongs to this user",
            entry.display()
        );
        let error = format!(
            "{:#}",
            store
                .ingest(&source)
                .expect_err("an entry this user cannot read was used")
        );
        assert!(error.contains("another user's copies"), "{error}");
        assert!(error.contains(&entry.display().to_string()), "{error}");
    }

    /// A run uses its own entries whatever their group and, under sudo, the invoker's entries
    /// with the invoker's group or the run's: the ids a VM's holder namespace maps, which are
    /// all Firecracker can open a mode 0400 entry as.
    #[test]
    fn only_entries_firecracker_can_open_are_usable() {
        let rootless = (1000, 1000);
        assert!(
            entry_owner_is_mapped((1000, 1000), rootless, &[]),
            "a run without root refused its own entry"
        );
        assert!(
            entry_owner_is_mapped((1000, 3000), rootless, &[]),
            "a run without root refused its own entry with another group"
        );
        assert!(
            !entry_owner_is_mapped((2000, 2000), rootless, &[]),
            "a run without root used another user's entry"
        );
        let root = (0, 0);
        let invoker = [(1000, 1000)];
        assert!(
            entry_owner_is_mapped((0, 0), root, &invoker),
            "a root run refused its own entry"
        );
        assert!(
            entry_owner_is_mapped((1000, 1000), root, &invoker),
            "a root run refused the invoker's entry"
        );
        assert!(
            entry_owner_is_mapped((1000, 0), root, &invoker),
            "a root run refused the invoker's entry with root's group"
        );
        assert!(
            !entry_owner_is_mapped((2000, 2000), root, &invoker),
            "a root run with an invoker used another user's entry"
        );
        assert!(
            !entry_owner_is_mapped((1000, 3000), root, &invoker),
            "a root run used the invoker's entry with a group its namespace does not map"
        );
        assert!(
            !entry_owner_is_mapped((2000, 2000), root, &[]),
            "a root run without an invoker used another user's entry"
        );
        // A sudo run by 1000 for a store 2000 owns maps both: the store owner's entry is
        // readable with its own group, and a third user's still is not. RED BEFORE THE FIX
        // (stand-in review of #2258): the rule mapped the invoker only and refused it.
        let both = [(1000, 1000), (2000, 2000)];
        assert!(
            entry_owner_is_mapped((2000, 2000), root, &both),
            "a root run refused the store owner's entry its namespace maps"
        );
        assert!(
            !entry_owner_is_mapped((3000, 3000), root, &both),
            "a root run used a third user's entry"
        );
        assert!(
            !entry_owner_is_mapped((2000, 3000), root, &both),
            "a root run used the store owner's entry with a group its namespace does not map"
        );
    }

    /// A root run refuses an entry of a user outside its VM's holder namespace, though root
    /// itself can read it: Firecracker in that namespace could not open it.
    #[cfg(feature = "privileged-tests")]
    #[test]
    fn a_root_run_refuses_an_entry_another_user_owns() {
        assert!(
            nix::unistd::geteuid().is_root(),
            "privileged tests run as root"
        );
        const OTHER: u32 = 3000;
        let invoker = crate::setup::sudo_invoker().map(|user| user.uid.as_raw());
        let sudo_uid = std::env::var("SUDO_UID")
            .ok()
            .and_then(|uid| uid.parse::<u32>().ok());
        assert!(
            invoker != Some(OTHER) && sudo_uid != Some(OTHER),
            "uid {OTHER} invoked this run, so its entries are usable; pick another fixture uid"
        );
        let disk = tempfile::tempdir_in(test_image_dir()).unwrap();
        let data = tempfile::tempdir().unwrap();
        let source = image_in(disk.path(), 2 * MIB);
        let store = PmemStore::open(data.path()).unwrap();
        let entry = store.ingest(&source).unwrap();
        nix::unistd::chown(
            &entry,
            Some(Uid::from_raw(OTHER)),
            Some(Gid::from_raw(OTHER)),
        )
        .unwrap();
        let error = format!(
            "{:#}",
            store
                .ingest(&source)
                .expect_err("a root run used an entry of a user outside its namespace")
        );
        assert!(
            error.contains("uid 0 cannot use pmem store entry"),
            "{error}"
        );
        assert!(error.contains(&entry.display().to_string()), "{error}");
    }

    /// Each owner a run cannot use is refused with a message that says why, and the
    /// invoker's entry passes in a root run with an invoker.
    #[test]
    fn each_owner_a_run_cannot_use_is_refused_with_its_reason() {
        let store = Path::new("/data/pmem");
        let entry = store.join(format!("{}.img", "a".repeat(64)));
        let check = |owner, own, invoker| {
            check_entry_owner(
                &entry,
                owner,
                store,
                RunIds {
                    own,
                    invoker,
                    store_owner: None,
                },
            )
        };
        let refusal = |owner, own, invoker| {
            format!(
                "{:#}",
                check(owner, own, invoker).expect_err("an entry the run cannot use passed")
            )
        };
        check((1000, 1000), (0, 0), Some((1000, 1000))).expect("the invoker's entry was refused");
        for (owner, own, invoker, reason) in [
            (
                (1000, 3000),
                (0, 0),
                Some((1000, 1000)),
                "belongs to the sudo invoker",
            ),
            ((0, 0), (1000, 1000), None, "belongs to root"),
            ((1000, 1000), (0, 0), None, "no sudo invoker"),
            ((2000, 2000), (1000, 1000), None, "another user's copies"),
            (
                (2000, 2000),
                (0, 0),
                Some((1000, 1000)),
                "another user's copies",
            ),
        ] {
            let error = refusal(owner, own, invoker);
            assert!(
                error.contains(reason) && error.contains(&entry.display().to_string()),
                "owner {owner:?}, run {own:?}, invoker {invoker:?}: {error}"
            );
        }
    }

    /// Firecracker is only ever given a store entry.
    #[test]
    fn attach_refuses_a_path_outside_the_store() {
        let disk = tempfile::tempdir_in(test_image_dir()).unwrap();
        let data = tempfile::tempdir().unwrap();
        let source = image_in(disk.path(), 2 * MIB);
        let store = PmemStore::open(data.path()).unwrap();
        let entry = store.ingest(&source).unwrap();
        let device = |path: &Path| PmemDevice {
            path: path.display().to_string(),
            source: source.display().to_string(),
            mount_path: "/mnt/cache".to_string(),
            identity: String::new(),
        };
        assert_eq!(store.attach_path(&device(&entry)).unwrap(), entry);
        for outside in [
            source.clone(),
            store.dir().join("tmp").join(entry.file_name().unwrap()),
            store.dir().join("cache.img"),
        ] {
            let error = format!(
                "{:#}",
                store
                    .attach_path(&device(&outside))
                    .expect_err("a path outside the store was attached")
            );
            assert!(
                error.contains("not an entry of the pmem image store"),
                "{error}"
            );
        }
    }

    /// A symlink at `<data_dir>/pmem` or at its `tmp` is refused, and nothing is created
    /// where it points. A root run creates the store's directories and hands them to the
    /// user who ran sudo, so following a symlink that user planted would make root create
    /// directories wherever it points and hand them over, /etc included.
    #[test]
    fn a_symlink_at_the_store_or_its_temp_directory_is_refused() {
        let elsewhere = tempfile::tempdir().unwrap();
        for at in ["pmem", "pmem/tmp"] {
            let data = tempfile::tempdir().unwrap();
            if at == "pmem/tmp" {
                std::fs::create_dir(data.path().join("pmem")).unwrap();
            }
            std::os::unix::fs::symlink(elsewhere.path(), data.path().join(at)).unwrap();
            let error = format!(
                "{:#}",
                PmemStore::open(data.path())
                    .expect_err("a store reached through a symlink was opened")
            );
            assert!(error.contains("is not a directory"), "{at}: {error}");
            assert_eq!(
                std::fs::read_dir(elsewhere.path()).unwrap().count(),
                0,
                "opening the store created something through the symlink at {at}"
            );
        }
    }

    /// Without a sudo invoker nothing is handed back, so a directory put at the name between
    /// the mkdirat and the open is used as found: a check there would protect no one, and
    /// it would refuse a filesystem that gives a new directory another owner.
    #[test]
    fn a_created_directory_is_checked_only_when_it_will_be_handed_back() {
        let data = tempfile::tempdir().unwrap();
        let parent = File::open(data.path()).unwrap();
        let store = data.path().join("pmem");
        let prepared = data.path().join("prepared");
        std::fs::create_dir(&prepared).unwrap();
        std::fs::write(prepared.join("entry"), b"x").unwrap();
        let swap = |path: &Path| std::fs::rename(&prepared, path).unwrap();
        let steps = CreateSteps {
            created: &swap,
            ..CreateSteps::REAL
        };
        let (_, created) = open_or_create_dir(&parent, "pmem", &store, None, steps, leave_empty)
            .expect("without a hand-back the directory is used as found");
        assert!(
            created,
            "the mkdirat succeeded, so the call created the name"
        );
        assert!(
            store.join("entry").exists(),
            "the swapped-in directory was not the one used"
        );
    }

    /// A copy-on-write source is cloned into a store whose temp directory makes new files
    /// nodatacow (`chattr +C` on the directory): the temp drops the flag it inherited,
    /// since btrfs refuses a clone between a nodatacow file and a copy-on-write one.
    #[test]
    fn a_copy_on_write_source_is_cloned_into_a_nodatacow_directory() {
        let dir = tempfile::tempdir_in("/mnt/fcvm-btrfs").expect("temp dir on the btrfs store");
        assert_eq!(
            fs_type(dir.path()),
            nix::sys::statfs::BTRFS_SUPER_MAGIC,
            "/mnt/fcvm-btrfs is not btrfs here, so this test would not cover a clone"
        );
        let nocow = dir.path().join("nocow");
        std::fs::create_dir(&nocow).unwrap();
        let nocow_dir = File::open(&nocow).unwrap();
        let flags = inode_flags(&nocow_dir).expect("btrfs has inode flags");
        set_inode_flags(&nocow_dir, flags | FS_NOCOW_FL).expect("chattr +C on a directory");
        let source = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.path().join("image"))
            .unwrap();
        assert_eq!(inode_flags(&source).unwrap() & FS_NOCOW_FL, 0);
        const LEN: u64 = 4 * MIB;
        source.set_len(LEN).unwrap();
        let bytes = random(MIB as usize);
        source.write_all_at(&bytes, 0).unwrap();
        let copy = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(nocow.join("copy"))
            .unwrap();
        assert_ne!(
            inode_flags(&copy).unwrap() & FS_NOCOW_FL,
            0,
            "the temp did not inherit nodatacow, so this test would not cover clearing it"
        );

        let method = copy_image(&source, &copy, LEN).unwrap();
        assert_eq!(
            method,
            CopyMethod::Reflink,
            "the copy-on-write source was copied byte by byte"
        );
        let mut read = vec![0u8; MIB as usize];
        copy.read_exact_at(&mut read, 0).unwrap();
        assert!(read == bytes, "the clone differs");
    }

    /// A source whose data runs hold all-zero blocks, here a fully allocated one, still
    /// gives a sparse copy: a filesystem that cannot report holes reports every block as
    /// data, and writing its zeros would allocate them. The first MiB repeats random, zero
    /// and random 4 KiB blocks, so a run of data blocks also ends at a zero block in the
    /// middle of one read and has to be written there. The whole copy is compared.
    #[test]
    fn the_byte_copy_leaves_zero_blocks_unwritten() {
        let shm = tempfile::tempdir_in("/dev/shm").unwrap();
        assert_eq!(
            fs_type(shm.path()),
            TMPFS_MAGIC,
            "/dev/shm is not tmpfs here"
        );
        let data = tempfile::tempdir().unwrap();
        assert_ne!(dev(shm.path()), dev(data.path()));
        // Written in full into /dev/shm, which is 64 MiB in a container by default and shared
        // with the tests that run beside this one: 32 MiB failed with ENOSPC there.
        const LEN: u64 = 8 * MIB;
        let mut expected = vec![0u8; LEN as usize];
        for (index, block) in expected[..MIB as usize].chunks_mut(ZERO_BLOCK).enumerate() {
            if index % 3 != 1 {
                block.copy_from_slice(&random(ZERO_BLOCK));
            }
        }
        expected[(LEN - MIB) as usize..].copy_from_slice(&random(MIB as usize));
        let source = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(shm.path().join("image"))
            .unwrap();
        source.write_all_at(&expected, 0).unwrap();
        assert!(
            source.metadata().unwrap().blocks() * 512 >= LEN,
            "the source is not fully allocated, so this test would not cover the zero skip"
        );
        assert_eq!(seek(&source, 0, libc::SEEK_HOLE).unwrap(), Some(LEN));
        let copy = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(data.path().join("copy"))
            .unwrap();

        assert_eq!(copy_image(&source, &copy, LEN).unwrap(), CopyMethod::Bytes);
        copy.sync_all().unwrap();
        let metadata = copy.metadata().unwrap();
        assert_eq!(metadata.len(), LEN);
        let mut read = vec![0u8; LEN as usize];
        copy.read_exact_at(&mut read, 0).unwrap();
        let first_difference = read.iter().zip(&expected).position(|(a, b)| a != b);
        assert_eq!(first_difference, None, "the copy differs from the source");
        let allocated = metadata.blocks() * 512;
        assert!(
            allocated < 4 * MIB,
            "the copy allocates {allocated} bytes for under 2 MiB of non-zero data in {LEN} bytes"
        );
    }

    /// The store hands back only what a run created: `open_or_create_dir` and `open_lock`
    /// report whether this call created the directory or the lock, and refuse a symlink
    /// there, with and without an invoker. A lock that is a FIFO is refused, and the open does
    /// not block on it.
    #[test]
    fn the_store_reports_which_directories_and_lock_it_created() {
        let me = this_user();
        for invoker in [Some(&me), None] {
            let data = tempfile::tempdir().unwrap();
            let parent = File::open(data.path()).unwrap();
            let store = data.path().join("pmem");
            let open = || {
                open_or_create_dir(
                    &parent,
                    "pmem",
                    &store,
                    invoker,
                    CreateSteps::REAL,
                    leave_empty,
                )
            };
            let (_, created) = open().unwrap();
            assert!(
                created,
                "invoker {}: a new directory was not reported as created",
                invoker.is_some()
            );
            let (_, created) = open().unwrap();
            assert!(
                !created,
                "invoker {}: an existing directory was reported as created",
                invoker.is_some()
            );
            let other = data.path().join("other");
            std::fs::create_dir(&other).unwrap();
            std::os::unix::fs::symlink(&store, other.join("pmem")).unwrap();
            let other_dir = File::open(&other).unwrap();
            open_or_create_dir(
                &other_dir,
                "pmem",
                &other.join("pmem"),
                invoker,
                CreateSteps::REAL,
                leave_empty,
            )
            .expect_err("a symlink was taken as a store directory");
        }

        let data = tempfile::tempdir().unwrap();
        let parent = File::open(data.path()).unwrap();
        let store = data.path().join("pmem");
        let (dir, _) = open_or_create_dir(
            &parent,
            "pmem",
            &store,
            None,
            CreateSteps::REAL,
            leave_empty,
        )
        .unwrap();
        let lock = store.join(".lock");
        assert!(
            open_lock(&dir, &lock).unwrap().1,
            "a new lock was not reported as created"
        );
        assert!(
            !open_lock(&dir, &lock).unwrap().1,
            "an existing lock was reported as created"
        );

        let other = data.path().join("other");
        std::fs::create_dir(&other).unwrap();
        let other_dir = File::open(&other).unwrap();
        let other_lock = other.join(".lock");
        nix::unistd::mkfifo(&other_lock, Mode::from_bits_truncate(0o600)).unwrap();
        let error = format!(
            "{:#}",
            open_lock(&other_dir, &other_lock).expect_err("a FIFO was taken as the lock")
        );
        assert!(error.contains("not a regular file"), "{error}");
        std::fs::remove_file(&other_lock).unwrap();
        std::os::unix::fs::symlink(&lock, &other_lock).unwrap();
        open_lock(&other_dir, &other_lock).expect_err("a symlink was taken as the lock");
    }

    /// The mode bits of `path`, setuid, setgid and sticky included.
    fn mode_of(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    /// Create `<data>/pmem` for an invoker, this user, renaming `prepared` onto the directory
    /// mkdirat made, under its temporary name, before the run opens it, as the owner of
    /// `data` can. Returns the result and the temporary name's path.
    fn create_store_dir_swapping_in(
        data: &Path,
        prepared: &Path,
    ) -> (Result<(File, bool)>, PathBuf) {
        let parent = File::open(data).unwrap();
        let created = RefCell::new(None);
        let swap = |path: &Path| {
            std::fs::rename(prepared, path).unwrap();
            *created.borrow_mut() = Some(path.to_path_buf());
        };
        let steps = CreateSteps {
            created: &swap,
            ..CreateSteps::REAL
        };
        let me = this_user();
        let result = open_or_create_dir(
            &parent,
            "pmem",
            &data.join("pmem"),
            Some(&me),
            steps,
            leave_empty,
        );
        let created = created.into_inner().expect("mkdirat made no directory");
        (result, created)
    }

    /// A non-empty directory put in place of the one mkdirat made, before the open, is
    /// refused, not reported as created: under sudo the run would hand it to the invoking
    /// user, who owns the store's parent and can make that swap. This one has the creation
    /// mode and the run's owner, so only its entries tell it from the one mkdirat made.
    #[test]
    fn a_non_empty_directory_swapped_in_after_mkdirat_is_refused() {
        let data = tempfile::tempdir().unwrap();
        let prepared = data.path().join("prepared");
        std::fs::create_dir(&prepared).unwrap();
        std::fs::set_permissions(&prepared, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(prepared.join("victim"), b"another user's file").unwrap();
        let (result, swapped) = create_store_dir_swapping_in(data.path(), &prepared);
        let error = format!(
            "{:#}",
            result.expect_err("a non-empty directory swapped in after mkdirat was accepted")
        );
        assert!(error.contains("changed while fcvm created it"), "{error}");
        assert!(error.contains("victim"), "{error}");
        assert_eq!(
            mode_of(&swapped),
            0o700,
            "the refused directory's mode was changed"
        );
        assert!(
            swapped.join("victim").exists(),
            "the refused directory lost its entry"
        );
        assert!(
            !data.path().join("pmem").exists(),
            "the refused directory was published"
        );
    }

    /// An empty directory with mode 1777, a shared sticky directory, put in place of the one
    /// mkdirat made, before the open, is refused: handing it over would let the invoking user
    /// remove other users' files in it.
    #[test]
    fn a_sticky_directory_swapped_in_after_mkdirat_is_refused() {
        let data = tempfile::tempdir().unwrap();
        let prepared = data.path().join("prepared");
        std::fs::create_dir(&prepared).unwrap();
        std::fs::set_permissions(&prepared, std::fs::Permissions::from_mode(0o1777)).unwrap();
        let (result, swapped) = create_store_dir_swapping_in(data.path(), &prepared);
        let error = format!(
            "{:#}",
            result.expect_err("a 1777 directory swapped in after mkdirat was accepted")
        );
        assert!(error.contains("changed while fcvm created it"), "{error}");
        assert!(error.contains("1777"), "{error}");
        assert_eq!(
            mode_of(&swapped),
            0o1777,
            "the refused directory's mode was changed"
        );
        assert!(
            !data.path().join("pmem").exists(),
            "the refused directory was published"
        );
    }

    /// A root run under sudo publishes the store directory and its tmp only once they belong
    /// to the invoker with their final mode. A rootless run of that user racing it never finds
    /// either one still root's with mode 0700, where it could neither open the store nor
    /// create a temp. No directory under a temporary name is left behind.
    #[cfg(feature = "privileged-tests")]
    #[test]
    fn a_sudo_run_publishes_store_directories_only_once_they_are_the_invokers() {
        assert!(
            nix::unistd::geteuid().is_root(),
            "privileged tests run as root"
        );
        const INVOKER: u32 = 2000;
        let invoker = user(INVOKER, INVOKER);
        let data = tempfile::tempdir().unwrap();
        let final_mode = 0o777 & !crate::utils::process_umask().unwrap();
        let finals = [data.path().join("pmem"), data.path().join("pmem/tmp")];
        let found = |path: &Path| match std::fs::symlink_metadata(path) {
            Ok(metadata) => Some((metadata.uid(), metadata.gid(), metadata.mode() & 0o7777)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => panic!("{}: {error}", path.display()),
        };
        let seen = RefCell::new(Vec::new());
        let check = |step: &str, at: &Path| {
            seen.borrow_mut().push(step.to_string());
            for path in &finals {
                if let Some(found) = found(path) {
                    assert_eq!(
                        found,
                        (INVOKER, INVOKER, final_mode),
                        "{step} {}: {} is visible as uid {}, gid {}, mode {:04o} before it is \
                         the invoker's with mode {final_mode:04o}",
                        at.display(),
                        path.display(),
                        found.0,
                        found.1,
                        found.2
                    );
                }
            }
        };
        let created = |at: &Path| check("created", at);
        let publishing = |at: &Path| check("publishing", at);
        let steps = CreateSteps {
            created: &created,
            publishing: &publishing,
            ..CreateSteps::REAL
        };
        let store = PmemStore::open_with(data.path(), Some(&invoker), steps).unwrap();
        assert_eq!(
            seen.into_inner(),
            ["created", "created", "publishing", "publishing"],
            "the store directory and its tmp were not each made and then published"
        );
        for path in &finals {
            assert_eq!(
                found(path),
                Some((INVOKER, INVOKER, final_mode)),
                "{}",
                path.display()
            );
        }
        assert_eq!(names_in(data.path()), ["pmem"]);
        assert_eq!(names_in(&data.path().join("pmem")), ["tmp"]);
        drop(store);
    }

    /// A run under sudo that another run beats to publishing the store directory, and then
    /// its tmp, opens the directories that run published and removes its own, the tmp it had
    /// made inside the losing store directory included.
    #[test]
    fn a_run_that_loses_the_publication_race_opens_the_winners_directories() {
        let data = tempfile::tempdir().unwrap();
        let finals = [data.path().join("pmem"), data.path().join("pmem/tmp")];
        let winners = RefCell::new(Vec::new());
        let publish_first = |to: &Path| {
            if finals.iter().any(|path| path == to) {
                std::fs::create_dir(to).unwrap();
                let ino = std::fs::metadata(to).unwrap().ino();
                winners.borrow_mut().push((to.to_path_buf(), ino));
            }
        };
        let steps = CreateSteps {
            publishing: &publish_first,
            ..CreateSteps::REAL
        };
        let store = PmemStore::open_with(data.path(), Some(&this_user()), steps).unwrap();
        let ino = |dir: &File| dir.metadata().unwrap().ino();
        assert_eq!(
            winners.into_inner(),
            [
                (finals[0].clone(), ino(&store.pmem)),
                (finals[1].clone(), ino(&store.tmp))
            ],
            "the run did not lose both publications and open what the other run published"
        );
        assert_eq!(names_in(data.path()), ["pmem"]);
        assert_eq!(names_in(&finals[0]), ["tmp"]);
    }

    /// A directory whose hand-over to the sudo invoker did not take (a failed chown is only
    /// logged) is removed, not published: published, it would stay root's with mode 0700, and
    /// no rootless run of the invoker could open the store or create a temp in it.
    #[test]
    fn a_directory_the_invoker_did_not_receive_is_not_published() {
        let data = tempfile::tempdir().unwrap();
        let me = this_user();
        let invoker = user(me.uid.as_raw() + 1, me.gid.as_raw() + 1);
        let keep = |_: &File, _: &Path, _: &User| {};
        let steps = CreateSteps {
            hand_over: &keep,
            ..CreateSteps::REAL
        };
        let error = format!(
            "{:#}",
            PmemStore::open_with(data.path(), Some(&invoker), steps)
                .expect_err("a directory the invoker did not receive was published")
        );
        assert!(error.contains("could not hand"), "{error}");
        assert_eq!(
            names_in(data.path()),
            Vec::<String>::new(),
            "a directory the invoker did not receive was left behind"
        );
    }

    /// A directory this run made under a temporary name and could not finish after it passed
    /// the check is removed: a failed mode change of the store directory, and one of its tmp,
    /// which fails the store directory's populate step. Left behind, one would pile up in the
    /// data_dir on every such run under sudo.
    #[test]
    fn a_directory_that_fails_after_its_check_is_removed() {
        for failing in [".pmem-creating-", ".tmp-creating-"] {
            let data = tempfile::tempdir().unwrap();
            let fail = |dir: &File, path: &Path, mode: u32| {
                let name = path.file_name().unwrap().to_string_lossy();
                if name.starts_with(failing) {
                    return Err(std::io::Error::from_raw_os_error(libc::EIO));
                }
                set_dir_mode(dir, path, mode)
            };
            let steps = CreateSteps {
                set_mode: &fail,
                ..CreateSteps::REAL
            };
            let error = format!(
                "{:#}",
                PmemStore::open_with(data.path(), Some(&this_user()), steps)
                    .expect_err("a failed mode change was ignored")
            );
            assert!(error.contains("setting the mode of"), "{failing}: {error}");
            assert_eq!(
                names_in(data.path()),
                Vec::<String>::new(),
                "{failing}: a directory this run made was left behind"
            );
        }
    }

    /// The store refuses a tmp whose name no longer leads to the directory it holds, as it
    /// refuses such a store directory.
    #[test]
    fn the_store_refuses_a_tmp_that_is_not_the_one_it_holds() {
        let data = tempfile::tempdir().unwrap();
        let store = PmemStore::open(data.path()).unwrap();
        canonical_store_dir(data.path(), &store.pmem, Some(&store.tmp))
            .expect("the store's own tmp was refused");
        let tmp = store.dir().join("tmp");
        std::fs::rename(&tmp, store.dir().join("old-tmp")).unwrap();
        std::fs::create_dir(&tmp).unwrap();
        let error = format!(
            "{:#}",
            canonical_store_dir(data.path(), &store.pmem, Some(&store.tmp))
                .expect_err("a tmp the run does not hold was accepted")
        );
        assert!(error.contains("temp directory"), "{error}");
        assert!(error.contains("was replaced"), "{error}");
    }

    /// A directory this call created is reported as created and ends with the mode a
    /// plain mkdir gives in the same parent, 0777 less the umask, with the setgid bit a
    /// setgid parent passes down, whether it was made in place or published for an invoker.
    #[test]
    fn a_directory_this_call_created_ends_with_the_mode_mkdir_gives() {
        let me = this_user();
        for (invoker, setgid_parent) in [
            (None, false),
            (None, true),
            (Some(&me), false),
            (Some(&me), true),
        ] {
            let data = tempfile::tempdir().unwrap();
            if setgid_parent {
                std::fs::set_permissions(data.path(), std::fs::Permissions::from_mode(0o2700))
                    .unwrap();
            }
            let reference = data.path().join("reference");
            std::fs::create_dir(&reference).unwrap();
            assert_eq!(
                mode_of(&reference) & 0o2000 != 0,
                setgid_parent,
                "mkdir did not pass the parent's setgid bit down, so this case tests nothing"
            );
            let parent = File::open(data.path()).unwrap();
            let store = data.path().join("pmem");
            let (dir, created) = open_or_create_dir(
                &parent,
                "pmem",
                &store,
                invoker,
                CreateSteps::REAL,
                leave_empty,
            )
            .unwrap();
            assert!(created, "a new directory was not reported as created");
            assert_eq!(
                dir.metadata().unwrap().permissions().mode() & 0o7777,
                mode_of(&reference),
                "invoker {}, setgid parent {setgid_parent}: the store directory's mode differs \
                 from mkdir's",
                invoker.is_some()
            );
        }
    }

    /// What a sync step was asked to sync: the name that had appeared in the directory, the
    /// directory's inode, and whether the directory held that name then.
    type Synced = (String, u64, bool);

    /// A sync step that records each call in `log` and then syncs.
    fn recording_sync(
        log: &RefCell<Vec<Synced>>,
    ) -> impl Fn(&File, &Path) -> std::io::Result<()> + '_ {
        move |parent: &File, child: &Path| {
            let name = child.file_name().unwrap();
            let held = entries(parent, child)
                .unwrap()
                .any(|held| held.unwrap().as_os_str() == name);
            let ino = parent.metadata()?.ino();
            log.borrow_mut()
                .push((name.to_string_lossy().into_owned(), ino, held));
            sync_parent(parent, child)
        }
    }

    /// A sync step that fails.
    fn failing_sync(_: &File, _: &Path) -> std::io::Result<()> {
        Err(std::io::Error::from_raw_os_error(libc::EIO))
    }

    /// Creating the store syncs `tmp` into the store directory and the store directory into
    /// the data_dir, each after it appears there and before `open` returns, whether it is made
    /// in place or published under sudo; `tmp` is synced again when the run opens it by name.
    /// Without the syncs a host crash can remove the store while a snapshot that names one of
    /// its entries survives. A failed sync fails the open.
    #[test]
    fn creating_the_store_syncs_each_new_directory_into_its_parent() {
        let me = this_user();
        for invoker in [None, Some(&me)] {
            let data = tempfile::tempdir().unwrap();
            let log = RefCell::new(Vec::new());
            let record = recording_sync(&log);
            let steps = CreateSteps {
                sync_parent: &record,
                ..CreateSteps::REAL
            };
            let store = PmemStore::open_with(data.path(), invoker, steps).unwrap();
            let data_ino = std::fs::metadata(data.path()).unwrap().ino();
            let store_ino = store.pmem.metadata().unwrap().ino();
            assert_eq!(
                log.take(),
                [
                    ("tmp".to_string(), store_ino, true),
                    ("pmem".to_string(), data_ino, true),
                    ("tmp".to_string(), store_ino, true)
                ],
                "invoker {}: tmp and the store directory were not each synced, after they \
                 appeared, into the directory that holds them",
                invoker.is_some()
            );
        }
        let data = tempfile::tempdir().unwrap();
        let steps = CreateSteps {
            sync_parent: &failing_sync,
            ..CreateSteps::REAL
        };
        let error = format!(
            "{:#}",
            PmemStore::open_with(data.path(), None, steps).expect_err("a failed sync was ignored")
        );
        assert!(
            error.contains("syncing the directory that holds"),
            "{error}"
        );
    }

    /// Ingest syncs the store directory once before it returns an entry: one it published,
    /// one another run published while it copied, and one it found already there. Another
    /// run links its entry before it syncs the directory, so without the sync a found entry
    /// could vanish in a host crash after this run booted a VM or saved a snapshot that names
    /// it. A failed sync fails the ingest.
    #[test]
    fn ingest_syncs_the_store_directory_before_it_returns_an_entry() {
        let data = tempfile::tempdir().unwrap();
        let store = PmemStore::open(data.path()).unwrap();
        let store_ino = store.pmem.metadata().unwrap().ino();
        let disk = tempfile::tempdir_in(test_image_dir()).unwrap();
        let source = image_in(disk.path(), 2 * MIB);
        let raced_disk = tempfile::tempdir_in(test_image_dir()).unwrap();
        let raced = image_in(raced_disk.path(), 2 * MIB);
        let ingest = |case: &str, source: &Path, after_copy: &dyn Fn() -> Result<()>| {
            let log = RefCell::new(Vec::new());
            let record = recording_sync(&log);
            let entry = store
                .ingest_with(source, after_copy, &record, &coarse_realtime)
                .unwrap();
            let name = entry.file_name().unwrap().to_string_lossy().into_owned();
            assert_eq!(
                log.take(),
                [(name, store_ino, true)],
                "{case}: ingest did not sync the store directory, holding the entry, once \
                 before it returned the entry"
            );
        };
        ingest("published", &source, &|| Ok(()));
        ingest("lost the race", &raced, &|| store.ingest(&raced).map(drop));
        ingest("found", &source, &|| Ok(()));
        let error = format!(
            "{:#}",
            store
                .ingest_with(&source, || Ok(()), &failing_sync, &coarse_realtime)
                .expect_err("a failed sync of a found entry was ignored")
        );
        assert!(
            error.contains("syncing the directory that holds"),
            "{error}"
        );
    }

    /// A run that finds the store directory, or its tmp, already there syncs it into the
    /// directory that holds it before `open` returns, as it syncs one it creates. Another run
    /// makes a directory before it syncs the parent, so a name found a moment after it
    /// appeared need not survive a host crash yet, while a VM or a snapshot of this run can
    /// name an entry inside it. Covered: both directories found, the store directory found
    /// before the run that made it created its tmp, each with and without an invoker, and a
    /// sudo run that loses both publications and opens the winner's directories.
    #[test]
    fn a_run_that_finds_a_store_directory_syncs_it_into_its_parent() {
        let me = this_user();
        let synced = |data: &Path, store: &PmemStore| {
            [
                (
                    "pmem".to_string(),
                    std::fs::metadata(data).unwrap().ino(),
                    true,
                ),
                (
                    "tmp".to_string(),
                    store.pmem.metadata().unwrap().ino(),
                    true,
                ),
            ]
        };
        for invoker in [None, Some(&me)] {
            for with_tmp in [true, false] {
                let data = tempfile::tempdir().unwrap();
                std::fs::create_dir(data.path().join("pmem")).unwrap();
                if with_tmp {
                    std::fs::create_dir(data.path().join("pmem/tmp")).unwrap();
                }
                let log = RefCell::new(Vec::new());
                let record = recording_sync(&log);
                let steps = CreateSteps {
                    sync_parent: &record,
                    ..CreateSteps::REAL
                };
                let store = PmemStore::open_with(data.path(), invoker, steps).unwrap();
                assert_eq!(
                    log.take(),
                    synced(data.path(), &store),
                    "invoker {}, tmp already there {with_tmp}: the store directory and tmp were \
                     not each synced into the directory that holds them",
                    invoker.is_some()
                );
            }
        }

        let data = tempfile::tempdir().unwrap();
        let finals = [data.path().join("pmem"), data.path().join("pmem/tmp")];
        let publish_first = |to: &Path| {
            if finals.iter().any(|path| path == to) {
                std::fs::create_dir(to).unwrap();
            }
        };
        let log = RefCell::new(Vec::new());
        let record = recording_sync(&log);
        let steps = CreateSteps {
            publishing: &publish_first,
            sync_parent: &record,
            ..CreateSteps::REAL
        };
        let store = PmemStore::open_with(data.path(), Some(&me), steps).unwrap();
        // The first sync is of the tmp this run made inside its own store directory, which it
        // removed when it lost.
        let log = log.take();
        assert!(
            log.ends_with(&synced(data.path(), &store)),
            "a run that lost both publications did not sync the winner's store directory and \
             tmp into the directories that hold them: {log:?}"
        );
    }

    /// The pieces of `bytes` that hold a non-zero byte, as an archive carries a file: runs
    /// on 512-byte boundaries, cut into pieces of at most `piece` bytes.
    fn data_pieces(bytes: &[u8], piece: usize) -> Vec<(u64, &[u8])> {
        let mut pieces = Vec::new();
        let mut run: Option<usize> = None;
        let blocks = bytes.len().div_ceil(512);
        for block in 0..=blocks {
            let start = block * 512;
            let data = block < blocks && !is_zero(&bytes[start..(start + 512).min(bytes.len())]);
            match (data, run) {
                (true, None) => run = Some(start),
                (false, Some(first)) => {
                    let end = start.min(bytes.len());
                    let mut at = first;
                    while at < end {
                        let stop = (at + piece).min(end);
                        pieces.push((at as u64, &bytes[at..stop]));
                        at = stop;
                    }
                    run = None;
                }
                _ => {}
            }
        }
        pieces
    }

    fn stream_digest(len: u64, pieces: &[(u64, &[u8])]) -> [u8; 32] {
        let mut digest = StreamDigest::new(len);
        for (offset, bytes) in pieces {
            digest.piece(*offset, bytes).unwrap();
        }
        digest.finish()
    }

    /// The digest of an image's bytes as they arrive in a stream is the digest of the file
    /// that holds them, whatever the pieces are: whole MiBs with their zeros, data runs on
    /// 512-byte boundaries in pieces that end inside 4 KiB blocks, and pieces smaller than
    /// a block. One changed byte changes it.
    #[test]
    fn the_stream_digest_is_the_content_digest_of_the_same_bytes() {
        const LEN: u64 = HASH_SEGMENT + 2 * MIB;
        let mut bytes = vec![0u8; LEN as usize];
        let mut put = |at: usize, len: usize| bytes[at..at + len].copy_from_slice(&random(len));
        // The first block, a run across the segment boundary, a run that starts and ends
        // inside 4 KiB blocks, two runs with an all-zero block between them, and the last
        // block of the image.
        put(0, 4096);
        put((HASH_SEGMENT - 6 * 4096) as usize, 12 * 4096);
        put(3 * MIB as usize + 512, 4096 + 1024);
        put(5 * MIB as usize, 4096);
        put(5 * MIB as usize + 2 * 4096, 4096);
        put((LEN - 4096) as usize, 4096);
        let disk = tempfile::tempdir_in(test_image_dir()).unwrap();
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(disk.path().join("image"))
            .unwrap();
        file.write_all_at(&bytes, 0).unwrap();
        let expected = content_digest(&file, LEN).unwrap();

        let whole: Vec<(u64, &[u8])> = bytes
            .chunks(MIB as usize)
            .enumerate()
            .map(|(index, chunk)| (index as u64 * MIB, chunk))
            .collect();
        assert_eq!(stream_digest(LEN, &whole), expected, "whole MiBs");
        for piece in [MIB as usize, 7000, 1000] {
            let pieces = data_pieces(&bytes, piece);
            assert!(
                pieces.len() >= 6,
                "control: the image streams as several pieces"
            );
            assert_eq!(
                stream_digest(LEN, &pieces),
                expected,
                "data runs in pieces of at most {piece} bytes"
            );
        }
        assert_eq!(
            stream_digest(LEN, &[]),
            content_digest(&tempfile_of_len(disk.path(), LEN), LEN).unwrap(),
            "an image of holes"
        );

        bytes[3 * MIB as usize + 600] ^= 0x01;
        assert_ne!(
            stream_digest(LEN, &data_pieces(&bytes, 7000)),
            expected,
            "one changed byte"
        );

        let mut digest = StreamDigest::new(LEN);
        digest.piece(8192, &[1; 100]).unwrap();
        assert!(
            digest.piece(8000, &[1; 100]).is_err(),
            "a piece before the end of the last one was taken"
        );
    }

    /// A file of `len` bytes under `dir` that is one hole.
    fn tempfile_of_len(dir: &Path, len: u64) -> File {
        let file = tempfile::tempfile_in(dir).unwrap();
        file.set_len(len).unwrap();
        file
    }

    /// Stream the bytes of the file at `source` into a stream ingest of `store`, as an
    /// import does: in pieces, zeros included.
    fn stream_into<'a>(store: &'a PmemStore, source: &Path) -> StreamIngest<'a> {
        let bytes = std::fs::read(source).unwrap();
        let mut ingest = store.begin_stream_ingest(bytes.len() as u64).unwrap();
        for (index, chunk) in bytes.chunks(64 << 10).enumerate() {
            ingest.write_at((index * (64 << 10)) as u64, chunk).unwrap();
        }
        ingest
    }

    /// A stream ingest leaves what a run of the same bytes by the same user leaves: the
    /// entry under the same name, read-only, with the same bytes and its holes, the store's
    /// lock and no temp. It leaves no link from an image to the entry, because there is no
    /// image, and a later run of the image finds the entry by its bytes.
    #[test]
    fn a_stream_ingest_publishes_the_entry_a_run_of_the_same_bytes_publishes() {
        let disk = tempfile::tempdir_in(test_image_dir()).unwrap();
        let source = image_in(disk.path(), 4 * MIB);
        let exporting = tempfile::tempdir_in(test_image_dir()).unwrap();
        let ran = PmemStore::open(exporting.path()).unwrap();
        let published = ran.ingest(&source).unwrap();

        let importing = tempfile::tempdir_in(test_image_dir()).unwrap();
        let store = PmemStore::open(importing.path()).unwrap();
        let expected = store.dir().join(published.file_name().unwrap());
        let staged = stream_into(&store, &published)
            .finish_as(&expected)
            .unwrap();
        assert!(
            !expected.exists(),
            "the entry has its name before it is published"
        );
        let installed = store.publish_staged(staged).unwrap();
        assert!(installed.linked, "the staged copy did not get the name");
        let entry = installed.path;
        assert_eq!(entry, expected);
        let metadata = std::fs::metadata(&entry).unwrap();
        assert_eq!(metadata.permissions().mode() & 0o7777, ENTRY_MODE);
        assert_eq!(metadata.uid(), nix::unistd::geteuid().as_raw());
        assert!(
            std::fs::read(&entry).unwrap() == std::fs::read(&published).unwrap(),
            "the entry does not hold the streamed bytes"
        );
        assert_eq!(
            seek(&File::open(&entry).unwrap(), MIB, libc::SEEK_DATA).unwrap(),
            None,
            "the zeros after the image's first MiB were written"
        );
        assert_eq!(
            names_in(store.dir()),
            [".lock", entry.file_name().unwrap().to_str().unwrap(), "tmp"]
        );
        assert_eq!(contents(&store), (vec![entry.clone()], vec![]));

        // A run of the image on this host maps the entry the import published.
        let inode = metadata.ino();
        assert_eq!(store.ingest(&source).unwrap(), entry);
        assert_eq!(std::fs::metadata(&entry).unwrap().ino(), inode);
    }

    /// The name of an entry is a digest of its owner's uid and of its bytes. A stream whose
    /// bytes get another name than the path the snapshot recorded, because the store
    /// publishes for another uid or because the bytes are others, is refused with a message
    /// that says so, and leaves no entry and no temp.
    #[test]
    fn a_stream_that_is_not_the_recorded_entry_is_refused_and_leaves_no_temp() {
        let disk = tempfile::tempdir_in(test_image_dir()).unwrap();
        let source = image_in(disk.path(), 2 * MIB);
        let data = tempfile::tempdir_in(test_image_dir()).unwrap();
        let mut store = PmemStore::open(data.path()).unwrap();
        let recorded = store.ingest(&source).unwrap();
        let bytes = std::fs::read(&recorded).unwrap();
        std::fs::remove_file(&recorded).unwrap();
        let failure = |store: &PmemStore, bytes: &[u8]| {
            let mut ingest = store.begin_stream_ingest(bytes.len() as u64).unwrap();
            ingest.write_at(0, bytes).unwrap();
            assert_eq!(
                contents(store).1.len(),
                1,
                "control: the stream has its temp"
            );
            match ingest.finish_as(&recorded) {
                Ok(_) => panic!("the stream was staged as {}", recorded.display()),
                Err(error) => format!("{error:#}"),
            }
        };

        let mut other = bytes.clone();
        other[100] ^= 0x01;
        let message = failure(&store, &other);
        assert!(
            message.contains("the bytes are not the ones the snapshot mapped"),
            "other bytes: {message}"
        );
        assert_eq!(contents(&store), (vec![], vec![]), "other bytes");

        // The same bytes, in a store that publishes for another uid.
        let here = nix::unistd::geteuid();
        let another = here.as_raw() + 1;
        store.invoker = Some(user(another, nix::unistd::getegid().as_raw()));
        let message = failure(&store, &bytes);
        assert!(
            message.contains(&format!("when uid {another} publishes it"))
                && message.contains("belongs to another uid"),
            "another uid: {message}"
        );
        assert_eq!(contents(&store), (vec![], vec![]), "another uid");

        // Control: the same bytes for the uid that owns the entry are the recorded entry.
        store.invoker = None;
        let mut ingest = store.begin_stream_ingest(bytes.len() as u64).unwrap();
        ingest.write_at(0, &bytes).unwrap();
        let staged = ingest.finish_as(&recorded).unwrap();
        assert_eq!(store.publish_staged(staged).unwrap().path, recorded);
    }

    /// A stream holds the store's lock for as long as its temp exists, so a collection of
    /// abandoned temps leaves it, and a stream that is dropped removes its temp. A run
    /// that publishes the same bytes while a stream is staged keeps its entry: the stream's
    /// publication uses the file that has the name.
    #[test]
    fn a_stream_keeps_its_temp_from_a_collector_and_never_replaces_an_entry() {
        let disk = tempfile::tempdir_in(test_image_dir()).unwrap();
        let source = image_in(disk.path(), 2 * MIB);
        let data = tempfile::tempdir_in(test_image_dir()).unwrap();
        let store = PmemStore::open(data.path()).unwrap();
        let recorded = store.ingest(&source).unwrap();
        let aside = disk.path().join("entry-aside");
        std::fs::rename(&recorded, &aside).unwrap();

        let ingest = stream_into(&store, &aside);
        assert_eq!(contents(&store).1.len(), 1);
        assert_eq!(
            collect_abandoned_temps(data.path()).unwrap(),
            0,
            "the collector removed the temp of a stream that is running"
        );
        drop(ingest);
        assert_eq!(
            contents(&store),
            (vec![], vec![]),
            "a dropped stream left its temp"
        );

        let staged = stream_into(&store, &aside).finish_as(&recorded).unwrap();
        // A run of the image publishes while the stream is staged. Its source link is
        // gone with the entry it named, so the image is hashed and copied again.
        assert_eq!(store.ingest(&source).unwrap(), recorded);
        let inode = std::fs::metadata(&recorded).unwrap().ino();
        let published = store.publish_staged(staged).unwrap();
        assert_eq!(published.path, recorded);
        assert!(!published.linked);
        assert_eq!(
            std::fs::metadata(&published.path).unwrap().ino(),
            inode,
            "the stream replaced an entry a run had published"
        );
        assert_eq!(contents(&store), (vec![recorded], vec![]));
    }

    /// The length of a stream comes from an archive. Nothing is allocated for it before
    /// the bytes arrive: an ingest of a length no host has memory to describe starts, takes
    /// a piece, and ends with its temp removed.
    #[test]
    fn a_stream_ingest_allocates_nothing_for_the_length_it_is_told() {
        let root = tempfile::tempdir_in(test_image_dir()).unwrap();
        let store = PmemStore::open(root.path()).unwrap();
        // 2^62 bytes: one 32-byte digest per 64 MiB segment of it is 2 TiB.
        let mut ingest = store.begin_stream_ingest(1 << 62).unwrap();
        ingest.write_at(MIB, &[7u8; 4096]).unwrap();
        drop(ingest);
        assert_eq!(contents(&store), (vec![], vec![]));
    }

    /// A pmem image is a non-empty multiple of 2 MiB, and a piece lies inside it.
    #[test]
    fn a_stream_ingest_refuses_a_length_or_a_piece_that_is_not_an_images() {
        let data = tempfile::tempdir_in(test_image_dir()).unwrap();
        let store = PmemStore::open(data.path()).unwrap();
        for len in [0, MIB, 2 * MIB + 4096] {
            let error = match store.begin_stream_ingest(len) {
                Ok(_) => panic!("a stream of {len} bytes was started"),
                Err(error) => format!("{error:#}"),
            };
            assert!(error.contains("multiple of 2 MiB"), "{len}: {error}");
        }
        let mut ingest = store.begin_stream_ingest(2 * MIB).unwrap();
        let error = ingest.write_at(2 * MIB - 100, &[1; 200]).unwrap_err();
        assert!(
            format!("{error:#}").contains("end past the image"),
            "{error:#}"
        );
        drop(ingest);
        assert_eq!(contents(&store), (vec![], vec![]));
    }
}
