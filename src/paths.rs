//! Where fcvm keeps what it makes.
//!
//! - The assets directory (`assets_dir`): content-addressed kernels, root filesystems,
//!   initrds and image exports, shared by every data directory.
//! - The data directory (`data_dir`), on the store: what outlives a process and a reboot.
//!   Snapshots, owner records (`crate::reclaim`), and each VM's disk directory
//!   (`vm_disk_dir`, `vm-disks/<bucket>/<vm_id>`), which holds its disks and the logs its
//!   runtime directory does not.
//! - The runtime directory (`runtime_dir`, `crate::runtime_dir`), on tmpfs where it can be:
//!   what describes running processes only. VM states, the namespace pool, and each VM's
//!   runtime directory (`vm_runtime_dir`, `<runtime>/vm/<bucket>/<12 hex digits of the id>`), which
//!   holds its sockets, markers, snapshot lock and, below Debug, Firecracker's log. A start
//!   creates a dozen entries there; on the store each create waited for the btrfs transaction
//!   commit that clone disk snapshots start.
//!
//! A VM's two directories are recorded in its state (`VmConfig::vm_runtime_dir`,
//! `VmConfig::vm_disk_dir`) and with its owner before either is made.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Global directory for mutable per-instance data (vm-disks, state, snapshots)
static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Global directory for shared content-addressed assets
static ASSETS_DIR: OnceLock<PathBuf> = OnceLock::new();

/// `paths.runtime_dir` of the config this process loaded, if it names a base.
static RUNTIME_SETTING: OnceLock<Option<String>> = OnceLock::new();

/// Where VM states and the namespace pool live (`crate::runtime_dir`), once that is
/// settled for this process: the store's record of this boot names it, or a setting does.
static RUNTIME_DIR: OnceLock<crate::runtime_dir::RuntimeDir> = OnceLock::new();

/// Until then, the directory [`runtime`] last returned: where this process would bind the
/// store as the first writer of this boot.
static RUNTIME_CANDIDATE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// Set once this process has found its runtime directory bound to its data directory
/// (`bind_runtime_dir`).
static RUNTIME_BOUND: OnceLock<()> = OnceLock::new();

/// Default base directory when no config file exists
const DEFAULT_BASE_DIR: &str = "/mnt/fcvm-btrfs";

/// Initialize directories from config file.
/// Must be called before any path functions are used.
///
/// For nested VM support, each nesting level uses a different data_dir
/// while sharing the same assets_dir for content-addressed files.
///
/// A config that will not load is an error the command returns, so fcvm exits 1 with the
/// list of places it searched; it is not a panic (exit 101), which a caller that reads the
/// exit status would take for a crash.
pub fn init_from_config() -> anyhow::Result<()> {
    use anyhow::Context;
    let (config, _, _) = crate::setup::rootfs::load_config(None)
        .context("Failed to load config - run 'fcvm setup --generate-config' first")?;
    init_from_loaded_config(&config);
    Ok(())
}

/// Initialize directories from an already loaded config. The FCVM_DATA_DIR environment
/// variable overrides its data_dir, which keeps root, container and rootless runs on one host
/// in separate data directories: a rootless container's root is another uid on the host, so
/// sharing a directory such as `reclaim/0` with host root fails its ownership check.
pub fn init_from_loaded_config(config: &crate::setup::rootfs::Plan) {
    let _ = DATA_DIR.set(resolve_data_dir(&config.paths.data_dir));
    let _ = RUNTIME_SETTING.set(config.paths.runtime_dir.clone());
    crate::confine::set_config_mode(config.confine.mode);
    crate::confine::set_config_allow_seccomp_log(config.confine.allow_seccomp_log);
    let _ = ASSETS_DIR.set(resolve_assets_dir(&config.paths.assets_dir));
}

/// FCVM_DATA_DIR when set, otherwise the configured data_dir, as an absolute path.
fn resolve_data_dir(configured: &str) -> PathBuf {
    resolve_data_dir_from(std::env::var_os("FCVM_DATA_DIR"), configured)
}

fn resolve_data_dir_from(env: Option<std::ffi::OsString>, configured: &str) -> PathBuf {
    let (path, source) = match env {
        Some(env) => (PathBuf::from(env), "FCVM_DATA_DIR"),
        None => (PathBuf::from(configured), "paths.data_dir"),
    };
    if path
        .components()
        .any(|component| component == std::path::Component::ParentDir)
    {
        // `std::path::absolute` keeps `..`, and the path then names a directory its own
        // components do not: `<root>/data/..` is not recognised as `<root>/data`'s parent
        // when the data directory is made, so it is made without its shared directory.
        panic!("{source} {path:?} holds a `..` component. Give the data directory without one");
    }
    absolute(path, source)
}

/// The configured assets_dir, as an absolute path.
fn resolve_assets_dir(configured: &str) -> PathBuf {
    absolute(PathBuf::from(configured), "paths.assets_dir")
}

/// `path` as an absolute path, a relative one taken against the working directory.
///
/// Every directory the path functions return goes through here once, when its `OnceLock` is
/// set, so a run names one directory whatever its working directory is later. Reclaim
/// records, state files and snapshot configs store paths under these directories as given:
/// with a relative FCVM_DATA_DIR, a record of `data/snapshots/<tag>.creating` meant another
/// directory, or none, to a reclaim pass that ran from another working directory, and the
/// staging directory it recorded was never removed (#1918). `source` names the setting in
/// the panic, which, like a config that will not load, leaves the run nothing to work in.
fn absolute(path: PathBuf, source: &str) -> PathBuf {
    std::path::absolute(&path).unwrap_or_else(|error| {
        panic!(
            "{source} {:?} cannot be made an absolute path: {error}. Give it as an absolute \
             path",
            path
        )
    })
}

/// Initialize directories with default values (no config file required).
/// Used for commands like --generate-config that don't need an existing config.
///
/// FCVM_DATA_DIR still names the data directory, as it does for every command that loads the
/// config: `fcvm fleet` starts here and makes directories under it.
pub fn init_with_defaults() {
    let _ = DATA_DIR.set(default_data_dir_from(std::env::var_os("FCVM_DATA_DIR")));
    let _ = ASSETS_DIR.set(PathBuf::from(DEFAULT_BASE_DIR));
}

/// The data directory when no config is loaded: `env` (FCVM_DATA_DIR) when set, else the
/// default base directory.
fn default_data_dir_from(env: Option<std::ffi::OsString>) -> PathBuf {
    resolve_data_dir_from(env, DEFAULT_BASE_DIR)
}

/// Initialize directories with explicit paths (for testing).
/// This allows tests to use custom directories without requiring a config file.
pub fn init_with_paths(data_dir: impl Into<PathBuf>, assets_dir: impl Into<PathBuf>) {
    let _ = DATA_DIR.set(absolute(data_dir.into(), "data_dir"));
    let _ = ASSETS_DIR.set(absolute(assets_dir.into(), "assets_dir"));
}

/// Directory for mutable per-instance data that outlives its processes (vm-disks,
/// snapshots, owner records). VM states are in [`runtime_dir`].
/// Configure via `paths.data_dir` in rootfs-config.toml for nested VM nesting.
/// FCVM_DATA_DIR environment variable overrides config value. Always absolute: a relative
/// value is taken against the working directory once, when it is first read.
pub fn data_dir() -> PathBuf {
    DATA_DIR
        .get_or_init(|| {
            if let Some(data_dir) = std::env::var_os("FCVM_DATA_DIR") {
                return absolute(PathBuf::from(data_dir), "FCVM_DATA_DIR");
            }
            let (config, _, _) =
                crate::setup::rootfs::load_config(None).expect("Failed to load config");
            resolve_data_dir(&config.paths.data_dir)
        })
        .clone()
}

/// Directory for shared content-addressed assets (kernels, rootfs, initrd, image-cache).
/// Configure via `paths.assets_dir` in rootfs-config.toml.
pub fn assets_dir() -> PathBuf {
    ASSETS_DIR
        .get_or_init(|| {
            let (config, _, _) =
                crate::setup::rootfs::load_config(None).expect("Failed to load config");
            resolve_assets_dir(&config.paths.assets_dir)
        })
        .clone()
}

/// The assets directory `config` names, as an absolute path, whatever paths this process
/// started with. `fcvm fleet` starts with the default paths ([`init_with_defaults`]) and
/// runs `fcvm` commands that read the config, so a lookup it shares with those commands
/// takes the directory from the config.
pub fn configured_assets_dir(config: &crate::setup::rootfs::Plan) -> PathBuf {
    resolve_assets_dir(&config.paths.assets_dir)
}

/// The data directory `config` names (FCVM_DATA_DIR when set), as an absolute path,
/// whatever paths this process started with.
pub fn configured_data_dir(config: &crate::setup::rootfs::Plan) -> PathBuf {
    resolve_data_dir(&config.paths.data_dir)
}

/// Assets directory *only if* it has already been initialised.
///
/// Unlike [`assets_dir`] this never loads the config (and so never panics when
/// no config exists). Used by best-effort on-disk caches that must degrade to a
/// process-local cache rather than take down a caller that never needed paths.
pub fn assets_dir_if_initialized() -> Option<PathBuf> {
    ASSETS_DIR.get().cloned()
}

// === Content-addressed assets (use assets_dir) ===
//
// The asset store subdirectories listed here are also enumerated in
// scripts/normalize-store-ownership.sh (the root-owned-entry heal); keep the
// two lists in sync when adding a store.

/// Directory for kernel images (vmlinux-*.bin files).
pub fn kernel_dir() -> PathBuf {
    assets_dir().join("kernels")
}

/// Directory for rootfs images (layer2-*.raw files).
pub fn rootfs_dir() -> PathBuf {
    assets_dir().join("rootfs")
}

/// Directory for initrd images (fc-agent-*.initrd files).
pub fn initrd_dir() -> PathBuf {
    assets_dir().join("initrd")
}

/// Directory for container image cache (sha256:* directories).
pub fn image_cache_dir() -> PathBuf {
    assets_dir().join("image-cache")
}

// NOTE: Podman cache snapshots now use snapshot_dir() with cache_key as name.
// This unifies snapshot storage - cached snapshots are regular snapshots.

/// Directory for downloaded files (ubuntu cloud image, etc).
pub fn cache_dir() -> PathBuf {
    assets_dir().join("cache")
}

/// Make `dir`, and any missing parent, looking each up before making it.
///
/// A mkdir of a directory that exists fails with EEXIST, but the kernel takes the lock of
/// the directory it would be made in, for writing, before it finds that out, and on btrfs
/// the holder can wait out a transaction commit. `std::fs::create_dir_all` makes that mkdir
/// first and looks only after it fails, so every start that called it on a store directory
/// queued on that directory's parent. This looks first: a directory that exists costs one
/// lookup and takes no lock for writing. A missing one is made, parents first, and a mkdir
/// that loses a race to another process (EEXIST) is success when a directory is there.
///
/// The data directory, when it is `dir` or one of its missing parents, is made by
/// [`ensure_data_dir`], so it is never seen empty. fcvm makes no directory any other way
/// (`tests/test_data_dir_creation.rs`).
///
/// A directory that sits directly in the data directory or the assets directory is shared by
/// every fcvm that uses the store, so root makes it for the store's owner
/// ([`make_store_dir`]).
pub fn ensure_dir(dir: impl AsRef<std::path::Path>) -> std::io::Result<()> {
    ensure_dir_for(dir.as_ref(), StoreRoots::configured(), 0o777)
}

