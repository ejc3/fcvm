//! Passthrough filesystem implementation using fuse-backend-rs.
//!
//! This wraps the production-grade passthrough filesystem from the
//! Cloud Hypervisor project. It provides full POSIX semantics with
//! proper permission enforcement.
//!
//! # Credential Handling
//!
//! fuse-backend-rs handles credentials internally via `set_creds()` which
//! uses `setfsuid()`/`setfsgid()` to switch filesystem credentials before
//! operations that need it (mkdir, create, mknod, symlink, setattr truncate/utimes).
//!
//! Unlike `setresuid()`/`setresgid()`, these syscalls only affect filesystem
//! access checks and do NOT change the real/effective UID, so the process
//! retains access to /proc/self/fd/ for inode resolution.

use super::handler::FilesystemHandler;
use super::zerocopy::{SliceReader, VecWriter};
use crate::protocol::{DirEntry, DirEntryPlus, FileAttr, VolumeRequest, VolumeResponse};

use fuse_backend_rs::abi::fuse_abi::{CreateIn, FsOptions};
use fuse_backend_rs::api::filesystem::{Context, Entry, FileSystem, SetattrValid};
use fuse_backend_rs::passthrough::{Config, PassthroughFs as FuseBackendPassthrough};

use std::cell::RefCell;
use std::ffi::CString;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

// Thread-local storage for supplementary groups during request handling.
// This allows the individual operation methods to access groups without
// changing their signatures.
thread_local! {
    static CURRENT_GROUPS: RefCell<Option<Vec<libc::gid_t>>> = const { RefCell::new(None) };
}

/// Default attribute TTL in seconds.
const ATTR_TTL_SECS: u64 = 1;
/// Buffer size used when iterating large directories.
const READDIR_CHUNK_SIZE: u32 = 64 * 1024;

/// A passthrough filesystem that maps operations to a local directory.
///
/// This implementation wraps fuse-backend-rs's production-grade PassthroughFs,
/// providing full POSIX semantics with proper permission enforcement, inode
/// tracking, and file handle management.
///
/// File handles are managed by fuse-backend-rs internally, providing:
/// - Inode validation on every access
/// - Thread-safe operations with per-handle locking
/// - Proper open flag tracking
pub struct PassthroughFs {
    inner: Arc<FuseBackendPassthrough>,
    root_path: PathBuf,
    attr_ttl_secs: u64,
    /// The server of a read-only volume: OPEN answers ENOSYS, see `try_for_volume`.
    zero_message_open: bool,
    /// The server of a read-only volume refuses every request that could change it, see
    /// `handle_request`.
    read_only: bool,
    /// The directories the guest mounts something over inside this volume, see
    /// `with_mount_points`.
    mount_points: Option<MountPoints>,
}

/// Inodes per thread below which [`PassthroughFs::inode_table`] adds no thread.
const INODE_TABLE_CHUNK: usize = 16_384;

/// What [`PassthroughFs::capture_inodes`] took while the guest was paused: the held inodes,
/// each kept open so its path can be read after the guest forgets it, and the highest handle.
pub struct CapturedInodes {
    pins: Vec<fuse_backend_rs::passthrough::PinnedInode>,
    max_handle: u64,
}

/// The directories inside a volume that the guest mounts other filesystems over, and the
/// directories on the way to them (`PassthroughFs::with_mount_points`).
struct MountPoints {
    state: std::sync::Mutex<MountPointState>,
}

/// The names below one directory that are, or lead to, a mount point.
#[derive(Default, Clone)]
struct MountTree {
    names: std::collections::HashMap<Vec<u8>, MountTree>,
}

#[derive(Default)]
struct MountPointState {
    /// The part of the mount-point tree below each directory inode the guest got on the way to
    /// a mount point, and below the root. Keyed by inode, not path, so a guest rename that
    /// moves a directory moves what is below it with it.
    below: std::collections::HashMap<u64, MountTree>,
    /// The inode the guest first got for each such name, by (parent inode, name).
    first: std::collections::HashMap<(u64, Vec<u8>), u64>,
}

impl MountPointState {
    /// The subtree at `name` in `parent`, when that name is on the way to a mount point.
    fn tree_at(&self, parent: u64, name: &[u8]) -> Option<MountTree> {
        self.below.get(&parent)?.names.get(name).cloned()
    }

    /// Record `inode` as the directory the guest got at `name` in `parent`.
    fn keep(&mut self, parent: u64, name: &[u8], inode: u64, tree: MountTree) {
        if let Some(earlier) = self.first.insert((parent, name.to_vec()), inode) {
            if earlier != inode {
                self.below.remove(&earlier);
            }
        }
        self.below.insert(inode, tree);
    }
}

/// Whether `entry` is a directory.
fn is_dir(entry: &Entry) -> bool {
    entry.attr.st_mode & libc::S_IFMT == libc::S_IFDIR
}

impl PassthroughFs {
    /// Create the server of a volume that is `read_only` or not.
    ///
    /// # Panics
    /// Panics if the passthrough filesystem cannot be created or imported.
    /// Use [`try_for_volume()`](Self::try_for_volume) for a fallible version.
    pub fn for_volume<P: Into<PathBuf>>(root_path: P, read_only: bool) -> Self {
        Self::try_for_volume(root_path, read_only).expect("Failed to create passthrough filesystem")
    }

    /// Create the server of a volume that is `read_only` or not.
    ///
    /// A read-only volume's server answers OPEN and FLUSH with ENOSYS (fuse-backend-rs's
    /// zero-message open). After the mount's first OPEN and FLUSH, which those replies switch off,
    /// the kernel sends no OPEN, FLUSH or RELEASE for it,
    /// keeps a file's page cache from one open to the next, and reads with file handle 0, which the
    /// server serves by opening the inode. Without it every open and close of a file is three round
    /// trips and drops the file's cached pages. The guest mounts a read-only volume read-only and
    /// without the writeback cache (`MountSettings::for_volume`), so the kernel takes each file's size
    /// and mtime from this server once the attribute timeout passes, and FUSE_AUTO_INVAL_DATA drops
    /// pages whose size or mtime the host changed. The client drops those of a file whose ctime
    /// alone moved (`client/host_change.rs`). A read-write volume opens and closes through the server,
    /// as its writes need.
    ///
    /// # Errors
    /// Returns an error if the passthrough filesystem cannot be created or
    /// if the root directory cannot be imported.
    pub fn try_for_volume<P: Into<PathBuf>>(
        root_path: P,
        read_only: bool,
    ) -> std::io::Result<Self> {
        let root_path = root_path.into();
        let root_dir = root_path.to_string_lossy().to_string();

        // fuse-backend-rs turns no_open back off, logging only a warning, unless the cache policy
        // is Always (passthrough/mod.rs). Always changes nothing else here: this server drops the
        // open options fuse-backend-rs returns and replies to OPEN and OPENDIR without flags.
        let (no_open, cache_policy) = if read_only {
            (true, fuse_backend_rs::passthrough::CachePolicy::Always)
        } else {
            (false, fuse_backend_rs::passthrough::CachePolicy::Auto)
        };

        let cfg = Config {
            root_dir,
            do_import: true,
            writeback: true, // Server-side: handle open flags for writeback
            no_open,
            no_opendir: false,
            xattr: true,
            // Use real host inode numbers instead of sequential virtual ones.
            // Critical for snapshot/clone: when a clone starts a new VolumeServer,
            // sequential numbering would reuse the same FUSE ino (e.g., 2) for a
            // different file than the baseline had. The kernel's writeback cache
            // preserves the old i_size for reused inodes, causing truncated reads.
            // Host inodes are unique per-file, preventing this collision.
            use_host_ino: true,
            cache_policy,
            attr_timeout: Duration::from_secs(ATTR_TTL_SECS),
            entry_timeout: Duration::from_secs(ATTR_TTL_SECS),
            ..Default::default()
        };

        let inner = FuseBackendPassthrough::new(cfg)?;

        // Initialize the filesystem with writeback cache and auto-invalidation.
        // - WRITEBACK_CACHE: sets the internal writeback flag which enables
        //   O_WRONLY -> O_RDWR promotion. Without this, files opened with O_WRONLY
        //   will fail with EBADF when the kernel issues read requests for page cache.
        // - AUTO_INVAL_DATA: kernel checks mtime on reads and invalidates cached
        //   pages if the file was modified. Essential for FICLONE/reflink where
        //   file content changes without going through normal write path.
        // - ZERO_MESSAGE_OPEN, read-only volumes only: turns on fuse-backend-rs's no_open, so OPEN
        //   and FLUSH answer ENOSYS (see try_for_volume).
        let mut options = FsOptions::WRITEBACK_CACHE | FsOptions::AUTO_INVAL_DATA;
        if no_open {
            options |= FsOptions::ZERO_MESSAGE_OPEN;
        }
        inner.init(options)?;

        Ok(Self {
            inner: Arc::new(inner),
            root_path,
            attr_ttl_secs: ATTR_TTL_SECS,
            zero_message_open: no_open,
            read_only,
            mount_points: None,
        })
    }

    /// Keep answering each of `mount_points` (paths relative to the volume's root at which the
    /// guest mounts another filesystem) and each directory on the way to one with the inode the
    /// guest first got there.
    ///
    /// The guest's kernel looks a name up again once its entry timeout passes, and when the
    /// answer is another inode it drops the dentry, and with it every mount on it
    /// (`d_invalidate`). So a host that replaced or removed the directory an inner map, disk or
    /// share is mounted on took that mount out of the guest within a second, and the guest saw
    /// the outer volume's new directory in its place (#1043). The directory the guest mounted
    /// over is the one it keeps: the host's replacement stays out of sight under the mount, as
    /// the original was.
    pub fn with_mount_points(mut self, mount_points: &[PathBuf]) -> Self {
        use std::os::unix::ffi::OsStrExt;
        let mut tree = MountTree::default();
        for mount_point in mount_points {
            // Where a `..` leads depends on symlinks in the guest, so such a path names no
            // directory here, and it is not kept.
            let names: Option<Vec<&[u8]>> = mount_point
                .components()
                .filter(|component| *component != std::path::Component::CurDir)
                .map(|component| match component {
                    std::path::Component::Normal(name) => Some(name.as_bytes()),
                    _ => None,
                })
                .collect();
            let Some(names) = names else {
                continue;
            };
            let mut at = &mut tree;
            for name in names {
                at = at.names.entry(name.to_vec()).or_default();
            }
        }
        if tree.names.is_empty() {
            self.mount_points = None;
            return self;
        }
        let mut state = MountPointState::default();
        state
            .below
            .insert(fuse_backend_rs::api::filesystem::ROOT_ID, tree);
        self.mount_points = Some(MountPoints {
            state: std::sync::Mutex::new(state),
        });
        self
    }

