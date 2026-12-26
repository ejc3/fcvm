use anyhow::{bail, ensure, Context, Result};
use std::path::{Path, PathBuf};
use tokio::fs;
use tracing::{debug, info, warn};

/// The inode number every btrfs subvolume root has.
const BTRFS_FIRST_FREE_OBJECTID: u64 = 256;

/// Whether `path` is the root of a btrfs subvolume: a directory on btrfs whose
/// inode is 256, which no other directory on btrfs has. The filesystem check
/// keeps a FUSE mount that forwards a host subvolume's inode (a `--map` in a
/// nested guest), or an inode-256 directory on another filesystem, from being
/// taken for one. A path that cannot be read is not one.
pub fn is_btrfs_subvolume(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let on_btrfs = nix::sys::statfs::statfs(path)
        .map(|fs| fs.filesystem_type() == nix::sys::statfs::BTRFS_SUPER_MAGIC)
        .unwrap_or(false);
    on_btrfs
        && std::fs::metadata(path)
            .map(|m| m.is_dir() && m.ino() == BTRFS_FIRST_FREE_OBJECTID)
            .unwrap_or(false)
}

/// Whether `dir` is a snapshot's disk directory that a clone may snapshot: it is
/// named as one, it is a btrfs subvolume, and this process would own the result.
/// The name check keeps a base disk in some other subvolume (an operator who made
/// the rootfs store one) from having its whole directory snapshotted.
pub(crate) fn is_snapshot_disk_subvolume(dir: &Path) -> bool {
    dir.file_name()
        .is_some_and(|name| name == crate::storage::snapshot::SNAPSHOT_DISK_SUBDIR)
        && is_btrfs_subvolume(dir)
        && can_own_subvolume_snapshot_of(dir)
}

/// Whether a subvolume snapshot of `base_dir` would give this process a disk
/// directory it can write to and remove. A snapshot keeps the owner of every
/// inode it copies, so an unprivileged clone of a directory another user made
/// would get a disk it cannot open for writing and a directory it cannot
/// remove at teardown; it reflinks the disk instead, which makes a copy it
/// owns. Root can write and remove anything.
pub fn can_own_subvolume_snapshot_of(base_dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let euid = nix::unistd::geteuid().as_raw();
    euid == 0
        || std::fs::metadata(base_dir)
            .map(|m| m.uid() == euid)
            .unwrap_or(false)
}

/// A snapshot made with `--memory-dir` (commit-free) reflinks a VM's disks of at most this
/// many extents into an ordinary directory, where it would otherwise snapshot the VM's disk
/// subvolume and commit a transaction; a clone of such a snapshot reflinks them again, since
/// an ordinary directory cannot be snapshotted. A reflink costs one extent reference per
/// extent, about 12 to 25 us each (a 860,177-extent disk took 9 to 11 s), so at this limit it
/// stays near 100 ms. A clone of a snapshot whose disks are a subvolume reflinks disks up to
/// [`CLONE_REFLINK_MAX_EXTENTS`] into an ordinary directory unconditionally, and larger disks
/// within this limit only while a snapshot create runs on the store ([`DiskManager::create_cow_disk`]).
pub const REFLINK_MAX_EXTENTS: u64 = 4096;

/// `FCVM_REFLINK_MAX_EXTENTS` replaces [`REFLINK_MAX_EXTENTS`] when it holds a number. `0`
/// gives every disk that has an extent the subvolume snapshot at snapshot create and clone.
pub const REFLINK_MAX_EXTENTS_ENV: &str = "FCVM_REFLINK_MAX_EXTENTS";

/// Clones of a snapshot whose disk directory has at most this many extents reflink into an
/// ordinary directory even when no snapshot create is in flight. On NVMe btrfs under open-loop
/// clone+teardown at 640-1024/s (1 s VM lifetime, 64 KiB dirty writes), reflinking <= 128
/// extents averaged 0.18-0.61 ms (max 0.35-3.32 ms) with zero transaction commits and zero
/// `subvol_sem` create/delete convoys, whereas subvolume snapshots collapsed into a commit
/// convoy above ~355/s per store. At 256+ extents single-tree reflink latency hits its
/// serialization knee (38.6 ms avg at 256 extents), so larger disks still take subvolume
/// snapshots unless a create is running.
pub const CLONE_REFLINK_MAX_EXTENTS: u64 = 128;

/// `FCVM_CLONE_REFLINK_MAX_EXTENTS` replaces [`CLONE_REFLINK_MAX_EXTENTS`] when it holds a
/// number (still capped by [`REFLINK_MAX_EXTENTS_ENV`] when that is lower, so
/// `FCVM_REFLINK_MAX_EXTENTS=0` disables reflink on both paths).
pub const CLONE_REFLINK_MAX_EXTENTS_ENV: &str = "FCVM_CLONE_REFLINK_MAX_EXTENTS";

/// `ioctl(FICLONE)`: make the destination share the source's extents.
const FICLONE: libc::c_ulong = 0x4004_9409;

/// `BTRFS_IOCTL_MAGIC` from linux/btrfs.h.
const BTRFS_IOCTL_MAGIC: u8 = 0x94;

/// `BTRFS_SUBVOL_NAME_MAX` from linux/btrfs.h: the longest name a snapshot can be given.
const BTRFS_SUBVOL_NAME_MAX: usize = 4039;

/// `struct btrfs_ioctl_vol_args_v2` from linux/btrfs.h, the argument of
/// `BTRFS_IOC_SNAP_CREATE_V2`:
///
/// ```c
/// struct btrfs_ioctl_vol_args_v2 {
///     __s64 fd;
///     __u64 transid;
///     __u64 flags;
///     union {
///         struct {
///             __u64 size;
///             struct btrfs_qgroup_inherit *qgroup_inherit;
///         };
///         __u64 unused[4];
///     };
///     union {
///         char name[BTRFS_SUBVOL_NAME_MAX + 1];
///         __u64 devid;
///         __u64 subvolid;
///     };
/// };
/// ```
///
/// The first union is `unused`'s 32 bytes (the struct beside it is 16), all zero here: no
/// qgroup inheritance. The second is the 4040-byte name; its `__u64` members give the struct
/// 8-byte alignment, which the `i64` gives this one, and 56 + 4040 is 4096, a multiple of 8,
/// so neither has padding.
#[repr(C)]
// The kernel reads the fields; Rust only writes them.
#[allow(dead_code)]
struct BtrfsIoctlVolArgsV2 {
    fd: i64,
    transid: u64,
    flags: u64,
    unused: [u64; 4],
    name: [u8; BTRFS_SUBVOL_NAME_MAX + 1],
}

/// `_IOW(kind, nr, size)` in the generic encoding, which x86_64 and aarch64 use: the
/// direction (1, write) in bits 30 and 31, the size in bits 16 to 29, the type in 8 to 15
/// and the number in 0 to 7.
const fn ioc_write(kind: u8, nr: u8, size: usize) -> libc::c_ulong {
    const IOC_WRITE: libc::c_ulong = 1;
    (IOC_WRITE << 30)
        | ((size as libc::c_ulong) << 16)
        | ((kind as libc::c_ulong) << 8)
        | nr as libc::c_ulong
}

/// `BTRFS_IOC_SNAP_CREATE_V2`: `_IOW(BTRFS_IOCTL_MAGIC, 23, struct btrfs_ioctl_vol_args_v2)`.
const BTRFS_IOC_SNAP_CREATE_V2: libc::c_ulong = ioc_write(
    BTRFS_IOCTL_MAGIC,
    23,
    std::mem::size_of::<BtrfsIoctlVolArgsV2>(),
);

/// `struct btrfs_ioctl_defrag_range_args` from linux/btrfs.h, 48 bytes.
#[repr(C)]
// The kernel reads the fields; Rust only writes them.
#[allow(dead_code)]
struct BtrfsIoctlDefragRangeArgs {
    start: u64,
    len: u64,
    flags: u64,
    extent_thresh: u32,
    compress_type: u32,
    unused: [u32; 4],
}

/// `BTRFS_IOC_DEFRAG_RANGE`: `_IOW(BTRFS_IOCTL_MAGIC, 16, struct btrfs_ioctl_defrag_range_args)`.
const BTRFS_IOC_DEFRAG_RANGE: libc::c_ulong = ioc_write(
    BTRFS_IOCTL_MAGIC,
    16,
    std::mem::size_of::<BtrfsIoctlDefragRangeArgs>(),
);

/// `BTRFS_DEFRAG_RANGE_START_IO`: write the rewritten range out before the ioctl returns.
const BTRFS_DEFRAG_RANGE_START_IO: u64 = 2;
/// `BTRFS_DEFRAG_RANGE_NOCOMPRESS` (Linux 6.17): write the rewritten range uncompressed,
/// whatever the mount options say. A kernel from 6.8 to 6.16 refuses it with EOPNOTSUPP.
const BTRFS_DEFRAG_RANGE_NOCOMPRESS: u64 = 8;

/// The extents of `file`, as `FS_IOC_FIEMAP` counts them after a sync.
pub(crate) fn extent_count(file: &std::fs::File) -> std::io::Result<u32> {
    fiemap_after_sync(file, 0)
}

/// Write the dirty pages of `file` to its disk with `FS_IOC_FIEMAP`, which waits for them when it
/// is asked for the extents of the file as they are on disk. It asks for one extent, so the
/// call takes no longer for a file that has many. A filesystem that has no extents to report,
/// such as tmpfs or FUSE, refuses with `EOPNOTSUPP`.
///
/// It is not for data that has to survive a crash: no filesystem has to commit its metadata
/// for it.
pub(crate) fn write_back_dirty_pages(file: &std::fs::File) -> std::io::Result<()> {
    fiemap_after_sync(file, 1).map(drop)
}

/// `FS_IOC_FIEMAP` over the whole of `file`, after a sync, with room for `room` extents (0 or 1).
/// Returns how many it reported, and with no room how many there are.
fn fiemap_after_sync(file: &std::fs::File, room: u32) -> std::io::Result<u32> {
    use std::os::fd::AsRawFd;
    #[repr(C)]
    struct Fiemap {
        start: u64,
        length: u64,
        flags: u32,
        mapped_extents: u32,
        extent_count: u32,
        reserved: u32,
        /// A struct fiemap_extent.
        extent: [u64; 7],
    }
    // _IOWR('f', 11, struct fiemap)
    const FS_IOC_FIEMAP: libc::c_ulong = 0xC020_660B;
    const FIEMAP_FLAG_SYNC: u32 = 1;
    assert!(room <= 1, "there is room for one extent");
    let mut map = Fiemap {
        start: 0,
        length: u64::MAX,
        flags: FIEMAP_FLAG_SYNC,
        mapped_extents: 0,
        extent_count: room,
        reserved: 0,
        extent: [0; 7],
    };
    // SAFETY: `map` is a struct fiemap with an array of at least `extent_count` extents, and
    // the kernel writes no more of them than that.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), FS_IOC_FIEMAP as _, &mut map) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(map.mapped_extents)
}

/// What [`write_contiguously`] did: the file's extents before and after, and whether the
/// kernel wrote it uncompressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rewrite {
    pub before: u32,
    pub after: u32,
    /// False when the kernel refused `BTRFS_DEFRAG_RANGE_NOCOMPRESS` (before Linux 6.17) and
    /// the rewrite followed the mount options: on a store mounted with `compress-force`, or
    /// `compress` for data that compresses, btrfs then keeps the data in compressed extents
    /// of at most 128 KiB. A kernel before 6.8 ignores the flag it does not know, and reads
    /// as true here.
    pub uncompressed: bool,
}

/// Rewrite the file at `path` in as few extents as btrfs makes (one
/// `BTRFS_IOC_DEFRAG_RANGE` over the whole file, every extent under 256 MiB rewritten),
/// and sync it. Its bytes and holes are unchanged. Returns its extents before and after,
/// or `None` when the filesystem refuses the rewrite (one that is not btrfs). A failed sync
/// is an error: the file's data may not be on disk.
///
/// The file is synced first: defragmentation rewrites the extents a file has, and data
/// still in the page cache has none yet.
///
/// The rewrite asks for no compression (`BTRFS_DEFRAG_RANGE_NOCOMPRESS`), since btrfs caps
/// a compressed extent at 128 KiB: on a store mounted with `compress-force=zstd:3`, 8 MiB
/// of data rewritten with the mount's compression was left in 64 extents, and rewritten
/// uncompressed in 1 (#2605). The image then takes its uncompressed size on the store. A
/// kernel that refuses the flag gets the rewrite without it ([`Rewrite::uncompressed`]).
///
/// For a base image every clone reflinks (Layer 2): a reflink costs one item per extent of
/// the source, and the setup VM's writes leave the image in thousands of them. The Layer 2
/// image of #2524 had 1676 extents, and a potato snapshot's disk cloned from it 2746; with
/// the image rewritten, a clone's reflink at 8 restores at once went from 28 to 9 ms at the
/// median, and a wake from 162.9 to 129.6 ms (#2546). Fails on a store that is not btrfs.
pub(crate) fn write_contiguously(path: &Path) -> std::io::Result<Option<Rewrite>> {
    use std::os::fd::AsRawFd;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
    file.sync_all()?;
    let Ok(before) = extent_count(&file) else {
        return Ok(None);
    };
    // 0, or the negated errno of the refusal.
    let defrag = |flags: u64| {
        let args = BtrfsIoctlDefragRangeArgs {
            start: 0,
            len: u64::MAX,
            flags,
            extent_thresh: 256 * 1024 * 1024,
            compress_type: 0,
            unused: [0; 4],
        };
        // SAFETY: `args` is a valid btrfs_ioctl_defrag_range_args that outlives the call.
        let rc = unsafe { libc::ioctl(file.as_raw_fd(), BTRFS_IOC_DEFRAG_RANGE as _, &args) };
        if rc == 0 {
            0
        } else {
            -std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO)
        }
    };
    let mut uncompressed = true;
    let mut rc = defrag(BTRFS_DEFRAG_RANGE_START_IO | BTRFS_DEFRAG_RANGE_NOCOMPRESS);
    if rc == -libc::EOPNOTSUPP {
        uncompressed = false;
        rc = defrag(BTRFS_DEFRAG_RANGE_START_IO);
    }
    if rc != 0 {
        // A rewrite that stopped part way (EIO, ENOSPC) can leave pages it dirtied:
        // they are written out, or the error fails the caller.
        file.sync_all()?;
        return Ok(None);
    }
    file.sync_all()?;
    Ok(extent_count(&file).ok().map(|after| Rewrite {
        before,
        after,
        uncompressed,
    }))
}

/// Maximum extent size rewritten when compacting a newly published snapshot's disk
/// (`defrag_snapshot_disk`). 4 MiB merges the small CoW extents a VM boot writes on top of
/// Layer 2 (measured 864 -> 127 extents in 198 ms on a 2.75 GiB snapshot while keeping 95.4%
/// of the base disk shared) without touching the large contiguous Layer 2 extents.
pub(crate) const SNAPSHOT_DISK_DEFRAG_THRESH: u32 = 4 * 1024 * 1024;

/// Rewrite only small extents (< `SNAPSHOT_DISK_DEFRAG_THRESH`) of an already-opened
/// snapshot disk file so clones can take the commit-free `FICLONE` path without unsharing
/// large contiguous base extents. Returns `Ok(None)` when the filesystem refuses defrag or
/// cannot report extents; real I/O errors (including `sync_all()`) are returned as `Err`.
pub(crate) fn defrag_snapshot_disk_file(
    file: &std::fs::File,
) -> std::io::Result<Option<(u32, u32)>> {
    use std::os::fd::AsRawFd;
    file.sync_all()?;
    let Ok(before) = extent_count(file) else {
        return Ok(None);
    };
    let args = BtrfsIoctlDefragRangeArgs {
        start: 0,
        len: u64::MAX,
        flags: BTRFS_DEFRAG_RANGE_START_IO,
        extent_thresh: SNAPSHOT_DISK_DEFRAG_THRESH,
        compress_type: 0,
        unused: [0; 4],
    };
    // SAFETY: `args` is a valid btrfs_ioctl_defrag_range_args that outlives the call.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), BTRFS_IOC_DEFRAG_RANGE as _, &args) };
    if rc != 0 {
        file.sync_all()?;
        return Ok(None);
    }
    file.sync_all()?;
    Ok(extent_count(file).ok().map(|after| (before, after)))
}

/// Number of read-only reflinked replicas of `disk.raw` created in
/// `<snapshot>/disk-shards/0.raw..7.raw` so concurrent `FICLONE` clones shard across
/// independent source inodes (`lock_two_nondirectories` -> `src->i_rwsem`).
pub const SNAPSHOT_DISK_SHARDS_COUNT: usize = 8;

/// Open a directory as a pinned `O_DIRECTORY` descriptor so `*at` operations cannot cross
/// into a replacement directory created later at the same pathname.
pub(crate) fn open_dir_fd(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(path)
}