/// [`ensure_dir`], making each missing directory with the permission bits `mode` (less the
/// umask), as a `DirBuilder` with `recursive(true)` does.
pub fn ensure_dir_mode(dir: impl AsRef<std::path::Path>, mode: u32) -> std::io::Result<()> {
    ensure_dir_for(dir.as_ref(), StoreRoots::configured(), mode)
}

/// The two directories whose own entries every user of a store shares, as far as this
/// process knows them.
#[derive(Clone, Copy, Default)]
struct StoreRoots<'a> {
    data: Option<&'a Path>,
    assets: Option<&'a Path>,
}

impl StoreRoots<'static> {
    fn configured() -> Self {
        Self {
            data: DATA_DIR.get().map(PathBuf::as_path),
            assets: ASSETS_DIR.get().map(PathBuf::as_path),
        }
    }
}

/// [`ensure_dir_mode`] with the store's directories named: `roots.data` is made by
/// [`ensure_data_dir`], and what is directly in either by [`make_store_dir`].
fn ensure_dir_for(dir: &Path, roots: StoreRoots<'_>, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    match std::fs::metadata(dir) {
        Ok(metadata) if metadata.is_dir() => return Ok(()),
        Ok(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("{} exists and is not a directory", dir.display()),
            ))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if roots.data.is_some_and(|data_dir| names(dir, data_dir)) {
        return make_dir_holding(dir, crate::reclaim::AREA, 0o1777, mode);
    }
    if let Some(parent) = dir.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        ensure_dir_for(parent, roots, mode)?;
        // One asked for with a private mode (a `--memory-dir`) is its maker's alone.
        let shared = mode & 0o077 != 0
            && [roots.data, roots.assets]
                .into_iter()
                .flatten()
                .any(|root| names(parent, root));
        if shared && make_store_dir(parent, dir) {
            return Ok(());
        }
    }
    match std::fs::DirBuilder::new().mode(mode).create(dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && dir.is_dir() => Ok(()),
        Err(error) => Err(error),
    }
}

/// Make the missing directory `dir` of the data or assets directory `root` for `root`'s
/// owner, when this process is root and the owner is not
/// (`crate::storage::handover::make_dir_for`). Whether a directory is there now: root's
/// first run in an owner's store left `snapshots/` root's, and the owner could neither
/// snapshot nor prune (#2904).
///
/// False also when it could not be handed over (a fuse-pipe mapped store refuses chown, an
/// NFS client RENAME_NOREPLACE), which is logged: the caller then makes a plain one, which
/// stays root's.
fn make_store_dir(root: &Path, dir: &Path) -> bool {
    let Some(name) = dir.file_name() else {
        return false;
    };
    let made = crate::storage::handover::OwnedDir::open(root)
        .map(|owned| crate::storage::handover::make_dir_for(&owned.dir, name, dir, owned.heir));
    match made {
        None => false,
        Some(Ok(())) => dir.is_dir(),
        Some(Err(error)) => {
            tracing::warn!(
                dir = %dir.display(),
                error = %format!("{error:#}"),
                "cannot make a store directory for the store's owner, so it is root's and the \
                 owner cannot write in it"
            );
            false
        }
    }
}

/// Whether `dir` names the absolute path `data_dir`, taking a relative `dir` against the
/// working directory.
fn names(dir: &Path, data_dir: &Path) -> bool {
    dir == data_dir || std::path::absolute(dir).is_ok_and(|dir| dir == data_dir)
}

/// Make the data directory `data_dir` when it is missing, already holding the owner
/// records' shared directory (`reclaim`, mode 1777), which every launch makes in it anyway.
///
/// An empty data directory on its parent's device is what a mount point with nothing
/// mounted looks like, and the host kernel publish refuses one (`data_dir_is_unmounted` in
/// `setup::kernel`). A data directory made with a mkdir is empty until its first entry is
/// made, so a publish that looked in between failed. Every maker of the data directory goes
/// through here: [`ensure_dir`] for the configured one, and the callers that are handed a
/// data directory (`reclaim::owner_dir_in`, `runtime_dir::bind`, `PmemStore::open`).
pub fn ensure_data_dir(data_dir: &Path) -> std::io::Result<()> {
    make_dir_holding(data_dir, crate::reclaim::AREA, 0o1777, 0o777)
}

/// Make the directory `dir` (permission bits `mode`, less the umask), when it is missing,
/// with the directory `child` (permission bits `child_mode`) already in it. Both are made
/// under a name of their own beside `dir`, then renamed into place without replacing a
/// `dir` another process made first (RENAME_NOREPLACE), which then stands, so `dir` is
/// never seen without `child`. No lock is taken: a flock does not cross a FUSE map in a
/// nested guest (see `store_buckets`). A `dir` that resolves to a directory, through a
/// symlink too, is left as it is, and one that does not is an error.
pub(crate) fn make_dir_holding(
    dir: &Path,
    child: &str,
    child_mode: u32,
    mode: u32,
) -> std::io::Result<()> {
    make_holding(dir, child, child_mode, mode, false).map(drop)
}

/// What [`ensure_data_subvolume`] made or found.
#[derive(Debug)]
pub enum DataDirKind {
    /// Made, as a btrfs subvolume.
    NewSubvolume,
    /// Made, as a directory: `fallback` is why no subvolume could be made, or `None` when one
    /// was not asked for.
    NewDirectory { fallback: Option<std::io::Error> },
    /// Already there, a subvolume; left as it is.
    ExistingSubvolume,
    /// Already there, a directory (or a symlink to one); left as it is.
    ExistingDirectory,
}

impl DataDirKind {
    fn existing(dir: &Path) -> Self {
        if crate::storage::disk::is_btrfs_subvolume(dir) {
            Self::ExistingSubvolume
        } else {
            Self::ExistingDirectory
        }
    }
}

/// [`ensure_data_dir`], with a data directory this call makes being a btrfs subvolume, so
/// its files are in a tree of their own: clones reflink their disks and unlink them in it,
/// and on one tree those queue on its root lock with every other VM's disk work (#2913).
/// Where no subvolume can be made (not btrfs) it is an ordinary directory, and one that is
/// already there is left as it is. A subvolume's mode is `0o777` less the umask, as a
/// mkdir's is.
pub fn ensure_data_subvolume(data_dir: &Path) -> std::io::Result<DataDirKind> {
    make_holding(data_dir, crate::reclaim::AREA, 0o1777, 0o777, true)
}

fn make_holding(
    dir: &Path,
    child: &str,
    child_mode: u32,
    mode: u32,
    subvolume: bool,
) -> std::io::Result<DataDirKind> {
    let context = |error: std::io::Error, what: String| {
        std::io::Error::new(error.kind(), format!("{what}: {error}"))
    };
    let not_a_directory = || {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("{} exists and is not a directory", dir.display()),
        )
    };
    match std::fs::metadata(dir) {
        Ok(metadata) if metadata.is_dir() => return Ok(DataDirKind::existing(dir)),
        Ok(_) => return Err(not_a_directory()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let parent = match dir.parent() {
        Some(parent) if parent.as_os_str().is_empty() => Path::new("."),
        Some(parent) => parent,
        // `/`, which exists.
        None => return Ok(DataDirKind::existing(dir)),
    };
    let Some(name) = dir.file_name() else {
        // A path ending in `..`: it names a directory that exists once the components
        // before the `..` do, and it is not made itself.
        ensure_dir_for(dir, StoreRoots::default(), mode)?;
        return Ok(DataDirKind::existing(dir));
    };
    ensure_dir(parent)?;
    use std::os::fd::AsFd;
    let parent_fd = nix::fcntl::open(
        parent,
        nix::fcntl::OFlag::O_PATH | nix::fcntl::OFlag::O_DIRECTORY | nix::fcntl::OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::empty(),
    )
    .map_err(|errno| context(errno.into(), format!("opening {}", parent.display())))?;
    // Not derived from `name`, which can be as long as the filesystem allows.
    let staged_name = format!(".fcvm-staged.{}", uuid::Uuid::new_v4().simple());
    let staged = parent.join(&staged_name);
    let inner = staged.join(child);
    // Everything below the parent is made and changed through descriptors, never by path,
    // so a directory another user swaps in for `staged` or `child` is never followed. The
    // subvolume ioctl goes to `parent_fd` too (`create_subvolume_at`).
    // The outer directory keeps the umask's bits, as a mkdir does; only `child` is exact.
    let staged_os = std::ffi::OsStr::new(&staged_name);
    let mut fallback = None;
    let made_subvolume = subvolume
        && match crate::storage::disk::create_subvolume_at(parent_fd.as_fd(), staged_os) {
            Ok(()) => true,
            Err(error) => {
                fallback = Some(error);
                false
            }
        };
    let staged_fd = if made_subvolume {
        open_dir_at(&parent_fd, staged_os)
    } else {
        mkdir_at(&parent_fd, staged_os, mode, || {})
    };
    let staged_fd = match staged_fd {
        Ok(fd) => fd,
        Err(error) => {
            // The name may have been made before the open failed.
            let _ =
                nix::unistd::unlinkat(&parent_fd, staged_os, nix::unistd::UnlinkatFlags::RemoveDir);
            return Err(context(error, format!("creating {}", staged.display())));
        }
    };
    let renamed = std::cell::Cell::new(false);
    let made = (|| -> std::io::Result<DataDirKind> {
        let inner_fd = mkdir_exact_at(&staged_fd, std::ffi::OsStr::new(child), child_mode, || {
            between_mkdir_and_chmod(&staged, child)
        })
        .map_err(|error| context(error, format!("creating {}", inner.display())))?;
        drop(inner_fd);
        failpoint::hit("paths.dir_holding.pre_rename");
        match nix::fcntl::renameat2(
            &parent_fd,
            std::ffi::OsStr::new(&staged_name),
            &parent_fd,
            name,
            nix::fcntl::RenameFlags::RENAME_NOREPLACE,
        ) {
            Ok(()) => {
                renamed.set(true);
                Ok(if made_subvolume {
                    DataDirKind::NewSubvolume
                } else {
                    DataDirKind::NewDirectory {
                        fallback: fallback.take(),
                    }
                })
            }
            // Another process made it first, or something that is not a directory (a
            // dangling symlink) is there.
            Err(nix::errno::Errno::EEXIST) if dir.is_dir() => Ok(DataDirKind::existing(dir)),
            Err(nix::errno::Errno::EEXIST) => Err(not_a_directory()),
            Err(errno) => Err(context(
                errno.into(),
                format!(
                    "renaming {} to {} without replacing (RENAME_NOREPLACE)",
                    staged.display(),
                    dir.display()
                ),
            )),
        }
    })();
    // What was not renamed into place. After the rename `staged_fd` is the data directory
    // itself, so nothing is removed through it then.
    if !renamed.get() {
        let _ = nix::unistd::unlinkat(
            &staged_fd,
            std::ffi::OsStr::new(child),
            nix::unistd::UnlinkatFlags::RemoveDir,
        );
        let _ = nix::unistd::unlinkat(
            &parent_fd,
            std::ffi::OsStr::new(&staged_name),
            nix::unistd::UnlinkatFlags::RemoveDir,
        );
    }
    made
}

/// Make the directory `name` in the directory `dirfd` (`mkdirat`), then give it exactly the
/// permission bits `mode`, which the umask cleared some of, with `fchmod` on a descriptor
/// opened `O_NOFOLLOW | O_DIRECTORY`. A chmod by path would look the name up again and follow
/// a symlink another user put there after the mkdir, and change its target. `between` runs
/// after the mkdir and before the descriptor is opened (a seam for the test that swaps the
/// entry); a name that is no longer the directory made fails the open.
pub(crate) fn mkdir_exact_at(
    dirfd: &impl std::os::fd::AsFd,
    name: &std::ffi::OsStr,
    mode: u32,
    between: impl FnOnce(),
) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;
    let fd = mkdir_at(dirfd, name, mode, between)?;
    // An O_PATH descriptor takes no fchmod, and the directory may have lost owner-read to
    // the umask, so it cannot be opened for reading. A chmod of /proc/self/fd/N acts on the
    // inode the descriptor holds, with no lookup of `name`.
    std::fs::set_permissions(
        format!("/proc/self/fd/{}", fd.as_raw_fd()),
        std::fs::Permissions::from_mode(mode),
    )?;
    Ok(fd)
}