    /// The guest made the directory `entry` at `name` in `parent`. fc-agent makes a missing
    /// mount point this way and mounts on the entry the reply gave it, with no lookup, so a
    /// mount point (`with_mount_points`) made here is the directory the guest mounts over.
    fn created_mount_point(&self, parent: u64, name: &[u8], entry: &Entry) {
        let Some(mount_points) = &self.mount_points else {
            return;
        };
        let mut state = mount_points.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tree) = state.tree_at(parent, name) {
            state.keep(parent, name, entry.inode, tree);
        }
    }

    /// The guest renamed `from` to `to`, each a name in a parent directory (`exchange`: swapped
    /// them). Its kernel moved its own dentries and the mounts under them, so the mount-point
    /// tree at `from` now hangs at `to`, whatever directory `to` is in, and what is below the
    /// moved directory, keyed by its inode, stays. The old name follows the host again. What
    /// was at `to` is dropped, as the guest replaced it, unless the rename swapped the two.
    fn renamed_by_guest(&self, from: (u64, &[u8]), to: (u64, &[u8]), exchange: bool) {
        let Some(mount_points) = &self.mount_points else {
            return;
        };
        let mut state = mount_points.state.lock().unwrap_or_else(|e| e.into_inner());
        let take = |state: &mut MountPointState, (parent, name): (u64, &[u8])| {
            let tree = state.below.get_mut(&parent)?.names.remove(name)?;
            Some((tree, state.first.remove(&(parent, name.to_vec()))))
        };
        let moved = take(&mut state, from);
        let replaced = take(&mut state, to);
        let put = |state: &mut MountPointState,
                   (parent, name): (u64, &[u8]),
                   (tree, kept): (MountTree, Option<u64>)| {
            state
                .below
                .entry(parent)
                .or_default()
                .names
                .insert(name.to_vec(), tree);
            if let Some(inode) = kept {
                state.first.insert((parent, name.to_vec()), inode);
            }
        };
        if let Some(moved) = moved {
            put(&mut state, to, moved);
        }
        match replaced {
            Some(replaced) if exchange => put(&mut state, from, replaced),
            Some((_, Some(inode))) => {
                state.below.remove(&inode);
            }
            _ => {}
        }
    }

    /// The guest's kernel forgot `inodes`, and the backend has been told. A kept directory
    /// among them that the backend no longer holds (the guest evicted it, which it does not
    /// while anything is mounted on it) is kept no longer, with what was kept below it, so its
    /// name follows the host again even if the directory is looked up later under another name
    /// the host gave it. Whether the backend still holds one is asked with a lookup of ".",
    /// undone at once: a LOOKUP served between the FORGET and here keeps it held, and then so
    /// is the pin. The pins' lock is held across, so no lookup records a pin in between.
    fn forgotten_by_guest(&self, inodes: &[u64]) {
        let Some(mount_points) = &self.mount_points else {
            return;
        };
        let mut state = mount_points.state.lock().unwrap_or_else(|e| e.into_inner());
        let ctx = Context::new();
        for &inode in inodes {
            if !state.first.values().any(|kept| *kept == inode) {
                continue;
            }
            match self.inner.lookup(&ctx, inode, c".") {
                Ok(held) => self.inner.forget(&ctx, held.inode, 1),
                // Held, but not reopened: keep it.
                Err(error) if error.raw_os_error() != Some(libc::EBADF) => {}
                Err(_) => {
                    state.first.retain(|_, kept| *kept != inode);
                    state.below.remove(&inode);
                }
            }
        }
    }

    /// Whether `name` in `parent` is a kept directory (`with_mount_points`) that the host has
    /// replaced or removed. The guest sees the kept directory there, the backend the host's,
    /// so a request that changes the entry by name (RMDIR, UNLINK, RENAME, LINK onto it) would
    /// act on a directory the guest does not see. Those are refused with EBUSY, as the guest's
    /// own kernel refuses to remove a mount point.
    fn kept_and_replaced(&self, parent: u64, name: &[u8]) -> bool {
        let Some(mount_points) = &self.mount_points else {
            return false;
        };
        let state = mount_points.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(&kept) = state.first.get(&(parent, name.to_vec())) else {
            return false;
        };
        let Ok(cname) = CString::new(name.to_vec()) else {
            return false;
        };
        let ctx = Context::new();
        match self.inner.lookup(&ctx, parent, &cname) {
            Ok(entry) => {
                self.inner.forget(&ctx, entry.inode, 1);
                entry.inode != kept
            }
            Err(_) => true,
        }
    }

    /// The guest removed `name` in `parent` itself. What was kept there is let go at once, even
    /// while the guest still holds the removed directory open, so the guest can put another
    /// directory at that name.
    fn removed_by_guest(&self, parent: u64, name: &[u8]) {
        let Some(mount_points) = &self.mount_points else {
            return;
        };
        let mut state = mount_points.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(kept) = state.first.remove(&(parent, name.to_vec())) {
            state.below.remove(&kept);
        }
    }

    /// What a lookup of `name` in `parent` answers, given what the backend `found`. For a
    /// mount point (`with_mount_points`) whose directory the host replaced or removed, that is
    /// the directory the guest got first, taken with a lookup of "." so that its count of
    /// lookups grows as the kernel's does, and the backend's new answer is forgotten.
    fn keep_mount_point(
        &self,
        ctx: &Context,
        parent: u64,
        name: &[u8],
        found: std::io::Result<Entry>,
    ) -> std::io::Result<Entry> {
        let Some(mount_points) = &self.mount_points else {
            return found;
        };
        let mut state = mount_points.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(tree) = state.tree_at(parent, name) else {
            return found;
        };
        let first = state.first.get(&(parent, name.to_vec())).copied();
        match (first, &found) {
            (Some(first), Ok(entry)) if entry.inode == first => found,
            // The probe runs as the server, not as the caller: the caller may have no search
            // permission on the covered directory it reaches the mount through.
            (Some(first), _) => match self.inner.lookup(&Context::new(), first, c".") {
                Ok(kept) => {
                    if let Ok(entry) = &found {
                        self.inner.forget(ctx, entry.inode, 1);
                    }
                    tracing::warn!(
                        target: "passthrough",
                        root = %self.root_path.display(),
                        parent,
                        name = %String::from_utf8_lossy(name),
                        "the host replaced or removed a directory the guest has a mount on; the \
                         guest keeps the directory it mounted over"
                    );
                    Ok(kept)
                }
                // The backend still holds the directory but could not reopen it (the host took
                // its search permission away): keep the pin, and answer the error rather than
                // the host's replacement, so the guest is never shown, and never acts by name
                // on, a directory other than the one it kept.
                Err(error) if error.raw_os_error() != Some(libc::EBADF) => {
                    tracing::warn!(
                        target: "passthrough",
                        root = %self.root_path.display(),
                        parent,
                        name = %String::from_utf8_lossy(name),
                        %error,
                        "a directory the guest has a mount on could not be reopened"
                    );
                    if let Ok(entry) = &found {
                        self.inner.forget(&Context::new(), entry.inode, 1);
                    }
                    Err(error)
                }
                // EBADF: the guest forgot the directory, and the server with it. Nothing is
                // mounted on it any more, so the host's directory is the answer.
                Err(_) => {
                    state.first.remove(&(parent, name.to_vec()));
                    state.below.remove(&first);
                    if let Some(entry) = found.as_ref().ok().filter(|entry| is_dir(entry)) {
                        state.keep(parent, name, entry.inode, tree);
                    }
                    found
                }
            },
            // Only a directory can have a mount on it or lead to one (a symlink on the way is
            // the guest's to follow), so only a directory is kept.
            (None, Ok(entry)) if is_dir(entry) => {
                state.keep(parent, name, entry.inode, tree);
                found
            }
            (None, Ok(_)) => found,
            (None, Err(_)) => found,
        }
    }

    /// Set the attribute TTL.
    pub fn with_attr_ttl(mut self, secs: u64) -> Self {
        self.attr_ttl_secs = secs;
        self
    }

    /// Get the root path.
    pub fn root_path(&self) -> &PathBuf {
        &self.root_path
    }

    /// The inodes the backend holds, pinned, and the highest handle given out: what
    /// [`Self::inode_table`] needs, taken while the guest is paused for a snapshot (#1684).
    ///
    /// The backend drops an inode only at the guest's FORGET, and a paused guest sends none, so
    /// these are every inode the saved guest can name. Taking them costs one reference count per
    /// inode; the paths are read later, after the guest runs again, so the pause does not grow
    /// with the number of inodes it holds.
    pub fn capture_inodes(&self) -> CapturedInodes {
        CapturedInodes {
            pins: self.inner.pin_held_inodes(),
            max_handle: self.inner.max_handle(),
        }
    }

    /// This volume's inode table for a snapshot, in the form `RemapFs::restore_from_table` reads.
    ///
    /// The guest names files by the inode numbers this server gave it, and a server started for
    /// a clone gives out its own. The table lists each captured inode by the path it has now,
    /// and the highest handle given out, so the clone's server can resolve the guest's inodes by
    /// path and reopen its handles. An inode whose file was deleted, that now lies outside the
    /// volume, or whose reported path leads to another inode, is recorded as gone: a request on
    /// it is refused, never served from another file.
    pub fn inode_table(&self, captured: CapturedInodes) -> String {
        self.inode_table_in_chunks(captured, INODE_TABLE_CHUNK)
    }

    /// [`Self::inode_table`], with at least `chunk` inodes per thread.
    pub(crate) fn inode_table_in_chunks(&self, captured: CapturedInodes, chunk: usize) -> String {
        use std::os::unix::ffi::OsStrExt;
        type Paths = std::collections::BTreeMap<u64, Vec<u8>>;
        let root = self
            .inner
            .readlinkat_proc_file(fuse_backend_rs::api::filesystem::ROOT_ID);
        // One readlink and two stats per inode: about 3.5 us each, so a guest holding a million
        // files takes seconds on one thread. The creator waits for this after the resume, so the
        // inodes are split across threads.
        let threads = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(16)
            .min(captured.pins.len() / chunk.max(1) + 1);
        let chunk = captured.pins.len().div_ceil(threads).max(1);
        let read = |pins: &[fuse_backend_rs::passthrough::PinnedInode]| -> (Paths, Paths) {
            let mut paths = Paths::new();
            let mut gone = Paths::new();
            for pinned in pins {
                let ino = pinned.inode();
                if ino == fuse_backend_rs::api::filesystem::ROOT_ID {
                    continue;
                }
                let path = self.inner.pinned_path(pinned);
                let relative = match (&root, &path) {
                    (Ok(root), Ok(path)) => path.strip_prefix(root).ok(),
                    _ => None,
                };
                // The path the kernel reports for a descriptor is only a name: a removed dentry
                // reads "<name> (deleted)", which another file can have, and a dentry under a
                // directory the host has since covered with a mount still reports its old path,
                // which now leads to the covering file. The table names the inode only while that
                // path still leads to it, so every path is checked, not only the removed ones.
                let names_the_inode = |relative: &std::path::Path| {
                    let (Ok(root), Ok(stat)) = (&root, &self.inner.pinned_stat(pinned)) else {
                        return false;
                    };
                    std::fs::symlink_metadata(root.join(relative)).is_ok_and(|found| {
                        use std::os::unix::fs::MetadataExt;
                        found.dev() == stat.st_dev
                            && found.ino() == stat.st_ino
                            && stat.st_nlink > 0
                    })
                };
                match relative {
                    Some(relative) if names_the_inode(relative) => {
                        paths.insert(ino, relative.as_os_str().as_bytes().to_vec());
                    }
                    _ => {
                        let shown = path.as_ref().map_or_else(
                            |error| format!("<path unreadable: {error}>").into_bytes(),
                            |path| path.as_os_str().as_bytes().to_vec(),
                        );
                        gone.insert(ino, shown);
                    }
                }
            }
            (paths, gone)
        };
        let parts: Vec<(Paths, Paths)> = if threads <= 1 {
            vec![read(&captured.pins)]
        } else {
            // A thread that cannot start (the process at its thread or memory limit) leaves its
            // chunk to this thread, so the table is still whole.
            std::thread::scope(|scope| {
                let workers: Vec<_> = captured
                    .pins
                    .chunks(chunk)
                    .map(|pins| {
                        std::thread::Builder::new()
                            .name("fcvm-inode-table".into())
                            .spawn_scoped(scope, move || read(pins))
                            .map_err(|_| pins)
                    })
                    .collect();
                workers
                    .into_iter()
                    .map(|worker| match worker {
                        Ok(worker) => worker.join().expect("an inode table worker panicked"),
                        Err(pins) => read(pins),
                    })
                    .collect()
            })
        };
        let mut paths = Paths::new();
        let mut gone = Paths::new();
        for (part_paths, part_gone) in parts {
            paths.extend(part_paths);
            gone.extend(part_gone);
        }
        super::remap::table_json(captured.max_handle, &paths, &gone)
    }

    /// Create a Context from uid/gid/pid with optional supplementary groups.
    fn make_context(
        uid: u32,
        gid: u32,
        pid: u32,
        supplementary_groups: Option<Vec<libc::gid_t>>,
    ) -> Context {
        let pid = if pid == 0 { std::process::id() } else { pid };
        Context {
            uid,
            gid,
            pid: pid as i32,
            supplementary_groups,
            supp_gid: None,
        }
    }

    /// Create a Context from uid/gid/pid, using thread-local supplementary groups if set.
    fn make_context_simple(uid: u32, gid: u32, pid: u32) -> Context {
        let groups = CURRENT_GROUPS.with(|g| g.borrow().clone());
        Self::make_context(uid, gid, pid, groups)
    }

    /// Convert fuse-backend-rs Entry to our FileAttr.
    #[allow(clippy::unnecessary_cast)] // st_nlink is u64 on x86_64, u32 on ARM64
    fn entry_to_attr(entry: &Entry) -> FileAttr {
        let attr = &entry.attr;
        FileAttr {
            ino: entry.inode,
            size: attr.st_size as u64,
            blocks: attr.st_blocks as u64,
            atime_secs: attr.st_atime,
            atime_nsecs: attr.st_atime_nsec as u32,
            mtime_secs: attr.st_mtime,
            mtime_nsecs: attr.st_mtime_nsec as u32,
            ctime_secs: attr.st_ctime,
            ctime_nsecs: attr.st_ctime_nsec as u32,
            mode: attr.st_mode,
            nlink: attr.st_nlink as u32,
            uid: attr.st_uid,
            gid: attr.st_gid,
            rdev: attr.st_rdev as u32,
            blksize: attr.st_blksize as u32,
        }
    }

    /// Convert libc::stat64 to our FileAttr.
    #[allow(clippy::unnecessary_cast)] // st_nlink is u64 on x86_64, u32 on ARM64
    fn stat_to_attr(ino: u64, st: &libc::stat64) -> FileAttr {
        FileAttr {
            ino,
            size: st.st_size as u64,
            blocks: st.st_blocks as u64,
            atime_secs: st.st_atime,
            atime_nsecs: st.st_atime_nsec as u32,
            mtime_secs: st.st_mtime,
            mtime_nsecs: st.st_mtime_nsec as u32,
            ctime_secs: st.st_ctime,
            ctime_nsecs: st.st_ctime_nsec as u32,
            mode: st.st_mode,
            nlink: st.st_nlink as u32,
            uid: st.st_uid,
            gid: st.st_gid,
            rdev: st.st_rdev as u32,
            blksize: st.st_blksize as u32,
        }
    }
}

impl FilesystemHandler for PassthroughFs {
    /// Handle a request with supplementary groups.
    ///
    /// Sets the groups in thread-local storage so that make_context_simple
    /// can include them in the Context passed to fuse-backend-rs.
    fn handle_request_with_groups(
        &self,
        request: &VolumeRequest,
        supplementary_groups: &[u32],
    ) -> VolumeResponse {
        // Store groups in thread-local (converted to gid_t)
        let groups: Vec<libc::gid_t> = supplementary_groups
            .iter()
            .map(|&g| g as libc::gid_t)
            .collect();
        // Some even when the caller has no supplementary groups: fuse-backend-rs switches
        // to the caller's credentials for lookup, open, opendir, unlink, rmdir, rename,
        // setattr and write only when the context carries a group list, as the fork did
        // for every request. The mount's default_permissions makes the kernel's check
        // first; this keeps the server's own check as the caller.
        let groups_opt = Some(groups);

        CURRENT_GROUPS.with(|g| {
            *g.borrow_mut() = groups_opt;
        });

        // Use a Drop guard to ensure thread-local is cleared even on panic
        struct GroupsGuard;
        impl Drop for GroupsGuard {
            fn drop(&mut self) {
                CURRENT_GROUPS.with(|g| {
                    *g.borrow_mut() = None;
                });
            }
        }
        let _guard = GroupsGuard;

        self.handle_request(request)
    }

    /// The server of a read-only volume answers a request that could change the volume with
    /// EROFS (`VolumeRequest::writes_to_volume`) and serves the rest.
    ///
    /// fc-agent mounts a read-only volume read-only, so the guest kernel refuses a write before it
    /// becomes a request. This is the host's own check, for a guest that remounts the volume
    /// read-write or runs an agent that mounts it read-write: the host directory of a read-only
    /// map is not written from the guest whatever the guest does. Every request reaches the
    /// volume through here, `RemapFs`'s reopens of handles from before a restore included.
    fn handle_request(&self, request: &VolumeRequest) -> VolumeResponse {
        if self.read_only && request.writes_to_volume() {
            tracing::debug!(
                target: "passthrough",
                op = request.op_name(),
                "refused on a read-only volume"
            );
            return VolumeResponse::error(libc::EROFS);
        }
        super::handler::dispatch(self, request)
    }