fn openat_file(
    dir_fd: &std::fs::File,
    name: &std::ffi::CStr,
    flags: libc::c_int,
    mode: libc::mode_t,
) -> std::io::Result<std::fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    // SAFETY: `dir_fd` is an open directory descriptor and `name` is a NUL-terminated CStr.
    let fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            mode,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` is a newly opened descriptor owned by the returned `File`.
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

/// Recursively remove `name` (file, symlink, or directory tree) strictly under the pinned
/// directory descriptor `dir_fd`, without resolving any pathname outside `dir_fd`.
fn remove_tree_at(dir_fd: &std::fs::File, name: &std::ffi::CStr) {
    use std::os::fd::AsRawFd;
    // Fast path: unlink non-directory entries (regular files, symlinks, etc.) in one call.
    // SAFETY: `dir_fd` is an open directory descriptor and `name` is NUL-terminated.
    if unsafe { libc::unlinkat(dir_fd.as_raw_fd(), name.as_ptr(), 0) } == 0 {
        return;
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() != Some(libc::EISDIR) && err.raw_os_error() != Some(libc::EPERM) {
        return;
    }
    if let Ok(child_fd) = openat_file(dir_fd, name, libc::O_RDONLY | libc::O_DIRECTORY, 0) {
        // SAFETY: dup + fdopendir takes ownership of the dup'd descriptor; closedir releases it.
        let dup_fd = unsafe { libc::fcntl(child_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if dup_fd >= 0 {
            let dirp = unsafe { libc::fdopendir(dup_fd) };
            if dirp.is_null() {
                unsafe { libc::close(dup_fd) };
            } else {
                let mut entries = Vec::new();
                loop {
                    let ent = unsafe { libc::readdir(dirp) };
                    if ent.is_null() {
                        break;
                    }
                    // SAFETY: `d_name` is NUL-terminated inside `dirent`.
                    let cname = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
                    let bytes = cname.to_bytes();
                    if bytes == b"." || bytes == b".." {
                        continue;
                    }
                    entries.push(cname.to_owned());
                }
                unsafe { libc::closedir(dirp) };
                for entry in entries {
                    remove_tree_at(&child_fd, &entry);
                }
            }
        }
    }
    // SAFETY: `dir_fd` is an open directory descriptor and `name` is NUL-terminated.
    unsafe {
        let _ = libc::unlinkat(dir_fd.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR);
    }
}

/// Remove any pre-existing `disk-shards` entry (file, symlink, or directory tree) strictly
/// under the pinned `snap_dir_fd`.
fn remove_disk_shards_at(snap_dir_fd: &std::fs::File) {
    let shards_name = std::ffi::CString::new(crate::storage::snapshot::SNAPSHOT_DISK_SHARDS_SUBDIR)
        .expect("static subdir name has no interior NUL");
    remove_tree_at(snap_dir_fd, &shards_name);
}

/// Create `SNAPSHOT_DISK_SHARDS_COUNT` reflinked read-only replicas of `disk/disk.raw`
/// strictly inside the pinned directory descriptor `snap_dir_fd` (`disk-shards/0.raw..7.raw`).
///
/// Using `openat`/`mkdirat`/`unlinkat` on `snap_dir_fd` ensures:
/// 1. Any pre-existing or archived `disk-shards/` entries are always removed and rebuilt from
///    `disk/disk.raw` (never skipped via `exists()`).
/// 2. A canceled create's background worker pinned to an unlinked staging inode can never
///    write into or delete `disk-shards/` inside a replacement staging directory created at
///    the same path by a subsequent generation.
pub(crate) fn create_snapshot_disk_shards_at(snap_dir_fd: &std::fs::File) {
    use std::os::fd::AsRawFd;
    remove_disk_shards_at(snap_dir_fd);

    let disk_dir_name = std::ffi::CString::new(crate::storage::snapshot::SNAPSHOT_DISK_SUBDIR)
        .expect("static subdir name");
    let disk_file_name = std::ffi::CString::new(crate::storage::snapshot::SNAPSHOT_DISK_FILE)
        .expect("static file name");
    let shards_name = std::ffi::CString::new(crate::storage::snapshot::SNAPSHOT_DISK_SHARDS_SUBDIR)
        .expect("static subdir name");

    let Ok(disk_dir_fd) = openat_file(
        snap_dir_fd,
        &disk_dir_name,
        libc::O_RDONLY | libc::O_DIRECTORY,
        0,
    ) else {
        return;
    };
    let Ok(src) = openat_file(&disk_dir_fd, &disk_file_name, libc::O_RDONLY, 0) else {
        return;
    };
    if !src.metadata().is_ok_and(|m| m.is_file()) {
        return;
    }

    // SAFETY: `snap_dir_fd` is open and `shards_name` is NUL-terminated.
    let rc = unsafe { libc::mkdirat(snap_dir_fd.as_raw_fd(), shards_name.as_ptr(), 0o755) };
    if rc != 0 {
        return;
    }
    let Ok(shards_fd) = openat_file(
        snap_dir_fd,
        &shards_name,
        libc::O_RDONLY | libc::O_DIRECTORY,
        0,
    ) else {
        remove_disk_shards_at(snap_dir_fd);
        return;
    };

    for i in 0..SNAPSHOT_DISK_SHARDS_COUNT {
        let shard_name = std::ffi::CString::new(format!("{i}.raw")).expect("valid shard name");
        let dst = match openat_file(
            &shards_fd,
            &shard_name,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            0o644,
        ) {
            Ok(f) => f,
            Err(_) => {
                remove_disk_shards_at(snap_dir_fd);
                return;
            }
        };
        // SAFETY: both descriptors are open regular files.
        let clone_rc = unsafe { libc::ioctl(dst.as_raw_fd(), FICLONE as _, src.as_raw_fd()) };
        if clone_rc != 0 {
            let error = std::io::Error::last_os_error();
            debug!(
                shard = i,
                %error,
                "could not create snapshot disk shard; clones will use disk.raw directly"
            );
            drop(dst);
            remove_disk_shards_at(snap_dir_fd);
            return;
        }
    }
}

/// Choose the source file to `FICLONE` from for `vm_id`: if `<snapshot>/disk-shards/<idx>.raw`
/// exists beside `base_rootfs`'s `disk/` directory, return it so clones spread across
/// `SNAPSHOT_DISK_SHARDS_COUNT` independent inodes; otherwise return `base_rootfs`.
fn reflink_source_for_clone(base_rootfs: &Path, vm_id: &str) -> PathBuf {
    let Some(base_dir) = base_rootfs.parent() else {
        return base_rootfs.to_path_buf();
    };
    let Some(snap_dir) = base_dir.parent() else {
        return base_rootfs.to_path_buf();
    };
    if base_rootfs.file_name()
        != Some(std::ffi::OsStr::new(
            crate::storage::snapshot::SNAPSHOT_DISK_FILE,
        ))
    {
        return base_rootfs.to_path_buf();
    }
    use sha2::Digest;
    let idx = (sha2::Sha256::digest(vm_id.as_bytes())[0] as usize) % SNAPSHOT_DISK_SHARDS_COUNT;
    snap_dir
        .join(crate::storage::snapshot::SNAPSHOT_DISK_SHARDS_SUBDIR)
        .join(format!("{idx}.raw"))
}

/// A `--memory-dir` snapshot whose disks hold more extents than this has its most crowded
/// windows compacted ([`compact_crowded_windows`]).
///
/// A VM that sleeps and wakes again and again (a potato player) carries its disk from
/// generation to generation, and each life's scattered 4 KiB writes add extents: 500 in the
/// first minute of play, 860 after 100 lives. Counting and reflinking the disk while the VM is
/// paused costs about 1.1 ms per 100 extents, and the next wake's reflink nearly as much (#3049).
pub const COMMIT_FREE_COMPACT_ABOVE: u64 = 256;

/// How many windows one `--memory-dir` snapshot compacts at most: about 5 ms, after the disk
/// was captured. A defrag of the whole image took 63 to 80 ms, most of it spent walking the
/// extents it leaves alone.
const COMMIT_FREE_COMPACT_WINDOWS: usize = 8;

/// The aligned length [`compact_crowded_windows`] rewrites as one extent.
const COMPACT_WINDOW: u64 = 256 << 10;

/// Fewer extents than this that touch the one before them do not make a window worth a rewrite.
const COMPACT_MIN_JOINS: u32 = 3;

/// Rewrite the `most` windows of [`COMPACT_WINDOW`] bytes with the most small extents among the
/// files of `disk_dir`, each into as few extents as btrfs can, and return how many were
/// rewritten. Only extents that touch count, since a hole between two keeps them apart. It
/// syncs nothing itself, so it commits no transaction. A filesystem that refuses (not btrfs)
/// leaves the files as they are: the contents never change either way.
fn compact_crowded_windows(
    disk_dir: &Path,
    most: usize,
    cancelled: &std::sync::atomic::AtomicBool,
) -> usize {
    use std::os::fd::AsRawFd;
    let Ok(dir_fd) = open_dir_fd(disk_dir) else {
        return 0;
    };
    let mut files = Vec::new();
    // (joins, file, window)
    let mut crowded: Vec<(u32, usize, u64)> = Vec::new();
    for name in names_at(&dir_fd) {
        let Ok(file) = openat_file(&dir_fd, &name, libc::O_RDWR | libc::O_NONBLOCK, 0) else {
            continue;
        };
        if !file.metadata().is_ok_and(|m| m.is_file()) {
            continue;
        }
        let mut joins = std::collections::BTreeMap::<u64, u32>::new();
        let mut previous_end = None;
        let read = super::extents::for_each_extent(&file, |extent| {
            if previous_end == Some(extent.start) && !extent.start.is_multiple_of(COMPACT_WINDOW) {
                *joins.entry(extent.start / COMPACT_WINDOW).or_default() += 1;
            }
            previous_end = Some(extent.start + extent.len);
            std::ops::ControlFlow::Continue(())
        });
        if read.is_err() {
            continue;
        }
        crowded.extend(
            joins
                .into_iter()
                .filter(|(_, joins)| *joins >= COMPACT_MIN_JOINS)
                .map(|(window, joins)| (joins, files.len(), window)),
        );
        files.push(file);
    }
    crowded.sort_unstable_by(|a, b| b.cmp(a));
    let mut rewritten = 0;
    for (_, file, window) in crowded.into_iter().take(most) {
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        let args = BtrfsIoctlDefragRangeArgs {
            start: window * COMPACT_WINDOW,
            len: COMPACT_WINDOW,
            flags: BTRFS_DEFRAG_RANGE_START_IO,
            extent_thresh: COMPACT_WINDOW as u32,
            compress_type: 0,
            unused: [0; 4],
        };
        // SAFETY: `args` is a valid btrfs_ioctl_defrag_range_args that outlives the call.
        let rc =
            unsafe { libc::ioctl(files[file].as_raw_fd(), BTRFS_IOC_DEFRAG_RANGE as _, &args) };
        // Zero, or how many sectors the kernel handled.
        if rc < 0 {
            debug!(error = %std::io::Error::last_os_error(), "compacting a disk window refused");
            break;
        }
        rewritten += 1;
    }
    rewritten
}

/// The names in the directory `dir_fd` is open on, without `.` and `..`; none if it cannot be
/// read.
fn names_at(dir_fd: &std::fs::File) -> Vec<std::ffi::CString> {
    use std::os::fd::AsRawFd;
    let mut names = Vec::new();
    // SAFETY: `dir_fd` is an open descriptor; the duplicate is owned by the stream below.
    let dup_fd = unsafe { libc::fcntl(dir_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        return names;
    }
    // SAFETY: `dup_fd` is a descriptor this function owns, closed here or by `closedir`.
    let dirp = unsafe { libc::fdopendir(dup_fd) };
    if dirp.is_null() {
        // SAFETY: as above; `fdopendir` did not take it.
        unsafe { libc::close(dup_fd) };
        return names;
    }
    loop {
        // SAFETY: `dirp` is the open stream made above.
        let ent = unsafe { libc::readdir(dirp) };
        if ent.is_null() {
            break;
        }
        // SAFETY: `d_name` of a returned entry is NUL-terminated.
        let name = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
        if !matches!(name.to_bytes(), b"." | b"..") {
            names.push(name.to_owned());
        }
    }
    // SAFETY: `dirp` is open and not used after this.
    unsafe { libc::closedir(dirp) };
    names
}

/// Compact small CoW extents in a newly published snapshot's `disk/` directory when the total
/// extent count sits in `(CLONE_REFLINK_MAX_EXTENTS, REFLINK_MAX_EXTENTS]` and the clone
/// reflink path is enabled, materialize `disk-shards/` inside the pinned `snap_dir_fd` when the
/// resulting extent count fits `<= CLONE_REFLINK_MAX_EXTENTS`, and return the exact extent
/// count (or `Ok(None)` if the count exceeds the scan limit or cannot be read, so a capped
/// lower bound is never persisted as an exact count). A `commit_free` snapshot, which must not
/// sync, has its most crowded windows compacted instead, above [`COMMIT_FREE_COMPACT_ABOVE`].
///
/// Real I/O errors during compaction (such as `sync_all()` failing) are returned as `Err` so
/// publication fails loudly instead of publishing an unsynced disk; unsupported defrag on
/// non-btrfs filesystems returns `Ok(None)` from `defrag_snapshot_disk` and is not an error.
pub(crate) fn prepare_snapshot_disk_extents_pinned(
    snap_dir_fd: &std::fs::File,
    snap_dir: &Path,
    commit_free: bool,
    cancelled: &std::sync::atomic::AtomicBool,
) -> std::io::Result<Option<u64>> {
    use std::sync::atomic::Ordering;
    if cancelled.load(Ordering::Acquire) {
        return Ok(None);
    }
    let disk_dir = crate::storage::snapshot::snapshot_disk_dir(snap_dir);
    let clone_limit = clone_reflink_max_extents(
        std::env::var(CLONE_REFLINK_MAX_EXTENTS_ENV).ok().as_deref(),
        std::env::var(REFLINK_MAX_EXTENTS_ENV).ok().as_deref(),
    );
    let reflink_limit = reflink_max_extents(std::env::var(REFLINK_MAX_EXTENTS_ENV).ok().as_deref());
    let scan_limit = reflink_limit
        .max(clone_limit)
        .max(CLONE_REFLINK_MAX_EXTENTS);
    let Some(before) = exact_dir_extents_within(&disk_dir, scan_limit) else {
        return Ok(None);
    };
    let result = if commit_free && before > COMMIT_FREE_COMPACT_ABOVE {
        let compacted = compact_crowded_windows(&disk_dir, COMMIT_FREE_COMPACT_WINDOWS, cancelled);
        if compacted == 0 {
            before
        } else {
            let Some(after) = exact_dir_extents_within(&disk_dir, scan_limit) else {
                return Ok(None);
            };
            debug!(
                extents_before = before,
                extents_after = after,
                windows = compacted,
                "compacted crowded windows of a commit-free snapshot's disk"
            );
            after
        }
    } else if commit_free || clone_limit == 0 || before <= clone_limit || before > reflink_limit {
        before
    } else {
        let disk_dir_name = std::ffi::CString::new(crate::storage::snapshot::SNAPSHOT_DISK_SUBDIR)
            .expect("static subdir name");
        if let Ok(disk_dir_fd) = openat_file(
            snap_dir_fd,
            &disk_dir_name,
            libc::O_RDONLY | libc::O_DIRECTORY,
            0,
        ) {
            for cname in names_at(&disk_dir_fd) {
                if cancelled.load(Ordering::Acquire) {
                    return Ok(None);
                }
                let ro = match openat_file(&disk_dir_fd, &cname, libc::O_RDONLY, 0) {
                    Ok(f) => f,
                    Err(_) => continue,
                };
                if !ro.metadata().is_ok_and(|m| m.is_file()) {
                    continue;
                }
                drop(ro);
                let rw = openat_file(&disk_dir_fd, &cname, libc::O_RDWR, 0)?;
                if let Some((b, a)) = defrag_snapshot_disk_file(&rw)? {
                    info!(
                        disk = %cname.to_string_lossy(),
                        extents_before = b,
                        extents_after = a,
                        "compacted small extents in snapshot disk"
                    );
                }
            }
        }
        if cancelled.load(Ordering::Acquire) {
            return Ok(None);
        }
        let Some(after) = exact_dir_extents_within(&disk_dir, scan_limit) else {
            return Ok(None);
        };
        after
    };
    if !cancelled.load(Ordering::Acquire)
        && !commit_free
        && clone_limit > 0
        && result <= clone_limit
    {
        create_snapshot_disk_shards_at(snap_dir_fd);
    }
    Ok(Some(result))
}

#[cfg(test)]
pub(crate) fn prepare_snapshot_disk_extents(
    snap_dir: &Path,
    commit_free: bool,
) -> std::io::Result<Option<u64>> {
    let dir_fd = open_dir_fd(snap_dir)?;
    let cancelled = std::sync::atomic::AtomicBool::new(false);
    prepare_snapshot_disk_extents_pinned(&dir_fd, snap_dir, commit_free, &cancelled)
}

/// Discard any pre-existing `disk-shards/` in an imported staging directory, count its disk
/// extents on this host (returning `None` when the scan exceeds the scan limit or fails,
/// never a capped sentinel), and build fresh `disk-shards/` from `disk/disk.raw` when the
/// archived config carried `disk_extents` and the exact count fits the clone reflink limit.
pub(crate) fn refresh_imported_snapshot_disk_extents(
    snap_dir: &Path,
    had_disk_extents: bool,
) -> Option<u64> {
    let snap_dir_fd = open_dir_fd(snap_dir).ok()?;
    remove_disk_shards_at(&snap_dir_fd);

    let disk_dir = crate::storage::snapshot::snapshot_disk_dir(snap_dir);
    // The shards would lack what arrives later, and the count would be wrong by then.
    if !super::arrival::incomplete_in(&disk_dir).is_ok_and(|disks| disks.is_empty()) {
        return None;
    }
    let clone_limit = clone_reflink_max_extents(
        std::env::var(CLONE_REFLINK_MAX_EXTENTS_ENV).ok().as_deref(),
        std::env::var(REFLINK_MAX_EXTENTS_ENV).ok().as_deref(),
    );
    let reflink_limit = reflink_max_extents(std::env::var(REFLINK_MAX_EXTENTS_ENV).ok().as_deref());
    let scan_limit = reflink_limit
        .max(clone_limit)
        .max(CLONE_REFLINK_MAX_EXTENTS);
    let extents = exact_dir_extents_within(&disk_dir, scan_limit)?;
    if had_disk_extents && clone_limit > 0 && extents <= clone_limit {
        create_snapshot_disk_shards_at(&snap_dir_fd);
    }
    Some(extents)
}

/// Make `dest`, which must not exist, a read-write snapshot of the btrfs subvolume `src`
/// with one `BTRFS_IOC_SNAP_CREATE_V2` on `dest`'s parent directory, in this process: the
/// ioctl `btrfs subvolume snapshot` makes, without a fork and an exec of the btrfs tool for
/// each snapshot. It blocks until the snapshot's transaction commit ends. A refusal creates
/// nothing: a parent that is not on btrfs answers ENOTTY, a source on another filesystem
/// EXDEV, a source this user does not own EPERM, an existing `dest` EEXIST.
///
/// Both directories are opened for reading: the kernel takes the source from a descriptor
/// it can read, and an ioctl on an `O_PATH` descriptor fails with EBADF.
pub fn snapshot_subvolume_blocking(src: &Path, dest: &Path) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    let invalid = |why: &str| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} {why}", dest.display()),
        )
    };
    let name = dest
        .file_name()
        .ok_or_else(|| invalid("has no file name"))?
        .as_bytes();
    if name.len() > BTRFS_SUBVOL_NAME_MAX || name.contains(&0) {
        return Err(invalid("is not a name a subvolume can have"));
    }
    let parent = dest
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let open_dir = |path: &Path| {
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(path)
    };
    let source = open_dir(src)?;
    let parent = open_dir(parent)?;
    let mut args = BtrfsIoctlVolArgsV2 {
        fd: i64::from(source.as_raw_fd()),
        transid: 0,
        flags: 0,
        unused: [0; 4],
        name: [0; BTRFS_SUBVOL_NAME_MAX + 1],
    };
    args.name[..name.len()].copy_from_slice(name);
    let request: *mut BtrfsIoctlVolArgsV2 = &mut args;
    // SAFETY: both descriptors are open for the duration of the call, and `args` is a
    // `btrfs_ioctl_vol_args_v2` with a NUL-terminated name that outlives it.
    let rc = unsafe { libc::ioctl(parent.as_raw_fd(), BTRFS_IOC_SNAP_CREATE_V2 as _, request) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// `_IOR(kind, nr, size)` in the generic encoding: as [`ioc_write`], with direction 2 (read).
const fn ioc_read(kind: u8, nr: u8, size: usize) -> libc::c_ulong {
    const IOC_READ: libc::c_ulong = 2;
    (IOC_READ << 30)
        | ((size as libc::c_ulong) << 16)
        | ((kind as libc::c_ulong) << 8)
        | nr as libc::c_ulong
}

/// The size of `struct btrfs_ioctl_get_subvol_info_args` from linux/btrfs.h, and the offsets
/// of its `uuid` and `parent_uuid` fields: an 8-byte tree id, the 256-byte name, four
/// `__u64`s, then the 16-byte UUIDs (296 and 312), three more of them, four `__u64`
/// transaction ids, four 16-byte timespecs and eight reserved `__u64`s, 504 in all.
const SUBVOL_INFO_SIZE: usize = 504;
const SUBVOL_INFO_UUID: usize = 296;
const SUBVOL_INFO_PARENT_UUID: usize = 312;

/// `BTRFS_IOC_GET_SUBVOL_INFO`: `_IOR(BTRFS_IOCTL_MAGIC, 60, struct btrfs_ioctl_get_subvol_info_args)`.
const BTRFS_IOC_GET_SUBVOL_INFO: libc::c_ulong = ioc_read(BTRFS_IOCTL_MAGIC, 60, SUBVOL_INFO_SIZE);

/// The identity btrfs records for a subvolume: its own UUID, and the UUID of the subvolume
/// it was snapshotted from, all zero for one that was created empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubvolumeIds {
    pub uuid: [u8; 16],
    pub parent_uuid: [u8; 16],
}

/// The [`SubvolumeIds`] of the subvolume that holds `dir`, from one
/// `BTRFS_IOC_GET_SUBVOL_INFO`, which any user who can open `dir` may call. It tells a
/// subvolume snapshot of another subvolume (its `parent_uuid` is that one's `uuid`) from a
/// subvolume created empty, which an inode number cannot: both are 256. On a directory that
/// is not itself a subvolume it describes the subvolume around it.
pub fn subvolume_ids(dir: &Path) -> std::io::Result<SubvolumeIds> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(dir)?;
    // u64s, for the struct's 8-byte alignment
    let mut args = [0u64; SUBVOL_INFO_SIZE / 8];
    let request: *mut [u64; SUBVOL_INFO_SIZE / 8] = &mut args;
    // SAFETY: the descriptor is open for the duration of the call, and `args` is a writable,
    // 8-byte aligned buffer of the struct's size.
    let rc = unsafe { libc::ioctl(dir.as_raw_fd(), BTRFS_IOC_GET_SUBVOL_INFO as _, request) };
    // The kernel can return 1 here (a path search that ended past the last item) after
    // filling the struct; only a negative return is a failure.
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let bytes: Vec<u8> = args.iter().flat_map(|word| word.to_ne_bytes()).collect();
    let uuid_at = |offset: usize| -> [u8; 16] { bytes[offset..offset + 16].try_into().unwrap() };
    Ok(SubvolumeIds {
        uuid: uuid_at(SUBVOL_INFO_UUID),
        parent_uuid: uuid_at(SUBVOL_INFO_PARENT_UUID),
    })
}

/// `BTRFS_IOC_SUBVOL_CREATE_V2`: `_IOW(BTRFS_IOCTL_MAGIC, 24, struct btrfs_ioctl_vol_args_v2)`.
const BTRFS_IOC_SUBVOL_CREATE_V2: libc::c_ulong = ioc_write(
    BTRFS_IOCTL_MAGIC,
    24,
    std::mem::size_of::<BtrfsIoctlVolArgsV2>(),
);

/// Make `path`, which must not exist, an empty btrfs subvolume with one
/// `BTRFS_IOC_SUBVOL_CREATE_V2` on its parent directory, in this process. A parent that is
/// not on btrfs answers ENOTTY, an existing `path` EEXIST.
pub fn create_subvolume_blocking(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let name = subvolume_name(path)?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(parent)?;
    subvolume_create_ioctl(&parent, name)
}

/// [`create_subvolume_blocking`] for the name `name` in the directory `parent` is a descriptor
/// of, which may be an `O_PATH` one: the directory is reopened through `/proc/self/fd`, which
/// names the inode the descriptor holds, so nothing looks the parent's path up again.
pub fn create_subvolume_at(
    parent: std::os::fd::BorrowedFd<'_>,
    name: &std::ffi::OsStr,
) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    let name = name.as_bytes();
    check_subvolume_name(name, "the name")?;
    let parent = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(format!("/proc/self/fd/{}", parent.as_raw_fd()))?;
    subvolume_create_ioctl(&parent, name)
}

fn check_subvolume_name(name: &[u8], what: &str) -> std::io::Result<()> {
    if name.is_empty() || name.len() > BTRFS_SUBVOL_NAME_MAX || name.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{what} is not a name a subvolume can have"),
        ));
    }
    Ok(())
}

fn subvolume_name(path: &Path) -> std::io::Result<&[u8]> {
    use std::os::unix::ffi::OsStrExt;
    let name = path.file_name().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} has no file name", path.display()),
        )
    })?;
    check_subvolume_name(name.as_bytes(), &path.display().to_string())?;
    Ok(name.as_bytes())
}

fn subvolume_create_ioctl(parent: &std::fs::File, name: &[u8]) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let mut args = BtrfsIoctlVolArgsV2 {
        fd: 0,
        transid: 0,
        flags: 0,
        unused: [0; 4],
        name: [0; BTRFS_SUBVOL_NAME_MAX + 1],
    };
    args.name[..name.len()].copy_from_slice(name);
    let request: *mut BtrfsIoctlVolArgsV2 = &mut args;
    // SAFETY: the descriptor is open for the call, and `args` is a `btrfs_ioctl_vol_args_v2`
    // with a NUL-terminated name that outlives it.
    let rc = unsafe { libc::ioctl(parent.as_raw_fd(), BTRFS_IOC_SUBVOL_CREATE_V2 as _, request) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// A VM's disk directory for a clone of a snapshot disk subvolume whose subvolume snapshot was
/// refused, so its root disk is reflinked: an empty subvolume made in this process, so that a
/// later `snapshot create` of the clone takes its disks as one subvolume snapshot
/// (`snapshot_disk_subvolume`) where a reflink of the root disk with the VM paused costs one
/// reference per extent. A store that cannot make one (not btrfs, or btrfs behind a FUSE map)
/// gets a plain directory.
///
/// A clone that reflinks because a snapshot create runs on the store does not come here: the
/// create of an empty subvolume waits behind what the running create has dirtied, the wait the
/// reflink exists to avoid (#2338: the disk step went from 12 to 98 ms at the median with 4
/// wakes beside 4 sleeps in the potato burst). Its disk directory is a plain one, and a later
/// snapshot of it reflinks the disks, which were at most `REFLINK_MAX_EXTENTS` extents when
/// the clone started, into a new disk subvolume.
async fn create_reflink_target_dir(dir: &Path) -> Result<()> {
    if let Some(parent) = dir.parent() {
        crate::paths::ensure_dir_async(parent)
            .await
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let target = dir.to_path_buf();
    let made = tokio::task::spawn_blocking(move || create_subvolume_blocking(&target))
        .await
        .context("subvolume create task panicked")?;
    match made {
        Ok(()) => Ok(()),
        Err(error) => {
            debug!(dir = %dir.display(), %error, "not a btrfs subvolume; created as a directory");
            crate::paths::ensure_dir_async(dir)
                .await
                .with_context(|| format!("creating {}", dir.display()))
        }
    }
}

/// [`snapshot_subvolume_blocking`] on a blocking thread: the ioctl waits out a transaction
/// commit, 20 ms to seconds.
pub async fn snapshot_subvolume(src: &Path, dest: &Path) -> std::io::Result<()> {
    let (src, dest) = (src.to_path_buf(), dest.to_path_buf());
    tokio::task::spawn_blocking(move || snapshot_subvolume_blocking(&src, &dest))
        .await
        .map_err(std::io::Error::other)?
}

/// Make `dst`, which must not exist, a reflink of `src`, as `cp --reflink=always` did: created
/// with `src`'s permission bits (less the umask), then cloned with FICLONE in this process. A
/// `cp` exec per clone was about 1 ms of CPU and a fork of this process. A clone that fails
/// leaves no `dst`.
pub fn reflink_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    let source = std::fs::File::open(src)?;
    let target = create_like(&source, dst)?;
    if let Err(error) = reflink_into(&source, &target) {
        drop(target);
        let _ = std::fs::remove_file(dst);
        return Err(error);
    }
    Ok(())
}

/// Create `dst`, which must not exist, with the permission bits of `source` (less the umask).
pub(in crate::storage) fn create_like(
    source: &std::fs::File,
    dst: &Path,
) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(source.metadata()?.permissions().mode() & 0o777)
        .open(dst)
}

/// Make `target`, an empty file, a reflink of `source` with FICLONE.
pub(in crate::storage) fn reflink_into(
    source: &std::fs::File,
    target: &std::fs::File,
) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let clone = || {
        // SAFETY: both descriptors are open for the duration of the call.
        match unsafe { libc::ioctl(target.as_raw_fd(), FICLONE as _, source.as_raw_fd()) } {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        }
    };
    clone().or_else(|error| {
        // btrfs refuses a clone between files whose nodatacow flags differ.
        if crate::storage::inode_flags::match_nodatacow(source, target) {
            clone()
        } else {
            Err(error)
        }
    })
}

/// Count extents across all regular files directly inside `dir`, stopping once the total
/// passes `limit` (returning `Some(limit + 1)`). Returns `None` if `dir` cannot be read or
/// any file's extents cannot be queried (for example on tmpfs).
pub fn dir_extents_up_to(dir: &Path, limit: u64) -> Option<u64> {
    let files: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.path())
        .collect();
    crate::storage::extents::extents_in_files_up_to(&files, limit).ok()
}

/// Count extents across all regular files directly inside `dir`, returning `Some(count)`
/// only when the exact count is `<= limit`. Returns `None` if the count exceeds `limit`
/// (so a capped lower bound is never mistaken for an exact count) or cannot be read.
pub fn exact_dir_extents_within(dir: &Path, limit: u64) -> Option<u64> {
    let count = dir_extents_up_to(dir, limit)?;
    (count <= limit).then_some(count)
}

/// A reflink slot for a clone of the snapshot disk subvolume `base_dir`, taken when a
/// snapshot create runs on the store and the subvolume's disks have at most
/// [`REFLINK_MAX_EXTENTS`] extents in all; None otherwise, and the clone takes the subvolume
/// snapshot. Counts the extents only when a create runs.
fn reflink_slot_while_a_create_runs(
    base_dir: &Path,
) -> Option<crate::storage::creates_in_flight::ReflinkSlot> {
    use crate::storage::creates_in_flight::{a_create_is_in_flight, take_reflink_slot};
    let snapshots_dir = base_dir.parent()?.parent()?;
    if !a_create_is_in_flight(snapshots_dir) {
        return None;
    }
    let limit = reflink_max_extents(std::env::var(REFLINK_MAX_EXTENTS_ENV).ok().as_deref());
    if !reflink_is_cheaper(dir_extents_up_to(base_dir, limit), limit) {
        return None;
    }
    take_reflink_slot(snapshots_dir)
}

/// The extent limit in force, from the value of [`REFLINK_MAX_EXTENTS_ENV`] if any.
fn reflink_max_extents(value: Option<&str>) -> u64 {
    value
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(REFLINK_MAX_EXTENTS)
}

/// The unconditional clone-reflink extent limit in force, from
/// [`CLONE_REFLINK_MAX_EXTENTS_ENV`] if set, capped by [`REFLINK_MAX_EXTENTS_ENV`].
fn clone_reflink_max_extents(clone_value: Option<&str>, reflink_value: Option<&str>) -> u64 {
    let clone_limit = clone_value
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(CLONE_REFLINK_MAX_EXTENTS);
    clone_limit.min(reflink_max_extents(reflink_value))
}

/// Whether a clone of a snapshot disk subvolume should reflink directly into an ordinary
/// directory without taking a subvolume snapshot or a `creates_in_flight` slot.
///
/// Decides strictly from `known_extents` (recorded once in `config.json` when the snapshot
/// was published or imported), never running `FS_IOC_FIEMAP` on the clone hot path: running
/// `FIEMAP_FLAG_SYNC` concurrently with `FICLONE` on the same source inode causes an
/// `i_rwsem` reader/writer convoy (`lock_two_nondirectories`).
fn should_reflink_small_snapshot_disk(known_extents: Option<u64>) -> bool {
    let limit = clone_reflink_max_extents(
        std::env::var(CLONE_REFLINK_MAX_EXTENTS_ENV).ok().as_deref(),
        std::env::var(REFLINK_MAX_EXTENTS_ENV).ok().as_deref(),
    );
    limit > 0 && reflink_is_cheaper(known_extents, limit)
}

/// Whether a base disk of `extents` extents (None: not counted) is cheaper to reflink than
/// to snapshot as a subvolume, at a limit of `limit` extents.
fn reflink_is_cheaper(extents: Option<u64>, limit: u64) -> bool {
    matches!(extents, Some(n) if n <= limit)
}

/// Whether `files` (with at most [`REFLINK_MAX_EXTENTS`] extents in all, or the limit in
/// [`REFLINK_MAX_EXTENTS_ENV`]) are cheaper to reflink than to snapshot as a subvolume. False
/// when they cannot be counted.
pub fn files_are_cheaper_to_reflink(files: &[PathBuf]) -> bool {
    let limit = reflink_max_extents(std::env::var(REFLINK_MAX_EXTENTS_ENV).ok().as_deref());
    reflink_is_cheaper(
        crate::storage::extents::extents_in_files_up_to(files, limit).ok(),
        limit,
    )
}

/// The file name prefix of a memory file `snapshot create --memory-dir` puts outside the
/// snapshot directory. [`remove_linked_memory_file`] removes only targets named this way.
pub const LINKED_MEMORY_PREFIX: &str = "fcvm-memory-";

/// Make `memory_dir` ready for `snapshot create --memory-dir` and return its resolved path:
/// created with mode 0700 when missing, and refused unless it is a directory owned by this
/// user that no group or other user can write (anyone who could would be able to swap the
/// memory file's name for another file between its creation and Firecracker's write), and
/// unless it is outside `snapshots_root`, whose generations are renamed and removed whole.
pub fn prepare_memory_dir(memory_dir: &Path, snapshots_root: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    crate::paths::ensure_dir_mode(memory_dir, 0o700)
        .with_context(|| format!("creating {}", memory_dir.display()))?;
    let dir = std::fs::canonicalize(memory_dir)
        .with_context(|| format!("resolving {}", memory_dir.display()))?;
    let meta =
        std::fs::symlink_metadata(&dir).with_context(|| format!("reading {}", dir.display()))?;
    let euid = nix::unistd::geteuid().as_raw();
    anyhow::ensure!(
        meta.is_dir() && meta.uid() == euid && meta.mode() & 0o022 == 0,
        "--memory-dir {} must be a directory owned by uid {euid} that group and others cannot \
         write (it is uid {}, mode {:o})",
        dir.display(),
        meta.uid(),
        meta.mode() & 0o7777
    );
    check_memory_dir_parents(&dir, euid)?;
    let root =
        std::fs::canonicalize(snapshots_root).unwrap_or_else(|_| snapshots_root.to_path_buf());
    anyhow::ensure!(
        !dir.starts_with(&root),
        "--memory-dir {} is inside the snapshot directory {}, whose generations are removed whole",
        dir.display(),
        root.display()
    );
    Ok(dir)
}

/// Every directory above the memory directory `dir` must keep others from renaming it away:
/// owned by root or by this user, and closed to group and other writes unless sticky (as /tmp
/// and /dev/shm are).
fn check_memory_dir_parents(dir: &Path, euid: u32) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    for ancestor in dir.ancestors().skip(1) {
        // the parent itself, never what a link in its place names: a parent swapped for a link
        // (to /tmp, say) must not borrow that directory's owner and mode
        let meta = std::fs::symlink_metadata(ancestor)
            .with_context(|| format!("reading {}", ancestor.display()))?;
        let owner_ok = meta.uid() == 0 || meta.uid() == euid;
        let others_kept_out = meta.mode() & 0o022 == 0 || meta.mode() & 0o1000 != 0;
        anyhow::ensure!(
            meta.is_dir() && owner_ok && others_kept_out,
            "--memory-dir {}: {} lets another user replace it (uid {}, mode {:o}); use a \
             directory whose every parent is root's or yours and closed to others or sticky",
            dir.display(),
            ancestor.display(),
            meta.uid(),
            meta.mode() & 0o7777
        );
    }
    Ok(())
}

/// The path of a new memory file in a prepared memory directory: `fcvm-memory-<uuid>.bin`.
pub fn linked_memory_target(memory_dir: &Path) -> PathBuf {
    memory_dir.join(format!(
        "{LINKED_MEMORY_PREFIX}{}.bin",
        uuid::Uuid::new_v4()
    ))
}

/// Create the empty memory file `target`, readable only by its owner, and make `link` a
/// symbolic link to it. Firecracker follows the link when it writes the snapshot, and so does
/// a restore. The file is removed again if the link cannot be made.
pub fn create_linked_memory_file(target: &Path, link: &Path) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(target)
        .with_context(|| format!("creating {}", target.display()))?;
    if let Err(error) = std::os::unix::fs::symlink(target, link) {
        let _ = std::fs::remove_file(target);
        return Err(error)
            .with_context(|| format!("linking {} to {}", link.display(), target.display()));
    }
    Ok(())
}

/// Refuse a restore of snapshot `name` whose memory file, `memory_path`, is a link to a file
/// that no longer exists: one `snapshot create --memory-dir` left in a tmpfs that a reboot
/// cleared, or that was removed by hand. Refuse one that a later create consumed
/// (`storage::consume`) or whose memory is not here yet, too. The restore stops here with that reason, before it
/// sets anything up, rather than in Firecracker's snapshot load.
pub fn ensure_memory_file_present(memory_path: &Path, name: &str) -> Result<()> {
    if let Some(dir) = memory_path.parent() {
        super::consume::ensure_not_consumed(name, dir)?;
    }
    let linked = std::fs::symlink_metadata(memory_path).is_ok_and(|m| m.file_type().is_symlink());
    if linked && !memory_path.exists() {
        let target = std::fs::read_link(memory_path).unwrap_or_default();
        bail!(
            "the memory file of snapshot {name} is gone: {} (a --memory-dir on a tmpfs loses it \
             at a reboot); the snapshot cannot be restored",
            target.display()
        );
    }
    anyhow::ensure!(
        super::memory_runs::beside(memory_path).is_none(),
        "the memory of snapshot {name} is not on this host: it was imported with \
         --memory-arrives, or it is an overlay. Only `snapshot run --snapshot {name}` with \
         --memory-from or --memory-base restores it"
    );
    Ok(())
}

/// Remove the memory file that `dir`'s `memory.bin` links to, when it is one
/// `snapshot create --memory-dir` made: a regular file named `fcvm-memory-*.bin`, owned by
/// the owner of `dir`. A link to anything else is left alone, and so is everything when `dir`
/// is itself a symbolic link (it names another snapshot's directory, whose memory stays).
/// A removal that fails is an error, so the caller keeps the directory and its link rather
/// than lose the only reference to a file that takes the guest's memory size.
pub fn remove_linked_memory_file(dir: &Path) -> std::io::Result<()> {
    remove_linked_memory_file_with(dir, &|target| std::fs::remove_file(target))
}

/// [`remove_linked_memory_file`] with the removal passed in, for the tests.
fn remove_linked_memory_file_with(
    dir: &Path,
    remove: &dyn Fn(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let Ok(dir_meta) = std::fs::symlink_metadata(dir) else {
        return Ok(());
    };
    if !dir_meta.is_dir() {
        return Ok(());
    }
    let link = dir.join(crate::storage::snapshot::SNAPSHOT_MEMORY_FILE);
    let Ok(target) = std::fs::read_link(&link) else {
        return Ok(());
    };
    let named = target.is_absolute()
        && target
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(LINKED_MEMORY_PREFIX) && name.ends_with(".bin"));
    let file = match std::fs::symlink_metadata(&target) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !(named && file.file_type().is_file() && file.uid() == dir_meta.uid()) {
        warn!(link = %link.display(), target = %target.display(),
            "memory.bin links to a file fcvm did not make; leaving it");
        return Ok(());
    }
    match remove(&target) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Create `path` as a btrfs subvolume, or as an ordinary directory where that
/// fails (a store that is not btrfs, or btrfs behind a FUSE map in a nested
/// guest, whose ioctls do not pass). A snapshot's disk directory that is a
/// subvolume is what lets a clone get its disks with one subvolume snapshot
/// ([`snapshot_subvolume`]), whatever the disks' extent count; a reflink of a 154 GB disk with
/// 860,177 extents measured 9 to 11 s per clone, a subvolume snapshot 20 ms.
pub async fn create_dir_or_subvolume(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        crate::paths::ensure_dir_async(parent)
            .await
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let output = crate::utils::helper_command("btrfs")
        .args(["subvolume", "create"])
        .arg(path)
        .output()
        .await;
    let reason = match output {
        Ok(output) if output.status.success() && is_btrfs_subvolume(path) => {
            debug!(path = %path.display(), "created as a btrfs subvolume");
            return Ok(());
        }
        Ok(output) => String::from_utf8_lossy(&output.stderr).trim().to_string(),
        Err(error) => format!("btrfs tool unavailable: {error}"),
    };
    info!(
        path = %path.display(),
        %reason,
        "not a btrfs subvolume; created as a directory (copies of it reflink its files)"
    );
    crate::paths::ensure_dir_async(path)
        .await
        .with_context(|| format!("creating {}", path.display()))
}

/// Remove a snapshot directory. A snapshot directory that is a btrfs subvolume (and its
/// `disk/` subvolume) is deleted as a subvolume, which detaches it at once and leaves the
/// cleaner thread to drop its extent references in the background: unlinking a memory file
/// written by in-place diffs drops one reference per extent first, 52 to 93 s for one with
/// 11.8 million extents. Anything else, or a subvolume this process may not delete (an
/// unprivileged caller without user_subvol_rm_allowed), is removed file by file.
pub async fn remove_snapshot_dir(dir: &Path) -> std::io::Result<()> {
    {
        let dir = dir.to_path_buf();
        tokio::task::spawn_blocking(move || remove_linked_memory_file(&dir))
            .await
            .map_err(std::io::Error::other)??;
    }
    if is_btrfs_subvolume(dir) {
        let disk = dir.join(crate::storage::snapshot::SNAPSHOT_DISK_SUBDIR);
        let disk_gone = !is_btrfs_subvolume(&disk) || delete_subvolume(&disk).await;
        if disk_gone && delete_subvolume(dir).await && !dir.exists() {
            // Dropped now, not with every generation deleted in the next 30 s (#2266).
            if let Some(parent) = dir.parent() {
                crate::storage::cleaner::drop_deleted_subvolumes_async(parent).await;
            }
            return Ok(());
        }
    }
    match fs::remove_dir_all(dir).await {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Remove a snapshot create's leftover staging directory, and fail if it is still there: a
/// subvolume snapshot made onto an existing directory lands inside it, and a subvolume
/// cannot be created over one, so a leftover would be silently reused.
pub async fn clear_staging(staging: &Path) -> Result<()> {
    clear_staging_with(staging, remove_snapshot_dir(staging).await)
}

/// `clear_staging` after its removal returned `removed`.
fn clear_staging_with(staging: &Path, removed: std::io::Result<()>) -> Result<()> {
    if staging.exists() {
        let reason = match removed {
            Err(error) => error.to_string(),
            Ok(()) => "it is still there after its removal".to_string(),
        };
        bail!(
            "could not remove the leftover staging directory {}: {reason}",
            staging.display()
        );
    }
    Ok(())
}

/// Wait for btrfs to free the space of subvolumes deleted on the filesystem holding `path`
/// (`btrfs subvolume sync`, bounded): a deleted subvolume's space comes back on the cleaner
/// thread after the delete returns, so a free-space check right after one can read low.
pub async fn wait_for_deleted_subvolumes(path: &Path) {
    let sync = crate::utils::helper_command("btrfs")
        .args(["subvolume", "sync"])
        .arg(path)
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(std::time::Duration::from_secs(120), sync).await {
        Ok(Ok(output)) if output.status.success() => {}
        Ok(Ok(output)) => debug!(path = %path.display(),
            stderr = %String::from_utf8_lossy(&output.stderr).trim(), "btrfs subvolume sync refused"),
        Ok(Err(error)) => debug!(path = %path.display(), %error, "btrfs tool unavailable"),
        Err(_) => warn!(path = %path.display(), "btrfs subvolume sync did not finish in 120 s"),
    }
}

/// `btrfs subvolume delete`, without waiting for the cleaner. Whether it succeeded.
///
/// The helper dies with fcvm (`helper_command`). It deletes a directory by a name that every
/// create of one tag uses in turn (`<tag>`, `<tag>.creating`, `<tag>.old`), under the tag's
/// lock, and a killed fcvm no longer holds that lock: a delete that ran on after it could
/// remove the directory the next create made under the name. A reclaim pass removes a killed
/// create's staging directory through here (`crate::reclaim`).
async fn delete_subvolume(path: &Path) -> bool {
    let output = crate::utils::helper_command("btrfs")
        .args(["subvolume", "delete"])
        .arg(path)
        .output()
        .await;
    match output {
        Ok(output) if output.status.success() => true,
        Ok(output) => {
            debug!(path = %path.display(), stderr = %String::from_utf8_lossy(&output.stderr).trim(),
                "btrfs subvolume delete refused; removing file by file");
            false
        }
        Err(error) => {
            debug!(path = %path.display(), %error, "btrfs tool unavailable; removing file by file");
            false
        }
    }
}

/// Take a snapshot's disk directory `dest` as a subvolume snapshot of the VM's disk directory `src`,
/// rename the root disk `root_name` to `disk.raw`, and keep only `disk.raw` and `keep`. Returns false,
/// leaving no `dest`, when `src` is not a subvolume this process may snapshot or the snapshot fails;
/// the caller then reflinks the disks. A restored clone's disk directory is a subvolume snapshot of
/// its snapshot's `disk/`, so this costs one transaction commit where a reflink of a 154 GB root disk
/// of 860,177 extents measured 9 to 11 s, 14.5 s with the VM paused in one www snapshot.
pub async fn snapshot_disk_subvolume(
    src: &Path,
    dest: &Path,
    root_name: &std::ffi::OsStr,
    keep: &[String],
) -> Result<bool> {
    if !is_btrfs_subvolume(src) || !can_own_subvolume_snapshot_of(src) {
        return Ok(false);
    }
    if dest.exists() {
        bail!(
            "{} exists; a subvolume snapshot would land inside it",
            dest.display()
        );
    }
    if let Err(reason) = snapshot_subvolume(src, dest).await {
        info!(src = %src.display(), %reason,
            "could not snapshot the VM's disk subvolume; reflinking the disks instead");
        clear_staging(dest).await?;
        return Ok(false);
    }
    let disk = std::ffi::OsStr::new("disk.raw");
    let kept = async {
        if root_name != disk {
            fs::rename(dest.join(root_name), dest.join(disk))
                .await
                .context("naming the snapshot's root disk")?;
        }
        let mut entries = fs::read_dir(dest).await?;
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name();
            if name == disk || keep.iter().any(|k| std::ffi::OsStr::new(k) == name) {
                continue;
            }
            let path = entry.path();
            if entry.file_type().await?.is_dir() {
                remove_snapshot_dir(&path).await?;
            } else {
                fs::remove_file(&path).await?;
            }
        }
        anyhow::Ok(())
    }
    .await;
    if let Err(error) = kept {
        warn!(dest = %dest.display(), error = %format!("{error:#}"),
            "could not keep only the disks in the snapshot's disk subvolume; reflinking instead");
        clear_staging(dest).await?;
        return Ok(false);
    }
    // An extra disk the snapshot records but the VM's disk directory does not hold would make
    // every clone's restore fail; the reflink path reports it now instead.
    let missing = missing_disks(dest, keep);
    if !missing.is_empty() {
        info!(dest = %dest.display(), missing = ?missing,
            "the VM's disk subvolume lacks disks the snapshot records; reflinking instead");
        clear_staging(dest).await?;
        return Ok(false);
    }
    Ok(true)
}

/// The disks a snapshot's disk directory `dir` must hold that it does not: `disk.raw` and `keep`.
fn missing_disks(dir: &Path, keep: &[String]) -> Vec<String> {
    std::iter::once("disk.raw")
        .chain(keep.iter().map(String::as_str))
        .filter(|name| !dir.join(name).is_file())
        .map(str::to_string)
        .collect()
}

/// Stage a diff snapshot's directory as a subvolume snapshot of its parent's, keeping only
/// the parent's memory file, which the diff is then written into. A subvolume snapshot costs
/// one transaction commit whatever the memory file's extent count, where a reflink of the
/// file costs one reference per extent: 133 s for a memory file of 11.8 million extents
/// written by eight in-place diffs. Returns false, leaving no `staging`, when the parent's
/// directory is not a subvolume this process may snapshot or the snapshot fails; the caller
/// then reflinks the memory file. A failed staging that cannot be removed is an error, since
/// the reflink path would otherwise create its directory over the parent's leftover files.
///
/// The parent's other files (its config, vmstate, recorded working set, locks) are removed
/// from the staging directory, and so is its `disk/`, which a subvolume snapshot shows as an
/// empty placeholder directory when it is a subvolume of its own.
pub async fn stage_from_parent_subvolume(parent: &Path, staging: &Path) -> Result<bool> {
    if !is_btrfs_subvolume(parent) || !can_own_subvolume_snapshot_of(parent) {
        return Ok(false);
    }
    if staging.exists() {
        bail!(
            "{} exists; a subvolume snapshot would land inside it",
            staging.display()
        );
    }
    let started = std::time::Instant::now();
    if let Err(reason) = snapshot_subvolume(parent, staging).await {
        info!(parent = %parent.display(), %reason,
            "could not snapshot the parent's subvolume; reflinking its memory file instead");
        clear_staging(staging).await?;
        return Ok(false);
    }
    let snapshot_ms = started.elapsed().as_millis() as u64;
    if let Err(error) = keep_only_memory_file(staging).await {
        warn!(staging = %staging.display(), %error,
            "could not clear the parent's other files from the staged snapshot; reflinking instead");
        clear_staging(staging).await?;
        return Ok(false);
    }
    debug!(parent = %parent.display(), staging = %staging.display(), snapshot_ms,
        "staged the snapshot as a subvolume snapshot of its parent");
    Ok(true)
}

/// Remove everything in `dir` but the memory file: files, directories, and the empty
/// placeholder a nested subvolume leaves in a subvolume snapshot.
async fn keep_only_memory_file(dir: &Path) -> Result<()> {
    let mut entries = fs::read_dir(dir)
        .await
        .with_context(|| format!("reading {}", dir.display()))?;
    while let Some(entry) = entries.next_entry().await? {
        if entry.file_name() == crate::storage::snapshot::SNAPSHOT_MEMORY_FILE {
            continue;
        }
        let path = entry.path();
        if entry.file_type().await?.is_dir() {
            fs::remove_dir_all(&path)
                .await
                .with_context(|| format!("removing {}", path.display()))?;
        } else {
            fs::remove_file(&path)
                .await
                .with_context(|| format!("removing {}", path.display()))?;
        }
    }
    Ok(())
}

/// Configuration for a VM disk
#[derive(Debug, Clone)]
pub struct DiskConfig {
    pub disk_path: PathBuf,
    pub is_root_device: bool,
    pub is_read_only: bool,
}

/// Which way [`DiskManager::create_cow_disk`] made a VM's disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::storage) enum Made {
    /// One subvolume snapshot of the snapshot's disk subvolume.
    Snapshot,
    /// A reflink of the base disk.
    Reflink,
    /// Nothing: the disk was already there (a retried start).
    Present,
}

/// Manages VM disks with CoW support
///
/// The disk is a raw partition image (layer2-{sha}.raw) with partitions.
/// fc-agent is injected at boot via initrd, not installed to disk.
/// This allows completely rootless per-VM disk creation.
pub struct DiskManager {
    vm_id: String,
    base_rootfs: PathBuf,
    vm_dir: PathBuf,
    inline_blocking: bool,
    known_extents: Option<u64>,
}

impl DiskManager {
    pub fn new(vm_id: String, base_rootfs: PathBuf, vm_dir: PathBuf) -> Self {
        Self {
            vm_id,
            base_rootfs,
            vm_dir,
            inline_blocking: false,
            known_extents: None,
        }
    }

    pub(in crate::storage) fn with_inline_blocking(mut self, inline_blocking: bool) -> Self {
        self.inline_blocking = inline_blocking;
        self
    }

    pub(in crate::storage) fn with_known_extents(mut self, known_extents: Option<u64>) -> Self {
        self.known_extents = known_extents;
        self
    }

    /// Create a CoW disk from base rootfs using btrfs reflinks
    ///
    /// The base rootfs is a raw disk image with partitions (e.g., /dev/vda1 for root).
    /// This operation is completely rootless - just a file copy with btrfs reflinks.
    ///
    /// Reflinks work through nested FUSE mounts when the kernel has the
    /// FUSE_REMAP_FILE_RANGE patch (kernel 6.18+ with nested profile).
    pub(in crate::storage) async fn create_cow_disk(&self) -> Result<(PathBuf, Made)> {
        info!(vm_id = %self.vm_id, "creating CoW disk");

        // Use .raw extension to match the new raw disk format
        let disk_path = self.vm_dir.join("rootfs.raw");

        if disk_path.exists() {
            return Ok((disk_path, Made::Present));
        }

        // A copy of a disk that is still arriving would lack what arrives later, so the first
        // clone takes the disk itself, and the snapshot has none for a second one.
        if take_if_arriving(&self.base_rootfs, &disk_path)? {
            return Ok((disk_path, Made::Reflink));
        }

        // A base in a snapshot's disk directory (a btrfs subvolume holding the
        // snapshot's disks and nothing else) is either:
        //
        // 1. Small-extent (<= CLONE_REFLINK_MAX_EXTENTS, 128): reflinked directly
        //    into an ordinary directory, avoiding BTRFS_IOC_SNAP_CREATE_V2, forced
        //    btrfs_commit_transaction, subvol_sem create/delete convoys, and
        //    btrfs-cleaner backlogs (0.18-0.61 ms avg at 640-1024/s per NVMe).
        // 2. Larger-extent (> 128): cloned with one subvolume snapshot of that
        //    directory, which becomes this VM's disk directory with the base disk
        //    renamed to the rootfs name. Above 128 extents single-tree reflinks hit
        //    their serialization knee (38.6 ms at 256 extents, 230-250/s at 871
        //    extents). A refused snapshot falls back to a reflink.
        //
        // The exception for tier 2 is a snapshot create running on the store: the
        // snapshot's commit then waits out what the create has dirtied, and a
        // reflink up to REFLINK_MAX_EXTENTS is faster (`creates_in_flight`, #2301).
        // Such a clone reflinks while it holds one of the store's reflink slots.
        let base_dir = self
            .base_rootfs
            .parent()
            .filter(|d| is_snapshot_disk_subvolume(d));
        let small_disk_reflink =
            base_dir.is_some() && should_reflink_small_snapshot_disk(self.known_extents);
        let reflink_slot = match base_dir {
            Some(dir) if !small_disk_reflink => {
                let dir = dir.to_path_buf();
                reflink_slot_while_a_create_runs(&dir)
            }
            _ => None,
        };
        let base_dir = base_dir.filter(|_| !small_disk_reflink && reflink_slot.is_none());
        let reflinked_from_snapshot_disks = self
            .base_rootfs
            .parent()
            .is_some_and(is_snapshot_disk_subvolume);
        if let Some(base_dir) = base_dir {
            let started = std::time::Instant::now();
            let snapshotted = self.snapshot_base_subvolume(base_dir, &disk_path).await;
            match snapshotted {
                Ok(()) => {
                    info!(
                        base = %self.base_rootfs.display(),
                        disk = %disk_path.display(),
                        duration_ms = started.elapsed().as_millis() as u64,
                        "created the disk directory as a btrfs subvolume snapshot of the snapshot's"
                    );
                    return Ok((disk_path, Made::Snapshot));
                }
                Err(error) => {
                    warn!(
                        base = %base_dir.display(),
                        %error,
                        "subvolume snapshot of the snapshot's disk directory failed; reflinking the disk instead"
                    );
                    if let Err(error) = std::fs::remove_dir_all(&self.vm_dir) {
                        if error.kind() != std::io::ErrorKind::NotFound {
                            return Err(error).with_context(|| {
                                format!("removing the failed snapshot at {}", self.vm_dir.display())
                            });
                        }
                    }
                }
            }
        }

        {
            let started = std::time::Instant::now();
            // For small-extent disks and while a create runs, the directory is a plain one:
            // creating an empty subvolume commits/waits on btrfs transactions (#2338).
            if reflinked_from_snapshot_disks && !small_disk_reflink && reflink_slot.is_none() {
                if self.inline_blocking {
                    if let Some(parent) = self.vm_dir.parent() {
                        crate::paths::ensure_dir(parent)
                            .with_context(|| format!("creating {}", parent.display()))?;
                    }
                    if let Err(error) = create_subvolume_blocking(&self.vm_dir) {
                        debug!(
                            dir = %self.vm_dir.display(),
                            %error,
                            "not a btrfs subvolume; created as a directory"
                        );
                        crate::paths::ensure_dir(&self.vm_dir)
                            .with_context(|| format!("creating {}", self.vm_dir.display()))?;
                    }
                } else {
                    create_reflink_target_dir(&self.vm_dir)
                        .await
                        .context("creating VM directory")?;
                }
            } else {
                crate::paths::ensure_dir(&self.vm_dir).context("creating VM directory")?;
            }
            info!(
                base = %self.base_rootfs.display(),
                disk = %disk_path.display(),
                "creating instant reflink copy (btrfs CoW)"
            );

            let shard_candidate = if small_disk_reflink {
                Some(reflink_source_for_clone(&self.base_rootfs, &self.vm_id))
            } else {
                None
            };
            let (base, disk) = (self.base_rootfs.clone(), disk_path.clone());
            let do_reflink = move || {
                if let Some(shard) = shard_candidate.as_deref() {
                    match reflink_file(shard, &disk) {
                        Ok(()) => return Ok(()),
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(err) => return Err(err),
                    }
                }
                reflink_file(&base, &disk)
            };
            let cloned = if self.inline_blocking {
                do_reflink()
            } else {
                tokio::task::spawn_blocking(do_reflink)
                    .await
                    .context("reflink task panicked")?
            };

            if let Err(error) = cloned {
                // No copy fallback. A reflink that silently becomes a copy is
                // not a slower success, it is a different operation: O(1)
                // becomes O(image size), per VM, and the only trace is a WARN.
                // Issue #810 lived seven months behind exactly that fallback
                // (55ef6350), surfacing as nested tests timing out at 843s
                // under load while passing on a quiet box. Fail loudly instead
                // and name both causes, because the fix differs per cause.
                let cross_device = error.raw_os_error() == Some(libc::EXDEV);
                anyhow::bail!(
                    "Reflink copy failed (required for CoW disk): {}\n\
                     base: {}\n\
                     disk: {}\n\
                     {}",
                    error,
                    self.base_rootfs.display(),
                    disk_path.display(),
                    if cross_device {
                        "Cause: the base image and the VM disk are on DIFFERENT filesystems, so \
                         the kernel refuses FICLONE with EXDEV before the filesystem is ever \
                         consulted. Put the data directory on the same filesystem as the base \
                         image (for a nested VM, that is the mapped /mnt/fcvm-btrfs, not the \
                         guest's local disk)."
                    } else {
                        "Cause: the filesystem holding these paths does not implement clone. \
                         Ensure the kernel has FUSE_REMAP_FILE_RANGE support (a kernel profile \
                         carrying kernel/patches/0001-fuse-add-remap_file_range-support.patch), \
                         and that the backing store is btrfs."
                    }
                );
            }
            info!(
                disk = %disk_path.display(),
                duration_ms = started.elapsed().as_millis() as u64,
                while_a_create_runs = reflink_slot.is_some(),
                "reflink copy done"
            );
        }
        drop(reflink_slot);

        Ok((disk_path, Made::Reflink))
    }

    /// Snapshot `base_dir` (a btrfs subvolume holding the base disk and the
    /// snapshot's extra disks) into this VM's disk directory, which must not
    /// exist yet, and give the base disk `disk_path`'s name.
    async fn snapshot_base_subvolume(&self, base_dir: &Path, disk_path: &Path) -> Result<()> {
        if let Some(parent) = self.vm_dir.parent() {
            crate::paths::ensure_dir(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let snapshotted = if self.inline_blocking {
            snapshot_subvolume_blocking(base_dir, &self.vm_dir)
        } else {
            snapshot_subvolume(base_dir, &self.vm_dir).await
        };
        snapshotted.with_context(|| {
            format!(
                "snapshotting the subvolume {} as {}",
                base_dir.display(),
                self.vm_dir.display()
            )
        })?;
        let source_name = self
            .base_rootfs
            .file_name()
            .context("base rootfs has no file name")?;
        std::fs::rename(self.vm_dir.join(source_name), disk_path)
            .context("naming the clone's disk")?;
        Ok(())
    }

    /// Get disk configuration for Firecracker
    pub fn get_disk_config(&self, disk_path: PathBuf, is_root: bool) -> DiskConfig {
        DiskConfig {
            disk_path,
            is_root_device: is_root,
            is_read_only: false,
        }
    }

    /// Cleanup VM disks
    pub async fn cleanup(&self) -> Result<()> {
        info!(vm_id = %self.vm_id, "cleaning up VM disks");

        if self.vm_dir.exists() {
            fs::remove_dir_all(&self.vm_dir)
                .await
                .context("removing VM directory")?;
        }

        Ok(())
    }
}

/// Ensure the filesystem has at least `min_free + extra_bytes` of free space.
/// `extra_bytes` accounts for content that will be written after boot (e.g., container image layers).
/// Auto-detects filesystem type (ext4 or btrfs) and uses the appropriate tools.
pub async fn ensure_free_space(
    disk_path: &Path,
    min_free_str: &str,
    extra_bytes: u64,
) -> Result<()> {
    let min_free = parse_size(min_free_str)
        .with_context(|| format!("parsing rootfs-size '{}'", min_free_str))?
        + extra_bytes;

    if min_free == 0 {
        return Ok(());
    }

    let fs_type = detect_filesystem_type(disk_path).await?;
    match fs_type.as_str() {
        "btrfs" => ensure_free_space_btrfs(disk_path, min_free).await,
        _ => ensure_free_space_ext4(disk_path, min_free).await,
    }
}

/// Detect filesystem type of an image file using blkid.
async fn detect_filesystem_type(path: &Path) -> Result<String> {
    let output = crate::utils::helper_command("blkid")
        .args(["-o", "value", "-s", "TYPE", path.to_string_lossy().as_ref()])
        .output()
        .await
        .context("running blkid")?;
    if !output.status.success() {
        anyhow::bail!(
            "blkid failed for {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// An e2fsprogs command run in the C locale. e2fsprogs translates dumpe2fs's
/// group headings and labels, and the parsers here read the English ones.
fn e2fsprogs(tool: &str) -> tokio::process::Command {
    let mut cmd = crate::utils::helper_command(tool);
    cmd.env("LC_ALL", "C");
    cmd
}

/// Ensure ext4 filesystem has sufficient free space by expanding and resizing.
async fn ensure_free_space_ext4(disk_path: &Path, min_free: u64) -> Result<()> {
    // Get current free space via dumpe2fs
    let output = e2fsprogs("dumpe2fs")
        .args(["-h", disk_path.to_string_lossy().as_ref()])
        .output()
        .await
        .context("running dumpe2fs")?;

    if !output.status.success() {
        bail!(
            "dumpe2fs failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let free_bytes = ext4_free_bytes(&stdout)?;
    let before = ext4_geometry(&stdout);

    if free_bytes >= min_free {
        debug!(
            disk = %disk_path.display(),
            free_bytes,
            min_free,
            "disk already has sufficient free space"
        );
        return Ok(());
    }

    let expand_by = min_free - free_bytes;
    info!(
        disk = %disk_path.display(),
        free_bytes,
        min_free,
        expand_by,
        "expanding ext4 rootfs to ensure minimum free space"
    );

    // Expand the sparse file
    let output = crate::utils::helper_command("truncate")
        .args([
            "-s",
            &format!("+{}", expand_by),
            disk_path.to_string_lossy().as_ref(),
        ])
        .output()
        .await
        .context("expanding disk file")?;

    if !output.status.success() {
        bail!(
            "truncate failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Check filesystem before resize (required by resize2fs)
    let e2fsck_output = e2fsprogs("e2fsck")
        .args(["-f", "-y", disk_path.to_string_lossy().as_ref()])
        .output()
        .await
        .context("running e2fsck")?;

    // e2fsck exit codes: 0=clean, 1=corrected, 2=corrected+reboot needed
    // Exit code >= 4 means uncorrected errors
    if e2fsck_output.status.code().unwrap_or(8) >= 4 {
        bail!(
            "e2fsck found uncorrectable errors: {}",
            String::from_utf8_lossy(&e2fsck_output.stderr)
        );
    }

    // Resize ext4 filesystem to fill the new space
    let output = e2fsprogs("resize2fs")
        .arg(disk_path.to_string_lossy().as_ref())
        .output()
        .await
        .context("resizing ext4 filesystem")?;

    if !output.status.success() {
        bail!(
            "resize2fs failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    match before {
        Some(before) if before.lazy_itables => {
            mark_added_inode_tables_zeroed(disk_path, before.groups).await?
        }
        Some(_) => {}
        None => warn!(
            disk = %disk_path.display(),
            "dumpe2fs header is ambiguous; added inode tables left to the guest"
        ),
    }

    info!(disk = %disk_path.display(), "ext4 rootfs expanded successfully");
    Ok(())
}

/// Block group descriptor flags (ext4 `bg_flags`), as dumpe2fs names them.
const BG_INODE_UNINIT: u32 = 0x1;
const BG_BLOCK_UNINIT: u32 = 0x2;
const BG_INODE_ZEROED: u32 = 0x4;

/// One block group as `dumpe2fs` prints it.
#[derive(Debug, PartialEq)]
struct BlockGroup {
    index: u64,
    /// `None` when the descriptor carries a flag this code does not know, so
    /// a rewrite of `bg_flags` could drop it.
    flags: Option<u32>,
    /// First and last block of the group's inode table.
    inode_table: Option<(u64, u64)>,
}

/// The filesystem facts the inode-table marking relies on, from dumpe2fs's
/// header.
#[derive(Debug, PartialEq)]
struct Ext4Geometry {
    block_size: u64,
    blocks: u64,
    groups: u64,
    /// metadata_csum or uninit_bg: only these have lazily initialised inode
    /// tables, and only for these does dumpe2fs print group flags.
    lazy_itables: bool,
}

/// The value of the one header line `key: value`, or `None` when the key is
/// missing or appears more than once. dumpe2fs prints header strings such as
/// the last mount point verbatim, so a second line with the same key is not
/// evidence of the value.
fn header_field<'a>(output: &'a str, key: &str) -> Option<&'a str> {
    let mut values = output
        .lines()
        .filter_map(|line| line.strip_prefix(key)?.strip_prefix(':'))
        .map(str::trim);
    let value = values.next()?;
    values.next().is_none().then_some(value)
}

/// `None` unless every field it reads appears once and the geometry is one
/// ext4 can have.
fn ext4_geometry(header: &str) -> Option<Ext4Geometry> {
    let number = |key| header_field(header, key)?.parse::<u64>().ok();
    let block_size = number("Block size")?;
    let blocks = number("Block count")?;
    let first = number("First block")?;
    let per_group = number("Blocks per group")?;
    if !block_size.is_power_of_two() || !(1024..=65536).contains(&block_size) {
        return None;
    }
    if per_group == 0 || first >= blocks {
        return None;
    }
    let features = header_field(header, "Filesystem features")?;
    let lazy_itables = features
        .split_whitespace()
        .any(|f| f == "metadata_csum" || f == "uninit_bg");
    Some(Ext4Geometry {
        block_size,
        blocks,
        groups: (blocks - first).div_ceil(per_group),
        lazy_itables,
    })
}

/// Every block group in full `dumpe2fs` output, with its flags and inode table.
///
/// `None` unless the output holds exactly one sequence of groups 0..`expected`,
/// in order, each with one inode table. dumpe2fs prints header strings such as
/// the volume name and the last mount point verbatim, so a "Group" or "Inode
/// table at" line outside that sequence is not a descriptor.
fn parse_block_groups(output: &str, expected: u64) -> Option<Vec<BlockGroup>> {
    let mut groups: Vec<BlockGroup> = Vec::new();
    for line in output.lines() {
        if let Some(rest) = line.strip_prefix("Group ") {
            let Some((index, rest)) = rest.split_once(':') else {
                continue;
            };
            let Ok(index) = index.trim().parse::<u64>() else {
                continue; // "Group descriptor size:" and the like
            };
            if index != groups.len() as u64 {
                return None;
            }
            let flags = match rest.split_once('[').and_then(|(_, f)| f.split_once(']')) {
                None => Some(0),
                Some((names, _)) => {
                    names
                        .split(',')
                        .map(str::trim)
                        .try_fold(0, |acc, name| match name {
                            "INODE_UNINIT" => Some(acc | BG_INODE_UNINIT),
                            "BLOCK_UNINIT" => Some(acc | BG_BLOCK_UNINIT),
                            "ITABLE_ZEROED" => Some(acc | BG_INODE_ZEROED),
                            _ => None,
                        })
                }
            };
            groups.push(BlockGroup {
                index,
                flags,
                inode_table: None,
            });
        } else if let Some(rest) = line.trim_start().strip_prefix("Inode table at ") {
            let group = groups.last_mut()?;
            if group.inode_table.is_some() {
                return None;
            }
            let range = rest.split_whitespace().next().unwrap_or("");
            let (a, b) = range.split_once('-').unwrap_or((range, range));
            group.inode_table = Some((a.parse().ok()?, b.parse().ok()?));
        }
    }
    if groups.len() as u64 != expected || groups.iter().any(|g| g.inode_table.is_none()) {
        return None;
    }
    Some(groups)
}

/// Whether every byte of `len` bytes at `offset` in `path` is zero.
fn range_is_zero(path: &Path, offset: u64, len: u64) -> Result<bool> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("opening {} to read inode tables", path.display()))?;
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; 1 << 20];
    let mut left = len;
    while left > 0 {
        let n = left.min(buf.len() as u64) as usize;
        file.read_exact(&mut buf[..n])
            .with_context(|| format!("reading {} at {}", path.display(), offset + len - left))?;
        if buf[..n].iter().any(|&b| b != 0) {
            return Ok(false);
        }
        left -= n as u64;
    }
    Ok(true)
}

/// Mark the inode tables `resize2fs` added as zeroed when their bytes are zero.
///
/// resize2fs leaves a new group's inode table unwritten and its descriptor
/// without ITABLE_ZEROED, so the guest kernel's ext4lazyinit thread zeroes it
/// after boot. A snapshot taken before that finishes hands the same unfinished
/// work to every clone, and each clone writes the zeros into its own disk file:
/// 16 MiB per clone in the page cache within 10 s of a restore, on a 4 vCPU
/// Chromium golden whose resize added 16 groups (64 MiB of inode tables).
///
/// A new group's table usually lies in the sparse region `truncate` just
/// added, but with flex_bg resize2fs may place it in free space of the old
/// filesystem, which can hold the bytes of a file that was moved or deleted.
/// So the table is read, and only an all-zero table is marked. A descriptor
/// with a flag this code does not know is left alone. The result must pass
/// `e2fsck -fn`.
async fn mark_added_inode_tables_zeroed(disk_path: &Path, groups_before: u64) -> Result<()> {
    let output = e2fsprogs("dumpe2fs")
        .arg(disk_path.as_os_str())
        .output()
        .await
        .context("running dumpe2fs")?;
    if !output.status.success() {
        bail!(
            "dumpe2fs failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let dump = String::from_utf8_lossy(&output.stdout);
    let geometry = ext4_geometry(&dump).filter(|g| g.lazy_itables);
    let Some((geometry, groups)) =
        geometry.and_then(|g| parse_block_groups(&dump, g.groups).map(|groups| (g, groups)))
    else {
        warn!(
            disk = %disk_path.display(),
            "dumpe2fs output is not one header and one sequence of block groups; \
             inode tables left to the guest"
        );
        return Ok(());
    };
    let (block_size, total) = (geometry.block_size, geometry.groups);

    let mut zeroed = Vec::new();
    let mut not_zero = 0u64;
    for group in groups.iter().filter(|g| g.index >= groups_before) {
        let (Some(flags), Some((first, last))) = (group.flags, group.inode_table) else {
            continue;
        };
        if flags & BG_INODE_ZEROED != 0 || last < first || last >= geometry.blocks {
            continue;
        }
        let path = disk_path.to_path_buf();
        let (offset, len) = (first * block_size, (last - first + 1) * block_size);
        let zero = tokio::task::spawn_blocking(move || range_is_zero(&path, offset, len))
            .await
            .context("joining inode table read")??;
        if zero {
            zeroed.push((group.index, flags | BG_INODE_ZEROED, len));
        } else {
            not_zero += 1;
        }
    }
    if not_zero > 0 {
        info!(
            disk = %disk_path.display(),
            groups = not_zero,
            "added inode tables hold nonzero bytes; the guest zeroes them"
        );
    }
    if zeroed.is_empty() {
        return Ok(());
    }

    let mut script = tempfile::NamedTempFile::new().context("creating debugfs script")?;
    {
        use std::io::Write;
        for (index, flags, _) in &zeroed {
            writeln!(script, "set_bg {index} flags {flags}")?;
            writeln!(script, "set_bg {index} checksum calc")?;
        }
        script.flush()?;
    }
    let output = e2fsprogs("debugfs")
        .arg("-w")
        .arg("-f")
        .arg(script.path())
        .arg(disk_path.as_os_str())
        .output()
        .await
        .context("running debugfs")?;
    if !output.status.success() {
        bail!(
            "debugfs failed marking inode tables zeroed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // debugfs reports a failed command on stderr and still exits 0, so the
    // result is checked: the filesystem must be clean and every group marked.
    let check = e2fsprogs("e2fsck")
        .args(["-f", "-n"])
        .arg(disk_path.as_os_str())
        .output()
        .await
        .context("running e2fsck")?;
    if !check.status.success() {
        bail!(
            "e2fsck -fn exited {:?} after marking inode tables zeroed: {}",
            check.status.code(),
            String::from_utf8_lossy(&check.stdout)
        );
    }
    let output = e2fsprogs("dumpe2fs")
        .arg(disk_path.as_os_str())
        .output()
        .await
        .context("running dumpe2fs")?;
    let after =
        parse_block_groups(&String::from_utf8_lossy(&output.stdout), total).unwrap_or_default();
    for (index, _, _) in &zeroed {
        let marked = after
            .iter()
            .any(|g| g.index == *index && g.flags.is_some_and(|f| f & BG_INODE_ZEROED != 0));
        if !output.status.success() || !marked {
            bail!(
                "group {index} of {} is not marked ITABLE_ZEROED after debugfs: {}",
                disk_path.display(),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
    info!(
        disk = %disk_path.display(),
        groups = zeroed.len(),
        mib = zeroed.iter().map(|(_, _, len)| len).sum::<u64>() >> 20,
        "marked added inode tables zeroed"
    );
    Ok(())
}

/// Ensure btrfs filesystem has sufficient free space by expanding the sparse file.
/// The guest resizes the btrfs filesystem at boot via `btrfs filesystem resize max /`.
async fn ensure_free_space_btrfs(disk_path: &Path, min_free: u64) -> Result<()> {
    // Parse btrfs superblock to get size info (no mount needed)
    let output = crate::utils::helper_command("btrfs")
        .args([
            "inspect-internal",
            "dump-super",
            disk_path.to_string_lossy().as_ref(),
        ])
        .output()
        .await
        .context("running btrfs dump-super")?;

    if !output.status.success() {
        bail!(
            "btrfs dump-super failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let total_bytes = parse_dump_super_value(&stdout, "total_bytes")?;
    let bytes_used = parse_dump_super_value(&stdout, "bytes_used")?;
    let free_bytes = total_bytes.saturating_sub(bytes_used);

    if free_bytes >= min_free {
        debug!(
            disk = %disk_path.display(),
            free_bytes,
            min_free,
            "btrfs disk already has sufficient free space"
        );
        return Ok(());
    }

    let expand_by = min_free - free_bytes;
    info!(
        disk = %disk_path.display(),
        free_bytes,
        min_free,
        expand_by,
        "expanding btrfs rootfs sparse file"
    );

    // Expand sparse file — fc-agent resizes btrfs at boot
    let output = crate::utils::helper_command("truncate")
        .args([
            "-s",
            &format!("+{}", expand_by),
            disk_path.to_string_lossy().as_ref(),
        ])
        .output()
        .await
        .context("expanding btrfs sparse file")?;

    if !output.status.success() {
        bail!(
            "truncate failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    info!(disk = %disk_path.display(), "btrfs rootfs sparse file expanded");
    Ok(())
}

/// Parse a value from `btrfs inspect-internal dump-super` output.
/// Format: "total_bytes\t\t10737418240" or "bytes_used\t\t2147483648"
fn parse_dump_super_value(output: &str, key: &str) -> Result<u64> {
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with(key) {
            if let Some(value) = trimmed.split_whitespace().last() {
                return value
                    .parse::<u64>()
                    .with_context(|| format!("parsing {} value '{}'", key, value));
            }
        }
    }
    bail!("'{}' not found in btrfs dump-super output", key)
}

/// Free bytes from dumpe2fs -h output: "Free blocks" times "Block size", each read
/// through `header_field`, so a key that is missing or appears twice (a header string
/// such as the last mount point printed verbatim can carry a forged line) fails the
/// resize instead of growing the disk by the wrong amount.
fn ext4_free_bytes(header: &str) -> Result<u64> {
    let number = |key: &str| -> Result<u64> {
        let value = header_field(header, key).with_context(|| {
            format!("'{key}' is missing from dumpe2fs output or appears more than once")
        })?;
        value
            .parse::<u64>()
            .with_context(|| format!("parsing dumpe2fs '{key}' value '{value}'"))
    };
    let block_size = number("Block size")?;
    if !block_size.is_power_of_two() || !(1024..=65536).contains(&block_size) {
        bail!("dumpe2fs 'Block size' {block_size} is not one ext4 can have");
    }
    let free_blocks = number("Free blocks")?;
    free_blocks
        .checked_mul(block_size)
        .with_context(|| format!("free space overflows: {free_blocks} blocks of {block_size}"))
}

/// Parse size strings like "10G", "500M", "1024K", or plain bytes.
/// Integers only — "10.5G" is not supported (matches truncate(1) convention).
pub fn parse_size(s: &str) -> Result<u64> {
    let s = s.trim();
    if s.is_empty() {
        bail!("empty size string");
    }

    let (num_str, multiplier) = if s.ends_with('G') || s.ends_with('g') {
        (&s[..s.len() - 1], 1024u64 * 1024 * 1024)
    } else if s.ends_with('M') || s.ends_with('m') {
        (&s[..s.len() - 1], 1024u64 * 1024)
    } else if s.ends_with('K') || s.ends_with('k') {
        (&s[..s.len() - 1], 1024u64)
    } else {
        (s, 1u64)
    };

    let num: u64 = num_str
        .parse()
        .with_context(|| format!("parsing size number '{}'", num_str))?;

    num.checked_mul(multiplier)
        .with_context(|| format!("size overflow: {} * {}", num, multiplier))
}

/// Take the snapshot's disk at `base` for a clone, to `dest`, if it is still arriving: a copy
/// would lack what arrives later, so the first clone takes the disk itself, and the snapshot
/// has none for a second one. Whether it took it. Fails, naming the clone that took it, when
/// an earlier clone did. The root disk (`create_cow_disk`) and the extra disks of a restore
/// are taken here.
pub(crate) fn take_if_arriving(base: &Path, dest: &Path) -> Result<bool> {
    let taken_marker = taken_marker_of(base);
    if super::arrival::is_incomplete(base)? {
        if let Some(dir) = dest.parent() {
            crate::paths::ensure_dir(dir).context("creating VM directory")?;
        }
        // The marker is locked from before the disk moves until it has: only one clone
        // can hold the lock, and the kernel drops it if that clone is killed, so a marker
        // whose lock is free and whose disk is still here is a dead taker's, not a taker.
        let mut marker = lock_taken_marker(&taken_marker, base)?;
        if !super::arrival::is_incomplete(base)? {
            // Between our look and our lock the disk was taken (it is gone) or finished
            // arriving (it is whole, and nobody took it).
            if !base.exists() {
                anyhow::bail!(taken_disk_message(base, &taken_marker));
            }
            let _ = std::fs::remove_file(&taken_marker);
        } else if !base.exists() {
            // A clone killed after it moved the disk and before it moved the table left
            // the table here, and the marker still names that clone.
            anyhow::bail!(taken_disk_message(base, &taken_marker));
        } else {
            {
                use std::io::Write;
                marker.set_len(0).ok();
                let _ = write!(marker, "{}", dest.display());
            }
            let taken = super::arrival::take(base, dest, |from, to| std::fs::rename(from, to));
            if let Err(error) = taken {
                // A failed first rename took nothing, so the snapshot has no taker.
                if base.exists() {
                    let _ = std::fs::remove_file(&taken_marker);
                }
                drop(marker);
                return Err(error)
                    .with_context(|| format!("taking the arriving disk {}", base.display()));
            }
            info!(disk = %dest.display(), "took the snapshot's disk, which is still arriving");
            return Ok(true);
        }
    }
    if !base.exists() && taken_marker.exists() {
        anyhow::bail!(taken_disk_message(base, &taken_marker));
    }
    Ok(false)
}

/// Move `disks`, all of a snapshot's, with their directory to `dest`, whether they are still arriving
/// or not. The snapshot has none after that, and markers say who has them. The caller has its lock,
/// exclusively, so no clone takes one meanwhile.
///
/// The directory moves as a whole because it can be a btrfs subvolume, and no file can be renamed
/// out of one. An ordinary directory cannot be either, when the snapshot's own is a subvolume: its
/// disks are reflinked, and then removed. A disk that is still arriving is in no subvolume.
pub(crate) fn take_all(disks: &[PathBuf], dest: &Path) -> Result<()> {
    let dir = disks.first().and_then(|disk| disk.parent());
    let dir = dir.context("a snapshot's disk has a directory")?;
    for disk in disks {
        let marker = taken_marker_of(disk);
        if !disk.exists() && marker.exists() {
            bail!(taken_disk_message(disk, &marker));
        }
        ensure!(
            disk.is_file() && disk.parent() == Some(dir),
            "there is no disk {}",
            disk.display()
        );
    }
    let moved = std::fs::rename(dir, dest).or_else(|error| {
        if error.kind() != std::io::ErrorKind::CrossesDevices {
            return Err(error);
        }
        if !super::arrival::incomplete_in(dir)
            .map_err(std::io::Error::other)?
            .is_empty()
        {
            // A copy would lack what arrives later.
            return Err(error);
        }
        std::fs::create_dir(dest)?;
        for disk in disks {
            let name = disk.file_name().unwrap_or_default();
            reflink_file(disk, &dest.join(name))?;
        }
        std::fs::remove_dir_all(dir)
    });
    moved.with_context(|| format!("moving {} to {}", dir.display(), dest.display()))?;
    std::fs::create_dir(dir).with_context(|| format!("creating {}", dir.display()))?;
    for disk in disks {
        let marker = taken_marker_of(disk);
        let name = disk.file_name().context("a disk has a name")?;
        std::fs::write(&marker, dest.join(name).display().to_string())
            .with_context(|| format!("writing {}", marker.display()))?;
    }
    Ok(())
}

/// Open `marker` and take its exclusive lock without waiting. A lock held means another clone
/// is taking the disk now. The file's identity is checked after the lock, since a taker that
/// failed removes it.
fn lock_taken_marker(marker: &Path, base: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::io::AsRawFd;
    loop {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(marker)
            .with_context(|| format!("opening {}", marker.display()))?;
        // SAFETY: flock on a descriptor this function owns.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::WouldBlock {
                anyhow::bail!(
                    "the disk {} of this snapshot is arriving and another clone is taking it \
                     right now, so the snapshot has no disk for this one",
                    base.display()
                );
            }
            return Err(error).with_context(|| format!("locking {}", marker.display()));
        }
        let same = match (file.metadata(), std::fs::metadata(marker)) {
            (Ok(held), Ok(found)) => held.ino() == found.ino() && held.dev() == found.dev(),
            _ => false,
        };
        if same {
            return Ok(file);
        }
    }
}

/// Left beside a snapshot's disk by the clone that took it while it was still arriving.
pub(crate) fn taken_marker_of(base: &Path) -> PathBuf {
    let mut name = base.as_os_str().to_owned();
    name.push(".taken");
    PathBuf::from(name)
}

/// Whether `path` is where the taken marker of a disk belongs ([`taken_marker_of`]).
pub(crate) fn is_taken_marker(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == "taken")
}

fn taken_disk_message(base: &Path, marker: &Path) -> String {
    taken_disk_says(base, marker, "has no disk for another clone")
}

/// Why the snapshot disk `base`, which a clone took while it was still arriving and marked
/// with `marker`, is not there to `act` on (`arrival::ensure_whole`).
pub(crate) fn taken_disk_refusal(base: &Path, marker: &Path, act: &str) -> String {
    taken_disk_says(base, marker, &format!("has no disk, and cannot {act}"))
}

fn taken_disk_says(base: &Path, marker: &Path, so: &str) -> String {
    let by = std::fs::read_to_string(marker).unwrap_or_default();
    format!(
        "the disk {} of this snapshot is gone: an earlier clone took it (as {}) while it was still \
         arriving, or `snapshot import --throwaway` did, so the snapshot {so}; \
         create a new snapshot or wait for the disk to arrive and import it again",
        base.display(),
        if by.is_empty() {
            "its own disk"
        } else {
            by.as_str()
        }
    )
}

/// A temporary directory on the btrfs store, which every host that runs these tests has.
#[cfg(test)]
pub(crate) fn btrfs_tempdir() -> tempfile::TempDir {
    let dir = tempfile::tempdir_in("/mnt/fcvm-btrfs").expect("temp dir on the btrfs store");
    assert_eq!(
        nix::sys::statfs::statfs(dir.path())
            .unwrap()
            .filesystem_type(),
        nix::sys::statfs::BTRFS_SUPER_MAGIC,
        "/mnt/fcvm-btrfs is not btrfs here, so this test would not cover a subvolume"
    );
    // The create mark and the reflink slots are per filesystem, which every test here
    // shares: each test process keeps its own.
    crate::storage::creates_in_flight::use_private_marks();
    dir
}

#[cfg(test)]
mod snapshot_dir_tests {
    use super::*;

    /// A copy of a disk that is still arriving would lack what arrives after it, so a clone
    /// takes the disk itself, table and all.
    #[tokio::test]
    async fn a_clone_takes_a_disk_that_is_still_arriving() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("disk.raw");
        std::fs::write(&base, "disk").unwrap();
        std::fs::write(crate::storage::arrival::table_of(&base), "table").unwrap();
        let inode = std::fs::metadata(&base).unwrap().ino();
        let vm_dir = dir.path().join("vm");

        let disk = DiskManager::new("vm".to_string(), base.clone(), vm_dir)
            .create_cow_disk()
            .await
            .unwrap()
            .0;

        assert_eq!(std::fs::metadata(&disk).unwrap().ino(), inode);
        assert!(crate::storage::arrival::table_of(&disk).exists());
        assert!(!base.exists() && !crate::storage::arrival::table_of(&base).exists());
    }

    /// A second clone of a snapshot whose disk the first took is told so, with the path.
    #[tokio::test]
    async fn a_second_clone_of_a_taken_arriving_disk_is_told_it_was_taken() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("disk.raw");
        std::fs::write(&base, "disk").unwrap();
        std::fs::write(crate::storage::arrival::table_of(&base), "table").unwrap();
        DiskManager::new("one".to_string(), base.clone(), dir.path().join("one"))
            .create_cow_disk()
            .await
            .unwrap();
        let error = DiskManager::new("two".to_string(), base.clone(), dir.path().join("two"))
            .create_cow_disk()
            .await
            .unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("an earlier clone took it"), "{text}");
        assert!(text.contains(&base.display().to_string()), "{text}");
    }

    /// A clone killed after it made the marker and before it moved the disk leaves a marker
    /// nobody holds: the next clone takes the disk.
    #[tokio::test]
    async fn a_dead_takers_marker_does_not_keep_the_disk_from_the_next_clone() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("disk.raw");
        std::fs::write(&base, "disk").unwrap();
        std::fs::write(crate::storage::arrival::table_of(&base), "table").unwrap();
        std::fs::write(taken_marker_of(&base), "dead").unwrap();
        let disk = DiskManager::new("next".to_string(), base.clone(), dir.path().join("next"))
            .create_cow_disk()
            .await
            .unwrap()
            .0;
        assert!(disk.exists() && !base.exists());
    }

    /// A clone killed after it moved the disk and before it moved the table leaves the table
    /// without its disk. The next clone is told who took it, and the marker still names that
    /// clone.
    #[tokio::test]
    async fn a_take_a_killed_clone_left_half_done_keeps_its_taker() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("disk.raw");
        std::fs::write(crate::storage::arrival::table_of(&base), "table").unwrap();
        let taker = dir.path().join("first/rootfs.raw");
        std::fs::write(taken_marker_of(&base), taker.display().to_string()).unwrap();
        let error = DiskManager::new("next".to_string(), base.clone(), dir.path().join("next"))
            .create_cow_disk()
            .await
            .unwrap_err();
        let text = format!("{error:#}");
        assert!(
            text.contains(&format!(
                "an earlier clone took it (as {})",
                taker.display()
            )),
            "{text}"
        );
        assert_eq!(
            std::fs::read_to_string(taken_marker_of(&base)).unwrap(),
            taker.display().to_string()
        );
    }

    /// A clone that finds the marker locked is told another clone is taking the disk.
    #[tokio::test]
    async fn a_clone_that_finds_the_disk_being_taken_is_told_so() {
        use std::os::unix::io::AsRawFd;
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("disk.raw");
        std::fs::write(&base, "disk").unwrap();
        std::fs::write(crate::storage::arrival::table_of(&base), "table").unwrap();
        let held = std::fs::File::create(taken_marker_of(&base)).unwrap();
        assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);
        let error = DiskManager::new("next".to_string(), base.clone(), dir.path().join("next"))
            .create_cow_disk()
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("taking it right now"),
            "{error:#}"
        );
        assert!(base.exists());
    }

    /// The look after the marker's lock cannot tell a disk that finished arriving from one that
    /// was taken, except by its being there: only a missing disk is reported as taken.
    #[test]
    fn a_disk_that_finished_arriving_meanwhile_is_not_reported_taken() {
        let source = include_str!("disk.rs");
        let take = &source[source.find("pub(crate) fn take_if_arriving(").unwrap()..];
        let recheck = &take[take.find("Between our look and our lock").unwrap()..];
        let recheck = &recheck[..recheck.find("} else ").unwrap()];
        assert!(recheck.contains("if !base.exists()"), "{recheck}");
        assert!(recheck.contains("remove_file(&taken_marker)"), "{recheck}");
    }

    /// The clone's disk is reflinked in this process: on a filesystem that clones it is made,
    /// on one that does not the refusal is reported and nothing is left, and create_cow_disk
    /// starts no `cp` (main ran one per clone).
    #[tokio::test]
    async fn the_disk_is_reflinked_without_cp() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let base = dir.path().join("base.raw");
        std::fs::write(&base, [0x5a; 8192]).unwrap();
        let vm_dir = dir.path().join("vm").join("disks");
        let disk = DiskManager::new("vm-test".to_string(), base, vm_dir.clone());
        match disk.create_cow_disk().await {
            Ok((path, _)) => assert_eq!(std::fs::read(path).unwrap(), vec![0x5a; 8192]),
            Err(error) => {
                let text = format!("{error:#}");
                assert!(text.contains("Reflink copy failed"), "{text}");
                // The refusal is the filesystem's, not some other failure.
                let refused = reflink_file(&dir.path().join("base.raw"), &dir.path().join("probe"))
                    .expect_err("this filesystem refused the clone above");
                assert!(
                    matches!(
                        refused.raw_os_error(),
                        Some(libc::EOPNOTSUPP | libc::ENOTTY | libc::EINVAL | libc::EXDEV)
                    ),
                    "{refused}"
                );
                assert!(
                    !vm_dir.join("rootfs.raw").exists(),
                    "a failed clone left its file"
                );
            }
        }
        let source = include_str!("disk.rs");
        let create = &source[source.find("async fn create_cow_disk(").unwrap()..];
        let create = &create[..create.find("\n    }\n").unwrap()];
        assert!(create.contains("reflink_file(&base, &disk)"));
        assert!(
            !create.contains("helper_command(\"cp\")"),
            "create_cow_disk runs cp"
        );
    }

    /// The two extent limits:
    /// 1. `CLONE_REFLINK_MAX_EXTENTS` (128, capped by `FCVM_REFLINK_MAX_EXTENTS`) decides
    ///    unconditional small-disk reflinks into an ordinary directory.
    /// 2. `REFLINK_MAX_EXTENTS` (4096) decides reflinks while a snapshot create runs on the
    ///    store (`reflink_slot_while_a_create_runs`), and only counts extents when a create runs.
    #[test]
    fn the_extent_limits_and_two_tier_clone_disk_selection() {
        let limit = REFLINK_MAX_EXTENTS;
        assert!(reflink_is_cheaper(Some(0), limit));
        assert!(reflink_is_cheaper(Some(684), limit));
        assert!(reflink_is_cheaper(Some(limit), limit));
        assert!(!reflink_is_cheaper(Some(limit + 1), limit));
        assert!(!reflink_is_cheaper(None, limit));
        // the override: a number replaces the limit, anything else leaves it
        assert_eq!(reflink_max_extents(None), REFLINK_MAX_EXTENTS);
        assert_eq!(reflink_max_extents(Some("0")), 0);
        assert_eq!(reflink_max_extents(Some(" 12\n")), 12);
        assert_eq!(reflink_max_extents(Some("many")), REFLINK_MAX_EXTENTS);
        assert!(!reflink_is_cheaper(
            Some(684),
            reflink_max_extents(Some("0"))
        ));
        // unconditional clone reflink limit and its cap by FCVM_REFLINK_MAX_EXTENTS
        assert_eq!(
            clone_reflink_max_extents(None, None),
            CLONE_REFLINK_MAX_EXTENTS
        );
        assert_eq!(clone_reflink_max_extents(Some("0"), None), 0);
        assert_eq!(clone_reflink_max_extents(None, Some("0")), 0);
        assert_eq!(clone_reflink_max_extents(Some("256"), Some("64")), 64);
        assert_eq!(clone_reflink_max_extents(Some("256"), None), 256);
        assert_eq!(
            clone_reflink_max_extents(Some("many"), None),
            CLONE_REFLINK_MAX_EXTENTS
        );
        let source = include_str!("disk.rs");
        let create = &source[source.find("async fn create_cow_disk(").unwrap()..];
        let create = &create[..create.find("\n    }\n").unwrap()];
        assert!(
            create.contains("should_reflink_small_snapshot_disk(self.known_extents)")
                && create.contains("reflink_slot_while_a_create_runs(&dir)")
                && create.contains("self.snapshot_base_subvolume(base_dir, &disk_path).await"),
            "create_cow_disk must route small disks to reflink, create-in-flight disks to a slot, and larger disks to subvolume snapshot"
        );
        assert!(
            !create.contains("dir_extents_up_to"),
            "create_cow_disk must never call FIEMAP directly on the clone hot path"
        );
        let ask = &source[source.find("fn reflink_slot_while_a_create_runs(").unwrap()..];
        let ask = &ask[..ask.find("\n}\n").unwrap()];
        let in_flight = ask
            .find("if !a_create_is_in_flight(snapshots_dir)")
            .unwrap();
        let counted = ask.find("dir_extents_up_to(base_dir, limit)").unwrap();
        assert!(
            in_flight < counted,
            "the create-in-flight fallback counts extents only when a create runs"
        );
    }

    /// A leftover staging directory that cannot be removed fails the create: a subvolume
    /// snapshot made onto it would land inside it. The removal's failure is given to the
    /// check, since root removes files from a read-only directory.
    #[tokio::test]
    async fn an_unremovable_leftover_staging_directory_fails() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("snap.creating");
        std::fs::create_dir_all(staging.join("disk")).unwrap();
        let refused = std::io::Error::from_raw_os_error(libc::EPERM);
        let error = clear_staging_with(&staging, Err(refused))
            .expect_err("an unremovable leftover must fail the create");
        assert!(
            error.to_string().contains("leftover staging directory"),
            "{error}"
        );
        clear_staging_with(&staging, Ok(())).expect_err("a leftover still present must fail");
        clear_staging(&staging).await.unwrap();
        assert!(!staging.exists());
        clear_staging(&staging).await.unwrap();
    }

    /// A temporary directory only this user can write, whatever the umask: `--memory-dir`
    /// refuses one under a parent its group could write.
    fn private_tempdir() -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    /// `snapshot create --memory-dir` leaves the memory file outside the snapshot directory,
    /// behind a `memory.bin` link. Removing the directory through fcvm (a replaced
    /// generation, a failed create) must remove that file, or every sleep leaks the guest's
    /// memory size in the memory directory.
    #[tokio::test]
    async fn removing_a_snapshot_removes_its_linked_memory_file() {
        let root = private_tempdir();
        let memory_dir = root.path().join("shm");
        let snapshot = root.path().join("snap");
        std::fs::create_dir_all(&snapshot).unwrap();
        let link = snapshot.join("memory.bin");
        let memory_dir = prepare_memory_dir(&memory_dir, &root.path().join("snapshots")).unwrap();
        let target = linked_memory_target(&memory_dir);
        create_linked_memory_file(&target, &link).unwrap();
        assert_eq!(std::fs::read_link(&link).unwrap(), target);
        std::fs::write(&link, b"guest memory").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"guest memory");
        remove_snapshot_dir(&snapshot).await.unwrap();
        assert!(!snapshot.exists());
        assert!(
            !target.exists(),
            "the linked memory file outlived its snapshot"
        );
        assert_eq!(std::fs::read_dir(&memory_dir).unwrap().count(), 0);
    }

    /// A snapshot directory reached through a symbolic link (an alias of another snapshot)
    /// is removed as the link alone: the snapshot it names keeps its memory file.
    #[tokio::test]
    async fn removing_an_alias_of_a_snapshot_keeps_the_snapshots_memory() {
        let root = private_tempdir();
        let live = root.path().join("live");
        std::fs::create_dir_all(&live).unwrap();
        let memory_dir =
            prepare_memory_dir(&root.path().join("shm"), &root.path().join("snapshots")).unwrap();
        let target = linked_memory_target(&memory_dir);
        create_linked_memory_file(&target, &live.join("memory.bin")).unwrap();
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(&live, &alias).unwrap();
        remove_snapshot_dir(&alias).await.unwrap();
        assert!(!alias.exists());
        assert!(target.exists(), "the aliased snapshot lost its memory file");
    }

    /// A linked memory file that cannot be removed fails the removal, and the link that is the
    /// only reference to the file stays.
    #[test]
    fn a_linked_memory_file_that_cannot_be_removed_keeps_its_link() {
        let root = private_tempdir();
        let snapshot = root.path().join("snap");
        std::fs::create_dir_all(&snapshot).unwrap();
        let memory_dir =
            prepare_memory_dir(&root.path().join("shm"), &root.path().join("snapshots")).unwrap();
        let target = linked_memory_target(&memory_dir);
        let link = snapshot.join("memory.bin");
        create_linked_memory_file(&target, &link).unwrap();
        let refused = |_: &Path| Err(std::io::Error::from_raw_os_error(libc::EACCES));
        let error = remove_linked_memory_file_with(&snapshot, &refused).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EACCES));
        assert!(std::fs::symlink_metadata(&link).is_ok() && target.exists());
    }

    /// A parent that has become a symbolic link (someone renamed the checked directory away and
    /// put a link in its place) is refused, even when it points at a sticky root directory such
    /// as /tmp: the check reads each parent itself, never what a link names.
    #[test]
    fn a_parent_swapped_for_a_link_is_refused() {
        let root = private_tempdir();
        let swapped = root.path().join("parent");
        std::os::unix::fs::symlink("/tmp", &swapped).unwrap();
        let euid = nix::unistd::geteuid().as_raw();
        let error = check_memory_dir_parents(&swapped.join("memory"), euid)
            .expect_err("a parent that is a link must be refused")
            .to_string();
        assert!(error.contains("lets another user replace it"), "{error}");
    }

    /// A memory directory others could write, or one inside the snapshot directory, is
    /// refused; a new one is made closed to group and others.
    #[test]
    fn a_memory_directory_must_be_private_and_outside_the_snapshots() {
        use std::os::unix::fs::PermissionsExt;
        let root = private_tempdir();
        let snapshots = root.path().join("snapshots");
        std::fs::create_dir_all(&snapshots).unwrap();
        std::fs::set_permissions(&snapshots, std::fs::Permissions::from_mode(0o700)).unwrap();
        let fresh = prepare_memory_dir(&root.path().join("a/b"), &snapshots).unwrap();
        assert_eq!(
            std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let open = root.path().join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o1777)).unwrap();
        let error = prepare_memory_dir(&open, &snapshots)
            .unwrap_err()
            .to_string();
        assert!(error.contains("group and others cannot write"), "{error}");
        // a parent others can write, not sticky, lets them rename the directory away
        let shared = root.path().join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).unwrap();
        let error = prepare_memory_dir(&shared.join("mem"), &snapshots)
            .unwrap_err()
            .to_string();
        assert!(error.contains("lets another user replace it"), "{error}");
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o1777)).unwrap();
        prepare_memory_dir(&shared.join("mem"), &snapshots).expect("a sticky parent is safe");
        let inside = prepare_memory_dir(&snapshots.join("tag/memory"), &snapshots)
            .unwrap_err()
            .to_string();
        assert!(inside.contains("inside the snapshot directory"), "{inside}");
    }

    /// A snapshot whose linked memory file is gone (a tmpfs cleared by a reboot) is refused
    /// with that reason; one whose memory file is present, linked or not, is not.
    #[test]
    fn a_restore_of_a_snapshot_whose_memory_is_gone_is_refused() {
        let root = private_tempdir();
        let snapshot = root.path().join("snap");
        std::fs::create_dir_all(&snapshot).unwrap();
        let link = snapshot.join("memory.bin");
        let memory_dir =
            prepare_memory_dir(&root.path().join("shm"), &root.path().join("snapshots")).unwrap();
        let target = linked_memory_target(&memory_dir);
        create_linked_memory_file(&target, &link).unwrap();
        ensure_memory_file_present(&link, "potato-1").unwrap();
        std::fs::remove_file(&target).unwrap();
        let error = ensure_memory_file_present(&link, "potato-1")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("memory file of snapshot potato-1 is gone"),
            "{error}"
        );
        let plain = root.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join("memory.bin"), b"m").unwrap();
        ensure_memory_file_present(&plain.join("memory.bin"), "p").unwrap();
    }

    /// Only a file fcvm made is removed through the link: a snapshot directory whose
    /// memory.bin links anywhere else loses the link, not the file it points to.
    #[tokio::test]
    async fn a_link_to_a_file_fcvm_did_not_make_is_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let other = root.path().join("precious.bin");
        std::fs::write(&other, b"keep").unwrap();
        let snapshot = root.path().join("snap");
        std::fs::create_dir_all(&snapshot).unwrap();
        std::os::unix::fs::symlink(&other, snapshot.join("memory.bin")).unwrap();
        remove_snapshot_dir(&snapshot).await.unwrap();
        assert!(!snapshot.exists());
        assert_eq!(std::fs::read(&other).unwrap(), b"keep");
    }

    /// A snapshot's disk directory must hold disk.raw and every extra disk it records.
    #[test]
    fn a_missing_extra_disk_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("disk.raw"), b"disk").unwrap();
        std::fs::write(dir.path().join("data.raw"), b"data").unwrap();
        let keep = ["data.raw".to_string(), "gone.raw".to_string()];
        assert_eq!(missing_disks(dir.path(), &keep), ["gone.raw"]);
        std::fs::remove_file(dir.path().join("disk.raw")).unwrap();
        assert_eq!(missing_disks(dir.path(), &keep[..1]), ["disk.raw"]);
    }

    /// A disk directory that is not a subvolume is not snapshotted; the caller reflinks.
    #[tokio::test]
    async fn a_plain_disk_directory_is_not_snapshotted() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("disks");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("rootfs.raw"), b"disk").unwrap();
        let dest = dir.path().join("snap").join("disk");
        let taken = snapshot_disk_subvolume(&src, &dest, std::ffi::OsStr::new("rootfs.raw"), &[])
            .await
            .unwrap();
        assert!(!taken);
        assert!(!dest.exists());
    }

    /// A staged snapshot keeps the parent's memory file and nothing else of its directory.
    #[tokio::test]
    async fn staging_keeps_only_the_memory_file() {
        let dir = tempfile::tempdir().unwrap();
        let staged = dir.path();
        std::fs::write(staged.join("memory.bin"), b"memory").unwrap();
        std::fs::write(staged.join("config.json"), b"{}").unwrap();
        std::fs::write(staged.join("memory.bin.working-set"), b"set").unwrap();
        std::fs::create_dir(staged.join("disk")).unwrap();
        std::fs::write(staged.join("disk").join("disk.raw"), b"disk").unwrap();
        std::fs::create_dir(staged.join("empty-placeholder")).unwrap();
        keep_only_memory_file(staged).await.unwrap();
        let mut left: Vec<String> = std::fs::read_dir(staged)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["memory.bin"]);
        assert_eq!(std::fs::read(staged.join("memory.bin")).unwrap(), b"memory");
    }

    /// A parent directory that is not a subvolume stages nothing, and the caller reflinks.
    #[tokio::test]
    async fn a_plain_parent_directory_is_not_staged() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("parent");
        std::fs::create_dir(&parent).unwrap();
        std::fs::write(parent.join("memory.bin"), b"memory").unwrap();
        let staging = dir.path().join("parent.creating");
        assert!(!stage_from_parent_subvolume(&parent, &staging)
            .await
            .unwrap());
        assert!(
            !staging.exists(),
            "a refused staging left {}",
            staging.display()
        );
    }

    /// The argument of `BTRFS_IOC_SNAP_CREATE_V2` is laid out as linux/btrfs.h lays out
    /// `struct btrfs_ioctl_vol_args_v2`, and the request number is `_IOW(0x94, 23, 4096)`.
    /// A wrong size changes the request number itself, and the kernel answers ENOTTY.
    #[test]
    fn the_snapshot_ioctl_argument_has_the_kernels_layout() {
        use std::mem::{align_of, offset_of, size_of};
        assert_eq!(size_of::<BtrfsIoctlVolArgsV2>(), 4096);
        assert_eq!(align_of::<BtrfsIoctlVolArgsV2>(), 8);
        assert_eq!(offset_of!(BtrfsIoctlVolArgsV2, fd), 0);
        assert_eq!(offset_of!(BtrfsIoctlVolArgsV2, transid), 8);
        assert_eq!(offset_of!(BtrfsIoctlVolArgsV2, flags), 16);
        assert_eq!(offset_of!(BtrfsIoctlVolArgsV2, unused), 24);
        assert_eq!(offset_of!(BtrfsIoctlVolArgsV2, name), 56);
        assert_eq!(size_of::<[u8; BTRFS_SUBVOL_NAME_MAX + 1]>(), 4040);
        assert_eq!(BTRFS_IOC_SNAP_CREATE_V2, 0x5000_9417);
        assert_eq!(BTRFS_IOC_DEFRAG_RANGE, 0x4030_9410);
        // The encoding against a request whose number is known: FICLONE is
        // _IOW(0x94, 9, int).
        assert_eq!(ioc_write(0x94, 9, size_of::<libc::c_int>()), FICLONE);
    }

    /// A rewrite the filesystem stops part way still syncs the file before it reports the
    /// refusal, so a page it dirtied and could not write fails the caller (#2559 review).
    #[test]
    fn a_refused_rewrite_syncs_before_it_returns() {
        let source = include_str!("disk.rs");
        let at = source
            .find("pub(crate) fn write_contiguously(")
            .expect("write_contiguously is gone");
        let body = &source[at..];
        let body = &body[..body.find("\n}\n").unwrap()];
        let refused = body.find("if rc != 0 {").expect("no refusal arm");
        let arm = &body[refused..];
        let arm = &arm[..arm
            .find("return Ok(None);")
            .expect("the refusal returns None")];
        assert!(
            arm.contains("file.sync_all()?;"),
            "a refused rewrite returns without syncing the pages it dirtied"
        );
    }

    /// A file written in scattered small writes, as the setup VM writes Layer 2, in `dir`,
    /// rewritten by [`write_contiguously`]. Asserts its bytes and holes are unchanged.
    fn rewrite_a_fragmented_image(dir: &Path) -> Rewrite {
        use std::os::unix::fs::FileExt;
        let path = dir.join("layer2.raw");
        let file = std::fs::File::create(&path).unwrap();
        // 8 MiB of data after a 1 MiB hole, then every other 4 KiB block rewritten with a
        // sync between, so each rewrite is an extent of its own. The rewritten blocks
        // compress, so a store that compresses keeps the data in extents of 128 KiB unless
        // the rewrite asks for none.
        let mut expect = vec![0u8; 9 << 20];
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        for byte in expect[1 << 20..].iter_mut() {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *byte = state as u8 | 1;
        }
        file.write_all_at(&expect[1 << 20..], 1 << 20).unwrap();
        file.sync_all().unwrap();
        for block in (256..2304u64).step_by(2) {
            let at = (block * 4096) as usize;
            expect[at..at + 4096].fill(0x5a);
            file.write_all_at(&expect[at..at + 4096], at as u64)
                .unwrap();
            file.sync_data().unwrap();
        }
        let before = extent_count(&file).unwrap();
        assert!(before >= 256, "control: the file has only {before} extents");

        let rewrite = write_contiguously(&path)
            .unwrap()
            .expect("btrfs rewrites the file");

        assert_eq!(rewrite.before, before);
        assert_eq!(rewrite.after, extent_count(&file).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), expect);
        // SAFETY: lseek on a descriptor this test owns.
        let data =
            unsafe { libc::lseek(std::os::fd::AsRawFd::as_raw_fd(&file), 0, libc::SEEK_DATA) };
        assert_eq!(data, 1 << 20, "the leading hole was filled");
        rewrite
    }

    /// A fragmented file on the store is left in a few extents.
    #[test]
    fn a_fragmented_image_is_rewritten_in_few_extents() {
        let dir = btrfs_tempdir();
        let rewrite = rewrite_a_fragmented_image(dir.path());
        assert!(
            rewrite.after <= 4,
            "{rewrite:?}: {} extents after the rewrite, {} before{}",
            rewrite.after,
            rewrite.before,
            if rewrite.uncompressed {
                ""
            } else {
                ". This kernel refused BTRFS_DEFRAG_RANGE_NOCOMPRESS, so the rewrite \
                 followed the store's mount options, and btrfs keeps compressed data in \
                 extents of at most 128 KiB: on a store mounted with compress-force this \
                 test needs Linux 6.17 or later"
            }
        );
    }

    /// The same on a store mounted with `compress-force=zstd:3`, where a rewrite that
    /// follows the mount options leaves the 8 MiB in 64 extents of 128 KiB (#2605). It
    /// needs Linux 6.17 or later, as the hosts that run the root lanes have.
    #[cfg(feature = "privileged-tests")]
    #[test]
    fn a_fragmented_image_on_a_store_that_forces_compression_is_rewritten_in_few_extents() {
        let run = |program: &str, args: &[&std::ffi::OsStr]| {
            let out = std::process::Command::new(program)
                .args(args)
                .output()
                .unwrap_or_else(|e| panic!("running {program}: {e}"));
            assert!(
                out.status.success(),
                "{program} {args:?}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        };
        struct Unmount(PathBuf);
        impl Drop for Unmount {
            fn drop(&mut self) {
                let _ = std::process::Command::new("umount").arg(&self.0).status();
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("store.img");
        let mount = dir.path().join("mnt");
        std::fs::create_dir(&mount).unwrap();
        std::fs::File::create(&image)
            .unwrap()
            .set_len(256 << 20)
            .unwrap();
        run(
            "mkfs.btrfs",
            &["-q".as_ref(), "-f".as_ref(), image.as_os_str()],
        );
        run(
            "mount",
            &[
                "-o".as_ref(),
                "loop,compress-force=zstd:3".as_ref(),
                image.as_os_str(),
                mount.as_os_str(),
            ],
        );
        let _unmount = Unmount(mount.clone());
        let rewrite = rewrite_a_fragmented_image(&mount);
        assert!(
            rewrite.uncompressed && rewrite.after <= 4,
            "{rewrite:?}: a store that forces compression keeps the rewritten image in \
             compressed extents of at most 128 KiB"
        );
    }

    /// Targeted snapshot disk compaction merges scattered small CoW writes down under
    /// `CLONE_REFLINK_MAX_EXTENTS` while leaving large untouched shared extents of the base
    /// image shared.
    #[test]
    fn snapshot_disk_compaction_reduces_small_cow_extents_and_keeps_base_shared() {
        use std::os::unix::fs::FileExt;
        let dir = btrfs_tempdir();
        let base = dir.path().join("layer2.raw");
        let base_file = std::fs::File::create(&base).unwrap();
        let mut chunk = vec![0u8; 1 << 20];
        let mut state = 0x1234_5678_9ABC_DEF0u64;
        for m in 0..32u64 {
            for b in &mut chunk {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                *b = (state as u8) | 1;
            }
            base_file.write_all_at(&chunk, m << 20).unwrap();
        }
        base_file.sync_all().unwrap();

        let snap_disk_dir = dir.path().join("disk");
        std::fs::create_dir_all(&snap_disk_dir).unwrap();
        let snap = snap_disk_dir.join("disk.raw");
        reflink_file(&base, &snap).unwrap();
        // Write 200 scattered 4 KiB blocks across the first 16 MiB (creating ~400 extents),
        // leaving the upper 16 MiB untouched and shared with `layer2.raw`.
        let snap_file = std::fs::OpenOptions::new().write(true).open(&snap).unwrap();
        for i in 0..200u64 {
            snap_file
                .write_all_at(&[(i as u8) | 1; 4096], i * 64 * 1024)
                .unwrap();
        }
        snap_file.sync_all().unwrap();
        drop(snap_file);

        let before = dir_extents_up_to(&snap_disk_dir, REFLINK_MAX_EXTENTS).unwrap();
        assert!(
            before > CLONE_REFLINK_MAX_EXTENTS,
            "control: expected > {} extents before compaction, got {before}",
            CLONE_REFLINK_MAX_EXTENTS
        );
        let after = prepare_snapshot_disk_extents(dir.path(), false)
            .unwrap()
            .unwrap();
        assert!(
            after <= CLONE_REFLINK_MAX_EXTENTS,
            "expected <= {} extents after compaction, got {after}",
            CLONE_REFLINK_MAX_EXTENTS
        );
        // All 8 reflinked source shards were created beside disk/ and match disk.raw.
        let shards_dir = dir
            .path()
            .join(crate::storage::snapshot::SNAPSHOT_DISK_SHARDS_SUBDIR);
        for i in 0..SNAPSHOT_DISK_SHARDS_COUNT {
            let shard = shards_dir.join(format!("{i}.raw"));
            assert!(shard.is_file(), "missing disk shard {}", shard.display());
        }
        // Remove shards_dir before checking base sharing: FIEMAP_EXTENT_SHARED counts any
        // shared reference, so keeping the 8 reflink shards would mask a full-disk rewrite.
        std::fs::remove_dir_all(&shards_dir).unwrap();
        let unshared = crate::storage::extents::unshared_bytes_up_to(
            &std::fs::File::open(&snap).unwrap(),
            32 << 20,
        )
        .unwrap();
        assert!(
            unshared > 0 && unshared < 24 << 20,
            "expected partial compaction keeping base shared (0 < unshared < 24 MiB), got {unshared} bytes"
        );
    }

    /// A copy of a disk that is still arriving would give a later clone zeros for what came after
    /// it, once the disk itself is whole.
    #[test]
    fn a_disk_that_is_still_arriving_gets_no_shards() {
        let dir = btrfs_tempdir();
        let disk = dir.path().join("disk").join("disk.raw");
        std::fs::create_dir(disk.parent().unwrap()).unwrap();
        std::fs::write(&disk, vec![0x42u8; 65_536]).unwrap();
        let table = crate::storage::arrival::table_of(&disk);
        std::fs::write(&table, [65_536u32, 0].map(u32::to_ne_bytes).concat()).unwrap();
        let shards = dir
            .path()
            .join(crate::storage::snapshot::SNAPSHOT_DISK_SHARDS_SUBDIR);
        assert_eq!(
            refresh_imported_snapshot_disk_extents(dir.path(), true),
            None
        );
        assert!(!shards.exists());

        std::fs::remove_file(&table).unwrap();
        assert!(refresh_imported_snapshot_disk_extents(dir.path(), true).is_some());
        assert!(shards.exists(), "control: a whole disk gets them");
    }

    /// Pre-existing (e.g. archived) `disk-shards/` must be discarded on import refresh
    /// whether or not reflinking is enabled, and any rebuilt shards must come from `disk.raw`.
    #[test]
    fn import_refresh_discards_preexisting_disk_shards_before_rebuilding() {
        let dir = btrfs_tempdir();
        let disk_dir = dir.path().join("disk");
        std::fs::create_dir(&disk_dir).unwrap();
        let real_bytes = vec![0x42u8; 65_536];
        std::fs::write(disk_dir.join("disk.raw"), &real_bytes).unwrap();
        let shards_dir = dir
            .path()
            .join(crate::storage::snapshot::SNAPSHOT_DISK_SHARDS_SUBDIR);
        std::fs::create_dir(&shards_dir).unwrap();
        std::fs::write(shards_dir.join("0.raw"), b"BOGUS_SHARD").unwrap();

        // Even when the archived config did not carry `disk_extents`, stale shards are removed.
        let _ = refresh_imported_snapshot_disk_extents(dir.path(), false);
        assert!(
            !shards_dir.exists(),
            "pre-existing disk-shards must be discarded when import does not rebuild them"
        );

        // When import does rebuild shards, a pre-existing shard file must be replaced, not kept.
        std::fs::create_dir(&shards_dir).unwrap();
        std::fs::write(shards_dir.join("0.raw"), b"BOGUS_SHARD").unwrap();
        let _ = refresh_imported_snapshot_disk_extents(dir.path(), true);
        // A regular file named `disk-shards` or a nested directory tree must also be discarded.
        std::fs::remove_dir_all(&shards_dir).unwrap();
        std::fs::write(&shards_dir, b"NOT_A_DIR").unwrap();
        let _ = refresh_imported_snapshot_disk_extents(dir.path(), true);
        assert!(
            shards_dir.is_dir(),
            "regular file at disk-shards must be replaced by rebuilt shard directory"
        );
        assert_eq!(std::fs::read(shards_dir.join("0.raw")).unwrap(), real_bytes);

        let nested = shards_dir.join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(nested.join("stale.raw"), b"NESTED").unwrap();
        let _ = refresh_imported_snapshot_disk_extents(dir.path(), false);
        assert!(
            !shards_dir.exists(),
            "nested disk-shards directory tree must be completely removed"
        );
    }

    /// A stale blocking worker pinned to an earlier staging directory inode cannot create or
    /// delete `disk-shards/` inside a replacement staging directory created at the same path.
    #[test]
    fn a_replaced_staging_dir_cannot_receive_shards_from_a_stale_worker() {
        let parent = btrfs_tempdir();
        let staging = parent.path().join("tag.creating");
        let old_staging = parent.path().join("tag.creating.old");

        // Generation A staging directory.
        std::fs::create_dir(&staging).unwrap();
        std::fs::create_dir(staging.join("disk")).unwrap();
        std::fs::write(staging.join("disk/disk.raw"), vec![0xAAu8; 65_536]).unwrap();
        let gen_a_fd = open_dir_fd(&staging).unwrap();

        // Generation A is canceled; Generation B clears and recreates `tag.creating`.
        std::fs::rename(&staging, &old_staging).unwrap();
        std::fs::create_dir(&staging).unwrap();
        std::fs::create_dir(staging.join("disk")).unwrap();
        let gen_b_bytes = vec![0xBBu8; 65_536];
        std::fs::write(staging.join("disk/disk.raw"), &gen_b_bytes).unwrap();

        // Generation A's stale worker finishes shard creation on its pinned fd.
        create_snapshot_disk_shards_at(&gen_a_fd);

        // Generation B's directory must remain completely untouched by A's worker.
        assert!(
            !staging
                .join(crate::storage::snapshot::SNAPSHOT_DISK_SHARDS_SUBDIR)
                .exists(),
            "stale worker wrote shards into replacement staging directory"
        );

        // Generation B creates its own shards and gets strictly its own disk bytes.
        let gen_b_fd = open_dir_fd(&staging).unwrap();
        create_snapshot_disk_shards_at(&gen_b_fd);
        assert_eq!(
            std::fs::read(
                staging
                    .join(crate::storage::snapshot::SNAPSHOT_DISK_SHARDS_SUBDIR)
                    .join("0.raw")
            )
            .unwrap(),
            gen_b_bytes
        );
    }

    /// A real I/O error during snapshot disk compaction (such as `EROFS` on a read-only
    /// subvolume, which fails even as root under `CAP_DAC_OVERRIDE`) must surface as `Err` to
    /// the publish step instead of silently succeeding.
    #[tokio::test]
    async fn prepare_snapshot_disk_extents_propagates_compaction_io_errors() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::FileExt;
        const BTRFS_IOC_SUBVOL_SETFLAGS: libc::c_ulong = 0x4008_941A;
        const BTRFS_SUBVOL_RDONLY: u64 = 1 << 1;

        let dir = btrfs_tempdir();
        let disk_dir = dir.path().join("disk");
        subvolume(&disk_dir).await;
        let disk = disk_dir.join("disk.raw");

        let f = std::fs::File::create(&disk).unwrap();
        for i in 0..(CLONE_REFLINK_MAX_EXTENTS + 40) {
            f.write_all_at(&[0x33; 4096], i * 8192).unwrap();
        }
        f.sync_all().unwrap();
        drop(f);

        // Mark the disk subvolume read-only so `openat(O_RDWR)` fails with EROFS even as root.
        let subvol_fd = open_dir_fd(&disk_dir).unwrap();
        let ro_flag: u64 = BTRFS_SUBVOL_RDONLY;
        // SAFETY: `subvol_fd` is an open btrfs subvolume fd and `ro_flag` is a valid u64.
        let rc = unsafe {
            libc::ioctl(
                subvol_fd.as_raw_fd(),
                BTRFS_IOC_SUBVOL_SETFLAGS as _,
                &ro_flag,
            )
        };
        assert_eq!(
            rc,
            0,
            "failed to set BTRFS_SUBVOL_RDONLY: {}",
            std::io::Error::last_os_error()
        );

        let res = prepare_snapshot_disk_extents(dir.path(), false);

        // Clear read-only flag and delete subvolume before TempDir drops.
        let rw_flag: u64 = 0;
        unsafe {
            let _ = libc::ioctl(
                subvol_fd.as_raw_fd(),
                BTRFS_IOC_SUBVOL_SETFLAGS as _,
                &rw_flag,
            );
        }
        drop(subvol_fd);
        let _ = remove_snapshot_dir(&disk_dir).await;

        let err = res.expect_err("compaction EROFS must fail prepare_snapshot_disk_extents");
        assert_eq!(
            err.raw_os_error(),
            Some(libc::EROFS),
            "expected EROFS from read-only subvolume, got {err:?}"
        );
    }

    /// A snapshot disk whose extent count exceeds `CLONE_REFLINK_MAX_EXTENTS` must never be
    /// recorded as a clamped lower bound (`CLONE_REFLINK_MAX_EXTENTS + 1`): if a caller later
    /// raises `FCVM_CLONE_REFLINK_MAX_EXTENTS`, a clamped value would falsely qualify a
    /// heavily fragmented disk for reflink. Exact counts within the scan limit are recorded
    /// verbatim; disks exceeding the scan limit record `None`.
    #[test]
    fn prepared_disk_extents_never_records_a_capped_lower_bound() {
        use std::os::unix::fs::FileExt;
        let dir = btrfs_tempdir();
        let snap_disk_dir = dir.path().join("disk");
        std::fs::create_dir_all(&snap_disk_dir).unwrap();
        let disk = snap_disk_dir.join("disk.raw");

        // 200 isolated 4 KiB extents (between CLONE_REFLINK_MAX_EXTENTS=128 and
        // REFLINK_MAX_EXTENTS=4096).
        let f = std::fs::File::create(&disk).unwrap();
        let count_mid = CLONE_REFLINK_MAX_EXTENTS + 72; // 200
        for i in 0..count_mid {
            f.write_all_at(&[0xA5; 4096], i * 8192).unwrap();
        }
        f.sync_all().unwrap();
        drop(f);

        let recorded_mid = prepare_snapshot_disk_extents(dir.path(), true).unwrap();
        assert_eq!(
            recorded_mid,
            Some(count_mid),
            "expected exact count {count_mid}, not a capped lower bound"
        );
        assert!(
            !reflink_is_cheaper(recorded_mid, count_mid - 1),
            "raising clone limit below exact extent count must not reflink"
        );
        assert_eq!(
            refresh_imported_snapshot_disk_extents(dir.path(), true),
            Some(count_mid),
            "import refresh must also record exact count {count_mid}"
        );

        // Now push past REFLINK_MAX_EXTENTS so the scan caps out.
        let f = std::fs::OpenOptions::new().write(true).open(&disk).unwrap();
        for i in count_mid..(REFLINK_MAX_EXTENTS + 32) {
            f.write_all_at(&[0x5A; 4096], i * 8192).unwrap();
        }
        f.sync_all().unwrap();
        drop(f);

        let recorded_over = prepare_snapshot_disk_extents(dir.path(), true).unwrap();
        assert_eq!(
            recorded_over, None,
            "a disk exceeding the scan cap must record None, not a capped sentinel"
        );
        assert_eq!(
            refresh_imported_snapshot_disk_extents(dir.path(), true),
            None,
            "import refresh must return None when extent scan caps out"
        );
        assert!(
            !reflink_is_cheaper(recorded_over, 1_000_000),
            "raising clone limit arbitrarily must not reflink a capped-out disk"
        );
    }

    /// A disk carried through many `--memory-dir` snapshots, as a potato player's is, keeps a
    /// bounded number of extents: without compaction every life's scattered writes stay in it
    /// as extents of their own, and the paused VM's disk step grows with them (#3049).
    #[test]
    fn a_disk_carried_through_commit_free_snapshots_keeps_few_extents() {
        use std::os::unix::fs::FileExt;
        const BLOCKS: u64 = 4096; // 16 MiB: 64 windows
        const LIVES: u64 = 40;
        const WRITES: u64 = 32;
        let dir = btrfs_tempdir();
        let mut expected = vec![0x11u8; (BLOCKS * 4096) as usize];
        let mut disk = dir.path().join("gold.raw");
        std::fs::write(&disk, &expected).unwrap();
        let mut counts = Vec::new();
        for life in 0..LIVES {
            let snapshot = dir.path().join(format!("generation-{life}"));
            std::fs::create_dir_all(snapshot.join("disk")).unwrap();
            let next = snapshot.join("disk/disk.raw");
            reflink_file(&disk, &next).unwrap();
            let file = std::fs::OpenOptions::new().write(true).open(&next).unwrap();
            for write in 0..WRITES {
                // Every other block of 8 windows, in another place each life.
                let block = (write % 8) * 64 + (write / 8 * 2 + life * 14) % 64;
                let bytes = [(life + 2) as u8; 4096];
                file.write_all_at(&bytes, block * 4096).unwrap();
                expected[(block * 4096) as usize..][..4096].copy_from_slice(&bytes);
                // One extent a write, as the guest's own flushes leave them.
                file.sync_data().unwrap();
            }
            drop(file);
            let recorded = prepare_snapshot_disk_extents(&snapshot, true)
                .unwrap()
                .unwrap();
            let actual = crate::storage::extents::extents_up_to(
                &std::fs::File::open(&next).unwrap(),
                u64::MAX - 1,
            )
            .unwrap();
            assert_eq!(recorded, actual, "life {life} recorded another count");
            counts.push(actual);
            disk = next;
        }
        assert!(
            counts.iter().max().unwrap() > &128,
            "the writes made no extents, so this shows nothing: {counts:?}"
        );
        assert!(
            counts
                .iter()
                .all(|count| *count <= COMMIT_FREE_COMPACT_ABOVE),
            "extents after each life: {counts:?}"
        );
        assert!(
            std::fs::read(&disk).unwrap() == expected,
            "compaction changed the disk's contents"
        );
    }

    /// A btrfs subvolume at `path`, made as a snapshot's disk directory is.
    async fn subvolume(path: &Path) {
        create_dir_or_subvolume(path).await.unwrap();
        assert!(
            is_btrfs_subvolume(path),
            "{} was made as a plain directory",
            path.display()
        );
    }

    /// `subvolume_ids` names a snapshot's source and gives a subvolume created empty no
    /// parent, and its request is the kernel's `BTRFS_IOC_GET_SUBVOL_INFO` (0x81f8943c, printed
    /// from linux/btrfs.h).
    #[tokio::test]
    async fn subvolume_ids_tell_a_snapshot_from_a_subvolume_created_empty() {
        assert_eq!(BTRFS_IOC_GET_SUBVOL_INFO, 0x81f8_943c);
        let root = btrfs_tempdir();
        let source = root.path().join("source");
        subvolume(&source).await;
        let copy = root.path().join("copy");
        snapshot_subvolume(&source, &copy).await.unwrap();
        let (source_ids, copy_ids) = (
            subvolume_ids(&source).unwrap(),
            subvolume_ids(&copy).unwrap(),
        );
        assert_eq!(
            source_ids.parent_uuid, [0; 16],
            "an empty subvolume has a parent"
        );
        assert_ne!(source_ids.uuid, [0; 16]);
        assert_eq!(
            copy_ids.parent_uuid, source_ids.uuid,
            "a snapshot does not name its source"
        );
        assert_ne!(copy_ids.uuid, source_ids.uuid);
        remove_snapshot_dir(&copy).await.unwrap();
        remove_snapshot_dir(&source).await.unwrap();
    }

    /// A temporary directory on tmpfs, where no btrfs ioctl is answered.
    fn tmpfs_tempdir() -> tempfile::TempDir {
        tempfile::tempdir_in("/dev/shm").expect("temp dir on /dev/shm")
    }

    /// The snapshot is made in process, by the ioctl: the copy is a subvolume holding the
    /// source's files, and a write to it leaves the source alone. A second snapshot onto
    /// the same name is refused with EEXIST and changes nothing.
    #[tokio::test]
    async fn a_subvolume_is_snapshotted_by_the_ioctl() {
        let root = btrfs_tempdir();
        let src = root.path().join("src");
        subvolume(&src).await;
        std::fs::write(src.join("disk.raw"), b"source").unwrap();
        let dest = root.path().join("dest");
        snapshot_subvolume(&src, &dest).await.unwrap();
        assert!(is_btrfs_subvolume(&dest), "the snapshot is not a subvolume");
        assert_eq!(std::fs::read(dest.join("disk.raw")).unwrap(), b"source");
        std::fs::write(dest.join("disk.raw"), b"copy").unwrap();
        assert_eq!(std::fs::read(src.join("disk.raw")).unwrap(), b"source");
        let again = snapshot_subvolume(&src, &dest).await.unwrap_err();
        assert_eq!(again.raw_os_error(), Some(libc::EEXIST), "{again}");
        assert_eq!(std::fs::read(dest.join("disk.raw")).unwrap(), b"copy");
        for dir in [&src, &dest] {
            remove_snapshot_dir(dir).await.unwrap();
        }
    }

    /// A snapshot whose destination is not on btrfs is refused by the kernel (ENOTTY: tmpfs
    /// answers no btrfs ioctl) and creates nothing, and so is one whose source is not on the
    /// destination's filesystem. The callers that take a subvolume snapshot then fall back
    /// to reflinks and leave no staging directory behind.
    #[tokio::test]
    async fn a_refused_snapshot_creates_nothing_and_the_caller_falls_back() {
        let root = btrfs_tempdir();
        let shm = tmpfs_tempdir();
        let src = root.path().join("disks");
        subvolume(&src).await;
        std::fs::write(src.join("rootfs.raw"), b"disk").unwrap();

        let onto_tmpfs = shm.path().join("dest");
        let refused = snapshot_subvolume(&src, &onto_tmpfs).await.unwrap_err();
        assert!(
            matches!(
                refused.raw_os_error(),
                Some(libc::ENOTTY | libc::EOPNOTSUPP)
            ),
            "{refused}"
        );
        assert!(!onto_tmpfs.exists());
        let from_tmpfs = root.path().join("from-tmpfs");
        snapshot_subvolume(shm.path(), &from_tmpfs)
            .await
            .expect_err("a source on tmpfs cannot be snapshotted on btrfs");
        assert!(!from_tmpfs.exists());

        let staging = shm.path().join("snap.creating");
        std::fs::create_dir(&staging).unwrap();
        let dest = staging.join("disk");
        assert!(
            !snapshot_disk_subvolume(&src, &dest, std::ffi::OsStr::new("rootfs.raw"), &[])
                .await
                .unwrap(),
            "a refused snapshot of the VM's disk subvolume was taken"
        );
        assert!(!dest.exists(), "a refused snapshot left {}", dest.display());
        let staged = shm.path().join("parent.creating");
        assert!(!stage_from_parent_subvolume(&src, &staged).await.unwrap());
        assert!(
            !staged.exists(),
            "a refused staging left {}",
            staged.display()
        );
        remove_snapshot_dir(&src).await.unwrap();
    }

    /// Write `path` as a file of `extents` separate 4 KiB extents, each followed by a hole.
    fn file_of_extents(path: &Path, extents: u64) {
        use std::os::unix::fs::FileExt;
        let file = std::fs::File::create(path).unwrap();
        for extent in 0..extents {
            let block = [(extent % 251) as u8 + 1; 4096];
            file.write_all_at(&block, extent * 2 * 4096).unwrap();
        }
        file.sync_all().unwrap();
    }

    /// Serializes tests that set the process-wide btrfs `creates_in_flight` mark (write lock)
    /// against btrfs `create_cow_disk` tests that assert the no-create-in-flight path (read
    /// lock), since all btrfs tempdirs in this process share the same filesystem UUID mark file.
    static BTRFS_CREATE_MARK_LOCK: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

    /// A clone of a disk above CLONE_REFLINK_MAX_EXTENTS takes the subvolume snapshot, and
    /// when the kernel refuses it (here EEXIST: the clone's disk directory is already there)
    /// the clone reflinks the disk instead, as it did when the btrfs tool failed.
    #[tokio::test]
    async fn a_refused_clone_snapshot_falls_back_to_a_reflink() {
        let _mark_guard = BTRFS_CREATE_MARK_LOCK.read().await;
        let root = btrfs_tempdir();
        let base_dir = root.path().join("snap").join("disk");
        subvolume(&base_dir).await;
        let base = base_dir.join("disk.raw");
        file_of_extents(&base, CLONE_REFLINK_MAX_EXTENTS + 1);
        let vm_dir = root.path().join("vm").join("disks");
        std::fs::create_dir_all(&vm_dir).unwrap();
        let disk = DiskManager::new("vm-test".to_string(), base.clone(), vm_dir.clone());
        let (made, _) = disk.create_cow_disk().await.unwrap();
        assert_eq!(made, vm_dir.join("rootfs.raw"));
        // The reflink lands in a subvolume created empty (#2311), not in a snapshot of the
        // snapshot's disk directory. Both are inode 256, so the parent UUID tells them apart.
        assert!(
            is_btrfs_subvolume(&vm_dir),
            "the reflinked clone's disk directory is not a subvolume"
        );
        assert_eq!(
            subvolume_ids(&vm_dir).unwrap().parent_uuid,
            [0; 16],
            "the clone's disk directory is a snapshot although its snapshot was refused"
        );
        assert!(std::fs::read(&made).unwrap() == std::fs::read(&base).unwrap());
        disk.cleanup().await.unwrap();
        remove_snapshot_dir(&base_dir).await.unwrap();
    }

    /// A clone of a snapshot disk subvolume above CLONE_REFLINK_MAX_EXTENTS (128) takes the
    /// subvolume snapshot when no create runs: at 256+ extents single-tree reflinks hit their
    /// serialization knee (38.6 ms avg at 256 extents, 230-250/s at 871 extents), whereas
    /// subvolume snapshots stay O(1) in extent count.
    #[tokio::test]
    async fn a_large_extent_clone_of_a_snapshot_disk_subvolume_takes_the_subvolume_snapshot() {
        let _mark_guard = BTRFS_CREATE_MARK_LOCK.read().await;
        let root = btrfs_tempdir();
        let base_dir = root.path().join("snap").join("disk");
        subvolume(&base_dir).await;
        let base = base_dir.join("disk.raw");
        file_of_extents(&base, CLONE_REFLINK_MAX_EXTENTS + 1);
        std::fs::write(base_dir.join("disk-dir-0.raw"), [0x6b; 4096]).unwrap();
        let vm_dir = root.path().join("vm").join("disks");
        let disk = DiskManager::new("vm-test".to_string(), base.clone(), vm_dir.clone());
        let (made, how) = disk.create_cow_disk().await.unwrap();
        assert_eq!(how, Made::Snapshot);
        assert!(
            is_btrfs_subvolume(&vm_dir),
            "a clone of a >128-extent disk was reflinked instead of taking the subvolume snapshot"
        );
        // the extra disk came with the subvolume, and the root disk has the rootfs name
        assert_eq!(names_in(&vm_dir), ["disk-dir-0.raw", "rootfs.raw"]);
        assert!(std::fs::read(&made).unwrap() == std::fs::read(&base).unwrap());
        disk.cleanup().await.unwrap();
        remove_snapshot_dir(&base_dir).await.unwrap();
    }

    /// A clone of a small-extent snapshot disk (<= 128 extents, recorded via `known_extents`)
    /// reflinks into an ordinary directory even with no snapshot create in flight, using the
    /// snapshot's `disk-shards/` replica when present. Legacy snapshots without `known_extents`
    /// (`None`) stay on the subvolume snapshot path so clone-time `FIEMAP` never convoys against
    /// `FICLONE` on `src->i_rwsem`.
    ///
    /// RED ON THE UNFIXED TREE: a 21-extent disk takes Made::Snapshot (a btrfs subvolume
    /// snapshot) when no snapshot create is in flight.
    #[tokio::test]
    async fn a_clone_of_a_small_extent_snapshot_disk_reflinks_into_a_plain_dir() {
        let _mark_guard = BTRFS_CREATE_MARK_LOCK.read().await;
        let root = btrfs_tempdir();
        let snap_dir = root.path().join("snap");
        let base_dir = snap_dir.join("disk");
        subvolume(&base_dir).await;
        let base = base_dir.join("disk.raw");
        file_of_extents(&base, 21);
        let recorded = prepare_snapshot_disk_extents(&snap_dir, false)
            .unwrap()
            .unwrap();
        assert!(recorded <= CLONE_REFLINK_MAX_EXTENTS);

        let vm_dir = root.path().join("vm").join("disks");
        let disk = DiskManager::new("vm-test".to_string(), base.clone(), vm_dir.clone())
            .with_known_extents(Some(recorded));
        let (made, how) = disk.create_cow_disk().await.unwrap();
        assert_eq!(
            how,
            Made::Reflink,
            "a 21-extent snapshot disk should reflink without waiting for a create in flight"
        );
        assert!(
            vm_dir.is_dir() && !is_btrfs_subvolume(&vm_dir),
            "a small-extent reflinked clone must land in an ordinary directory, not a subvolume"
        );
        assert_eq!(std::fs::read(&made).unwrap(), std::fs::read(&base).unwrap());
        disk.cleanup().await.unwrap();

        // Legacy snapshots without recorded disk_extents (`None`) stay on subvolume snapshot
        // so clones never run FIEMAP_FLAG_SYNC concurrently with FICLONE.
        let disk_legacy = DiskManager::new("vm-test".to_string(), base.clone(), vm_dir.clone());
        let (_, how_legacy) = disk_legacy.create_cow_disk().await.unwrap();
        assert_eq!(how_legacy, Made::Snapshot);
        assert!(is_btrfs_subvolume(&vm_dir));
        disk_legacy.cleanup().await.unwrap();

        // Precomputed known_extents past the limit also routes to a subvolume snapshot.
        let disk_known_large =
            DiskManager::new("vm-test".to_string(), base.clone(), vm_dir.clone())
                .with_known_extents(Some(CLONE_REFLINK_MAX_EXTENTS + 1));
        let (_, how_large) = disk_known_large.create_cow_disk().await.unwrap();
        assert_eq!(how_large, Made::Snapshot);
        assert!(is_btrfs_subvolume(&vm_dir));
        disk_known_large.cleanup().await.unwrap();
        remove_snapshot_dir(&snap_dir).await.unwrap();
    }

    /// While a snapshot create runs on the store, a clone of a medium-extent disk
    /// (CLONE_REFLINK_MAX_EXTENTS < extents <= REFLINK_MAX_EXTENTS) is reflinked into a
    /// plain directory, since the subvolume snapshot's commit would wait out the create's
    /// (#2301) and so would the create of an empty subvolume (#2338), and with every reflink
    /// slot held it takes the subvolume snapshot.
    ///
    /// RED BEFORE #2338: the reflinked clone's disk directory was a subvolume created empty.
    #[tokio::test]
    async fn a_clone_reflinks_a_small_disk_while_a_snapshot_create_runs() {
        use crate::storage::creates_in_flight::{
            mark_create_in_flight, take_reflink_slot, REFLINK_SLOTS,
        };
        let _mark_guard = BTRFS_CREATE_MARK_LOCK.write().await;
        let root = btrfs_tempdir();
        let base_dir = root.path().join("snap").join("disk");
        subvolume(&base_dir).await;
        let base = base_dir.join("disk.raw");
        file_of_extents(&base, CLONE_REFLINK_MAX_EXTENTS + 1);
        std::fs::write(base_dir.join("disk-dir-0.raw"), [0x6b; 4096]).unwrap();
        let create = mark_create_in_flight(root.path()).unwrap();

        let vm_dir = root.path().join("vm").join("disks");
        let disk = DiskManager::new("vm-test".to_string(), base.clone(), vm_dir.clone());
        let (made, _) = disk.create_cow_disk().await.unwrap();
        assert!(
            vm_dir.is_dir() && !is_btrfs_subvolume(&vm_dir),
            "the clone reflinked while a create runs made its disk directory a subvolume, which waits behind the create (#2338)"
        );
        // the reflink makes the root disk; the extra disks are the restore's to copy
        assert_eq!(names_in(&vm_dir), ["rootfs.raw"]);
        assert!(std::fs::read(&made).unwrap() == std::fs::read(&base).unwrap());
        disk.cleanup().await.unwrap();

        let held: Vec<_> = (0..REFLINK_SLOTS)
            .map(|_| take_reflink_slot(root.path()).expect("a free slot"))
            .collect();
        let disk = DiskManager::new("vm-test".to_string(), base.clone(), vm_dir.clone());
        disk.create_cow_disk().await.unwrap();
        assert!(
            is_btrfs_subvolume(&vm_dir),
            "a clone reflinked with every reflink slot held"
        );
        // every slot held, so the clone took the subvolume snapshot, which carries the extra disk
        assert_eq!(names_in(&vm_dir), ["disk-dir-0.raw", "rootfs.raw"]);
        disk.cleanup().await.unwrap();
        drop((held, create));
        remove_snapshot_dir(&base_dir).await.unwrap();
    }

    /// The names in `dir`, sorted.
    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// A plain snapshot directory is removed file by file, and a missing one is not an error.
    #[tokio::test]
    async fn a_plain_snapshot_directory_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let snapshot = dir.path().join("snap");
        std::fs::create_dir_all(snapshot.join("disk")).unwrap();
        std::fs::write(snapshot.join("memory.bin"), b"memory").unwrap();
        std::fs::write(snapshot.join("disk").join("disk.raw"), b"disk").unwrap();
        remove_snapshot_dir(&snapshot).await.unwrap();
        assert!(!snapshot.exists());
        remove_snapshot_dir(&snapshot).await.unwrap();
    }
}

#[cfg(test)]
mod resize_inode_table_tests {
    use super::*;
    use std::process::Command;

    fn run(cmd: &mut Command) -> std::process::Output {
        let out = cmd.env("LC_ALL", "C").output().expect("spawn");
        assert!(
            out.status.success(),
            "{cmd:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn groups(path: &Path) -> Vec<BlockGroup> {
        let out = run(Command::new("dumpe2fs").arg(path));
        let out = String::from_utf8_lossy(&out.stdout);
        parse_block_groups(&out, ext4_geometry(&out).unwrap().groups)
            .expect("one complete group sequence")
    }

    fn unzeroed(path: &Path) -> Vec<u64> {
        groups(path)
            .iter()
            .filter(|g| g.flags.unwrap_or(0) & BG_INODE_ZEROED == 0)
            .map(|g| g.index)
            .collect()
    }

    /// An ext4 image of `size` with every inode table written, 32 MiB groups.
    fn image(dir: &Path, size: &str) -> PathBuf {
        let path = dir.join("rootfs.raw");
        run(Command::new("truncate").args(["-s", size]).arg(&path));
        let mut mkfs = Command::new("mkfs.ext4");
        mkfs.args([
            "-q",
            "-F",
            "-b",
            "4096",
            "-g",
            "8192",
            "-E",
            "lazy_itable_init=0",
        ]);
        run(mkfs.arg(&path));
        assert_eq!(
            unzeroed(&path),
            Vec::<u64>::new(),
            "precondition: a fully zeroed image"
        );
        path
    }

    fn assert_clean(path: &Path) {
        let out = Command::new("e2fsck")
            .args(["-f", "-n"])
            .arg(path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "e2fsck -fn: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    /// RED ON MAIN: resize2fs left every group it added without ITABLE_ZEROED,
    /// so the guest's ext4lazyinit zeroed them after boot, and a golden
    /// snapshotted before it finished made each clone write the zeros again
    /// (16 of 96 groups unmarked on a 4 vCPU Chromium golden).
    ///
    /// The base is 16 groups, one flex group, as fcvm's 10 GiB layer2 rootfs is
    /// a whole number of them, so the added groups' tables lie in the region
    /// truncate made.
    #[tokio::test]
    async fn resize_marks_the_inode_tables_it_added_zeroed() {
        crate::utils::ensure_sbin_on_path();
        let dir = tempfile::tempdir().unwrap();
        let path = image(dir.path(), "512M");
        let before = groups(&path).len();

        ensure_free_space(&path, "1G", 0).await.unwrap();

        let after = groups(&path);
        assert!(after.len() > before, "the resize added no groups");
        assert_eq!(unzeroed(&path), Vec::<u64>::new());
        assert_clean(&path);
    }

    /// A group whose new inode table lands on blocks that hold old bytes keeps
    /// its descriptor as resize2fs wrote it. With flex_bg, resize2fs puts the
    /// tables of groups that join a partly filled flex group into that flex
    /// group's free space, and free blocks keep whatever a deleted or moved
    /// file left there. Here the free blocks are filled with 0xff first.
    #[tokio::test]
    async fn an_added_inode_table_over_old_bytes_is_left_unmarked() {
        use std::io::{Seek, SeekFrom, Write};
        crate::utils::ensure_sbin_on_path();
        let dir = tempfile::tempdir().unwrap();
        let path = image(dir.path(), "64M");
        let dump = run(Command::new("dumpe2fs").arg(&path));
        let dump = String::from_utf8_lossy(&dump.stdout);
        let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        for line in dump.lines() {
            // Only a group's own list, indented; the unindented header line
            // of the same name holds a count, not a block.
            let Some(ranges) = line.strip_prefix("  Free blocks: ") else {
                continue;
            };
            for range in ranges.split(',').map(str::trim).filter(|r| !r.is_empty()) {
                let (a, b) = range.split_once('-').unwrap_or((range, range));
                let (a, b): (u64, u64) = (a.parse().unwrap(), b.parse().unwrap());
                file.seek(SeekFrom::Start(a * 4096)).unwrap();
                file.write_all(&vec![0xffu8; ((b - a + 1) * 4096) as usize])
                    .unwrap();
            }
        }
        drop(file);
        assert_clean(&path); // the fill wrote only free blocks
        let before = groups(&path).len() as u64;

        ensure_free_space(&path, "256M", 0).await.unwrap();

        let mut over_old_bytes = 0;
        for group in groups(&path).iter().filter(|g| g.index >= before) {
            let (first, last) = group.inode_table.unwrap();
            let zero = range_is_zero(&path, first * 4096, (last - first + 1) * 4096).unwrap();
            let marked = group.flags.unwrap() & BG_INODE_ZEROED != 0;
            assert_eq!(
                marked, zero,
                "group {}: marked={marked}, table all zero={zero}",
                group.index
            );
            over_old_bytes += usize::from(!zero);
        }
        assert!(
            over_old_bytes > 0,
            "no added inode table landed on old bytes, so this proves nothing"
        );
        assert_clean(&path);
    }

    /// A filesystem without metadata_csum or uninit_bg has no lazily
    /// initialised inode tables, and dumpe2fs prints no group flags for it, so
    /// the check after marking could never see the flag and refused the resize.
    #[tokio::test]
    async fn a_filesystem_without_descriptor_checksums_still_grows() {
        crate::utils::ensure_sbin_on_path();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rootfs.raw");
        run(Command::new("truncate").args(["-s", "128M"]).arg(&path));
        run(Command::new("mkfs.ext4")
            .args([
                "-q",
                "-F",
                "-b",
                "4096",
                "-g",
                "8192",
                "-O",
                "^metadata_csum,^uninit_bg",
            ])
            .arg(&path));
        let before = groups(&path).len();

        ensure_free_space(&path, "256M", 0).await.unwrap();

        assert!(groups(&path).len() > before, "the resize added no groups");
        assert_clean(&path);
    }

    /// dumpe2fs prints header strings such as the last mount point verbatim, so
    /// a "Group" line can appear before the real descriptors. Only one
    /// complete sequence of groups 0..n is accepted.
    #[test]
    fn a_group_line_outside_the_descriptor_sequence_is_refused() {
        let real = "Group 0: (Blocks 0-8191) csum 0x1 [ITABLE_ZEROED]\n  \
                    Inode table at 37-548 (+37)\n\
                    Group 1: (Blocks 8192-16383) csum 0x2 [INODE_UNINIT]\n  \
                    Inode table at 549-1060 (bg #0 + 549)\n";
        assert_eq!(parse_block_groups(real, 2).map(|g| g.len()), Some(2));
        let injected = format!(
            "Last mounted on:          /x\nGroup 1: [INODE_UNINIT]\nInode table at 60000\n{real}"
        );
        assert_eq!(parse_block_groups(&injected, 2), None);
        assert_eq!(parse_block_groups(real, 3), None, "a missing group");
        let skipped = real.replace("Group 1:", "Group 2:");
        assert_eq!(
            parse_block_groups(&skipped, 2),
            None,
            "a group number out of sequence; marking writes to the group by number"
        );
        let doubled = real.replace(
            "Inode table at 549",
            "Inode table at 1-1\n  Inode table at 549",
        );
        assert_eq!(
            parse_block_groups(&doubled, 2),
            None,
            "two tables for one group"
        );
    }

    /// A header field that appears twice comes partly from a string dumpe2fs
    /// printed verbatim, such as the last mount point, so it is not trusted:
    /// a forged "Block size: 0" made every inode table read as zero bytes.
    #[test]
    fn a_header_field_that_appears_twice_is_refused() {
        let header = "Last mounted on:          /\n\
                      Block count:              131072\n\
                      First block:              0\n\
                      Block size:               4096\n\
                      Blocks per group:         32768\n\
                      Filesystem features:      has_journal extent metadata_csum\n";
        assert_eq!(
            ext4_geometry(header),
            Some(Ext4Geometry {
                block_size: 4096,
                blocks: 131072,
                groups: 4,
                lazy_itables: true
            })
        );
        for forged in [
            "Block size: 0\n",
            "Filesystem features: uninit_bg\n",
            "Block count: 9\n",
        ] {
            let injected = header.replacen("/\n", &format!("/x\n{forged}"), 1);
            assert_eq!(ext4_geometry(&injected), None, "{forged:?}");
        }
        let zero = header.replace(
            "Block size:               4096",
            "Block size:               0",
        );
        assert_eq!(ext4_geometry(&zero), None, "a block size ext4 cannot have");
    }

    /// The free-space reading that sizes the resize takes each field once: a forged
    /// "Free blocks" or "Block size" line before the real one, from a header string
    /// dumpe2fs prints verbatim, used to be the value read (#1546).
    #[test]
    fn free_space_refuses_a_header_field_that_appears_twice() {
        let header = "Last mounted on:          /\n\
                      Block count:              131072\n\
                      Free blocks:              1000\n\
                      Block size:               4096\n";
        assert_eq!(ext4_free_bytes(header).unwrap(), 4096 * 1000);
        for forged in ["Free blocks: 99999999\n", "Block size: 65536\n"] {
            let injected = header.replacen("/\n", &format!("/x\n{forged}"), 1);
            let error = ext4_free_bytes(&injected).expect_err(forged);
            assert!(error.to_string().contains("more than once"), "{error}");
        }
        let missing = header.replace("Free blocks:              1000\n", "");
        assert!(ext4_free_bytes(&missing).is_err());
        let zero = header.replace(
            "Block size:               4096",
            "Block size:               0",
        );
        assert!(
            ext4_free_bytes(&zero).is_err(),
            "a block size ext4 cannot have"
        );
    }

    /// e2fsprogs translates the group headings and the "Inode table at" label,
    /// so a translated locale made the parser find nothing and mark nothing.
    #[test]
    fn e2fsprogs_commands_run_in_the_c_locale() {
        let cmd = e2fsprogs("dumpe2fs");
        let envs: Vec<_> = cmd.as_std().get_envs().collect();
        assert!(
            envs.contains(&(
                std::ffi::OsStr::new("LC_ALL"),
                Some(std::ffi::OsStr::new("C"))
            )),
            "{envs:?}"
        );
    }

    #[test]
    fn dumpe2fs_groups_parse_with_their_flags_and_inode_tables() {
        let out = "Group descriptor size:    64\n\
                   Group 0: (Blocks 0-32767) csum 0xdccc [INODE_UNINIT, ITABLE_ZEROED]\n  \
                   Inode table at 2643-3154 (+2643)\n\
                   Group 1: (Blocks 32768-65535) csum 0x0001\n  \
                   Inode table at 3155-3666 (bg #0 + 3155)\n\
                   Group 2: (Blocks 65536-98303) csum 0x0002 [INODE_UNINIT, SOMETHING_NEW]\n  \
                   Inode table at 3667-4178 (bg #0 + 3667)\n";
        assert_eq!(
            parse_block_groups(out, 3).unwrap(),
            vec![
                BlockGroup {
                    index: 0,
                    flags: Some(BG_INODE_UNINIT | BG_INODE_ZEROED),
                    inode_table: Some((2643, 3154))
                },
                BlockGroup {
                    index: 1,
                    flags: Some(0),
                    inode_table: Some((3155, 3666))
                },
                BlockGroup {
                    index: 2,
                    flags: None,
                    inode_table: Some((3667, 4178))
                },
            ]
        );
    }
}