/// [`mkdir_exact_at`] without the mode change: the directory has the bits `mode` less the
/// umask, as after a mkdir, and is returned as a descriptor opened without following a
/// symlink.
fn mkdir_at(
    dirfd: &impl std::os::fd::AsFd,
    name: &std::ffi::OsStr,
    mode: u32,
    between: impl FnOnce(),
) -> std::io::Result<std::os::fd::OwnedFd> {
    use nix::sys::stat::{mkdirat, Mode};
    mkdirat(dirfd, name, Mode::from_bits_truncate(mode))?;
    between();
    open_dir_at(dirfd, name)
}

/// The directory `name` in the directory `dirfd`, opened without following a symlink.
fn open_dir_at(
    dirfd: &impl std::os::fd::AsFd,
    name: &std::ffi::OsStr,
) -> std::io::Result<std::os::fd::OwnedFd> {
    use nix::fcntl::{openat, OFlag};
    Ok(openat(
        dirfd,
        name,
        OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::empty(),
    )?)
}

/// Test seam: runs between the mkdir of `<staged>/<child>` and the open of it.
#[cfg(not(test))]
fn between_mkdir_and_chmod(_staged: &Path, _child: &str) {}

#[cfg(test)]
fn between_mkdir_and_chmod(staged: &Path, child: &str) {
    between_mkdir_and_chmod_at(&staged.join(child));
}

#[cfg(not(test))]
pub(crate) fn between_mkdir_and_chmod_at(_made: &Path) {}

/// Runs every registered hook on the directory just made. A hook ignores paths outside the
/// directory its test made, since tests run in parallel.
#[cfg(test)]
pub(crate) fn between_mkdir_and_chmod_at(made: &Path) {
    for hook in tests_seam::HOOKS.lock().unwrap().iter() {
        hook(made);
    }
}

#[cfg(test)]
pub(crate) mod tests_seam {
    pub(crate) type Hook = Box<dyn Fn(&std::path::Path) + Send>;
    pub(crate) static HOOKS: std::sync::Mutex<Vec<Hook>> = std::sync::Mutex::new(Vec::new());
}

/// Async wrapper around [`ensure_dir`] for async callers.
///
/// Runs inline because `ensure_dir` is a fast local `stat`/`mkdir` path and
/// offloading it to Tokio's blocking pool spawns OS threads on the clone
/// start hot path.
pub async fn ensure_dir_async(dir: impl AsRef<std::path::Path>) -> std::io::Result<()> {
    ensure_dir(dir.as_ref())
}

// === Mutable per-instance data (use data_dir) ===

/// The runtime directory, for what describes running processes only: where the store's
/// record of this boot says it is, else where this process would put it as the boot's
/// first writer (`crate::runtime_dir::locate`). With a data directory set without a config
/// (`init_with_paths`, `init_with_defaults`) only FCVM_RUNTIME_DIR can name its base.
///
/// Settled once: by the store's record, by a setting, or by this process's own
/// [`bind_runtime_dir`]. Until then every call locates again, because another first
/// writer may choose another place between two calls.
pub fn runtime() -> crate::runtime_dir::RuntimeDir {
    use crate::runtime_dir::Host;
    if let Some(runtime) = RUNTIME_DIR.get() {
        return runtime.clone();
    }
    let configured = RUNTIME_SETTING.get_or_init(|| match DATA_DIR.get() {
        Some(_) => None,
        None => {
            let (config, _, _) =
                crate::setup::rootfs::load_config(None).expect("Failed to load config");
            let _ = DATA_DIR.set(resolve_data_dir(&config.paths.data_dir));
            config.paths.runtime_dir
        }
    });
    // A host whose boot id cannot be read binds nothing: `bind_runtime_dir` returns that
    // error before anything is made or read here.
    let host = Host::current().unwrap_or_else(|_| Host {
        boot_id: "unknown".to_string(),
        euid: nix::unistd::geteuid().as_raw(),
    });
    let located = crate::runtime_dir::locate(
        std::env::var_os("FCVM_RUNTIME_DIR"),
        configured.as_deref(),
        &data_dir(),
        std::path::Path::new(crate::runtime_dir::RUN),
        &host,
    );
    if located.settled() {
        return RUNTIME_DIR.get_or_init(|| located).clone();
    }
    *RUNTIME_CANDIDATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(located.dir.clone());
    located
}

/// [`runtime`]'s directory. For a path into it, call [`bind_runtime_dir`] first: before
/// the store is bound in this boot this is only where it would be.
pub fn runtime_dir() -> PathBuf {
    runtime().dir
}

/// Directory for VM state files, in the runtime directory.
pub fn state_dir() -> PathBuf {
    runtime_dir().join("state")
}

/// Whether `dir` is this process's own state directory: the one in the runtime directory
/// its data directory is bound to, or would be bound to by this process. False until a
/// path function has located it, and for the directories tests and other tools give a
/// `StateManager` directly.
pub fn is_store_state_dir(dir: &std::path::Path) -> bool {
    RUNTIME_DIR
        .get()
        .is_some_and(|runtime| runtime.dir.join("state") == dir)
        || RUNTIME_CANDIDATE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .is_some_and(|candidate| candidate.join("state") == dir)
}

/// Check, and for a writer make, the binding between the data directory and the runtime
/// directory (`crate::runtime_dir::bind`), once per process once it holds. From then on
/// [`runtime_dir`] is the directory the store is bound to, which is not the one it
/// returned before when another first writer of this boot chose another place.
/// `Ok(false)` tells a reader that the store has no runtime directory in this boot, so no
/// VMs.
pub fn bind_runtime_dir(access: crate::runtime_dir::Access) -> anyhow::Result<bool> {
    if RUNTIME_BOUND.get().is_some() {
        return Ok(true);
    }
    let host = crate::runtime_dir::Host::current()?;
    let Some(bound) = crate::runtime_dir::bind(&data_dir(), &runtime(), access, &host)? else {
        return Ok(false);
    };
    if let Some(cached) = RUNTIME_DIR.get().filter(|cached| cached.dir != bound.dir) {
        anyhow::bail!(
            "this command went on in the runtime directory {}, and the data directory {} is \
             bound to {} now",
            cached.dir.display(),
            data_dir().display(),
            bound.dir.display()
        );
    }
    let _ = RUNTIME_DIR.set(bound);
    let _ = RUNTIME_BOUND.set(());
    Ok(true)
}

/// The directory the VMs' disk directories are in, one bucket down (`vm_disk_dir`).
pub fn vm_disks_dir() -> PathBuf {
    data_dir().join("vm-disks")
}

/// The bucket of `vm-disks` that VM `vm_id`'s disk directory is in: the first byte of
/// sha256(vm_id) as two hex digits, so 256 buckets. A pure function of the id: a snapshot
/// records its VM's paths, and a restore finds the VM's directory again from the id.
///
/// Every start makes its disk directory, and a mkdir holds its parent directory's lock
/// for writing across btrfs_mkdir, which joins the running transaction and so can wait out
/// a commit (every clone's disk is a subvolume snapshot, which ends in one). With one
/// `vm-disks` directory that lock was what every start queued on: 968 of 1411 ms of lock
/// wait a clone at 512 starts in flight, fcvm's host kernel, states off btrfs (2026-11-27).
pub fn vm_bucket(vm_id: &str) -> String {
    crate::store_buckets::name(vm_id)
}

/// Whether `name` is the name of a bucket of `vm-disks` (two lowercase hex digits). A VM id
/// is never one (`vm-` and 32 hex digits).
pub fn is_vm_bucket(name: &str) -> bool {
    crate::store_buckets::is_name(name)
}

/// VM `vm_id`'s disk directory, `vm-disks/<bucket>/<vm_id>` on the store: what needs the
/// store's filesystem (reflinks, subvolume snapshots) or can grow without bound. It holds
/// `disks/` (the root disk, extra disks, `--disk-dir` images), `disk-dir-staging/`, a Cloud
/// Hypervisor restore's `ch-restore/`, `firecracker.log` and a prepare's container output.
pub fn vm_disk_dir(vm_id: &str) -> PathBuf {
    vm_disk_dir_under(&data_dir(), vm_id)
}

/// [`vm_disk_dir`] under an explicit data directory.
pub fn vm_disk_dir_under(data_dir: &std::path::Path, vm_id: &str) -> PathBuf {
    data_dir.join("vm-disks").join(vm_bucket(vm_id)).join(vm_id)
}

/// The data directory and VM id of `path` when `path` is that VM's disk directory under
/// that data directory ([`vm_disk_dir_under`]), and None for any other path.
pub fn split_vm_disk_dir(path: &std::path::Path) -> Option<(PathBuf, String)> {
    let id = path.file_name()?.to_str()?;
    let data_dir = path.parent()?.parent()?.parent()?;
    (vm_disk_dir_under(data_dir, id) == path).then(|| (data_dir.to_path_buf(), id.to_string()))
}