    fn lookup(&self, parent: u64, name: &[u8], uid: u32, gid: u32, pid: u32) -> VolumeResponse {
        let ctx = Self::make_context_simple(uid, gid, pid);

        let cname = match CString::new(name.to_vec()) {
            Ok(c) => c,
            Err(_) => return VolumeResponse::error(libc::EINVAL),
        };

        match self.keep_mount_point(&ctx, parent, name, self.inner.lookup(&ctx, parent, &cname)) {
            Ok(entry) => {
                let attr = Self::entry_to_attr(&entry);
                tracing::debug!(
                    target: "passthrough",
                    parent, name = %String::from_utf8_lossy(name),
                    ino = attr.ino, size = attr.size, mode = format_args!("{:#o}", attr.mode),
                    "lookup result"
                );
                VolumeResponse::Entry {
                    attr,
                    generation: entry.generation,
                    ttl_secs: self.attr_ttl_secs,
                }
            }
            Err(e) => VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO)),
        }
    }

    fn getattr(&self, ino: u64) -> VolumeResponse {
        let ctx = Context::new();

        match self.inner.getattr(&ctx, ino, None) {
            Ok((st, _timeout)) => {
                let attr = Self::stat_to_attr(ino, &st);
                tracing::debug!(
                    target: "passthrough",
                    ino, size = attr.size, mode = format_args!("{:#o}", attr.mode),
                    "getattr result"
                );
                VolumeResponse::Attr {
                    attr,
                    ttl_secs: self.attr_ttl_secs,
                }
            }
            Err(e) => VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO)),
        }
    }

    fn setattr(
        &self,
        ino: u64,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime_secs: Option<i64>,
        atime_nsecs: Option<u32>,
        atime_now: bool,
        mtime_secs: Option<i64>,
        mtime_nsecs: Option<u32>,
        mtime_now: bool,
        fh: Option<u64>,
        caller_uid: u32,
        caller_gid: u32,
        caller_pid: u32,
    ) -> VolumeResponse {
        let ctx = Self::make_context_simple(caller_uid, caller_gid, caller_pid);

        // Get current file metadata to build the attr struct
        let current_attr = match self.inner.getattr(&ctx, ino, None) {
            Ok((st, _)) => st,
            Err(e) => return VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO)),
        };

        // Build the valid flags and attr struct for fuse-backend-rs
        let mut valid = SetattrValid::empty();
        let mut attr = current_attr;

        if let Some(m) = mode {
            valid |= SetattrValid::MODE;
            attr.st_mode = (attr.st_mode & libc::S_IFMT) | m;
        }

        if let Some(u) = uid {
            valid |= SetattrValid::UID;
            attr.st_uid = u;
        }

        if let Some(g) = gid {
            valid |= SetattrValid::GID;
            attr.st_gid = g;
        }

        if let Some(s) = size {
            valid |= SetattrValid::SIZE;
            attr.st_size = s as i64;
        }

        // Handle atime
        if atime_now {
            valid |= SetattrValid::ATIME | SetattrValid::ATIME_NOW;
        } else if let Some(secs) = atime_secs {
            valid |= SetattrValid::ATIME;
            attr.st_atime = secs;
            attr.st_atime_nsec = atime_nsecs.map(|n| n as i64).unwrap_or(0);
        }

        // Handle mtime
        if mtime_now {
            valid |= SetattrValid::MTIME | SetattrValid::MTIME_NOW;
        } else if let Some(secs) = mtime_secs {
            valid |= SetattrValid::MTIME;
            attr.st_mtime = secs;
            attr.st_mtime_nsec = mtime_nsecs.map(|n| n as i64).unwrap_or(0);
        }

        // Convert fh to Handle type for fuse-backend-rs
        // When fh is present (ftruncate), the passthrough layer uses the already-opened
        // fd which doesn't re-check permissions - this is correct POSIX behavior.
        let handle = fh;

        // Delegate to fuse-backend-rs which handles credential switching internally
        match self.inner.setattr(&ctx, ino, attr, handle, valid) {
            Ok((new_st, _timeout)) => {
                let result_attr = Self::stat_to_attr(ino, &new_st);
                VolumeResponse::Attr {
                    attr: result_attr,
                    ttl_secs: self.attr_ttl_secs,
                }
            }
            Err(e) => VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO)),
        }
    }

    fn readdir(&self, ino: u64, offset: u64, uid: u32, gid: u32, pid: u32) -> VolumeResponse {
        tracing::debug!(target: "passthrough", ino, offset, uid, gid, "readdir");
        let ctx = Self::make_context_simple(uid, gid, pid);

        tracing::debug!(target: "passthrough", ino, "readdir opening directory");
        // First open the directory
        let (handle, _) = match self.inner.opendir(&ctx, ino, libc::O_RDONLY as u32) {
            Ok(h) => h,
            Err(e) => {
                tracing::error!(target: "passthrough", error = ?e, "readdir opendir failed");
                return VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO));
            }
        };
        tracing::debug!(target: "passthrough", ino, handle = ?handle, "readdir directory opened");

        let mut entries = Vec::new();
        let handle_id = handle.unwrap_or(0);

        // Read directory entries in chunks until no new entries are returned.
        // We ignore the incoming offset because the client sends index-based offsets,
        // while fuse-backend-rs expects kernel d_off cookies.
        let mut next_offset = 0u64;
        loop {
            let start_len = entries.len();
            let mut last_offset = next_offset;

            let mut add_entry =
                |entry: fuse_backend_rs::api::filesystem::DirEntry| -> std::io::Result<usize> {
                    let name = entry.name.to_vec();

                    // Skip . and .. as we add them manually for offset 0
                    if name != b"." && name != b".." {
                        // Note: entry.type_ is already a d_type value (like DT_DIR=4),
                        // NOT a mode value (like S_IFDIR=0o40000). Use it directly.
                        entries.push(DirEntry {
                            ino: entry.ino,
                            name,
                            file_type: entry.type_ as u8,
                        });
                    }

                    last_offset = entry.offset;
                    Ok(1)
                };

            tracing::debug!(target: "passthrough", ino, offset = next_offset, "readdir reading entries chunk");
            if let Err(e) = self.inner.readdir(
                &ctx,
                ino,
                handle_id,
                READDIR_CHUNK_SIZE,
                next_offset,
                &mut add_entry,
            ) {
                tracing::error!(target: "passthrough", ino, handle = ?handle, error = ?e, "readdir read failed");
                let _ = self.inner.releasedir(&ctx, ino, 0, handle_id);
                return VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO));
            }

            // No new entries => end of directory
            if entries.len() == start_len {
                break;
            }

            // Prevent infinite loops if the backend returns a non-advancing offset
            if last_offset <= next_offset {
                break;
            }

            next_offset = last_offset;
        }
        tracing::debug!(target: "passthrough", ino, count = entries.len(), "readdir collected entries");

        // Release the directory handle
        let _ = self.inner.releasedir(&ctx, ino, 0, handle_id);

        // Build full entry list with . and .. at the beginning
        let mut full_entries = Vec::new();

        // Get parent inode - for root, parent is self
        let parent_ino = if ino == 1 {
            1
        } else {
            tracing::debug!(target: "passthrough", ino, "readdir looking up parent");
            let dotdot = CString::new("..").unwrap();
            match self.inner.lookup(&ctx, ino, &dotdot) {
                Ok(entry) => {
                    // do_lookup() takes an inode reference, but the kernel never
                    // learns about this internal lookup (the value is only used as
                    // the d_ino of the synthetic ".." dirent, not returned as a FUSE
                    // entry), so no FORGET will ever balance it. Release it here so
                    // repeated readdirs don't pin the parent's InodeData (and its
                    // O_PATH fd) for the lifetime of the server.
                    if entry.inode != 0 {
                        self.inner.forget(&ctx, entry.inode, 1);
                    }
                    entry.inode
                }
                Err(_) => ino, // Fallback to self if can't find parent
            }
        };

        full_entries.push(DirEntry::dot(ino));
        full_entries.push(DirEntry::dotdot(parent_ino));
        full_entries.extend(entries);

        // Now apply offset: skip entries before offset and return the rest
        // This implements the FUSE readdir contract where offset is the index
        // of the first entry to return
        let offset_usize = offset as usize;
        let result_entries = if offset_usize >= full_entries.len() {
            // Offset is past all entries - return empty to signal end of directory
            Vec::new()
        } else {
            full_entries.into_iter().skip(offset_usize).collect()
        };

        tracing::debug!(target: "passthrough", ino, offset, total = result_entries.len(), "readdir succeeded");
        VolumeResponse::DirEntries {
            entries: result_entries,
        }
    }

    fn mkdir(
        &self,
        parent: u64,
        name: &[u8],
        mode: u32,
        uid: u32,
        gid: u32,
        pid: u32,
    ) -> VolumeResponse {
        tracing::debug!(target: "passthrough", parent, ?name, mode, uid, gid, "mkdir");
        let ctx = Self::make_context_simple(uid, gid, pid);

        let cname = match CString::new(name.to_vec()) {
            Ok(c) => c,
            Err(_) => return VolumeResponse::error(libc::EINVAL),
        };

        // fuse-backend-rs handles credentials via Context internally.
        // Do NOT use CredentialsGuard here - it breaks fuse-backend-rs's
        // internal readlinkat on /proc/self/fd/.

        match self.inner.mkdir(&ctx, parent, &cname, mode, 0) {
            Ok(entry) => {
                tracing::debug!(target: "passthrough", inode = entry.inode, "mkdir succeeded");
                self.created_mount_point(parent, name, &entry);
                let attr = Self::entry_to_attr(&entry);
                VolumeResponse::Entry {
                    attr,
                    generation: entry.generation,
                    ttl_secs: self.attr_ttl_secs,
                }
            }
            Err(e) => {
                tracing::error!(target: "passthrough", error = ?e, "mkdir failed");
                VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO))
            }
        }
    }

    fn mknod(
        &self,
        parent: u64,
        name: &[u8],
        mode: u32,
        rdev: u32,
        uid: u32,
        gid: u32,
        pid: u32,
    ) -> VolumeResponse {
        let ctx = Self::make_context_simple(uid, gid, pid);

        let cname = match CString::new(name.to_vec()) {
            Ok(c) => c,
            Err(_) => return VolumeResponse::error(libc::EINVAL),
        };

        // fuse-backend-rs handles credentials via Context internally.

        match self.inner.mknod(&ctx, parent, &cname, mode, rdev, 0) {
            Ok(entry) => {
                let attr = Self::entry_to_attr(&entry);
                VolumeResponse::Entry {
                    attr,
                    generation: entry.generation,
                    ttl_secs: self.attr_ttl_secs,
                }
            }
            Err(e) => VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO)),
        }
    }

    fn rmdir(&self, parent: u64, name: &[u8], uid: u32, gid: u32, pid: u32) -> VolumeResponse {
        if self.kept_and_replaced(parent, name) {
            return VolumeResponse::error(libc::EBUSY);
        }
        let ctx = Self::make_context_simple(uid, gid, pid);

        // fuse-backend-rs handles credentials via Context internally.

        let cname = match CString::new(name.to_vec()) {
            Ok(c) => c,
            Err(_) => return VolumeResponse::error(libc::EINVAL),
        };

        match self.inner.rmdir(&ctx, parent, &cname) {
            Ok(()) => {
                self.removed_by_guest(parent, name);
                VolumeResponse::Ok
            }
            Err(e) => VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO)),
        }
    }

    fn create(
        &self,
        parent: u64,
        name: &[u8],
        mode: u32,
        flags: u32,
        uid: u32,
        gid: u32,
        pid: u32,
    ) -> VolumeResponse {
        let ctx = Self::make_context_simple(uid, gid, pid);
        tracing::debug!(target: "passthrough", parent, ?name, mode, flags, uid, gid, "create");

        let cname = match CString::new(name.to_vec()) {
            Ok(c) => c,
            Err(_) => return VolumeResponse::error(libc::EINVAL),
        };

        let create_in = CreateIn {
            flags,
            mode,
            umask: 0,
            fuse_flags: 0,
        };

        // fuse-backend-rs handles credentials via Context internally.

        match self.inner.create(&ctx, parent, &cname, create_in) {
            Ok((entry, handle, _opts, _open_opts)) => {
                tracing::debug!(target: "passthrough", inode = entry.inode, handle = ?handle, "create succeeded");
                let attr = Self::entry_to_attr(&entry);

                VolumeResponse::Created {
                    attr,
                    generation: entry.generation,
                    ttl_secs: self.attr_ttl_secs,
                    fh: handle.unwrap_or(0),
                    flags: 0,
                }
            }
            Err(e) => {
                tracing::error!(target: "passthrough", error = ?e, "inner.create failed");
                VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO))
            }
        }
    }

    fn open(&self, ino: u64, flags: u32, uid: u32, gid: u32, pid: u32) -> VolumeResponse {
        let ctx = Self::make_context_simple(uid, gid, pid);

        // fuse-backend-rs handles credentials via Context internally.

        match self.inner.open(&ctx, ino, flags, 0) {
            Ok((handle, _opts, _passthrough)) => {
                tracing::debug!(
                    target: "passthrough",
                    ino, flags = format_args!("{:#x}", flags),
                    fh = handle.unwrap_or(0),
                    "open result"
                );
                VolumeResponse::Opened {
                    fh: handle.unwrap_or(0),
                    flags: 0,
                }
            }
            Err(e) => VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO)),
        }
    }

    fn read(
        &self,
        ino: u64,
        fh: u64,
        offset: u64,
        size: u32,
        uid: u32,
        gid: u32,
        pid: u32,
    ) -> VolumeResponse {
        let ctx = Self::make_context_simple(uid, gid, pid);
        let mut writer = VecWriter::new(size as usize);

        match self
            .inner
            .read(&ctx, ino, fh, &mut writer, size, offset, None, 0)
        {
            Ok(_) => {
                let data = writer.into_vec();
                tracing::debug!(
                    target: "passthrough",
                    ino, fh, offset, requested_size = size, actual_len = data.len(),
                    first_bytes = ?&data[..std::cmp::min(32, data.len())],
                    "read result"
                );
                VolumeResponse::Data { data }
            }
            Err(e) => {
                tracing::warn!(
                    target: "passthrough",
                    ino, fh, offset, size, error = ?e,
                    "read failed"
                );
                VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO))
            }
        }
    }

    fn write(
        &self,
        ino: u64,
        fh: u64,
        offset: u64,
        data: &[u8],
        uid: u32,
        gid: u32,
        pid: u32,
    ) -> VolumeResponse {
        let ctx = Self::make_context_simple(uid, gid, pid);
        let mut reader = SliceReader::new(data);

        tracing::debug!(target: "passthrough", ino, fh, offset, len = data.len(), uid, gid, pid, "write called");

        match self.inner.write(
            &ctx,
            ino,
            fh,
            &mut reader,
            data.len() as u32,
            offset,
            None,  // lock_owner
            false, // delayed_write
            0,     // flags
            0,     // fuse_flags
        ) {
            Ok(n) => {
                tracing::debug!(target: "passthrough", fh, written = n, "write succeeded");
                VolumeResponse::Written { size: n as u64 }
            }
            Err(e) => {
                tracing::debug!(target: "passthrough", fh, error = ?e, "write failed");
                VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO))
            }
        }
    }

    fn release(&self, ino: u64, fh: u64) -> VolumeResponse {
        tracing::debug!(target: "passthrough", ino, fh, "release");
        let ctx = Context::new();

        match self.inner.release(&ctx, ino, 0, fh, false, true, None) {
            Ok(()) => {
                tracing::debug!(target: "passthrough", ino, fh, "release succeeded");
                VolumeResponse::Ok
            }
            // A read-only volume's server answers ENOSYS by design (try_for_volume).
            Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {
                tracing::debug!(target: "passthrough", ino, fh, "release not supported (zero-message open)");
                VolumeResponse::error(libc::ENOSYS)
            }
            Err(e) => {
                tracing::error!(target: "passthrough", ino, fh, error = ?e, "release failed");
                VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO))
            }
        }
    }

    fn flush(&self, ino: u64, fh: u64) -> VolumeResponse {
        tracing::debug!(target: "passthrough", ino, fh, "flush");
        let ctx = Context::new();

        match self.inner.flush(&ctx, ino, fh, 0) {
            Ok(()) => {
                tracing::debug!(target: "passthrough", ino, fh, "flush succeeded");
                VolumeResponse::Ok
            }
            // A read-only volume's server answers ENOSYS by design (try_for_volume).
            Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {
                tracing::debug!(target: "passthrough", ino, fh, "flush not supported (zero-message open)");
                VolumeResponse::error(libc::ENOSYS)
            }
            Err(e) => {
                tracing::error!(target: "passthrough", ino, fh, error = ?e, "flush failed");
                VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO))
            }
        }
    }

    fn fsync(&self, ino: u64, fh: u64, datasync: bool) -> VolumeResponse {
        let ctx = Context::new();

        match self.inner.fsync(&ctx, ino, datasync, fh) {
            Ok(()) => VolumeResponse::Ok,
            Err(e) => VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO)),
        }
    }

    fn unlink(&self, parent: u64, name: &[u8], uid: u32, gid: u32, pid: u32) -> VolumeResponse {
        if self.kept_and_replaced(parent, name) {
            return VolumeResponse::error(libc::EBUSY);
        }
        let ctx = Self::make_context_simple(uid, gid, pid);

        // fuse-backend-rs handles credentials via Context internally.

        let cname = match CString::new(name.to_vec()) {
            Ok(c) => c,
            Err(_) => return VolumeResponse::error(libc::EINVAL),
        };

        match self.inner.unlink(&ctx, parent, &cname) {
            Ok(()) => {
                self.removed_by_guest(parent, name);
                VolumeResponse::Ok
            }
            Err(e) => VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO)),
        }
    }

    fn rename(
        &self,
        parent: u64,
        name: &[u8],
        newparent: u64,
        newname: &[u8],
        flags: u32,
        uid: u32,
        gid: u32,
        pid: u32,
    ) -> VolumeResponse {
        if self.kept_and_replaced(parent, name) || self.kept_and_replaced(newparent, newname) {
            return VolumeResponse::error(libc::EBUSY);
        }
        let ctx = Self::make_context_simple(uid, gid, pid);

        // fuse-backend-rs handles credentials via Context internally.

        let cname = match CString::new(name.to_vec()) {
            Ok(c) => c,
            Err(_) => return VolumeResponse::error(libc::EINVAL),
        };

        let cnewname = match CString::new(newname.to_vec()) {
            Ok(c) => c,
            Err(_) => return VolumeResponse::error(libc::EINVAL),
        };

        match self
            .inner
            .rename(&ctx, parent, &cname, newparent, &cnewname, flags)
        {
            Ok(()) => {
                // RENAME_EXCHANGE (linux/fs.h) swaps the two names.
                self.renamed_by_guest((parent, name), (newparent, newname), flags & 2 != 0);
                VolumeResponse::Ok
            }
            Err(e) => VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO)),
        }
    }

    fn symlink(
        &self,
        parent: u64,
        name: &[u8],
        target: &[u8],
        uid: u32,
        gid: u32,
        pid: u32,
    ) -> VolumeResponse {
        let ctx = Self::make_context_simple(uid, gid, pid);

        let cname = match CString::new(name.to_vec()) {
            Ok(c) => c,
            Err(_) => return VolumeResponse::error(libc::EINVAL),
        };

        let ctarget = match CString::new(target.to_vec()) {
            Ok(c) => c,
            Err(_) => return VolumeResponse::error(libc::EINVAL),
        };

        // fuse-backend-rs handles credentials via Context internally.

        match self.inner.symlink(&ctx, &ctarget, parent, &cname) {
            Ok(entry) => {
                let attr = Self::entry_to_attr(&entry);
                VolumeResponse::Entry {
                    attr,
                    generation: entry.generation,
                    ttl_secs: self.attr_ttl_secs,
                }
            }
            Err(e) => VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO)),
        }
    }

    fn readlink(&self, ino: u64) -> VolumeResponse {
        let ctx = Context::new();

        match self.inner.readlink(&ctx, ino) {
            Ok(target_bytes) => VolumeResponse::Symlink {
                target: target_bytes,
            },
            Err(e) => VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO)),
        }
    }

    fn link(
        &self,
        ino: u64,
        newparent: u64,
        newname: &[u8],
        uid: u32,
        gid: u32,
        pid: u32,
    ) -> VolumeResponse {
        if self.kept_and_replaced(newparent, newname) {
            return VolumeResponse::error(libc::EBUSY);
        }
        let ctx = Self::make_context_simple(uid, gid, pid);

        // fuse-backend-rs handles credentials via Context internally.

        let cnewname = match CString::new(newname.to_vec()) {
            Ok(c) => c,
            Err(_) => return VolumeResponse::error(libc::EINVAL),
        };

        match self.inner.link(&ctx, ino, newparent, &cnewname) {
            Ok(entry) => {
                let attr = Self::entry_to_attr(&entry);
                VolumeResponse::Entry {
                    attr,
                    generation: entry.generation,
                    ttl_secs: self.attr_ttl_secs,
                }
            }
            Err(e) => VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO)),
        }
    }

    fn access(&self, ino: u64, mask: u32, uid: u32, gid: u32, pid: u32) -> VolumeResponse {
        let ctx = Self::make_context_simple(uid, gid, pid);

        match self.inner.access(&ctx, ino, mask) {
            Ok(()) => VolumeResponse::Ok,
            Err(e) => VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EACCES)),
        }
    }

    fn statfs(&self, ino: u64) -> VolumeResponse {
        let ctx = Context::new();

        match self.inner.statfs(&ctx, ino) {
            Ok(st) => VolumeResponse::Statfs {
                blocks: st.f_blocks,
                bfree: st.f_bfree,
                bavail: st.f_bavail,
                files: st.f_files,
                ffree: st.f_ffree,
                bsize: st.f_bsize as u32,
                namelen: st.f_namemax as u32,
                frsize: st.f_frsize as u32,
            },
            Err(e) => VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO)),
        }
    }

    fn opendir(&self, ino: u64, flags: u32, uid: u32, gid: u32, pid: u32) -> VolumeResponse {
        let ctx = Self::make_context_simple(uid, gid, pid);

        // fuse-backend-rs handles credentials via Context internally.

        match self.inner.opendir(&ctx, ino, flags) {
            Ok((handle, _opts)) => VolumeResponse::Openeddir {
                fh: handle.unwrap_or(0),
            },
            Err(e) => VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO)),
        }
    }

    fn releasedir(&self, ino: u64, fh: u64) -> VolumeResponse {
        let ctx = Context::new();

        match self.inner.releasedir(&ctx, ino, 0, fh) {
            Ok(()) => VolumeResponse::Ok,
            Err(e) => VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO)),
        }
    }

    fn fsyncdir(&self, ino: u64, fh: u64, datasync: bool) -> VolumeResponse {
        let ctx = Context::new();

        match self.inner.fsyncdir(&ctx, ino, datasync, fh) {
            Ok(()) => VolumeResponse::Ok,
            Err(e) => VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO)),
        }
    }

    fn setxattr(
        &self,
        ino: u64,
        name: &[u8],
        value: &[u8],
        flags: u32,
        uid: u32,
        gid: u32,
        pid: u32,
    ) -> VolumeResponse {
        let ctx = Self::make_context_simple(uid, gid, pid);

        // fuse-backend-rs handles credentials via Context internally.

        let cname = match CString::new(name.to_vec()) {
            Ok(c) => c,
            Err(_) => return VolumeResponse::error(libc::EINVAL),
        };

        match self.inner.setxattr(&ctx, ino, &cname, value, flags) {
            Ok(()) => VolumeResponse::Ok,
            Err(e) => VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO)),
        }
    }

    fn getxattr(
        &self,
        ino: u64,
        name: &[u8],
        size: u32,
        uid: u32,
        gid: u32,
        pid: u32,
    ) -> VolumeResponse {
        use fuse_backend_rs::api::filesystem::GetxattrReply;

        let ctx = Self::make_context_simple(uid, gid, pid);

        let cname = match CString::new(name.to_vec()) {
            Ok(c) => c,
            Err(_) => return VolumeResponse::error(libc::EINVAL),
        };

        match self.inner.getxattr(&ctx, ino, &cname, size) {
            Ok(reply) => match reply {
                GetxattrReply::Value(data) => VolumeResponse::Xattr { data },
                GetxattrReply::Count(count) => VolumeResponse::XattrSize { size: count },
            },
            Err(e) => VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO)),
        }
    }

    fn listxattr(&self, ino: u64, size: u32, uid: u32, gid: u32, pid: u32) -> VolumeResponse {
        use fuse_backend_rs::api::filesystem::ListxattrReply;

        let ctx = Self::make_context_simple(uid, gid, pid);

        match self.inner.listxattr(&ctx, ino, size) {
            Ok(reply) => match reply {
                ListxattrReply::Names(data) => VolumeResponse::Xattr { data },
                ListxattrReply::Count(count) => VolumeResponse::XattrSize { size: count },
            },
            Err(e) => VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO)),
        }
    }

    fn removexattr(&self, ino: u64, name: &[u8], uid: u32, gid: u32, pid: u32) -> VolumeResponse {
        let ctx = Self::make_context_simple(uid, gid, pid);

        // fuse-backend-rs handles credentials via Context internally.

        let cname = match CString::new(name.to_vec()) {
            Ok(c) => c,
            Err(_) => return VolumeResponse::error(libc::EINVAL),
        };

        match self.inner.removexattr(&ctx, ino, &cname) {
            Ok(()) => VolumeResponse::Ok,
            Err(e) => VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO)),
        }
    }

    fn fallocate(&self, ino: u64, fh: u64, offset: u64, length: u64, mode: u32) -> VolumeResponse {
        let ctx = Context::new();

        match self.inner.fallocate(&ctx, ino, fh, mode, offset, length) {
            Ok(()) => VolumeResponse::Ok,
            Err(e) => VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO)),
        }
    }

    fn lseek(&self, ino: u64, fh: u64, offset: i64, whence: u32) -> VolumeResponse {
        let ctx = Context::new();

        // fuse-backend-rs expects u64 for offset but casts to off64_t internally.
        // Reject negative offsets for SEEK_SET; otherwise preserve the two's complement
        // bits so the backend can interpret negative offsets for SEEK_CUR/SEEK_END.
        if offset < 0 && whence == libc::SEEK_SET as u32 {
            return VolumeResponse::error(libc::EINVAL);
        }
        let offset_u64 = offset as u64;

        // A file the guest opened without asking has handle 0, and fuse-backend-rs seeks only
        // through a handle. ENOSYS makes the kernel stop sending LSEEK for the mount and seek by
        // itself, which takes the whole file for data (SEEK_DATA 0, SEEK_HOLE at the end).
        if self.zero_message_open && fh == 0 {
            return VolumeResponse::error(libc::ENOSYS);
        }

        match self.inner.lseek(&ctx, ino, fh, offset_u64, whence) {
            Ok(new_offset) => VolumeResponse::Lseek { offset: new_offset },
            Err(e) => VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO)),
        }
    }

    /// Get information about a file lock.
    ///
    /// # Warning: Advisory Locking Not Implemented
    /// Advisory file locking is **not enforced** by fuse-pipe. This method always
    /// returns "no conflicting lock" (`F_UNLCK`), which makes all lock queries
    /// succeed. Applications relying on POSIX advisory locking for inter-process
    /// coordination will **not** work correctly through this filesystem.
    fn getlk(
        &self,
        _ino: u64,
        _fh: u64,
        _lock_owner: u64,
        start: u64,
        end: u64,
        _typ: i32,
        pid: u32,
    ) -> VolumeResponse {
        // fuse-backend-rs doesn't expose file locking, and we can't access the raw fd.
        // Return "no conflicting lock" which is the most permissive behavior.
        VolumeResponse::Lock {
            start,
            end,
            typ: libc::F_UNLCK, // No conflicting lock
            pid,
        }
    }

    /// Set or release a file lock.
    ///
    /// # Warning: Advisory Locking Not Implemented
    /// Advisory file locking is **not enforced** by fuse-pipe. This method always
    /// returns success, but locks are **not actually applied**. Applications relying
    /// on POSIX advisory locking for inter-process coordination will **not** work
    /// correctly through this filesystem.
    fn setlk(
        &self,
        _ino: u64,
        _fh: u64,
        _lock_owner: u64,
        _start: u64,
        _end: u64,
        _typ: i32,
        _pid: u32,
        _sleep: bool,
    ) -> VolumeResponse {
        // fuse-backend-rs doesn't expose file locking, and we can't access the raw fd.
        // Return success - this is permissive but prevents applications from failing.
        VolumeResponse::Ok
    }

    fn readdirplus(
        &self,
        ino: u64,
        fh: u64,
        offset: u64,
        uid: u32,
        gid: u32,
        pid: u32,
    ) -> VolumeResponse {
        tracing::debug!(target: "passthrough", ino, fh, offset, uid, gid, "readdirplus");
        let ctx = Self::make_context_simple(uid, gid, pid);

        let mut entries = Vec::new();

        // Iterate until the backend returns no new entries. See the note in
        // readdir() for why we ignore the incoming offset.
        let mut next_offset = 0u64;
        loop {
            let start_len = entries.len();
            let mut last_offset = next_offset;

            // Delegate to fuse-backend-rs readdirplus which handles everything
            // including . and .. entries and does lookups for full attributes
            let mut add_entry = |dir_entry: fuse_backend_rs::api::filesystem::DirEntry,
                                 entry: Entry|
             -> std::io::Result<usize> {
                entries.push((dir_entry.name.to_vec(), entry));
                last_offset = dir_entry.offset;
                Ok(1)
            };

            if let Err(e) = self.inner.readdirplus(
                &ctx,
                ino,
                fh,
                READDIR_CHUNK_SIZE,
                next_offset,
                &mut add_entry,
            ) {
                tracing::error!(target: "passthrough", error = ?e, "readdirplus failed");
                return VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO));
            }

            if entries.len() == start_len {
                break;
            }

            if last_offset <= next_offset {
                break;
            }

            next_offset = last_offset;
        }

        // The kernel drops a dentry, and every mount on it, when READDIRPLUS names another inode
        // for it, as a lookup does (`fuse_direntplus_link`), so a listing keeps mount points too.
        let entries = entries
            .into_iter()
            .filter_map(|(name, entry)| {
                let entry = if name == b"." || name == b".." {
                    entry
                } else {
                    // A kept directory that cannot be reopened is left out of the listing, as the
                    // host's replacement must not be named for it; keep_mount_point has
                    // forgotten the replacement's lookup.
                    self.keep_mount_point(&ctx, ino, &name, Ok(entry)).ok()?
                };
                Some(DirEntryPlus {
                    ino: entry.inode,
                    attr: Self::entry_to_attr(&entry),
                    generation: entry.generation,
                    name,
                    attr_ttl_secs: self.attr_ttl_secs,
                    entry_ttl_secs: self.attr_ttl_secs,
                })
            })
            .collect::<Vec<_>>();
        tracing::debug!(target: "passthrough", ino, offset, count = entries.len(), "readdirplus succeeded");
        VolumeResponse::DirEntriesPlus { entries }
    }

    fn copy_file_range(
        &self,
        ino_in: u64,
        fh_in: u64,
        offset_in: u64,
        ino_out: u64,
        fh_out: u64,
        offset_out: u64,
        len: u64,
        flags: u32,
    ) -> VolumeResponse {
        tracing::debug!(
            target: "passthrough",
            ino_in, fh_in, offset_in, ino_out, fh_out, offset_out, len, flags,
            "copy_file_range"
        );

        let ctx = Context::new();

        match self.inner.copy_file_range(
            &ctx,
            ino_in,
            fh_in,
            offset_in,
            ino_out,
            fh_out,
            offset_out,
            len,
            flags as u64,
        ) {
            Ok(n) => {
                tracing::debug!(target: "passthrough", copied = n, "copy_file_range succeeded");
                VolumeResponse::Written { size: n as u64 }
            }
            Err(e) => {
                tracing::debug!(target: "passthrough", error = ?e, "copy_file_range failed");
                VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO))
            }
        }
    }

    fn remap_file_range(
        &self,
        ino_in: u64,
        fh_in: u64,
        offset_in: u64,
        ino_out: u64,
        fh_out: u64,
        offset_out: u64,
        len: u64,
        remap_flags: u32,
    ) -> VolumeResponse {
        tracing::debug!(
            target: "passthrough",
            ino_in, fh_in, offset_in, ino_out, fh_out, offset_out, len, remap_flags,
            "remap_file_range called"
        );

        let ctx = Context::new();

        match self.inner.remap_file_range(
            &ctx,
            ino_in,
            fh_in,
            offset_in,
            ino_out,
            fh_out,
            offset_out,
            len,
            remap_flags,
        ) {
            Ok(n) => {
                tracing::debug!(target: "passthrough", cloned = n, "remap_file_range succeeded");
                VolumeResponse::Written { size: n as u64 }
            }
            Err(e) => {
                tracing::debug!(target: "passthrough", error = ?e, "remap_file_range failed");
                VolumeResponse::error(e.raw_os_error().unwrap_or(libc::EIO))
            }
        }
    }

    fn forget(&self, ino: u64, nlookup: u64) {
        let ctx = Context::new();
        self.inner.forget(&ctx, ino, nlookup);
        self.forgotten_by_guest(&[ino]);
    }

    fn batch_forget(&self, inodes: &[(u64, u64)]) {
        let ctx = Context::new();
        self.inner.batch_forget(
            &ctx,
            inodes
                .iter()
                .map(|&(ino, nlookup)| (ino, nlookup))
                .collect(),
        );
        self.forgotten_by_guest(&inodes.iter().map(|&(ino, _)| ino).collect::<Vec<_>>());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_passthrough_fs_creation() {
        let dir = tempfile::tempdir().unwrap();
        let fs = PassthroughFs::for_volume(dir.path(), false);
        assert_eq!(fs.root_path(), &dir.path().to_path_buf());
    }

    #[test]
    fn test_passthrough_getattr_root() {
        let dir = tempfile::tempdir().unwrap();
        let fs = PassthroughFs::for_volume(dir.path(), false);

        let resp = fs.getattr(1); // Root inode
        match resp {
            VolumeResponse::Attr { attr, .. } => {
                assert_eq!(attr.ino, 1);
                assert!(attr.is_dir());
            }
            _ => panic!("Expected Attr response"),
        }
    }

    #[test]
    fn test_passthrough_lookup() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("test.txt"), "hello").unwrap();

        let fs = PassthroughFs::for_volume(dir.path(), false);

        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();
        let resp = fs.lookup(1, b"test.txt", uid, gid, 0);
        match resp {
            VolumeResponse::Entry { attr, .. } => {
                assert!(attr.is_file());
                assert_eq!(attr.size, 5);
            }
            _ => panic!("Expected Entry response"),
        }
    }

    #[test]
    fn test_passthrough_read_write() {
        let dir = tempfile::tempdir().unwrap();
        let fs = PassthroughFs::for_volume(dir.path(), false);

        // Create file (use current user's uid/gid)
        // Note: flags must include O_RDWR for read/write access
        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();
        let resp = fs.create(1, b"test.txt", 0o644, libc::O_RDWR as u32, uid, gid, 0);
        let (ino, fh) = match resp {
            VolumeResponse::Created { attr, fh, .. } => (attr.ino, fh),
            VolumeResponse::Error { errno } => {
                panic!("Expected Created response, got error: {}", errno)
            }
            _ => panic!("Expected Created response"),
        };

        // Write (now using correct inode)
        let resp = fs.write(ino, fh, 0, b"hello", uid, gid, 0);
        match &resp {
            VolumeResponse::Written { size } => assert_eq!(*size, 5),
            VolumeResponse::Error { errno } => panic!("Write failed with errno: {}", errno),
            other => panic!("Unexpected response: {:?}", other),
        }

        // Read back
        let resp = fs.read(ino, fh, 0, 100, uid, gid, 0);
        match resp {
            VolumeResponse::Data { data } => {
                assert_eq!(data, b"hello");
            }
            _ => panic!("Expected Data response"),
        }

        // Release the file handle
        let resp = fs.release(ino, fh);
        assert!(resp.is_ok());
    }

    /// A read-only volume's server answers OPEN and FLUSH with ENOSYS, the zero-message open that
    /// makes the kernel stop sending OPEN, FLUSH and RELEASE, and reads a file by inode with file
    /// handle 0. A read-write volume's server opens files. fuse-backend-rs turns no_open off with
    /// only a warning in its log unless the cache policy is Always, so this checks the replies,
    /// not the configuration.
    #[test]
    fn test_read_only_server_answers_open_with_enosys() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("small.txt"), "content").unwrap();
        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();

        for read_only in [true, false] {
            let fs = PassthroughFs::for_volume(dir.path(), read_only);
            let ino = match fs.lookup(1, b"small.txt", uid, gid, 0) {
                VolumeResponse::Entry { attr, .. } => attr.ino,
                other => panic!("lookup: {other:?}"),
            };
            let opened = fs.open(ino, libc::O_RDONLY as u32, uid, gid, 0);
            if read_only {
                assert_eq!(
                    opened.errno(),
                    Some(libc::ENOSYS),
                    "read-only open: {opened:?}"
                );
                let flushed = fs.flush(ino, 0);
                assert_eq!(
                    flushed.errno(),
                    Some(libc::ENOSYS),
                    "read-only flush: {flushed:?}"
                );
                match fs.read(ino, 0, 0, 100, uid, gid, 0) {
                    VolumeResponse::Data { data } => assert_eq!(data, b"content"),
                    other => panic!("read with file handle 0: {other:?}"),
                }
            } else {
                assert!(
                    matches!(opened, VolumeResponse::Opened { .. }),
                    "read-write open: {opened:?}"
                );
            }
        }
    }

    /// The names of a path's extended attributes, not following a symlink.
    fn xattr_names(path: &std::path::Path) -> Vec<String> {
        use std::os::unix::ffi::OsStrExt;
        let cpath = CString::new(path.as_os_str().as_bytes()).unwrap();
        let mut buf = vec![0u8; 4096];
        // SAFETY: cpath is NUL-terminated and buf is writable for its length.
        let len = unsafe { libc::llistxattr(cpath.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        assert!(
            len >= 0,
            "llistxattr {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
        let mut names: Vec<String> = buf[..len as usize]
            .split(|b| *b == 0)
            .filter(|n| !n.is_empty())
            .map(|n| String::from_utf8_lossy(n).into_owned())
            .collect();
        names.sort();
        names
    }

    /// Everything a test can see of a directory tree: each path, its mode, size, mtime, contents and
    /// extended attribute names.
    #[allow(clippy::type_complexity)]
    fn tree_of(
        root: &std::path::Path,
    ) -> Vec<(String, u32, u64, (i64, i64), Vec<u8>, Vec<String>)> {
        use std::os::unix::fs::MetadataExt;
        let mut seen = Vec::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                let meta = std::fs::symlink_metadata(&path).unwrap();
                let contents = if meta.is_file() {
                    std::fs::read(&path).unwrap()
                } else if meta.file_type().is_symlink() {
                    std::fs::read_link(&path)
                        .unwrap()
                        .into_os_string()
                        .into_encoded_bytes()
                } else {
                    if meta.is_dir() {
                        pending.push(path.clone());
                    }
                    Vec::new()
                };
                let xattrs = xattr_names(&path);
                seen.push((
                    path.strip_prefix(root).unwrap().display().to_string(),
                    meta.mode(),
                    meta.size(),
                    (meta.mtime(), meta.mtime_nsec()),
                    contents,
                    xattrs,
                ));
            }
        }
        seen.sort();
        seen
    }

    /// The server of a read-only volume answers every request that could change the volume with
    /// EROFS, through the entry point the volume server calls, and the host directory stays as it
    /// was. A guest that remounts the volume read-write sends exactly these requests (#1042). Each
    /// request is first served by a read-write volume's server, which must change the directory,
    /// so that none of them is refused for some other reason.
    #[test]
    fn test_read_only_server_refuses_every_write() {
        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();
        let fixture = || {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("file.txt"), "content").unwrap();
            std::fs::create_dir(dir.path().join("sub")).unwrap();
            std::fs::create_dir(dir.path().join("empty")).unwrap();
            let file = CString::new(
                dir.path()
                    .join("file.txt")
                    .into_os_string()
                    .into_encoded_bytes(),
            )
            .unwrap();
            // SAFETY: both strings are NUL-terminated and the value is valid for its length.
            let set = unsafe {
                libc::setxattr(
                    file.as_ptr(),
                    c"user.kept".as_ptr(),
                    b"v".as_ptr().cast(),
                    1,
                    0,
                )
            };
            assert_eq!(set, 0, "setxattr: {}", std::io::Error::last_os_error());
            dir
        };
        let ino_of = |fs: &PassthroughFs, name: &[u8]| match fs.lookup(1, name, uid, gid, 0) {
            VolumeResponse::Entry { attr, .. } => attr.ino,
            other => panic!("lookup {}: {other:?}", String::from_utf8_lossy(name)),
        };
        // Each request, given the inodes of file.txt and sub/ and two handles on file.txt.
        type Build = Box<dyn Fn(u64, u64, (u64, u64)) -> VolumeRequest>;
        let setattr = move |ino, mode, size, mtime_now| VolumeRequest::Setattr {
            ino,
            mode,
            uid: None,
            gid: None,
            size,
            atime_secs: None,
            atime_nsecs: None,
            atime_now: false,
            mtime_secs: None,
            mtime_nsecs: None,
            mtime_now,
            fh: None,
            caller_uid: uid,
            caller_gid: gid,
            caller_pid: 0,
        };
        let writes: Vec<(&str, Build)> = vec![
            (
                "setattr mode",
                Box::new(move |f, _, _| setattr(f, Some(0o600), None, false)),
            ),
            (
                "setattr size",
                Box::new(move |f, _, _| setattr(f, None, Some(1), false)),
            ),
            (
                "setattr mtime",
                Box::new(move |f, _, _| setattr(f, None, None, true)),
            ),
            (
                "mkdir",
                Box::new(move |_, _, _| VolumeRequest::Mkdir {
                    parent: 1,
                    name: b"new-dir".to_vec(),
                    mode: 0o755,
                    uid,
                    gid,
                    pid: 0,
                }),
            ),
            (
                "mknod",
                Box::new(move |_, _, _| VolumeRequest::Mknod {
                    parent: 1,
                    name: b"fifo".to_vec(),
                    mode: libc::S_IFIFO | 0o644,
                    rdev: 0,
                    uid,
                    gid,
                    pid: 0,
                }),
            ),
            (
                "rmdir",
                Box::new(move |_, _, _| VolumeRequest::Rmdir {
                    parent: 1,
                    name: b"empty".to_vec(),
                    uid,
                    gid,
                    pid: 0,
                }),
            ),
            (
                "create",
                Box::new(move |_, _, _| VolumeRequest::Create {
                    parent: 1,
                    name: b"new.txt".to_vec(),
                    mode: 0o644,
                    flags: (libc::O_CREAT | libc::O_RDWR) as u32,
                    uid,
                    gid,
                    pid: 0,
                }),
            ),
            (
                "open with O_TRUNC",
                Box::new(move |f, _, _| VolumeRequest::Open {
                    ino: f,
                    flags: (libc::O_WRONLY | libc::O_TRUNC) as u32,
                    uid,
                    gid,
                    pid: 0,
                }),
            ),
            (
                "write",
                Box::new(move |f, _, (fh, _)| VolumeRequest::Write {
                    ino: f,
                    fh,
                    offset: 0,
                    data: b"CHANGED".to_vec(),
                    uid,
                    gid,
                    pid: 0,
                }),
            ),
            (
                "unlink",
                Box::new(move |_, _, _| VolumeRequest::Unlink {
                    parent: 1,
                    name: b"file.txt".to_vec(),
                    uid,
                    gid,
                    pid: 0,
                }),
            ),
            (
                "rename",
                Box::new(move |_, s, _| VolumeRequest::Rename {
                    parent: 1,
                    name: b"file.txt".to_vec(),
                    newparent: s,
                    newname: b"moved.txt".to_vec(),
                    flags: 0,
                    uid,
                    gid,
                    pid: 0,
                }),
            ),
            (
                "symlink",
                Box::new(move |_, _, _| VolumeRequest::Symlink {
                    parent: 1,
                    name: b"link".to_vec(),
                    target: b"file.txt".to_vec(),
                    uid,
                    gid,
                    pid: 0,
                }),
            ),
            (
                "link",
                Box::new(move |f, s, _| VolumeRequest::Link {
                    ino: f,
                    newparent: s,
                    newname: b"hard.txt".to_vec(),
                    uid,
                    gid,
                    pid: 0,
                }),
            ),
            (
                "setxattr",
                Box::new(move |f, _, _| VolumeRequest::Setxattr {
                    ino: f,
                    name: b"user.fcvm".to_vec(),
                    value: b"v".to_vec(),
                    flags: 0,
                    uid,
                    gid,
                    pid: 0,
                }),
            ),
            (
                "removexattr",
                Box::new(move |f, _, _| VolumeRequest::Removexattr {
                    ino: f,
                    name: b"user.kept".to_vec(),
                    uid,
                    gid,
                    pid: 0,
                }),
            ),
            (
                "fallocate",
                Box::new(move |f, _, (fh, _)| VolumeRequest::Fallocate {
                    ino: f,
                    fh,
                    offset: 0,
                    length: 1 << 20,
                    mode: 0,
                }),
            ),
            (
                "copy_file_range",
                Box::new(move |f, _, (fh, fh_out)| VolumeRequest::CopyFileRange {
                    ino_in: f,
                    fh_in: fh,
                    offset_in: 0,
                    ino_out: f,
                    fh_out,
                    offset_out: 7,
                    len: 7,
                    flags: 0,
                }),
            ),
        ];

        for (name, build) in &writes {
            let dir = fixture();
            let before = tree_of(dir.path());
            let fs = PassthroughFs::for_volume(dir.path(), false);
            let (file, sub) = (ino_of(&fs, b"file.txt"), ino_of(&fs, b"sub"));
            // COPY_FILE_RANGE reads through one handle and writes through the other.
            let open = || match fs.open(file, libc::O_RDWR as u32, uid, gid, 0) {
                VolumeResponse::Opened { fh, .. } => fh,
                other => panic!("open: {other:?}"),
            };
            let handles = (open(), open());
            let served = fs.handle_request_with_groups(&build(file, sub, handles), &[]);
            assert!(
                served.errno().is_none(),
                "{name} on a read-write volume: {served:?}"
            );
            assert_ne!(
                tree_of(dir.path()),
                before,
                "{name} on a read-write volume changed nothing"
            );

            let dir = fixture();
            let before = tree_of(dir.path());
            let fs = PassthroughFs::for_volume(dir.path(), true);
            let (file, sub) = (ino_of(&fs, b"file.txt"), ino_of(&fs, b"sub"));
            let refused = fs.handle_request_with_groups(&build(file, sub, (0, 0)), &[]);
            assert_eq!(
                refused.errno(),
                Some(libc::EROFS),
                "{name} on a read-only volume: {refused:?}"
            );
            assert_eq!(
                tree_of(dir.path()),
                before,
                "{name} changed a read-only volume"
            );
        }

        // A request that changes nothing itself but asks for write access is refused as a write
        // would be; the same request asking for read access is served.
        let dir = fixture();
        let fs = PassthroughFs::for_volume(dir.path(), true);
        let file = ino_of(&fs, b"file.txt");
        let request = |flags: i32| VolumeRequest::Open {
            ino: file,
            flags: flags as u32,
            uid,
            gid,
            pid: 0,
        };
        let access = |mask: i32| VolumeRequest::Access {
            ino: file,
            mask: mask as u32,
            uid,
            gid,
            pid: 0,
        };
        for (asked, flags) in [("O_RDWR", libc::O_RDWR), ("O_WRONLY", libc::O_WRONLY)] {
            let refused = fs.handle_request_with_groups(&request(flags), &[]);
            assert_eq!(
                refused.errno(),
                Some(libc::EROFS),
                "open {asked}: {refused:?}"
            );
        }
        let refused = fs.handle_request_with_groups(&access(libc::W_OK), &[]);
        assert_eq!(
            refused.errno(),
            Some(libc::EROFS),
            "access W_OK: {refused:?}"
        );
        let served = fs.handle_request_with_groups(&access(libc::R_OK), &[]);
        assert!(served.is_ok(), "access R_OK: {served:?}");
        let read = fs.handle_request_with_groups(
            &VolumeRequest::Read {
                ino: file,
                fh: 0,
                offset: 0,
                size: 100,
                uid,
                gid,
                pid: 0,
            },
            &[],
        );
        assert!(
            matches!(read, VolumeResponse::Data { ref data } if data == b"content"),
            "read: {read:?}"
        );
    }

    /// A directory on the way to a mount point that the guest forgot takes what was kept below
    /// it along: under the name the host moved it to, its old subdirectories follow the host.
    #[test]
    fn a_forgotten_directory_keeps_nothing_below_it() {
        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("a/inner")).unwrap();
        let fs =
            PassthroughFs::for_volume(root, false).with_mount_points(&[PathBuf::from("a/inner")]);
        let lookup = |parent: u64, name: &[u8]| match fs.lookup(parent, name, uid, gid, 0) {
            VolumeResponse::Entry { attr, .. } => attr.ino,
            other => panic!("lookup: {other:?}"),
        };
        let a = lookup(1, b"a");
        let inner = lookup(a, b"inner");
        fs.forget(inner, 1);
        fs.forget(a, 1);
        std::fs::rename(root.join("a"), root.join("a.old")).unwrap();
        std::fs::create_dir_all(root.join("a/inner")).unwrap();
        assert_ne!(lookup(1, b"a"), a);
        assert_eq!(lookup(1, b"a.old"), a);
        let seen = lookup(a, b"inner");
        std::fs::rename(root.join("a.old/inner"), root.join("a.old/inner.x")).unwrap();
        std::fs::create_dir(root.join("a.old/inner")).unwrap();
        assert_ne!(
            lookup(a, b"inner"),
            seen,
            "a subdirectory of a forgotten directory is still kept"
        );
    }

    /// A kept directory the host replaced is the one the guest sees at its name, so RMDIR,
    /// UNLINK, RENAME and LINK of that name are refused with EBUSY instead of acting on the
    /// host's replacement, which the guest does not see.
    #[test]
    fn a_kept_name_the_host_replaced_is_not_changed_by_name() {
        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("a/inner")).unwrap();
        let fs =
            PassthroughFs::for_volume(root, false).with_mount_points(&[PathBuf::from("a/inner")]);
        let looked_up = fs.lookup(1, b"a", uid, gid, 0);
        assert!(looked_up.errno().is_none(), "lookup: {looked_up:?}");
        std::fs::rename(root.join("a"), root.join("a.old")).unwrap();
        std::fs::create_dir(root.join("a")).unwrap();
        for (what, response) in [
            ("rmdir", fs.rmdir(1, b"a", uid, gid, 0)),
            ("rename", fs.rename(1, b"a", 1, b"b", 0, uid, gid, 0)),
        ] {
            assert_eq!(response.errno(), Some(libc::EBUSY), "{what}: {response:?}");
        }
        assert!(
            root.join("a").is_dir(),
            "the host's replacement was removed or moved"
        );
        assert!(root.join("a.old/inner").is_dir());
    }

    /// A kept directory the server cannot reopen for a moment (here: no search permission, for
    /// a server that is not root) stays kept; only one the backend no longer holds is let go.
    #[test]
    fn a_kept_directory_that_cannot_be_reopened_stays_kept() {
        use std::os::unix::fs::PermissionsExt;
        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("inner")).unwrap();
        let fs =
            PassthroughFs::for_volume(root, false).with_mount_points(&[PathBuf::from("inner")]);
        let lookup = |name: &[u8]| match fs.lookup(1, name, uid, gid, 0) {
            VolumeResponse::Entry { attr, .. } => attr.ino,
            other => panic!("lookup: {other:?}"),
        };
        let inner = lookup(b"inner");
        std::fs::rename(root.join("inner"), root.join("inner.old")).unwrap();
        std::fs::create_dir(root.join("inner")).unwrap();
        let mode = |m| {
            std::fs::set_permissions(root.join("inner.old"), std::fs::Permissions::from_mode(m))
                .unwrap()
        };
        mode(0o000);
        let refused = fs.lookup(1, b"inner", uid, gid, 0);
        mode(0o755);
        if uid != 0 {
            // Root searches a directory whatever its mode, so only a server that is not root
            // fails to reopen it, and then the guest gets the error, not the host's replacement.
            assert_eq!(refused.errno(), Some(libc::EACCES), "lookup: {refused:?}");
        }
        assert_eq!(
            lookup(b"inner"),
            inner,
            "a kept directory that could not be reopened once was let go"
        );
    }

    /// A kept name the guest removed itself is free for the guest to use again at once, even
    /// while it still holds the removed directory, before its FORGET.
    #[test]
    fn a_kept_name_the_guest_removed_can_be_used_again() {
        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("inner")).unwrap();
        std::fs::create_dir_all(root.join("other")).unwrap();
        let fs =
            PassthroughFs::for_volume(root, false).with_mount_points(&[PathBuf::from("inner")]);
        let looked_up = fs.lookup(1, b"inner", uid, gid, 0);
        assert!(looked_up.errno().is_none(), "lookup: {looked_up:?}");
        let removed = fs.rmdir(1, b"inner", uid, gid, 0);
        assert!(removed.errno().is_none(), "rmdir: {removed:?}");
        let renamed = fs.rename(1, b"other", 1, b"inner", 0, uid, gid, 0);
        assert!(
            renamed.errno().is_none(),
            "rename onto the removed name: {renamed:?}"
        );
    }

    /// A symlink on the way to a mount point is the guest's to follow, not a directory anything
    /// is mounted on, so it is not kept: the host may replace it and the guest may remove it.
    #[test]
    fn a_symlink_on_the_way_to_a_mount_point_is_not_kept() {
        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("real/inner")).unwrap();
        std::os::unix::fs::symlink("real", root.join("link")).unwrap();
        let fs = PassthroughFs::for_volume(root, false)
            .with_mount_points(&[PathBuf::from("link/inner")]);
        let lookup = |name: &[u8]| match fs.lookup(1, name, uid, gid, 0) {
            VolumeResponse::Entry { attr, .. } => attr.ino,
            other => panic!("lookup: {other:?}"),
        };
        let link = lookup(b"link");
        std::fs::remove_file(root.join("link")).unwrap();
        std::os::unix::fs::symlink("real", root.join("link")).unwrap();
        assert_ne!(
            lookup(b"link"),
            link,
            "a replaced symlink on the way to a mount point was kept"
        );
        let removed = fs.unlink(1, b"link", uid, gid, 0);
        assert!(removed.errno().is_none(), "unlink: {removed:?}");
    }

    /// A mount point with a `..` names no directory the server can tell before the guest
    /// resolves it, so it keeps nothing: `a/../inner` does not keep `a/inner`.
    #[test]
    fn a_mount_point_with_a_parent_component_keeps_nothing() {
        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a/inner")).unwrap();
        let fs = PassthroughFs::for_volume(dir.path(), false)
            .with_mount_points(&[PathBuf::from("a/../inner")]);
        let lookup = |parent: u64, name: &[u8]| match fs.lookup(parent, name, uid, gid, 0) {
            VolumeResponse::Entry { attr, .. } => attr.ino,
            other => panic!("lookup: {other:?}"),
        };
        let a = lookup(1, b"a");
        let inner = lookup(a, b"inner");
        std::fs::rename(dir.path().join("a/inner"), dir.path().join("a/inner.old")).unwrap();
        std::fs::create_dir(dir.path().join("a/inner")).unwrap();
        assert_ne!(
            lookup(a, b"inner"),
            inner,
            "a/inner was kept for the mount point a/../inner"
        );
    }

    /// A directory the guest mounts something over keeps the inode the guest first got, in a
    /// lookup and in a listing, after the host renames it away and makes a new one, and after
    /// the host removes it. The guest's kernel otherwise drops the dentry and every mount on it
    /// (#1043). A directory nothing is mounted on follows the host, and once the guest forgets
    /// the one it mounted over, the host's directory is the answer again.
    ///
    /// RED BEFORE THE FIX: the second lookup of "outer/inner" answered the new directory's inode.
    #[test]
    fn a_mount_point_keeps_its_inode_when_the_host_replaces_it() {
        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("outer/inner")).unwrap();
        std::fs::create_dir(root.join("plain")).unwrap();
        let fs = PassthroughFs::for_volume(root, false)
            .with_mount_points(&[PathBuf::from("outer/inner"), PathBuf::from("outer/made")]);
        let lookup = |parent: u64, name: &[u8]| match fs.lookup(parent, name, uid, gid, 0) {
            VolumeResponse::Entry { attr, .. } => attr.ino,
            other => panic!("lookup {}: {other:?}", String::from_utf8_lossy(name)),
        };
        let listed = |parent: u64, name: &[u8]| {
            let fh = match fs.opendir(parent, 0, uid, gid, 0) {
                VolumeResponse::Openeddir { fh } => fh,
                other => panic!("opendir: {other:?}"),
            };
            let ino = match fs.readdirplus(parent, fh, 0, uid, gid, 0) {
                VolumeResponse::DirEntriesPlus { entries } => entries
                    .iter()
                    .find(|e| e.name == name)
                    .map(|e| e.ino)
                    .unwrap_or_else(|| panic!("{} is not listed", String::from_utf8_lossy(name))),
                other => panic!("readdirplus: {other:?}"),
            };
            fs.releasedir(parent, fh);
            ino
        };

        let outer = lookup(1, b"outer");
        let inner = lookup(outer, b"inner");
        let plain = lookup(1, b"plain");
        let mut answers = 1u64;

        // The host replaces both directories.
        for name in ["outer/inner", "plain"] {
            std::fs::rename(root.join(name), root.join(format!("{name}.old"))).unwrap();
            std::fs::create_dir(root.join(name)).unwrap();
        }
        assert_eq!(
            lookup(outer, b"inner"),
            inner,
            "a replaced mount point got a new inode"
        );
        answers += 1;
        assert_eq!(
            listed(outer, b"inner"),
            inner,
            "a listing named a new inode for a mount point"
        );
        // The listing answered the directory twice: as "inner", and as "inner.old", the name
        // the host moved it to.
        answers += 2;
        assert_ne!(
            lookup(1, b"plain"),
            plain,
            "a directory nothing is mounted on stopped following the host"
        );

        // The host removes it.
        std::fs::remove_dir(root.join("outer/inner")).unwrap();
        assert_eq!(
            lookup(outer, b"inner"),
            inner,
            "a removed mount point is no longer found"
        );
        answers += 1;

        // The guest forgets it: the host's directory, once made again, is the answer.
        std::fs::create_dir(root.join("outer/inner")).unwrap();
        // A FORGET of fewer lookups than the guest holds, as when a LOOKUP is served before
        // it, leaves the directory held, and kept.
        fs.forget(inner, answers - 1);
        assert_eq!(
            lookup(outer, b"inner"),
            inner,
            "a FORGET of fewer lookups than the guest holds dropped the kept directory"
        );
        // The guest forgets it: the lookup left and the one just made.
        fs.forget(inner, 2);
        // Looked up again under the name the host gave it, the forgotten directory is back in
        // the server, and still not what `inner` answers.
        assert_eq!(lookup(outer, b"inner.old"), inner);
        assert_ne!(
            lookup(outer, b"inner"),
            inner,
            "a mount point the guest forgot still answers with the directory it forgot"
        );

        // A mount point the guest makes itself, as fc-agent does for a missing one, is kept
        // from its MKDIR, before any lookup of it.
        let made = match fs.mkdir(outer, b"made", 0o755, uid, gid, 0) {
            VolumeResponse::Entry { attr, .. } => attr.ino,
            other => panic!("mkdir: {other:?}"),
        };
        std::fs::rename(root.join("outer/made"), root.join("outer/made.old")).unwrap();
        std::fs::create_dir(root.join("outer/made")).unwrap();
        assert_eq!(
            lookup(outer, b"made"),
            made,
            "a mount point the guest made got the host's replacement in its first lookup"
        );

        // The guest renames the directory above its mount points: the old name is gone, as
        // it is in the guest, not answered with the directory the guest moved, and the mount
        // points moved with it are kept at their new path.
        let renamed = fs.rename(1, b"outer", 1, b"moved", 0, uid, gid, 0);
        assert!(renamed.errno().is_none(), "rename: {renamed:?}");
        let gone = fs.lookup(1, b"outer", uid, gid, 0);
        assert_eq!(
            gone.errno(),
            Some(libc::ENOENT),
            "the name the guest renamed away still answers: {gone:?}"
        );
        assert_eq!(
            lookup(1, b"moved"),
            outer,
            "the renamed directory has another inode"
        );
        std::fs::rename(root.join("moved/made"), root.join("moved/made.older")).unwrap();
        std::fs::create_dir(root.join("moved/made")).unwrap();
        assert_eq!(
            lookup(outer, b"made"),
            made,
            "a mount point the guest moved is no longer kept at its new path"
        );

        // Moved again, into a directory nothing is mounted under: still kept.
        let plain = lookup(1, b"plain");
        let renamed = fs.rename(1, b"moved", plain, b"deeper", 0, uid, gid, 0);
        assert!(renamed.errno().is_none(), "rename: {renamed:?}");
        std::fs::rename(
            root.join("plain/deeper/made"),
            root.join("plain/deeper/made.oldest"),
        )
        .unwrap();
        std::fs::create_dir(root.join("plain/deeper/made")).unwrap();
        assert_eq!(
            lookup(plain, b"deeper"),
            outer,
            "the moved directory has another inode"
        );
        assert_eq!(
            lookup(outer, b"made"),
            made,
            "a mount point moved into a directory with no mount points is no longer kept"
        );
    }

    /// A copy within one open file through one handle for both ends returns, as the guest's
    /// copy_file_range(fd, .., fd, ..) needs. fuse-backend-rs took that handle's lock twice, so
    /// the request never returned and the guest process hung in D state.
    #[test]
    fn a_copy_within_one_handle_returns() {
        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("one.txt"), "0123456789").unwrap();
        let fs = std::sync::Arc::new(PassthroughFs::for_volume(dir.path(), false));
        let ino = match fs.lookup(1, b"one.txt", uid, gid, 0) {
            VolumeResponse::Entry { attr, .. } => attr.ino,
            other => panic!("lookup: {other:?}"),
        };
        let fh = match fs.open(ino, libc::O_RDWR as u32, uid, gid, 0) {
            VolumeResponse::Opened { fh, .. } => fh,
            other => panic!("open: {other:?}"),
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let copier = fs.clone();
        std::thread::spawn(move || {
            let _ = tx.send(copier.handle_request_with_groups(
                &VolumeRequest::CopyFileRange {
                    ino_in: ino,
                    fh_in: fh,
                    offset_in: 0,
                    ino_out: ino,
                    fh_out: fh,
                    offset_out: 10,
                    len: 4,
                    flags: 0,
                },
                &[],
            ));
        });
        let copied = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("a copy within one handle did not return within 10 s");
        assert!(copied.errno().is_none(), "copy: {copied:?}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("one.txt")).unwrap(),
            "01234567890123"
        );
    }

    #[test]
    fn test_passthrough_open_read_write() {
        let dir = tempfile::tempdir().unwrap();
        let test_file = dir.path().join("existing.txt");
        std::fs::write(&test_file, "initial content").unwrap();

        let fs = PassthroughFs::for_volume(dir.path(), false);

        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();

        // Lookup the file first to get its inode
        let resp = fs.lookup(1, b"existing.txt", uid, gid, 0);
        let ino = match resp {
            VolumeResponse::Entry { attr, .. } => attr.ino,
            _ => panic!("Expected Entry response"),
        };

        // Open the file
        let resp = fs.open(ino, libc::O_RDWR as u32, uid, gid, 0);
        let fh = match resp {
            VolumeResponse::Opened { fh, .. } => fh,
            VolumeResponse::Error { errno } => {
                panic!("Expected Opened response, got error: {}", errno)
            }
            _ => panic!("Expected Opened response"),
        };

        // Read initial content
        let resp = fs.read(ino, fh, 0, 100, uid, gid, 0);
        match resp {
            VolumeResponse::Data { data } => {
                assert_eq!(data, b"initial content");
            }
            _ => panic!("Expected Data response"),
        }

        // Write new content at offset 8
        let resp = fs.write(ino, fh, 8, b"REPLACED", uid, gid, 0);
        assert!(matches!(resp, VolumeResponse::Written { size: 8 }));

        // Read back to verify
        let resp = fs.read(ino, fh, 0, 100, uid, gid, 0);
        match resp {
            VolumeResponse::Data { data } => {
                assert_eq!(data, b"initial REPLACED");
            }
            _ => panic!("Expected Data response"),
        }

        // Flush
        let resp = fs.flush(ino, fh);
        assert!(resp.is_ok());

        // Fsync
        let resp = fs.fsync(ino, fh, false);
        assert!(resp.is_ok());

        // Release
        let resp = fs.release(ino, fh);
        assert!(resp.is_ok());
    }

    #[test]
    fn test_passthrough_hardlink() {
        let dir = tempfile::tempdir().unwrap();
        eprintln!("=== Hardlink unit test diagnostics ===");
        eprintln!("tempdir: {:?}", dir.path());

        // Check if underlying filesystem supports hardlinks by trying one directly
        let test_src = dir.path().join("direct_test.txt");
        let test_link = dir.path().join("direct_link.txt");
        std::fs::write(&test_src, "test").expect("write direct test file");
        match std::fs::hard_link(&test_src, &test_link) {
            Ok(()) => {
                eprintln!("Direct hardlink: SUPPORTED");
                std::fs::remove_file(&test_link).ok();
            }
            Err(e) => {
                eprintln!("Direct hardlink: NOT SUPPORTED - {}", e);
                eprintln!("Skipping test - filesystem does not support hardlinks");
                std::fs::remove_file(&test_src).ok();
                return; // Skip test on filesystems that don't support hardlinks
            }
        }

        // Also test linkat with AT_EMPTY_PATH (used by fuse-backend-rs)
        use std::ffi::CString;
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd;
        let test_link2 = dir.path().join("at_empty_test.txt");
        let test_link2_name = CString::new("at_empty_test.txt").unwrap();
        let dir_fd = std::fs::File::open(dir.path()).expect("open dir");
        let src_fd = std::fs::File::options()
            .custom_flags(libc::O_PATH)
            .read(true)
            .open(&test_src)
            .expect("open src with O_PATH");
        let empty = CString::new("").unwrap();
        let res = unsafe {
            libc::linkat(
                src_fd.as_raw_fd(),
                empty.as_ptr(),
                dir_fd.as_raw_fd(),
                test_link2_name.as_ptr(),
                libc::AT_EMPTY_PATH,
            )
        };
        if res == 0 {
            eprintln!("linkat with AT_EMPTY_PATH: SUPPORTED");
            std::fs::remove_file(&test_link2).ok();
        } else {
            let err = std::io::Error::last_os_error();
            eprintln!("linkat with AT_EMPTY_PATH: FAILED - {}", err);
            eprintln!("This means fuse-backend-rs link() will also fail");
            eprintln!("Skipping test - AT_EMPTY_PATH not supported");
            std::fs::remove_file(&test_src).ok();
            return; // Skip test
        }
        std::fs::remove_file(&test_src).ok();

        let fs = PassthroughFs::for_volume(dir.path(), false);

        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();

        // Create source file
        let resp = fs.create(1, b"source.txt", 0o644, libc::O_RDWR as u32, uid, gid, 0);
        let (source_ino, fh) = match resp {
            VolumeResponse::Created { attr, fh, .. } => {
                eprintln!("create() returned inode={}, fh={}", attr.ino, fh);
                (attr.ino, fh)
            }
            VolumeResponse::Error { errno } => panic!("Create failed with errno: {}", errno),
            _ => panic!("Expected Created response"),
        };

        // Write to source and release handle
        let resp = fs.write(source_ino, fh, 0, b"hardlink test content", uid, gid, 0);
        assert!(matches!(resp, VolumeResponse::Written { .. }));
        fs.release(source_ino, fh);

        // In real FUSE, the kernel calls LOOKUP on the source before LINK.
        // This lookup refreshes the inode reference in fuse-backend-rs.
        // We must do the same when calling PassthroughFs directly.
        let resp = fs.lookup(1, b"source.txt", uid, gid, 0);
        let source_ino = match resp {
            VolumeResponse::Entry { attr, .. } => {
                eprintln!("lookup() returned inode={}", attr.ino);
                attr.ino
            }
            VolumeResponse::Error { errno } => {
                panic!("Lookup after release failed: errno={}", errno);
            }
            _ => panic!("Expected Entry response"),
        };

        // Create hardlink
        eprintln!(
            "Calling link(source_ino={}, parent=1, name='link.txt')...",
            source_ino
        );
        let resp = fs.link(source_ino, 1, b"link.txt", uid, gid, 0);
        let link_ino = match resp {
            VolumeResponse::Entry { attr, .. } => {
                eprintln!("link() succeeded with inode={}", attr.ino);
                // Hardlinks share the same inode
                assert_eq!(attr.ino, source_ino);
                attr.ino
            }
            VolumeResponse::Error { errno } => {
                // Extra diagnostics on failure
                let src_path = dir.path().join("source.txt");
                let link_path = dir.path().join("link.txt");
                eprintln!("=== link() FAILED ===");
                eprintln!(
                    "errno: {} ({})",
                    errno,
                    std::io::Error::from_raw_os_error(errno)
                );
                eprintln!("source.txt exists: {}", src_path.exists());
                eprintln!("link.txt exists: {}", link_path.exists());
                eprintln!(
                    "Direct hardlink attempt: {:?}",
                    std::fs::hard_link(&src_path, dir.path().join("link2.txt"))
                );
                panic!("Link failed with errno: {}", errno);
            }
            _ => panic!("Expected Entry response"),
        };

        // Delete source file
        let resp = fs.unlink(1, b"source.txt", uid, gid, 0);
        assert!(resp.is_ok(), "Unlink source failed");

        // Verify source is gone
        let resp = fs.lookup(1, b"source.txt", uid, gid, 0);
        assert!(matches!(resp, VolumeResponse::Error { errno } if errno == libc::ENOENT));

        // Hardlink should still be accessible and readable
        let resp = fs.lookup(1, b"link.txt", uid, gid, 0);
        let lookup_ino = match resp {
            VolumeResponse::Entry { attr, .. } => attr.ino,
            VolumeResponse::Error { errno } => {
                panic!("Lookup link.txt failed with errno: {}", errno)
            }
            _ => panic!("Expected Entry response"),
        };
        assert_eq!(lookup_ino, link_ino);

        // Open and read from hardlink
        let resp = fs.open(link_ino, libc::O_RDONLY as u32, uid, gid, 0);
        let fh = match resp {
            VolumeResponse::Opened { fh, .. } => fh,
            VolumeResponse::Error { errno } => panic!("Open link.txt failed with errno: {}", errno),
            _ => panic!("Expected Opened response"),
        };

        let resp = fs.read(link_ino, fh, 0, 100, uid, gid, 0);
        match resp {
            VolumeResponse::Data { data } => {
                assert_eq!(data, b"hardlink test content");
            }
            VolumeResponse::Error { errno } => panic!("Read failed with errno: {}", errno),
            _ => panic!("Expected Data response"),
        }

        fs.release(link_ino, fh);
    }

    #[test]
    fn test_readdir_returns_all_entries_across_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let fs = PassthroughFs::for_volume(dir.path(), false);

        // Choose enough entries with long names to exceed a single READDIR chunk.
        // Linux filename limit is 255 bytes, so use 200-char suffix (entry-NNN- is ~10 chars).
        let file_count = 200usize;
        let suffix = "y".repeat(200);
        for i in 0..file_count {
            let name = format!("entry-{i:03}-{suffix}");
            std::fs::write(dir.path().join(&name), "x").unwrap();
        }

        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();

        let resp = fs.readdir(1, 0, uid, gid, 0);
        let entries = match resp {
            VolumeResponse::DirEntries { entries } => entries,
            other => panic!("unexpected response: {:?}", other),
        };

        // Ignore the leading . and .. entries and ensure we saw every file we created.
        assert!(
            entries.len() >= file_count,
            "expected at least {} entries, got {}",
            file_count,
            entries.len()
        );

        for i in 0..file_count {
            let expected = format!("entry-{i:03}-");
            assert!(
                entries
                    .iter()
                    .any(|e| e.name.starts_with(expected.as_bytes())),
                "missing directory entry for {}",
                expected
            );
        }
    }

    /// Regression test: readdir of a non-root directory resolves ".." via an
    /// internal lookup. That lookup used to take an inode reference on the
    /// parent that the kernel never learns about, so no FORGET could ever
    /// release the parent's InodeData (and its O_PATH fd) in a long-running
    /// server. Verify that after balanced kernel-style forgets the parent
    /// inode is fully released, no matter how many readdirs ran in between.
    #[test]
    fn test_readdir_does_not_leak_parent_inode_reference() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("parent")).unwrap();
        std::fs::create_dir(dir.path().join("parent").join("child")).unwrap();

        let fs = PassthroughFs::for_volume(dir.path(), false);

        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();

        // Kernel-style lookups: exactly one reference each on parent and child.
        let parent_ino = match fs.lookup(1, b"parent", uid, gid, 0) {
            VolumeResponse::Entry { attr, .. } => attr.ino,
            other => panic!("lookup parent failed: {:?}", other),
        };
        let child_ino = match fs.lookup(parent_ino, b"child", uid, gid, 0) {
            VolumeResponse::Entry { attr, .. } => attr.ino,
            other => panic!("lookup child failed: {:?}", other),
        };

        // Each readdir of the child resolves ".." (the parent) internally.
        // Those internal lookups must not leave extra references behind.
        for _ in 0..10 {
            let resp = fs.readdir(child_ino, 0, uid, gid, 0);
            let entries = match resp {
                VolumeResponse::DirEntries { entries } => entries,
                other => panic!("readdir failed: {:?}", other),
            };
            assert_eq!(entries[1].name, b"..");
            assert_eq!(
                entries[1].ino, parent_ino,
                "\"..\" entry should report the parent's inode"
            );
        }

        // The parent is still pinned by the kernel's single reference.
        let resp = fs.getattr(parent_ino);
        assert!(
            matches!(resp, VolumeResponse::Attr { .. }),
            "parent inode should still be valid before forget, got {:?}",
            resp
        );

        // Release exactly the references the kernel took. If readdir leaked
        // references on the parent, this cannot drop its refcount to zero and
        // the parent's InodeData (with its O_PATH fd) stays pinned forever.
        fs.forget(child_ino, 1);
        fs.forget(parent_ino, 1);

        let resp = fs.getattr(parent_ino);
        assert!(
            matches!(resp, VolumeResponse::Error { .. }),
            "parent inode should be fully released after balanced forgets, got {:?}",
            resp
        );
    }

    /// Test remap_file_range (FICLONE) functionality.
    /// This test only works on filesystems that support FICLONE (btrfs, xfs with reflinks).
    /// On other filesystems, the ioctl returns EOPNOTSUPP which is expected.
    #[test]
    fn test_remap_file_range() {
        let dir = tempfile::tempdir().unwrap();
        let fs = PassthroughFs::for_volume(dir.path(), false);

        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();

        // Create source file with test data
        let test_data = b"Hello, FICLONE! This tests reflink remap support.";
        let resp = fs.create(1, b"source.txt", 0o644, libc::O_RDWR as u32, uid, gid, 0);
        let (src_ino, src_fh) = match resp {
            VolumeResponse::Created { attr, fh, .. } => (attr.ino, fh),
            VolumeResponse::Error { errno } => panic!("Create source failed: {}", errno),
            _ => panic!("Expected Created response"),
        };

        // Write test data
        let resp = fs.write(src_ino, src_fh, 0, test_data, uid, gid, 0);
        assert!(matches!(resp, VolumeResponse::Written { .. }));

        // Sync the source file
        let resp = fs.fsync(src_ino, src_fh, false);
        assert!(resp.is_ok());

        // Create destination file
        let resp = fs.create(1, b"dest.txt", 0o644, libc::O_RDWR as u32, uid, gid, 0);
        let (dst_ino, dst_fh) = match resp {
            VolumeResponse::Created { attr, fh, .. } => (attr.ino, fh),
            VolumeResponse::Error { errno } => panic!("Create dest failed: {}", errno),
            _ => panic!("Expected Created response"),
        };

        // Call remap_file_range (FICLONE equivalent - whole file)
        let resp = fs.remap_file_range(
            src_ino, src_fh, 0, // source: ino, fh, offset
            dst_ino, dst_fh, 0, // dest: ino, fh, offset
            0, // len = 0 means whole file clone
            0, // no special flags
        );

        match resp {
            VolumeResponse::Written { size } => {
                eprintln!("remap_file_range succeeded, size={}", size);

                // For whole-file clone (len=0), we return the file size on success
                assert_eq!(
                    size,
                    test_data.len() as u64,
                    "FICLONE should return file size for whole file (len=0)"
                );

                // Verify the data was cloned by reading destination
                let resp = fs.read(dst_ino, dst_fh, 0, 100, uid, gid, 0);
                match resp {
                    VolumeResponse::Data { data } => {
                        assert_eq!(
                            data.as_slice(),
                            test_data,
                            "cloned data should match source"
                        );
                    }
                    VolumeResponse::Error { errno } => panic!("Read dest failed: {}", errno),
                    _ => panic!("Expected Data response"),
                }
            }
            VolumeResponse::Error { errno } => {
                // EOPNOTSUPP or EINVAL is expected on filesystems without reflink support
                // tmpfs returns EINVAL, ext4/xfs without reflinks return EOPNOTSUPP
                if errno == libc::EOPNOTSUPP || errno == libc::EINVAL {
                    eprintln!(
                        "FICLONE not supported on this filesystem (errno={}) - OK",
                        errno
                    );
                    // Check filesystem type
                    eprintln!("tempdir path: {:?}", dir.path());
                    // Try direct FICLONE to confirm
                    let src_path = dir.path().join("direct_src.txt");
                    let dst_path = dir.path().join("direct_dst.txt");
                    std::fs::write(&src_path, b"test").unwrap();
                    std::fs::write(&dst_path, b"").unwrap();

                    let src_file = std::fs::File::open(&src_path).unwrap();
                    let dst_file = std::fs::OpenOptions::new()
                        .write(true)
                        .open(&dst_path)
                        .unwrap();

                    use std::os::unix::io::AsRawFd;
                    let result = unsafe {
                        nix::libc::ioctl(dst_file.as_raw_fd(), 0x40049409, src_file.as_raw_fd())
                    };
                    if result < 0 {
                        let err = std::io::Error::last_os_error();
                        eprintln!(
                            "Direct FICLONE also failed: {} - filesystem doesn't support reflinks",
                            err
                        );
                    }
                } else {
                    panic!(
                        "remap_file_range failed with unexpected errno: {} ({})",
                        errno,
                        std::io::Error::from_raw_os_error(errno)
                    );
                }
            }
            _ => panic!("Unexpected response"),
        }

        // Cleanup
        fs.release(src_ino, src_fh);
        fs.release(dst_ino, dst_fh);
    }

    /// Test FICLONERANGE (partial clone) functionality.
    #[test]
    fn test_remap_file_range_partial() {
        let dir = tempfile::tempdir().unwrap();
        let fs = PassthroughFs::for_volume(dir.path(), false);

        let uid = nix::unistd::Uid::effective().as_raw();
        let gid = nix::unistd::Gid::effective().as_raw();

        // Create source file - must be 4K aligned for FICLONERANGE on most filesystems
        // Use 8K to ensure we have full blocks
        let block_size = 4096usize;
        let test_data: Vec<u8> = (0..block_size * 2).map(|i| (i % 256) as u8).collect();
        let resp = fs.create(1, b"source.txt", 0o644, libc::O_RDWR as u32, uid, gid, 0);
        let (src_ino, src_fh) = match resp {
            VolumeResponse::Created { attr, fh, .. } => (attr.ino, fh),
            VolumeResponse::Error { errno } => panic!("Create source failed: {}", errno),
            _ => panic!("Expected Created response"),
        };

        let resp = fs.write(src_ino, src_fh, 0, &test_data, uid, gid, 0);
        assert!(matches!(resp, VolumeResponse::Written { .. }));
        fs.fsync(src_ino, src_fh, false);

        // Create destination file, pre-allocate to same size
        let resp = fs.create(1, b"dest.txt", 0o644, libc::O_RDWR as u32, uid, gid, 0);
        let (dst_ino, dst_fh) = match resp {
            VolumeResponse::Created { attr, fh, .. } => (attr.ino, fh),
            VolumeResponse::Error { errno } => panic!("Create dest failed: {}", errno),
            _ => panic!("Expected Created response"),
        };

        // Pre-fill destination with zeros
        let zeros: Vec<u8> = vec![0; block_size * 2];
        fs.write(dst_ino, dst_fh, 0, &zeros, uid, gid, 0);
        fs.fsync(dst_ino, dst_fh, false);

        // Clone second block from source to first block of destination
        let resp = fs.remap_file_range(
            src_ino,
            src_fh,
            block_size as u64, // source offset: second block
            dst_ino,
            dst_fh,
            0,                 // dest offset: first block
            block_size as u64, // length: one block
            0,                 // no special flags
        );

        match resp {
            VolumeResponse::Written { size } => {
                eprintln!("FICLONERANGE succeeded, size={}", size);
                assert_eq!(size, block_size as u64, "should clone requested size");

                // Verify: first block of dest should equal second block of source
                let resp = fs.read(dst_ino, dst_fh, 0, block_size as u32, uid, gid, 0);
                match resp {
                    VolumeResponse::Data { data } => {
                        assert_eq!(
                            data.as_slice(),
                            &test_data[block_size..block_size * 2],
                            "cloned block should match source's second block"
                        );
                    }
                    VolumeResponse::Error { errno } => panic!("Read dest failed: {}", errno),
                    _ => panic!("Expected Data response"),
                }
            }
            VolumeResponse::Error { errno } => {
                if errno == libc::EOPNOTSUPP || errno == libc::EINVAL {
                    eprintln!(
                        "FICLONERANGE not supported or invalid on this filesystem (errno={}) - OK",
                        errno
                    );
                } else {
                    panic!("FICLONERANGE failed with unexpected errno: {}", errno);
                }
            }
            _ => panic!("Unexpected response"),
        }

        fs.release(src_ino, src_fh);
        fs.release(dst_ino, dst_fh);
    }
}