/// VM `vm_id`'s runtime directory, `<runtime>/vm/<v>` in [`runtime_dir`]: its Unix sockets
/// (`firecracker.sock`, `vsock.sock` and every `vsock.sock_<port>`, the memory server's and
/// the RDP relay's), `pasta.pid`, the container's ready and exit markers and the memory
/// server's failure note. Each of those is a directory entry a start creates, and on the
/// store each create waited for the running btrfs transaction commit, which every clone's
/// subvolume snapshot starts: 0.6 to 1.0 s a clone. On tmpfs nothing waits.
///
/// `<v>` is `<bucket>/<12 digits>`: the bucket is [`vm_bucket`] (two hex digits of the id's
/// hash, 256 of them), so in the store's own place, where `vm/` is on btrfs, a start's mkdir
/// takes the lock of its bucket and not of one directory every start of the store shares
/// (#2457). The 12 digits are the first 12 hex digits of the id after `vm-` (an id is `vm-`
/// and 32 hex digits), which keeps the sockets short: the bucket costs 3 bytes and the four
/// digits left out give 4 back. The start makes the directory exclusively, so two VMs in one
/// bucket that share those digits (56 bits with the bucket) cannot share it.
///
/// For a path that names the directory the store is bound to, call
/// [`bind_runtime_dir`] first, as every start does.
pub fn vm_runtime_dir(vm_id: &str) -> PathBuf {
    vm_runtime_dir_under(&runtime_dir(), vm_id)
}

/// [`vm_runtime_dir`] under an explicit runtime directory.
pub fn vm_runtime_dir_under(runtime_dir: &std::path::Path, vm_id: &str) -> PathBuf {
    runtime_dir
        .join(crate::runtime_dir::VM_DIR)
        .join(vm_bucket(vm_id))
        .join(vm_runtime_name(vm_id))
}

/// The name of VM `vm_id`'s runtime directory in its bucket: the first 12 characters of the
/// id after `vm-`, or the whole of a shorter id.
fn vm_runtime_name(vm_id: &str) -> &str {
    let id = vm_id.strip_prefix("vm-").unwrap_or(vm_id);
    id.get(..12).unwrap_or(id)
}

/// Both directories of one VM ([`vm_disk_dir`], [`vm_runtime_dir`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmDirs {
    /// On tmpfs: sockets, markers, the failure note, the snapshot lock, and Firecracker's log
    /// below Debug (`crate::firecracker::firecracker_log`).
    pub runtime: PathBuf,
    /// On the store: disks, and the logs the runtime directory does not hold.
    pub disk: PathBuf,
}

impl VmDirs {
    /// Where a start of VM `vm_id` puts its directories. Binds the runtime directory for
    /// writing first (`bind_runtime_dir`), so the runtime path is the one the store is bound
    /// to: the start records both paths with its owner (`crate::reclaim`) before it makes
    /// either.
    pub fn for_start(vm_id: &str) -> anyhow::Result<Self> {
        use anyhow::Context;
        bind_runtime_dir(crate::runtime_dir::Access::Write)
            .context("binding the runtime directory for the VM's runtime directory")?;
        Ok(Self {
            runtime: vm_runtime_dir(vm_id),
            disk: vm_disk_dir(vm_id),
        })
    }
}

/// Make VM `vm_id`'s disk directory in its bucket of `vm-disks` ([`crate::store_buckets`]:
/// a start makes its own bucket if it is missing, with `vm-disks`' owner and permission
/// bits, so root's and a user's VMs share them when they share a data directory). One that
/// exists already is used: a `--disk-dir` launch makes it before it stages the directory.
pub async fn create_vm_disk_dir(vm_id: &str) -> anyhow::Result<PathBuf> {
    use anyhow::Context;
    let dir = vm_disk_dir(vm_id);
    let bucket = vm_bucket(vm_id);
    let vm_disks = vm_disks_dir_of(&dir);
    crate::store_buckets::ensure(&vm_disks, &bucket)
        .map(|_| ())
        .with_context(|| format!("making the bucket {bucket} of {}", vm_disks.display()))?;
    std::fs::create_dir(&dir)
        .or_else(|error| match error.kind() {
            std::io::ErrorKind::AlreadyExists => Ok(()),
            _ => Err(error),
        })
        .with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

/// Make both of VM `vm_id`'s directories: its disk directory ([`create_vm_disk_dir`]), and
/// its runtime directory in the runtime directory's `vm/` (made for the store's owner when
/// missing, `crate::runtime_dir::make_vm_dir`). The runtime directory is made exclusively:
/// one that exists belongs to another VM whose id starts with the same 12 digits in its bucket, and the
/// start fails rather than share it.
pub async fn create_vm_runtime_dir(vm_id: &str) -> anyhow::Result<VmDirs> {
    let dirs = VmDirs::for_start(vm_id)?;
    create_vm_disk_dir(vm_id).await?;
    let runtime = runtime_dir();
    let data = data_dir();
    crate::runtime_dir::make_vm_dir(&data, &runtime)
        .and_then(|_| crate::runtime_dir::make_own_vm_dir(&dirs.runtime))
        .inspect_err(|error| {
        // The directory that exists is another VM's, which this start's owner record names
        // (recorded before the create, for crash recovery): drop that entry, or the next
        // sweep removes the running VM's directory (#2500).
        let exists = error.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::AlreadyExists)
        });
        if exists {
            let own = &dirs.runtime;
            if let Err(forget) = crate::reclaim::forget(vm_id, |resource| {
                matches!(resource, crate::reclaim::Resource::RuntimeDir { path } if path == own)
            }) {
                tracing::warn!(vm_id, error = %forget, "dropping the record of another VM's runtime directory");
            }
        }
    })?;
    Ok(dirs)
}

/// The `vm-disks` directory a disk directory `<vm-disks>/<bucket>/<vm_id>` is in.
fn vm_disks_dir_of(dir: &std::path::Path) -> PathBuf {
    dir.parent()
        .and_then(std::path::Path::parent)
        .expect("a disk directory is in a bucket of vm-disks")
        .to_path_buf()
}

/// `sockaddr_un.sun_path` is 108 bytes including the NUL, so a path of 107
/// bytes is the most that can ever be bound.
pub const SUN_PATH_MAX: usize = 107;

/// The longest socket file placed in a VM's runtime directory.
///
/// Checked rather than assumed: if a longer name is added later, the budget
/// below silently stops covering it, so this constant and the check move
/// together.
const LONGEST_SOCKET_NAME: &str = "vsock.sock_inode_tables";

/// Fail early when this VM's runtime directory leaves no room for its sockets.
///
/// A directory only a few characters too deep pushes the VM's sockets past
/// `sun_path`, `bind` returns ENAMETOOLONG, and what the operator sees is a
/// downstream symptom with no mention of paths at all. Observed 2026-08-16: a
/// nested data directory keyed by a full uuid produced a 128 byte socket path,
/// and the failure surfaced as
///   "VolumeServer 0 failed to signal ready: channel closed"
/// which names neither the path nor the limit. Worse, the same class of failure
/// appears to have been misdiagnosed in 55ef6350 as "FUSE doesn't support Unix
/// sockets", and the workaround for that non-problem disabled reflinks for
/// every nested VM for seven months (issue #810).
///
/// The sockets are in the VM's runtime directory ([`vm_runtime_dir`]), so the setting to
/// shorten is the runtime directory's base, or the data directory when the runtime
/// directory is in the store's own place. Call [`bind_runtime_dir`] first.
pub fn check_socket_path_budget(vm_id: &str) -> anyhow::Result<()> {
    check_socket_path_budget_under(&runtime(), vm_id)
}

/// [`check_socket_path_budget`] against an explicit runtime directory.
///
/// Split out so the rule is testable: the real one reads a process-global
/// `OnceLock`, and a check that cannot be tested is how the limit gets
/// forgotten again.
pub fn check_socket_path_budget_under(
    runtime: &crate::runtime_dir::RuntimeDir,
    vm_id: &str,
) -> anyhow::Result<()> {
    use crate::runtime_dir::Place;
    let longest = vm_runtime_dir_under(&runtime.dir, vm_id).join(LONGEST_SOCKET_NAME);
    let length = longest.as_os_str().len();
    let shorten = match runtime.place {
        Place::Named => {
            "Shorten the runtime directory's base (FCVM_RUNTIME_DIR or paths.runtime_dir)"
        }
        Place::Store => {
            "Shorten the data directory (FCVM_DATA_DIR or paths.data_dir), which holds the \
             runtime directory, or name a short base for the runtime directory \
             (FCVM_RUNTIME_DIR or paths.runtime_dir)"
        }
        Place::Run => {
            "Name a short base for the runtime directory (FCVM_RUNTIME_DIR or paths.runtime_dir)"
        }
    };
    anyhow::ensure!(
        length <= SUN_PATH_MAX,
        "the runtime directory is too deep for this VM's Unix sockets: {length} bytes, \
         limit {SUN_PATH_MAX} (sockaddr_un.sun_path)\n  {}\n\
         {shorten}. This fails here on purpose: bind() would otherwise return \
         ENAMETOOLONG and surface as an unrelated-looking readiness or channel error.",
        longest.display()
    );
    Ok(())
}

/// Directory for snapshot data
pub fn snapshot_dir() -> PathBuf {
    data_dir().join("snapshots")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_dir::{Place, RuntimeDir};
    use std::path::Path;

    /// A 32-hex vm_id, the real shape.
    const VM_ID: &str = "vm-1036ea9415214256aff023d3e28646a9";

    /// A bucket's width in a path (two hex digits); only lengths are measured with it.
    const BUCKET: &str = "00";

    /// The runtime directory a data directory has in the store's own place
    /// (`<data_dir>/run/boot-<16>`).
    fn on_store(data_dir: &Path) -> RuntimeDir {
        RuntimeDir {
            dir: data_dir
                .join(crate::runtime_dir::STORE_PLACE)
                .join("boot-0123456789abcdef"),
            place: Place::Store,
            followed: false,
        }
    }

    /// A data directory as deep as the container lane's (`/mnt/fcvm-btrfs/container/<8>`) has
    /// room in the store's own place for every socket a VM binds, as it had when the sockets
    /// were in the VM's disk directory (106 bytes there).
    ///
    /// RED ON THE PREVIOUS TREE: `<data>/runtime/boot-<16>/vm/<16>/vsock.sock_inode_tables`
    /// was 108 bytes, one over the limit, and test_reclaim's launches failed on it. With the
    /// bucket (`vm/<2>/<12>`, #2457) the path is 103 bytes: 4 bytes of room, where a bucket
    /// on the 16 digits would have taken the last byte there was.
    #[test]
    fn the_stores_own_place_fits_every_socket_under_a_container_lanes_data_directory() {
        let data = Path::new("/mnt/fcvm-btrfs/container/0a1b2c3d");
        check_socket_path_budget_under(&on_store(data), VM_ID)
            .expect("the store's own place under a container lane's data directory");
        let longest = vm_runtime_dir_under(&on_store(data).dir, VM_ID)
            .join(LONGEST_SOCKET_NAME)
            .display()
            .to_string();
        assert!(
            longest.len() <= SUN_PATH_MAX - 4,
            "{} bytes leaves under 4 bytes of room: {longest}",
            longest.len()
        );
    }

    /// Every socket a VM's runtime directory can hold is no longer than the name the budget
    /// measures ([`LONGEST_SOCKET_NAME`]), so a runtime directory the budget accepts has room
    /// for each of them. The names come from the code, not a list here: every socket file
    /// name written as a literal in the crate's non-test source (the vsock base, the VMM's API
    /// socket, the memory server's private socket, the inode-table socket), the vsock base
    /// with each host-side vsock port the crate declares (`VSOCK_*PORT*` constants), and with
    /// the highest volume port (`VSOCK_VOLUME_PORT_BASE` and 9999 volumes). A name bound
    /// somewhere else only makes this stricter.
    #[test]
    fn every_socket_of_a_vm_runtime_directory_is_within_the_budgets_name() {
        let literal =
            regex::Regex::new(r#""((?:[A-Za-z0-9_.-]*/)*([A-Za-z0-9_-]+\.sock[A-Za-z0-9_]*))""#)
                .unwrap();
        let port =
            regex::Regex::new(r"const (VSOCK_[A-Z_]*PORT[A-Z_]*): u32 = ([0-9_]+);").unwrap();
        let mut names = std::collections::BTreeSet::new();
        let mut ports = std::collections::BTreeMap::new();
        let mut files = vec![std::path::PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src"
        ))];
        let mut read = 0;
        while let Some(path) = files.pop() {
            if path.is_dir() {
                files.extend(
                    std::fs::read_dir(&path)
                        .unwrap()
                        .map(|entry| entry.unwrap().path()),
                );
                continue;
            }
            let test_file = path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().ends_with("tests.rs"));
            if path.extension().is_none_or(|ext| ext != "rs") || test_file {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            // The non-test source: up to the file's test module.
            let code = text.split("#[cfg(test)]\nmod ").next().unwrap();
            read += 1;
            for found in literal.captures_iter(code) {
                names.insert(found[2].to_string());
            }
            for found in port.captures_iter(code) {
                ports.insert(
                    found[1].to_string(),
                    found[2].replace('_', "").parse::<u32>().unwrap(),
                );
            }
        }
        assert!(
            read > 50,
            "read {read} source files: the walk did not find the crate"
        );
        for required in [
            "vsock.sock",
            "firecracker.sock",
            crate::uffd::PRIVATE_SOCKET_NAME,
        ] {
            assert!(
                names.contains(required),
                "{required} is not among the source's socket names: {names:?}"
            );
        }
        let volume_base = *ports
            .get("VSOCK_VOLUME_PORT_BASE")
            .expect("the volume port base is declared");
        assert!(ports.len() >= 6, "found only {ports:?}");
        for number in ports.values().copied().chain([volume_base + 9999]) {
            names.insert(format!("vsock.sock_{number}"));
        }
        for name in &names {
            assert!(
                name.len() <= LONGEST_SOCKET_NAME.len(),
                "{name} is longer than the {LONGEST_SOCKET_NAME} the socket budget measures"
            );
        }
    }

    /// The exact data directory that broke the nested L2 launch on 2026-08-16, holding its
    /// runtime directory. The error names the data directory as the setting to shorten.
    #[test]
    fn a_runtime_dir_that_overflows_sun_path_is_rejected() {
        let too_deep =
            Path::new("/mnt/fcvm-btrfs/nested-data/9db69791-596f-4f92-9717-44208140b129");
        let runtime = on_store(too_deep);
        let error = check_socket_path_budget_under(&runtime, VM_ID)
            .expect_err("a socket path past sun_path must be refused, not bound");
        let text = error.to_string();
        let length = format!(
            "{}/vm/{BUCKET}/1036ea941521/{LONGEST_SOCKET_NAME}",
            runtime.dir.display()
        )
        .len();
        assert!(length > SUN_PATH_MAX, "test set-up is wrong: {length}");
        assert!(
            text.contains("sun_path") && text.contains(&format!("{length} bytes")),
            "the error must name the limit AND the measured length, or the operator \
             is left with the same unattributable symptom this replaces: {text}"
        );
        assert!(
            text.contains("FCVM_DATA_DIR or paths.data_dir"),
            "a runtime directory in the store's place is shortened through the data \
             directory: {text}"
        );
    }

    /// A runtime directory under a named base is shortened through that base, and the
    /// error says so.
    #[test]
    fn a_named_base_that_overflows_names_the_runtime_dir_setting() {
        let base = format!("/{}", "b".repeat(80));
        let runtime = RuntimeDir {
            dir: Path::new(&base)
                .join("0123456789abcdef")
                .join("boot-0123456789abcdef"),
            place: Place::Named,
            followed: false,
        };
        let text = check_socket_path_budget_under(&runtime, VM_ID)
            .expect_err("past sun_path")
            .to_string();
        assert!(
            text.contains("FCVM_RUNTIME_DIR or paths.runtime_dir")
                && !text.contains("FCVM_DATA_DIR"),
            "{text}"
        );
    }

    /// The shortened nested data directory still fits with its runtime directory in it.
    #[test]
    fn the_shortened_nested_data_dir_fits() {
        check_socket_path_budget_under(&on_store(Path::new("/mnt/fcvm-btrfs/nd/9db69791")), VM_ID)
            .expect("the shortened nested data directory must be accepted");
    }

    /// The default layouts must have room, or every VM would fail to start: the store's
    /// place in the default data directory, and `/run/fcvm-<uid>` for the widest uid.
    #[test]
    fn the_default_runtime_dirs_fit() {
        check_socket_path_budget_under(&on_store(Path::new("/mnt/fcvm-btrfs")), VM_ID)
            .expect("the default data dir must leave room for VM sockets");
        let run = RuntimeDir {
            dir: Path::new("/run/fcvm-4294967295/0123456789abcdef/boot-0123456789abcdef")
                .to_path_buf(),
            place: Place::Run,
            followed: false,
        };
        check_socket_path_budget_under(&run, VM_ID)
            .expect("/run/fcvm-<uid> must leave room for VM sockets");
    }

    /// Every socket fcvm binds in a VM's runtime directory must fit the name the budget reserves.
    /// The portable-volume inode table socket (`vsock.sock_inode_tables`) is the longest.
    #[test]
    fn the_budget_covers_the_inode_table_socket() {
        let name = crate::volume::inode_table_socket_path(Path::new("vsock.sock"));
        assert!(
            name.as_os_str().len() <= LONGEST_SOCKET_NAME.len(),
            "{} is longer than the {LONGEST_SOCKET_NAME} the budget reserves",
            name.display()
        );
    }

    /// Exactly at the limit is allowed; one byte over is not. Pins the
    /// boundary, so an off-by-one cannot creep in unnoticed.
    #[test]
    fn the_boundary_is_exact() {
        let suffix_len = format!("/vm/{BUCKET}/1036ea941521/{LONGEST_SOCKET_NAME}").len();
        let named = |dir: String| RuntimeDir {
            dir: PathBuf::from(dir),
            place: Place::Named,
            followed: false,
        };
        let at_limit = "/".repeat(SUN_PATH_MAX - suffix_len);
        assert_eq!(
            at_limit.len() + suffix_len,
            SUN_PATH_MAX,
            "test set-up is wrong"
        );
        check_socket_path_budget_under(&named(at_limit.clone()), VM_ID)
            .expect("a path of exactly SUN_PATH_MAX bytes must be accepted");

        let over = format!("{at_limit}x");
        check_socket_path_budget_under(&named(over), VM_ID)
            .expect_err("one byte over SUN_PATH_MAX must be refused");
    }

    /// A VM's disk directory is in the bucket its id gives, two hex digits, the same for
    /// the same id every time (a restore finds a snapshot's source directory from the id).
    #[test]
    fn a_disk_directory_is_in_the_bucket_of_its_id() {
        let dir = vm_disk_dir_under(Path::new("/srv/store"), VM_ID);
        let bucket = vm_bucket(VM_ID);
        assert_eq!(
            dir,
            Path::new("/srv/store/vm-disks").join(&bucket).join(VM_ID)
        );
        assert!(is_vm_bucket(&bucket), "{bucket}");
        assert_eq!(vm_bucket(VM_ID), bucket);
        let buckets: std::collections::BTreeSet<String> = (0..4096)
            .map(|index| vm_bucket(&format!("vm-{index:032x}")))
            .collect();
        assert_eq!(
            buckets.len(),
            256,
            "4096 ids reach every one of the 256 buckets"
        );
        for name in [VM_ID, "a", "abc", "AB", "0g", ".ab"] {
            assert!(!is_vm_bucket(name), "{name} is not a bucket's name");
        }
    }

    /// A start whose runtime directory exists already (another VM's: the same bucket and the
    /// same 12 digits) fails, and its owner record must not name that directory, or the next
    /// sweep removes the running VM's sockets (#2500).
    ///
    /// RED ON THE PREVIOUS TREE: the record stayed, and completing the second owner removed
    /// the first VM's directory.
    #[tokio::test]
    async fn a_start_refused_for_an_existing_runtime_directory_leaves_no_record_of_it() {
        let first = format!("vm-{}{}", "5f0c2a7e9d41", "0".repeat(20));
        let second = (0u32..)
            .map(|n| format!("vm-{}{n:020x}", "5f0c2a7e9d41"))
            .find(|id| id != &first && vm_bucket(id) == vm_bucket(&first))
            .unwrap();
        assert_eq!(vm_runtime_dir(&first), vm_runtime_dir(&second));
        let running = create_vm_runtime_dir(&first).await.unwrap();
        std::fs::write(running.runtime.join("api.sock"), b"").unwrap();

        let owner = crate::reclaim::Owner::begin_vm(&second).unwrap();
        let dirs = VmDirs::for_start(&second).unwrap();
        owner
            .record(crate::reclaim::Resource::RuntimeDir {
                path: dirs.runtime.clone(),
            })
            .unwrap();
        create_vm_runtime_dir(&second)
            .await
            .expect_err("the directory is the first VM's");
        owner.complete().await.unwrap();

        assert!(
            running.runtime.join("api.sock").exists(),
            "the refused start's record removed the running VM's directory"
        );
        let _ = std::fs::remove_dir_all(&running.runtime);
        let _ = std::fs::remove_dir_all(&running.disk);
        let _ = std::fs::remove_dir_all(vm_disk_dir(&second));
    }

    /// A VM's runtime directory is `<runtime>/vm/<bucket>/` and the first 12 hex digits of its
    /// id: the bucket is the VM's own ([`vm_bucket`]), so the directories of the VMs of a
    /// store are spread over 256 directories and not made in one (#2457).
    #[test]
    fn a_runtime_directory_is_in_its_vms_bucket_of_the_vm_directory() {
        let runtime = Path::new("/run/fcvm-1000/0123456789abcdef/boot-0123456789abcdef");
        assert_eq!(
            vm_runtime_dir_under(runtime, VM_ID),
            runtime
                .join("vm")
                .join(vm_bucket(VM_ID))
                .join("1036ea941521")
        );
        // Shorter ids, as tests give, keep what they have.
        assert_eq!(
            vm_runtime_dir_under(runtime, "vm-abc123"),
            runtime
                .join("vm")
                .join(vm_bucket("vm-abc123"))
                .join("abc123")
        );
        // Ids spread over the buckets.
        let buckets: std::collections::BTreeSet<_> = (0..64)
            .map(|n| vm_bucket(&format!("vm-{n:032x}")))
            .collect();
        assert!(buckets.len() > 32, "{} buckets for 64 ids", buckets.len());
        assert_ne!(
            vm_runtime_dir_under(runtime, VM_ID),
            vm_disk_dir_under(Path::new("/srv/store"), VM_ID)
        );
        // An empty id never names the `vm` directory itself.
        assert_ne!(vm_runtime_dir_under(runtime, ""), runtime.join("vm"));
    }
}

#[cfg(test)]
mod ensure_dir_tests {
    use super::*;

    /// A directory that exists is looked up and nothing is made; a missing one is made with
    /// its missing parents; a file in the way is an error.
    #[test]
    fn ensure_dir_makes_only_what_is_missing() {
        let root = tempfile::tempdir().unwrap();
        let deep = root.path().join("a/b/c");
        ensure_dir(&deep).unwrap();
        assert!(deep.is_dir());
        ensure_dir(&deep).unwrap();
        let file = root.path().join("f");
        std::fs::write(&file, b"").unwrap();
        assert!(ensure_dir(&file).is_err());
    }

    /// The modules a start, a restore and their teardown run through make directories only
    /// with [`ensure_dir`]: `create_dir_all` makes the mkdir before it looks, and a mkdir of
    /// a directory that exists takes its parent's lock for writing. Test modules are not
    /// checked (everything from a file's `#[cfg(test)] mod` on).
    #[test]
    fn the_start_path_makes_directories_only_through_ensure_dir() {
        let sources = [
            (
                "commands/podman/image.rs",
                include_str!("commands/podman/image.rs"),
            ),
            (
                "commands/podman/mod.rs",
                include_str!("commands/podman/mod.rs"),
            ),
            (
                "commands/podman/snapshot.rs",
                include_str!("commands/podman/snapshot.rs"),
            ),
            (
                "commands/podman/vm_config.rs",
                include_str!("commands/podman/vm_config.rs"),
            ),
            ("commands/snapshot.rs", include_str!("commands/snapshot.rs")),
            ("commands/common.rs", include_str!("commands/common.rs")),
            ("commands/vm.rs", include_str!("commands/vm.rs")),
            ("storage/disk.rs", include_str!("storage/disk.rs")),
            ("storage/disk_dir.rs", include_str!("storage/disk_dir.rs")),
            (
                "storage/hugepage_spares.rs",
                include_str!("storage/hugepage_spares.rs"),
            ),
            (
                "storage/pmem_store.rs",
                include_str!("storage/pmem_store.rs"),
            ),
            ("storage/snapshot.rs", include_str!("storage/snapshot.rs")),
            ("network/mod.rs", include_str!("network/mod.rs")),
            ("network/routed.rs", include_str!("network/routed.rs")),
            ("network/pasta.rs", include_str!("network/pasta.rs")),
            ("store_buckets.rs", include_str!("store_buckets.rs")),
            ("reclaim.rs", include_str!("reclaim.rs")),
            ("state/manager.rs", include_str!("state/manager.rs")),
            ("state/held.rs", include_str!("state/held.rs")),
            ("runtime_dir.rs", include_str!("runtime_dir.rs")),
            ("uffd/server.rs", include_str!("uffd/server.rs")),
            ("utils.rs", include_str!("utils.rs")),
        ];
        let mut found = Vec::new();
        for (file, source) in sources {
            let code = source
                .find("#[cfg(test)]\nmod ")
                .map_or(source, |at| &source[..at]);
            for (number, line) in code.lines().enumerate() {
                if line.contains("create_dir_all(") && !line.trim_start().starts_with("//") {
                    found.push(format!("src/{file}:{}: {}", number + 1, line.trim()));
                }
            }
        }
        assert!(
            found.is_empty(),
            "create_dir_all on the start path (use paths::ensure_dir):\n{}",
            found.join("\n")
        );
    }
}

#[cfg(test)]
mod data_dir_override_tests {
    use super::*;

    /// `fcvm fleet` initialises with [`init_with_defaults`], which ignored FCVM_DATA_DIR
    /// (#2471), so a `--out` inside it was made with a plain mkdir.
    #[test]
    fn the_default_paths_follow_fcvm_data_dir() {
        assert_eq!(
            default_data_dir_from(Some("/mnt/other/data".into())),
            PathBuf::from("/mnt/other/data")
        );
        assert_eq!(default_data_dir_from(None), PathBuf::from(DEFAULT_BASE_DIR));
    }

    /// A `..` in the data directory is refused: `ensure_dir` of `<root>/data/..` is not
    /// recognised as the data directory's parent, so the data directory was made by a plain
    /// mkdir, empty (#2471).
    #[test]
    #[should_panic(expected = "holds a `..` component")]
    fn a_data_dir_with_a_parent_component_is_refused() {
        resolve_data_dir_from(Some("/mnt/root/data/../data".into()), "/mnt/store");
    }

    #[test]
    #[should_panic(expected = "holds a `..` component")]
    fn a_configured_data_dir_with_a_parent_component_is_refused() {
        resolve_data_dir_from(None, "/mnt/root/../store");
    }

    #[test]
    fn fcvm_data_dir_overrides_the_configured_data_dir() {
        assert_eq!(
            resolve_data_dir_from(Some("/mnt/store/container".into()), "/mnt/store"),
            PathBuf::from("/mnt/store/container")
        );
        assert_eq!(
            resolve_data_dir_from(None, "/mnt/store"),
            PathBuf::from("/mnt/store")
        );
    }

    /// A relative FCVM_DATA_DIR or paths value is taken against the working directory, so
    /// what a run records under its data directory names that directory from any other
    /// working directory too (#1918).
    #[test]
    fn a_relative_data_or_assets_dir_is_made_absolute() {
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            resolve_data_dir_from(Some("relative/data".into()), "/mnt/store"),
            cwd.join("relative/data")
        );
        assert_eq!(
            resolve_data_dir_from(None, "relative/configured"),
            cwd.join("relative/configured")
        );
        assert_eq!(
            resolve_assets_dir("relative/assets"),
            cwd.join("relative/assets")
        );
    }

    /// `fcvm setup` must take its data dir through the same override as every other
    /// command. When it read the configured data_dir directly, setup in CI's rootless
    /// container (FCVM_DATA_DIR=<store>/container) wrote root's owner records into the host's
    /// `<store>/reclaim/0` as host uid 1000, and the next host-root job on that runner
    /// refused the directory (and the reverse, as uid 65534).
    #[test]
    fn setup_initializes_paths_through_the_data_dir_override() {
        let setup = include_str!("commands/setup.rs");
        assert!(
            setup.contains("paths::init_from_loaded_config(&config)"),
            "fcvm setup does not initialize its paths through init_from_loaded_config"
        );
        assert!(
            !setup.contains("init_with_paths(&config.paths.data_dir"),
            "fcvm setup reads the configured data_dir past FCVM_DATA_DIR"
        );
    }
}

#[cfg(test)]
mod data_dir_creation_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn data_root(data: &Path) -> StoreRoots<'_> {
        StoreRoots {
            data: Some(data),
            assets: None,
        }
    }

    /// The data directory keeps the umask's bits, as it did when made with a mkdir; only the
    /// shared directory inside it gets an exact mode. A chmod of the outer directory would
    /// make it 0777 under umask 0022.
    #[test]
    fn a_data_directory_made_holding_an_entry_keeps_the_umask() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let old = nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o027));
        let made = ensure_data_dir(&data);
        nix::sys::stat::umask(old);
        made.unwrap();
        assert_eq!(
            std::fs::metadata(&data).unwrap().permissions().mode() & 0o7777,
            0o750
        );
        assert_eq!(
            std::fs::metadata(data.join("reclaim"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o1777
        );
    }

    /// A umask that clears owner-read still gets the shared directory its exact mode.
    #[test]
    fn make_dir_holding_sets_the_exact_mode_under_a_umask_that_clears_owner_read() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let old = nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o477));
        let made = ensure_data_dir(&data);
        nix::sys::stat::umask(old);
        made.unwrap();
        assert_eq!(
            std::fs::metadata(data.join("reclaim"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o1777
        );
    }

    /// Swaps the directory a maker just made for a symlink to `target`.
    fn swap_in_symlink_to(root: &Path, target: &Path) {
        let (root, target) = (root.to_path_buf(), target.to_path_buf());
        tests_seam::HOOKS
            .lock()
            .unwrap()
            .push(Box::new(move |made| {
                if made.starts_with(&root) {
                    std::fs::remove_dir(made).unwrap();
                    std::os::unix::fs::symlink(&target, made).unwrap();
                }
            }));
    }

    /// The mode of a directory made inside a missing data directory is set through a
    /// descriptor. A symlink put where the directory was made, between the mkdir and the mode
    /// change, must not have its target chmodded (#2471).
    #[test]
    fn make_dir_holding_does_not_chmod_through_a_symlink_swapped_in_after_the_mkdir() {
        let root = tempfile::tempdir().unwrap();
        let victim = root.path().join("victim");
        std::fs::create_dir(&victim).unwrap();
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mine = root.path().join("mine");
        std::fs::create_dir(&mine).unwrap();
        swap_in_symlink_to(&mine, &victim);
        let result = make_dir_holding(&mine.join("data"), "reclaim", 0o1777, 0o777);
        assert!(result.is_err(), "the swapped entry must be refused");
        assert_eq!(
            std::fs::metadata(&victim).unwrap().permissions().mode() & 0o7777,
            0o700
        );
        assert!(!mine.join("data").exists(), "nothing is published");
    }

    /// Every way fcvm makes a missing data directory reaches the staged rename of
    /// [`make_dir_holding`] with the data directory still absent, so no caller shows it empty
    /// in between; and it ends holding its shared directory with nothing staged beside it.
    /// Each caller is stopped at the `paths.dir_holding.pre_rename` failpoint, parked, so
    /// the check runs at the same point every time.
    #[test]
    fn every_maker_of_the_data_directory_publishes_it_holding_an_entry() {
        type Make = fn(&Path) -> anyhow::Result<()>;
        let callers: &[(&str, &str, Make)] = &[
            ("ensure_dir of the data directory", "reclaim", |data| {
                Ok(ensure_dir_for(data, data_root(data), 0o777)?)
            }),
            ("ensure_dir of a vm-disks bucket", "reclaim", |data| {
                Ok(ensure_dir_for(
                    &data.join("vm-disks").join("ab"),
                    data_root(data),
                    0o777,
                )?)
            }),
            ("ensure_dir of the snapshots", "reclaim", |data| {
                Ok(ensure_dir_for(
                    &data.join("snapshots"),
                    data_root(data),
                    0o777,
                )?)
            }),
            (
                "ensure_dir of a store runtime directory",
                "reclaim",
                |data| {
                    Ok(ensure_dir_for(
                        &data.join("run").join("boot-0"),
                        data_root(data),
                        0o777,
                    )?)
                },
            ),
            (
                "ensure_dir_mode of a --memory-dir under it",
                "reclaim",
                |data| {
                    Ok(ensure_dir_for(
                        &data.join("memory"),
                        data_root(data),
                        0o700,
                    )?)
                },
            ),
            ("ensure_data_dir (runtime_dir::bind)", "reclaim", |data| {
                Ok(ensure_data_dir(data)?)
            }),
            ("reclaim::owner_dir_in", "reclaim", |data| {
                crate::reclaim::owner_dir_in(data).map(drop)
            }),
            (
                "reclaim::owner_dir_under, another area",
                "cgroup-sweep",
                |data| crate::reclaim::owner_dir_under(data, "cgroup-sweep").map(drop),
            ),
            ("PmemStore::open", "reclaim", |data| {
                crate::storage::pmem_store::PmemStore::open(data).map(drop)
            }),
        ];

        let park = tempfile::tempdir().unwrap();
        failpoint::arm_from_str(&format!(
            "paths.dir_holding.pre_rename:park:{}",
            park.path().display()
        ));
        let reached = |seq: usize| {
            std::fs::read_dir(park.path())
                .unwrap()
                .next()
                .map(|entry| entry.unwrap().path().join(format!("{seq:06}.reached")))
                .filter(|path| path.exists())
        };
        for (seq, (caller, holds, make)) in callers.iter().enumerate() {
            let root = tempfile::tempdir().unwrap();
            let data = root.path().join("data");
            let (done, result) = std::sync::mpsc::channel();
            let (thread_data, make) = (data.clone(), *make);
            std::thread::spawn(move || {
                let _ = done.send(make(&thread_data).map_err(|e| format!("{e:#}")));
            });
            let guard = std::time::Instant::now() + std::time::Duration::from_secs(120);
            let stop = loop {
                if let Some(stop) = reached(seq) {
                    break stop;
                }
                if let Ok(made) = result.try_recv() {
                    panic!(
                        "{caller} made the data directory without the staged rename \
                         ({made:?})"
                    );
                }
                assert!(std::time::Instant::now() < guard, "{caller} never finished");
                std::thread::sleep(std::time::Duration::from_millis(5));
            };
            assert!(
                !data.exists(),
                "{caller}: the data directory was visible before it held anything"
            );
            std::fs::write(stop.with_extension("go"), b"").unwrap();
            let made = result
                .recv_timeout(std::time::Duration::from_secs(120))
                .unwrap_or_else(|e| panic!("{caller} did not finish once let go: {e}"));
            assert_eq!(made, Ok(()), "{caller}");
            let mode = std::fs::metadata(data.join(holds))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o7777, 0o1777, "{caller}: {holds}");
            let beside: Vec<_> = std::fs::read_dir(root.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(beside, ["data"], "{caller}");
        }
    }

    /// A directory that is not the data directory is made as before, with nothing in it.
    #[test]
    fn ensure_dir_puts_nothing_in_other_directories() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let other = root.path().join("other").join("deeper");
        ensure_dir_for(&other, data_root(&data), 0o777).unwrap();
        assert_eq!(std::fs::read_dir(&other).unwrap().count(), 0);
        assert_eq!(
            std::fs::read_dir(root.path().join("other"))
                .unwrap()
                .count(),
            1
        );
        assert!(!data.exists());
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// A data directory that is a symlink to a directory is used through the link. The
    /// link's parent is not writable here, so making anything beside the link fails.
    #[test]
    fn a_data_directory_reached_through_a_symlink_is_used_as_it_is() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let fixed = root.path().join("fixed");
        std::fs::create_dir(&fixed).unwrap();
        let link = fixed.join("data");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        std::fs::set_permissions(&fixed, std::fs::Permissions::from_mode(0o555)).unwrap();
        let made = (
            ensure_data_dir(&link).map_err(|e| e.to_string()),
            crate::reclaim::owner_dir_in(&link).map_err(|e| format!("{e:#}")),
            crate::reclaim::owner_dir_under(&link, "cgroup-sweep").map_err(|e| format!("{e:#}")),
        );
        std::fs::set_permissions(&fixed, std::fs::Permissions::from_mode(0o755)).unwrap();
        made.0.unwrap();
        made.1.unwrap();
        made.2.unwrap();
        assert_eq!(names_in(&target), ["cgroup-sweep", "reclaim"]);
        assert_eq!(names_in(&fixed), ["data"]);
    }

    /// The staged name does not grow with the data directory's name, so a name as long as
    /// the filesystem allows can still be made.
    #[test]
    fn a_data_directory_with_the_longest_name_is_made() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("d".repeat(255));
        ensure_data_dir(&data).unwrap();
        assert_eq!(names_in(&data), ["reclaim"]);
        assert_eq!(names_in(root.path()), ["d".repeat(255)]);
    }

    /// A data directory that is a missing parent of a directory made with a mode gets that
    /// mode, as every directory `ensure_dir_mode` makes does.
    #[test]
    fn a_data_directory_made_as_a_parent_takes_the_requested_mode() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        ensure_dir_for(&data.join("memory"), data_root(&data), 0o700).unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode(&data) & 0o077, 0, "data is {:o}", mode(&data));
        assert_eq!(mode(&data.join("memory")) & 0o077, 0);
        assert_eq!(mode(&data.join("reclaim")), 0o1777);
    }

    /// A data directory given as a path ending in `..` names a directory once the
    /// components before the `..` exist, so they are made.
    #[test]
    fn a_data_directory_ending_in_dot_dot_has_its_components_made() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("missing").join("..");
        ensure_data_dir(&data).unwrap();
        assert!(root.path().join("missing").is_dir());
        assert!(data.is_dir());
    }

    /// A data directory that is something other than a directory (a file, a dangling
    /// symlink) is an error, and the staged copy is removed.
    #[test]
    fn a_data_directory_that_is_not_a_directory_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("file");
        std::fs::write(&file, b"").unwrap();
        let dangling = root.path().join("dangling");
        std::os::unix::fs::symlink(root.path().join("nowhere"), &dangling).unwrap();
        for data in [&file, &dangling] {
            let error = ensure_data_dir(data).expect_err(&data.display().to_string());
            assert!(
                error.to_string().contains("is not a directory"),
                "{}: {error}",
                data.display()
            );
            let error = ensure_dir_for(data, data_root(data), 0o777).expect_err("ensure_dir");
            assert!(error.to_string().contains("is not a directory"), "{error}");
        }
        assert_eq!(names_in(root.path()), ["dangling", "file"]);
    }

    /// Where the filesystem has no subvolumes the store is a directory, and the call says why
    /// (the ioctl's own error), so a host's kind of store can be told from its log.
    #[test]
    fn a_data_subvolume_where_there_are_none_is_a_directory_that_says_why() {
        let root = tempfile::tempdir_in("/dev/shm").unwrap();
        let store = root.path().join("store");
        match ensure_data_subvolume(&store).unwrap() {
            DataDirKind::NewDirectory {
                fallback: Some(error),
            } => assert_eq!(error.raw_os_error(), Some(libc::ENOTTY), "{error}"),
            other => panic!("expected a new directory with its error, got {other:?}"),
        }
        assert!(store.join(crate::reclaim::AREA).is_dir());
        assert_eq!(names_in(root.path()), ["store"]);
        assert!(matches!(
            ensure_data_subvolume(&store).unwrap(),
            DataDirKind::ExistingDirectory
        ));
        // A data directory that asked for no subvolume has no fallback to explain.
        let plain = root.path().join("plain");
        assert!(matches!(
            make_holding(&plain, crate::reclaim::AREA, 0o1777, 0o777, false).unwrap(),
            DataDirKind::NewDirectory { fallback: None }
        ));
    }

    /// On btrfs each of the answers is given: a new subvolume, the same one found again, and a
    /// directory that was already there (left as it is).
    #[test]
    fn a_data_subvolume_says_what_it_made_or_found_on_btrfs() {
        let dir = crate::storage::disk::btrfs_tempdir();
        let store = dir.path().join("store");
        assert!(matches!(
            ensure_data_subvolume(&store).unwrap(),
            DataDirKind::NewSubvolume
        ));
        assert!(crate::storage::disk::is_btrfs_subvolume(&store));
        assert!(matches!(
            ensure_data_subvolume(&store).unwrap(),
            DataDirKind::ExistingSubvolume
        ));
        let old = dir.path().join("old");
        std::fs::create_dir(&old).unwrap();
        assert!(matches!(
            ensure_data_subvolume(&old).unwrap(),
            DataDirKind::ExistingDirectory
        ));
        assert!(!crate::storage::disk::is_btrfs_subvolume(&old));
    }

    /// A subvolume staged and then refused its rename is removed, and nothing is left beside
    /// the data directory.
    #[test]
    fn a_staged_subvolume_is_removed_when_the_data_directory_is_refused() {
        let dir = crate::storage::disk::btrfs_tempdir();
        let dangling = dir.path().join("dangling");
        std::os::unix::fs::symlink(dir.path().join("nowhere"), &dangling).unwrap();
        let error = ensure_data_subvolume(&dangling).expect_err("a dangling symlink");
        assert!(error.to_string().contains("is not a directory"), "{error}");
        assert_eq!(names_in(dir.path()), ["dangling"]);
    }

    /// The subvolume is made through the descriptor of the parent that the rest works on, so a
    /// parent path swapped for another directory after it was opened is not where it lands.
    #[test]
    fn the_subvolume_is_made_in_the_opened_parent_not_where_its_path_leads_now() {
        use std::os::fd::AsFd;
        let dir = crate::storage::disk::btrfs_tempdir();
        let (here, there) = (dir.path().join("here"), dir.path().join("there"));
        std::fs::create_dir(&here).unwrap();
        std::fs::create_dir(&there).unwrap();
        let opened = std::fs::File::open(&here).unwrap();
        std::fs::rename(&here, dir.path().join("moved")).unwrap();
        std::os::unix::fs::symlink(&there, &here).unwrap();
        crate::storage::disk::create_subvolume_at(opened.as_fd(), std::ffi::OsStr::new("sub"))
            .unwrap();
        assert!(crate::storage::disk::is_btrfs_subvolume(
            &dir.path().join("moved/sub")
        ));
        assert!(!there.join("sub").exists());
    }

    /// A relative path that names the data directory reaches the staged rename too. The
    /// path is relative to the working directory the test starts in, which it does not
    /// change: the working directory is shared by every test thread under `cargo test`.
    #[test]
    fn a_relative_path_to_the_data_directory_is_made_holding_an_entry() {
        // Under the build output, which the working directory (the crate) holds and git
        // ignores.
        let root = tempfile::tempdir_in("target").unwrap();
        let relative = Path::new("target").join(root.path().file_name().unwrap());
        let data = std::env::current_dir()
            .unwrap()
            .join(&relative)
            .join("data");
        ensure_dir_for(
            &relative.join("data").join("output"),
            data_root(&data),
            0o777,
        )
        .unwrap();
        assert_eq!(names_in(&data), ["output", "reclaim"]);
    }
}

/// Root in a store that another user owns (#2904).
#[cfg(all(test, feature = "privileged-tests"))]
mod store_owner_tests {
    use super::*;
    use std::os::unix::fs::{chown, symlink, MetadataExt, PermissionsExt};

    const OWNER: u32 = 54321;

    fn entries(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect()
    }

    fn uid(path: &Path) -> u32 {
        std::fs::symlink_metadata(path).unwrap().uid()
    }

    /// Every maker of a directory directly in the data or the assets directory, each run by
    /// root as the first in a store that another user owns, leaves only directories the
    /// owner can write: the owner's, or shared by every user as /tmp is (mode 1777). RED
    /// BEFORE THE FIX: `snapshots/`, the asset stores and `pmem/` were root's 0755.
    ///
    /// The makers run in a child, this test again: the paths they use are the process's, and
    /// its environment is set there and not in this process.
    #[test]
    fn root_first_in_an_owners_store_leaves_every_shared_directory_the_owners() {
        const CHILD: &str = "FCVM_TEST_STORE_OWNER_ROOT";
        const RAN: &str = "every maker ran";
        let Some(root) = std::env::var_os(CHILD).map(PathBuf::from) else {
            let root = tempfile::tempdir().unwrap();
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "paths::store_owner_tests::root_first_in_an_owners_store_leaves_every_shared_directory_the_owners",
                    "--nocapture",
                ])
                .env(CHILD, root.path())
                // Under sudo the pmem store is the invoker's, which is another rule than this.
                .env_remove("SUDO_USER")
                // Not /run/fcvm-<OWNER>, which would outlive the test.
                .env("FCVM_RUNTIME_DIR", root.path().join("runtime"))
                .output()
                .unwrap();
            let (stdout, stderr) = (
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
            // A name that matches no test exits 0 with nothing run.
            assert!(
                out.status.success() && stdout.contains(RAN),
                "{}:\n{stdout}\n{stderr}",
                out.status
            );
            return;
        };
        std::fs::set_permissions(&root, PermissionsExt::from_mode(0o755)).unwrap();
        let (data, assets) = (root.join("data"), root.join("assets"));
        let owned = [&data, &assets];
        for dir in owned {
            std::fs::create_dir(dir).unwrap();
            chown(dir, Some(OWNER), Some(OWNER)).unwrap();
        }
        init_with_paths(&data, &assets);
        assert_eq!(data_dir(), data, "this test needs a process of its own");
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();

        type Make<'a> = Box<dyn Fn() -> anyhow::Result<()> + 'a>;
        let mut makers: Vec<(String, PathBuf, Make)> = Vec::new();
        let mut maker = |what: &str, made: PathBuf, make: Make<'static>| {
            makers.push((what.to_string(), made, make));
        };
        maker(
            "a run's, a serve's, an import's snapshots directory",
            snapshot_dir(),
            Box::new(|| Ok(ensure_dir(snapshot_dir())?)),
        );
        let handle = runtime.handle().clone();
        maker(
            "a create's staging directory",
            snapshot_dir(),
            Box::new(move || {
                handle.block_on(crate::storage::disk::create_dir_or_subvolume(
                    &snapshot_dir().join("tag.creating"),
                ))
            }),
        );
        let handle = runtime.handle().clone();
        maker(
            "a VM's disk directory",
            vm_disks_dir(),
            Box::new(move || handle.block_on(create_vm_disk_dir("vm-1")).map(drop)),
        );
        maker(
            "a held snapshot's ready disk",
            vm_disks_dir(),
            Box::new(|| {
                let owners = crate::reclaim::owner_dir()?;
                crate::storage::vm_disks::ReadyDisk::begin(
                    &data_dir(),
                    &owners,
                    uuid::Uuid::new_v4(),
                )
                .map(drop)
            }),
        );
        maker(
            "the pmem store",
            data.join("pmem"),
            Box::new(|| crate::storage::pmem_store::PmemStore::open(&data_dir()).map(drop)),
        );
        maker(
            "the runtime binding",
            data.join("state"),
            Box::new(|| bind_runtime_dir(crate::runtime_dir::Access::Write).map(drop)),
        );
        for store in [image_cache_dir(), cache_dir(), assets.join("version-cache")] {
            let dir = store.clone();
            maker(
                "an asset store",
                store,
                Box::new(move || Ok(ensure_dir(&dir)?)),
            );
        }
        for store in [
            "kernels",
            "rootfs",
            "initrd",
            "firecracker",
            "cloud-hypervisor",
        ] {
            let (store, handle) = (assets.join(store), runtime.handle().clone());
            let lock = store.join("x.lock");
            maker(
                "a locked asset store",
                store,
                Box::new(move || {
                    handle
                        .block_on(crate::setup::lock_store_dir(&lock, "test"))
                        .map(drop)
                }),
            );
        }

        let mut unusable = Vec::new();
        for (what, made, make) in &makers {
            for entry in owned.into_iter().flat_map(|dir| entries(dir)) {
                std::fs::remove_dir_all(entry).unwrap();
            }
            make().unwrap_or_else(|error| panic!("{what}: {error:#}"));
            assert!(made.is_dir(), "{what} made no {}", made.display());
            let mut found: Vec<_> = owned.into_iter().flat_map(|dir| entries(dir)).collect();
            if made.ends_with("pmem") {
                found.push(made.join("tmp"));
            }
            for entry in found {
                let meta = std::fs::symlink_metadata(&entry).unwrap();
                let owners = (meta.uid(), meta.gid(), meta.mode() & 0o700) == (OWNER, OWNER, 0o700);
                if !owners && (entry == *made || meta.mode() & 0o7777 != 0o1777) {
                    unusable.push(format!(
                        "{what}: {} is {}'s, mode {:o}",
                        entry.strip_prefix(&root).unwrap().display(),
                        meta.uid(),
                        meta.mode() & 0o7777
                    ));
                }
            }
        }
        assert!(
            unusable.is_empty(),
            "the owner cannot write in:\n{}",
            unusable.join("\n")
        );
        println!("{RAN}");
    }

    /// The owner of a store can own a directory above it too, and put a link to a directory of
    /// root's at the store's path right after root has read who owns the store. Nothing root
    /// makes there is then given to them: a store directory, a snapshot's lock, a file beside
    /// a generation, or a staged snapshot. RED BEFORE THE FIX: each was the owner's, in the
    /// directory the link names.
    #[test]
    fn a_store_swapped_after_its_owner_was_read_gives_nothing_of_roots_away() {
        use crate::storage::handover;
        type Make = fn(&Path) -> anyhow::Result<()>;
        let makers: [(&str, Make); 4] = [
            ("a store directory", |store| {
                let roots = StoreRoots {
                    data: Some(store),
                    assets: None,
                };
                Ok(ensure_dir_for(&store.join("snapshots"), roots, 0o777)?)
            }),
            ("a shared lock", |store| {
                Ok(crate::utils::open_shared_lock_file(&store.join("tag.lock")).map(drop)?)
            }),
            ("a file beside a generation", |store| {
                // Made through the link, which leads back to the store by the time it is handed.
                let (aside, victim) = (
                    store.with_extension("aside"),
                    store.with_extension("victim"),
                );
                std::fs::rename(store, &aside)?;
                symlink(&victim, store)?;
                let file = std::fs::File::create_new(store.join("set.tmp"))?;
                std::fs::remove_file(store)?;
                std::fs::rename(&aside, store)?;
                handover::hand_new_file(&file, &store.join("set.tmp"));
                Ok(())
            }),
            ("a staged snapshot", |store| {
                std::fs::create_dir(store.join("tag.creating"))?;
                handover::hand_staged_dir(&store.join("tag.creating"), &store.join("tag"))
            }),
        ];
        let mut given = Vec::new();
        for (what, make) in makers {
            let root = tempfile::tempdir().unwrap();
            let store = root.path().join("store");
            let victim = root.path().join("store.victim");
            std::fs::create_dir(&store).unwrap();
            chown(&store, Some(OWNER), Some(OWNER)).unwrap();
            std::fs::create_dir(&victim).unwrap();
            // What a staging directory of root's that the owner cannot reach would be.
            std::fs::create_dir(victim.join("tag.creating")).unwrap();
            let swapped = std::rc::Rc::new(std::cell::Cell::new(false));
            if what != "a file beside a generation" {
                let (store, victim, swapped) = (store.clone(), victim.clone(), swapped.clone());
                handover::owner_read_hook::set(move || {
                    std::fs::rename(&store, store.with_extension("aside")).unwrap();
                    symlink(&victim, &store).unwrap();
                    swapped.set(true);
                });
            } else {
                swapped.set(true);
            }
            let _ = make(&store);
            assert!(swapped.get(), "{what}: the store was not swapped");
            for entry in entries(&victim) {
                if uid(&entry) != 0 {
                    given.push(format!("{what}: {:?}", entry.file_name().unwrap()));
                }
            }
        }
        assert!(given.is_empty(), "given away: {given:#?}");
    }

    /// A file root made in the owner's store that has another name by the time it is handed
    /// stays root's: handing it would give away the other name's file too. RED BEFORE THE
    /// FIX: it was given to the owner under both names.
    #[test]
    fn a_new_file_with_another_name_stays_roots() {
        let root = tempfile::tempdir().unwrap();
        let store = root.path().join("store");
        std::fs::create_dir(&store).unwrap();
        chown(&store, Some(OWNER), Some(OWNER)).unwrap();
        let make = |name: &str| {
            let path = store.join(name);
            (std::fs::File::create_new(&path).unwrap(), path)
        };
        let (file, path) = make("linked.tmp");
        std::fs::hard_link(&path, root.path().join("other")).unwrap();
        crate::storage::handover::hand_new_file(&file, &path);
        assert_eq!(uid(&path), 0);
        // Control: without the other name it is handed.
        let (file, path) = make("alone.tmp");
        crate::storage::handover::hand_new_file(&file, &path);
        assert_eq!(uid(&path), OWNER);
    }

    /// Root gives away only what it makes for everyone: a `--memory-dir` in the store, a
    /// directory further down and a store that is root's stay root's, and a dangling link is
    /// refused.
    #[test]
    fn root_keeps_its_private_directories_and_gives_away_nothing_it_did_not_make() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        std::fs::create_dir(&data).unwrap();
        chown(&data, Some(OWNER), Some(OWNER)).unwrap();
        let roots = StoreRoots {
            data: Some(&data),
            assets: None,
        };
        ensure_dir_for(&data.join("memory"), roots, 0o700).unwrap();
        assert_eq!(uid(&data.join("memory")), 0);
        ensure_dir_for(&data.join("snapshots/deeper"), roots, 0o777).unwrap();
        assert_eq!(uid(&data.join("snapshots")), OWNER);
        assert_eq!(uid(&data.join("snapshots/deeper")), 0);

        symlink(root.path().join("nowhere"), data.join("dangling")).unwrap();
        ensure_dir_for(&data.join("dangling"), roots, 0o777).unwrap_err();
        assert!(!root.path().join("nowhere").exists());

        let roots_own = root.path().join("roots");
        std::fs::create_dir(&roots_own).unwrap();
        let roots = StoreRoots {
            data: Some(&roots_own),
            assets: None,
        };
        ensure_dir_for(&roots_own.join("snapshots"), roots, 0o777).unwrap();
        assert_eq!(uid(&roots_own.join("snapshots")), 0);
    }
}
