//! Host resources a killed fcvm leaves behind, and how the next fcvm takes them back.
//!
//! fcvm creates host resources that outlive its process unless teardown removes them: a
//! VM's two directories (its disk directory `vm-disks/<bucket>/<vm_id>` on the store, and its
//! runtime directory `<runtime>/vm/<v>` for sockets and markers, `crate::paths`), the
//! temporaries of an image export. A SIGKILL skips
//! teardown. The kernel ends the child processes (pdeathsig) and releases locks; every
//! other resource stays.
//!
//! An owner record makes each of them reclaimable. Its files live in an owner directory,
//! `<area>/reclaim/<euid>/<b>/`, where `<b>` is the bucket of the owner's id
//! (`crate::store_buckets`, 256 buckets, each made by the first launch that needs it), so that owners
//! beginning and completing together share each directory's lock with one start in 256.
//! There are two areas:
//!
//! - **This boot's runtime directory** (`crate::paths::runtime_dir`, a tmpfs under `/run`
//!   where root has made one): VM starts ([`Owner::begin_vm`]). Every record operation is a
//!   create, rename or unlink in the owner directory, and on the store each of those waited
//!   out the btrfs commit that every clone's subvolume snapshot forces. Measured per clone at
//!   512 starts in flight on an m8gd.metal-48xl: 452 ms p50 from the loaded snapshot
//!   configuration to the memory load with the records on the store, 67 ms on tmpfs. Such a
//!   record goes with the boot, so it names only what goes with the boot (kernel objects,
//!   directories in the runtime directory) and the VM's own disk directory, which the disk
//!   scan below finds without it; anything else is refused when it is recorded.
//! - **The store**, `<data_dir>/reclaim/`: every other owner ([`Owner::begin`]), whose files
//!   (temporaries, staging directories, memory files) outlive a reboot under names nothing
//!   can enumerate.
//!
//! | step | what the owner does |
//! |------|----------------------|
//! | [`Owner::begin`], [`Owner::begin_vm`] | creates `<id>.lock` and holds an exclusive flock on it until it completes or exits |
//! | [`record`] | adds the resource to `<id>.json` (written under a temporary name and renamed) before creating it |
//! | [`complete`] | at the end of teardown, undoes what is still recorded and deletes both files |
//!
//! The disk scan: after a reboot the runtime directory is empty, and the disk directory of a
//! VM the reboot killed (`vm-disks/<b>/<vm_id>` on the store) has no record. Once a boot, the
//! sweep lists this user's disk directories, then the records in every owner directory of
//! this user in both areas, and removes each listed disk directory no record names. A VM's
//! `<id>.lock` exists from before its disk directory is made until after it is removed (a
//! VM owner never discards its record), so a disk directory listed first and found without
//! a record second was either removed in between or belongs to a VM of an earlier boot; in
//! the other order a start between the two listings would lose its directory. A disk
//! directory is made with the uid of the process that made its owner directory, so this
//! user's disk directories can only have records in this user's owner directories, which it
//! can read; another user's are left to that user. An owner directory of this user that
//! cannot be read stops the scan with nothing removed. `.disk-scan-done` in this boot's
//! owner directory marks the scan done for the boot, and `.disk-scan-left` names the disk
//! directories it has not removed yet; an attempt that leaves work holds off the next for a
//! minute. The scan runs only in a runtime directory whose binding replaced the binding of
//! an earlier boot (`crate::runtime_dir::follows_an_earlier_boot`): a binding made with none
//! to replace may follow one removed by hand while VMs ran, whose records are in another
//! runtime directory (#2441). It is then left to the next boot.
//!
//! A command that does not start a VM (setup, an import) never binds the store. On a store
//! no command has bound in this boot it has no owner directory of this boot, and it scans
//! while it holds the store's binding lock shared and the binding is of an earlier boot
//! (`crate::runtime_dir::hold_unbound_since_an_earlier_boot`): every VM start binds the
//! store first, under that lock held exclusively, so none of this boot has a disk directory
//! during the two listings (#2439). On a store with no binding, or one bound in this boot,
//! it scans nothing.
//!
//! Root's owner directory in a boot directory of a user's place (`<data_dir>/run` with no
//! base) is one the user cannot remove when the user binds the store in a later boot, so
//! root's sweep removes earlier boots' directories in its places as the first writer does
//! (`crate::runtime_dir::remove_earlier_boots_as_root`, #2438).
//!
//! [`reclaim_abandoned`] is the sweep. It lists every bucket and takes every owner lock it
//! can without waiting, so its cost grows with the owners alive. The commands that need the
//! room a killed process left (setup, snapshot import and export) run it when they
//! start. A VM launch runs it through [`reclaim_abandoned_if_due`]: at most one launch
//! in each [`RECLAIM_EVERY`] sweeps, and the others read one stamp and go on, so a launch
//! lists or locks nothing whose size grows with the VMs running. What a killed owner
//! recorded is therefore reclaimed by the first launch that starts `RECLAIM_EVERY` (1 s) or
//! more after the last sweep began, or by the next of those commands: that launch or
//! command is "the next sweep" wherever a comment says so. A launch that is refused
//! something a killed VM may hold sweeps at once and tries again
//! ([`reclaim_abandoned_on_contention`]): a bridged launch that finds no free subnet. Nothing a launch makes
//! depends on an earlier sweep: names are random or settled against what exists, and an
//! owner that dies just after a sweep listed it was never seen by that sweep either.
//!
//! The sweep takes every owner lock it can
//! without waiting. A lock nobody holds belongs to an owner that exited without completing,
//! so the resources in its record are undone and the record is deleted. The flock is the
//! owner's liveness: the kernel releases it when the process dies however it dies, and a
//! reused PID cannot hold it. A resource that cannot be undone yet stays in the record for
//! the next sweep.
//!
//! Recording comes before creating, so a kill between the two leaves a record of something
//! that does not exist, and undoing it finds nothing. That is safe only for names no other
//! process can create, which holds for a VM's directories, named by its random vm_id (the
//! runtime directory by 16 hex digits of it, made exclusively), and a temporary, named by a
//! random UUID.
//!
//! A VM's two directories are two [`Resource::RuntimeDir`] records, each undone on its own.
//! A reboot takes the runtime directory with the record; the disk directory on the store is
//! the disk scan's. A new kind would be dropped as [`Resource::Unknown`] by an fcvm before it,
//! which would delete the record with the resource still there.
//!
//! A snapshot create's staging directory (`<tag>.creating`) is the exception: every create
//! of one tag stages under that name, so a killed create's record names a directory that a
//! later create of the tag makes again. A create holds the tag's lock exclusively for as
//! long as it uses the directory, so the undo removes it only under that lock, taken
//! without waiting, and leaves it while a create holds the lock
//! ([`Resource::SnapshotStaging`]).
//!
//! Network objects follow the same rule with one change, because their names are not
//! random: a namespace is named from a few characters of the vm_id and settled by
//! `ip netns add` (`network::names`), so it is recorded right after it is created, and a
//! kill between the two leaks it. Every other object of a VM's network is named from the
//! namespace's base or carries an address the VM's veth holds, so no other VM can have it
//! while the namespace exists, and is recorded before it is created. Teardown drops those
//! records before it deletes the veth and the namespace, which is when another VM can
//! take the names (`forget`). Kernel objects are gone after a reboot and their names
//! can be taken again, so a record from another boot is never acted on for them.
//!
//! Records an fcvm before the buckets wrote sit in the owner directory itself, and the
//! sweep reads them there. Such an fcvm does not read the buckets: it leaves what a newer
//! one recorded to a newer one's sweep.
//!
//! Each user reclaims only the records in its own directory, which it creates mode 0700
//! and refuses when anyone else can write it, so root never acts on a record another user
//! wrote. Records stay per data_dir (and its runtime directory), like the VMs they describe:
//! flock is authoritative within one kernel, and a data_dir is not shared across nesting
//! levels.

use std::collections::HashMap;
use std::fs::File;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use anyhow::{bail, Context, Result};
use nix::fcntl::{Flock, FlockArg};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

/// A host resource an owner creates and teardown removes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Resource {
    /// A directory of a VM, its runtime directory or its disk directory (one record each).
    /// Removed whole; one that is gone (a runtime directory after a reboot) is done.
    RuntimeDir { path: PathBuf },
    /// A snapshot create's staging directory (`<tag>.creating`), which is renamed into
    /// place or removed when the create finishes. Every create of the tag uses this name
    /// while it holds `lock`, the tag's lock, exclusively, so the directory is removed
    /// only under that lock: with a plain `Temp`, the record of a killed create would
    /// remove the directory a live create of the same tag is writing.
    SnapshotStaging { path: PathBuf, lock: PathBuf },
    /// A temporary file or directory that is renamed into place or removed when its
    /// operation finishes.
    Temp { path: PathBuf },
    /// A snapshot that `snapshot run --from` or `snapshot hold --from` installed for itself.
    /// Removed while it is still the generation with this id, so never one that a create
    /// made under the same tag since.
    FetchedSnapshot {
        path: PathBuf,
        generation: uuid::Uuid,
    },
    /// A memory file `snapshot create --memory-dir` wrote outside its snapshot directory.
    /// Removed unless `link`, the published snapshot's `memory.bin`, names it: a create killed
    /// before it published leaves the file to be removed, one killed after keeps it.
    LinkedMemory { path: PathBuf, link: PathBuf },
    /// A socket that `snapshot run --memory-from` made at a path of its caller's. Removed only
    /// while the path still names that inode, so never a socket another run made there.
    Socket { path: PathBuf, inode: u64 },
    /// A named network namespace (`ip netns add`).
    Netns { name: String },
    /// A host network interface. Deleting one end of a veth pair deletes the other.
    Link { name: String },
    /// An iptables or ip6tables rule, as the arguments that append it (`-A`).
    Rule { program: String, args: Vec<String> },
    /// A bridged clone's host route to its guest address through its own veth.
    HostRoute { guest_ip: String, via: String },
    /// The MASQUERADE rules every bridged VM shares, removed once no running bridged VM
    /// uses them (`portmap::cleanup_global_nat_if_unused`).
    GlobalNat,
    /// A routed VM's proxy NDP entry and, without `--ipv6-prefix`, its MASQUERADE rule,
    /// both keyed by its IPv6 address. Undone only while nobody holds the address's
    /// lease, which every routed VM holds for as long as it uses the address.
    RoutedAddress {
        address: std::net::Ipv6Addr,
        iface: String,
        masquerade: bool,
    },
    /// A kind this build does not know, such as a `mount_target` an fcvm before #1311
    /// recorded for a source directory it recreated. It is dropped from the record, so the
    /// record's other resources are still undone; without it, one unknown entry made the
    /// whole record unreadable and every resource in it stayed.
    #[serde(other)]
    Unknown,
}

impl Resource {
    /// An object of the running kernel, which a reboot discards.
    fn is_kernel_object(&self) -> bool {
        !matches!(
            self,
            Resource::RuntimeDir { .. }
                | Resource::SnapshotStaging { .. }
                | Resource::Temp { .. }
                | Resource::FetchedSnapshot { .. }
                | Resource::LinkedMemory { .. }
                | Resource::Socket { .. }
                | Resource::Unknown
        )
    }

    /// Part of a VM's network, which its teardown removes (`forget`).
    pub fn is_network(&self) -> bool {
        self.is_kernel_object()
    }
}

impl std::fmt::Display for Resource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Resource::RuntimeDir { path } => write!(f, "VM directory {}", path.display()),
            Resource::SnapshotStaging { path, .. } => {
                write!(f, "snapshot staging directory {}", path.display())
            }
            Resource::Unknown => write!(f, "a resource of a kind this build does not know"),
            Resource::Temp { path } => write!(f, "temporary {}", path.display()),
            Resource::FetchedSnapshot { path, .. } => {
                write!(f, "fetched snapshot {}", path.display())
            }
            Resource::LinkedMemory { path, .. } => write!(f, "memory file {}", path.display()),
            Resource::Socket { path, .. } => write!(f, "socket {}", path.display()),
            Resource::Netns { name } => write!(f, "network namespace {name}"),
            Resource::Link { name } => write!(f, "interface {name}"),
            Resource::Rule { program, args } => write!(f, "{program} {}", args.join(" ")),
            Resource::HostRoute { guest_ip, via } => {
                write!(f, "host route {guest_ip}/32 via {via}")
            }
            Resource::GlobalNat => write!(f, "shared bridged MASQUERADE rules"),
            Resource::RoutedAddress { address, iface, .. } => {
                write!(f, "proxy NDP and MASQUERADE of {address} on {iface}")
            }
        }
    }
}

/// What `<id>.json` holds. The PID is for whoever reads the file; liveness is the lock.
#[derive(Debug, Serialize, Deserialize)]
struct Record {
    pid: u32,
    /// The kernel's boot id when the record was written. Kernel objects of another boot
    /// are gone.
    boot_id: String,
    /// The inode of the user namespace the record was written in; None in a record
    /// written before this field, all of which were written in the initial one.
    #[serde(default)]
    user_namespace: Option<u64>,
    /// The scope the owner's process named in [`SCOPE_ENV`], if any. It is in the record so
    /// that it survives a power loss: a sweep can tell the owners of one embedding module's
    /// runs from every other fcvm user's ([`Reclaimed::scoped`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
    resources: Vec<Resource>,
}

/// The environment variable that names a scope for the owners a process and its children
/// begin. A module that runs fcvm processes sets it to a name of its own, and counts only
/// what its own scope left behind.
pub const SCOPE_ENV: &str = "FCVM_RECLAIM_SCOPE";

fn scope_from_env() -> Option<String> {
    std::env::var(SCOPE_ENV).ok().filter(|s| !s.is_empty())
}

fn boot_id() -> Result<String> {
    crate::sweep::boot_id()
}

/// The directory this user's owner records live in, under `data_dir`.
pub fn owner_dir() -> Result<PathBuf> {
    owner_dir_in(&crate::paths::data_dir())
}

/// The inode of the initial user namespace (`PROC_USER_INIT_INO`, linux/proc_ns.h).
const INITIAL_USER_NAMESPACE: u64 = 0xEFFF_FFFD;

/// The inode of this process's user namespace, or None when /proc does not say.
fn current_user_namespace() -> Option<u64> {
    std::fs::metadata("/proc/self/ns/user")
        .ok()
        .map(|ns| ns.ino())
}

/// The host uid `euid` maps to in this process's user namespace, from its
/// `/proc/self/uid_map` (`map`): lines of `inside outside count`.
fn host_uid_of(map: &str, euid: u32) -> Option<u32> {
    map.lines().find_map(|line| {
        let mut fields = line.split_whitespace().map(|f| f.parse::<u64>().ok());
        let (inside, outside, count) = (fields.next()??, fields.next()??, fields.next()??);
        let euid = u64::from(euid);
        (inside <= euid && euid < inside + count)
            .then(|| u32::try_from(outside + (euid - inside)).ok())
            .flatten()
    })
}

/// The name of this process's owner directory under `reclaim/`: the euid in the initial
/// user namespace, and in any other the euid with the host uid it maps to
/// (`<euid>-host<uid>`, or `<euid>-userns<inode>` when the map does not say).
///
/// A container's root is uid 0 of its own user namespace, not the host's root, and when
/// the two share a store (CI runners keep /mnt/fcvm-btrfs between jobs) the host root's
/// `reclaim/0` shows in the container as owned by the overflow uid, which `owner_dir_in`
/// refuses. Naming by the mapping rather than by the namespace keeps a replaced
/// container's records reachable to the next container with the same mapping, so the
/// files they name are reclaimed; the kernel objects they name were the old namespace's,
/// and `reclaim_abandoned_in` leaves those alone.
fn owner_dir_name(euid: u32, user_namespace: Option<u64>, host_uid: Option<u32>) -> String {
    match (user_namespace, host_uid) {
        (None, _) => euid.to_string(),
        (Some(namespace), _) if namespace == INITIAL_USER_NAMESPACE => euid.to_string(),
        (Some(_), Some(host)) => format!("{euid}-host{host}"),
        (Some(namespace), None) => format!("{euid}-userns{namespace}"),
    }
}

/// How many directories one owner directory name has: `<name>`, then `<name>.1` and on.
const OWNER_DIR_SLOTS: usize = 64;

/// The owner directory under `shared` for the name `name` and the uid `euid`: the first of
/// `<name>`, `<name>.1`, `<name>.2`, ... that `euid` owns, or else the first that can be made.
/// `owner_of` reads who owns a path, or None when nothing is there.
///
/// The name is the euid with the uid it maps to in the parent user namespace, which is all a
/// process can read of its mapping. In a user namespace nested inside another non-initial one,
/// two containers can both map uid 0 to their parent's uid 0 while their parents map to
/// different host owners. Both get the name `0-host0`, and the directory the first one made
/// shows to the second as owned by the overflow uid, which `owner_dir_in` refuses (#1465). The
/// owner that the filesystem records is what separates them, so a directory another uid owns
/// is passed over. A directory this uid owns is looked for first, in every slot, so that a
/// later process with the same mapping finds the records the earlier one left, whichever slot
/// it was given.
fn pick_owner_dir(
    shared: &Path,
    name: &str,
    euid: u32,
    owner_of: impl Fn(&Path) -> Option<u32>,
) -> Result<PathBuf> {
    let slot = |n: usize| {
        if n == 0 {
            shared.join(name)
        } else {
            shared.join(format!("{name}.{n}"))
        }
    };
    if let Some(mine) = (0..OWNER_DIR_SLOTS)
        .map(slot)
        .find(|path| owner_of(path) == Some(euid))
    {
        return Ok(mine);
    }
    for n in 0..OWNER_DIR_SLOTS {
        let path = slot(n);
        match std::fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return Ok(path),
            // Made by another process of this uid in the meantime, or another uid's.
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if owner_of(&path) == Some(euid) {
                    return Ok(path);
                }
            }
            Err(error) => {
                return Err(error).with_context(|| format!("creating {}", path.display()))
            }
        }
    }
    bail!(
        "every owner directory named {name} in {} belongs to another uid ({OWNER_DIR_SLOTS} \
         tried); remove the ones no fcvm uses",
        shared.display()
    )
}

/// [`owner_dir`] under an explicit data directory.
pub fn owner_dir_in(data_dir: &Path) -> Result<PathBuf> {
    owner_dir_under(data_dir, AREA)
}

/// This user's directory under `<data_dir>/<area>/`, made and checked as the owner records'
/// directory is: mode 0700, owned by this user, refused when anyone else can write it. Root
/// and a user share a data directory but never such a directory.
pub fn owner_dir_under(data_dir: &Path, area: &str) -> Result<PathBuf> {
    // Each directory is looked up before it is made: a mkdir of one that exists fails with
    // EEXIST but still takes, for writing, the lock of the directory it would be made in,
    // which every launch would then queue on.
    let present = |path: &Path| std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir());
    if !present(data_dir) {
        // Made holding `area`: an empty data directory reads as a mount point with nothing
        // mounted (`crate::paths::ensure_data_dir`).
        crate::paths::make_dir_holding(data_dir, area, 0o1777, 0o777)
            .with_context(|| format!("creating data directory {}", data_dir.display()))?;
    }
    let shared = data_dir.join(area);
    if !present(&shared) {
        // Made and given its mode through a descriptor of the data directory, so a
        // directory another user moves in place of `data_dir` or `area` after the mkdir is
        // never the one changed.
        let data_fd = nix::fcntl::open(
            data_dir,
            nix::fcntl::OFlag::O_PATH
                | nix::fcntl::OFlag::O_DIRECTORY
                | nix::fcntl::OFlag::O_CLOEXEC,
            nix::sys::stat::Mode::empty(),
        )
        .with_context(|| format!("opening {}", data_dir.display()))?;
        // Like /tmp: every user makes a directory of its own here, and the sticky bit
        // keeps users from removing each other's.
        match crate::paths::mkdir_exact_at(&data_fd, std::ffi::OsStr::new(area), 0o1777, || {
            crate::paths::between_mkdir_and_chmod_at(&shared)
        }) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error).with_context(|| format!("creating {}", shared.display()));
            }
        }
    }
    let euid = nix::unistd::geteuid().as_raw();
    let host_uid = std::fs::read_to_string("/proc/self/uid_map")
        .ok()
        .and_then(|map| host_uid_of(&map, euid));
    let name = owner_dir_name(euid, current_user_namespace(), host_uid);
    let mine = pick_owner_dir(&shared, &name, euid, |path| {
        std::fs::symlink_metadata(path)
            .ok()
            .map(|metadata| metadata.uid())
    })?;
    let metadata =
        std::fs::symlink_metadata(&mine).with_context(|| format!("reading {}", mine.display()))?;
    if !metadata.is_dir() || metadata.uid() != euid || metadata.mode() & 0o022 != 0 {
        bail!(
            "refusing this user's directory {}: it must be a directory owned by uid {euid} that \
             no one else can write (found uid {}, mode {:o}{})",
            mine.display(),
            metadata.uid(),
            metadata.mode() & 0o7777,
            if metadata.is_dir() {
                ""
            } else {
                ", not a directory"
            }
        );
    }
    Ok(mine)
}

/// A user's owner directory, held open. Every record is created, read, renamed and removed
/// through this descriptor, never by path: under sudo root works in a data directory a
/// user owns, and that user could otherwise move another directory in place of root's
/// between the check and the use, and make root act on records it did not write.
struct OwnerDir {
    path: PathBuf,
    fd: File,
}

impl OwnerDir {
    /// Open `path` without following a symlink, and refuse it unless it is a directory of
    /// this user's that no one else can write, judged on the descriptor itself. Opened
    /// `O_PATH`: every use is `fstat` or an `*at` call, and opening a directory for reading
    /// takes its inode lock on btrfs, which every launch would queue on.
    fn open(path: &Path) -> Result<Self> {
        use nix::fcntl::OFlag;
        let fd = nix::fcntl::open(
            path,
            OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            nix::sys::stat::Mode::empty(),
        )
        .with_context(|| format!("opening owner directory {}", path.display()))?;
        Self::checked(path.to_path_buf(), File::from(fd))
    }

    /// The checks of [`OwnerDir::open`], on an open descriptor.
    fn checked(path: PathBuf, fd: File) -> Result<Self> {
        let metadata = fd
            .metadata()
            .with_context(|| format!("reading owner directory {}", path.display()))?;
        let euid = nix::unistd::geteuid().as_raw();
        if metadata.uid() != euid || metadata.mode() & 0o022 != 0 {
            bail!(
                "refusing owner records in {}: it must be owned by uid {euid} and writable by \
                 no one else (found uid {}, mode {:o})",
                path.display(),
                metadata.uid(),
                metadata.mode() & 0o7777
            );
        }
        Ok(Self { path, fd })
    }

    /// The bucket directory `name` of this owner directory, opened `O_PATH` through this
    /// descriptor and held to the rules of the owner directory itself, or `None` when there
    /// is none.
    fn open_bucket(&self, name: &str) -> Result<Option<Self>> {
        let path = self.path.join(name);
        match crate::store_buckets::open(&self.fd, name)
            .with_context(|| format!("opening owner bucket {}", path.display()))?
        {
            Some(fd) => Self::checked(path, File::from(fd)).map(Some),
            None => Ok(None),
        }
    }

    /// The bucket directory that holds the files of the owner `id`. A launch looks it up;
    /// the first launch of an owner directory that finds it missing makes that one.
    fn bucket_of(&self, id: &str) -> Result<Self> {
        let name = crate::store_buckets::name(id);
        crate::store_buckets::ensure_at(&self.fd, &self.path, &name)?;
        self.open_bucket(&name)?
            .with_context(|| format!("the owner bucket {} is gone", self.display(&name)))
    }

    /// Every directory of this owner directory that can hold records: the buckets that
    /// exist, the one-digit buckets of the builds from 7fe6dc9e2 (2026-11-25) to before the
    /// 256 buckets, and the owner directory itself, where an fcvm before 7fe6dc9e2 kept them.
    /// A VM an older build started can outlive the upgrade, and its records are where that
    /// build wrote them: only the sweep reads them, and not reading them would leak what
    /// such a VM's fcvm made if it is killed.
    ///
    /// Each is opened when the iterator reaches it, so a sweep holds one or two of them. Held
    /// all at once they take descriptors 64, 128 and 256, and at each of those the kernel
    /// makes the process a larger descriptor table: with more than one thread that waits for
    /// an RCU grace period, and the start that swept paid 45 ms for the three.
    fn record_dirs(self) -> impl Iterator<Item = Result<Self>> {
        let mut names = crate::store_buckets::names().chain(OLD_BUCKETS.chars().map(String::from));
        let mut owner = Some(self);
        std::iter::from_fn(move || {
            let dir = owner.as_ref()?;
            match names.find_map(|name| dir.open_bucket(&name).transpose()) {
                Some(bucket) => Some(bucket),
                None => owner.take().map(Ok),
            }
        })
    }

    fn display(&self, name: &str) -> String {
        self.path.join(name).display().to_string()
    }

    /// Where the sweep of this owner directory keeps its lock and its stamp.
    fn sweep_place(&self) -> crate::sweep::Place<'_> {
        crate::sweep::Place::new(&self.fd, &self.path)
    }

    fn open_file(&self, name: &str, flags: nix::fcntl::OFlag) -> nix::Result<File> {
        use nix::fcntl::OFlag;
        nix::fcntl::openat(
            &self.fd,
            name,
            flags | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            nix::sys::stat::Mode::from_bits_truncate(0o600),
        )
        .map(File::from)
    }

    /// The identity of `name` in the directory, or `None` when there is nothing there.
    fn identity(&self, name: &str) -> Result<Option<(u64, u64)>> {
        match nix::sys::stat::fstatat(&self.fd, name, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(Some((stat.st_dev, stat.st_ino))),
            Err(nix::errno::Errno::ENOENT) => Ok(None),
            Err(error) => Err(error).with_context(|| format!("reading {}", self.display(name))),
        }
    }

    fn remove(&self, name: &str) -> Result<()> {
        match nix::unistd::unlinkat(&self.fd, name, nix::unistd::UnlinkatFlags::NoRemoveDir) {
            Ok(()) | Err(nix::errno::Errno::ENOENT) => Ok(()),
            Err(error) => Err(error).with_context(|| format!("removing {}", self.display(name))),
        }
    }

    fn read(&self, name: &str) -> Result<Option<Vec<u8>>> {
        use std::io::Read;
        let mut file = match self.open_file(name, nix::fcntl::OFlag::O_RDONLY) {
            Ok(file) => file,
            Err(nix::errno::Errno::ENOENT) => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("opening {}", self.display(name)))
            }
        };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .with_context(|| format!("reading {}", self.display(name)))?;
        Ok(Some(bytes))
    }

    fn names(&self) -> Result<Vec<String>> {
        use nix::fcntl::OFlag;
        let listing = nix::dir::Dir::openat(
            &self.fd,
            ".",
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            nix::sys::stat::Mode::empty(),
        )
        .with_context(|| format!("listing {}", self.path.display()))?;
        let mut names = Vec::new();
        for entry in listing {
            let entry = entry.with_context(|| format!("listing {}", self.path.display()))?;
            if let Ok(name) = entry.file_name().to_str() {
                if name != "." && name != ".." {
                    names.push(name.to_string());
                }
            }
        }
        Ok(names)
    }
}

/// The names of the buckets the builds from 7fe6dc9e2 to before the 256 buckets wrote owner
/// records into (one hex digit of sha256(id)), read by the sweep only ([`OwnerDir::record_dirs`]).
const OLD_BUCKETS: &str = "0123456789abcdef";

/// How often a VM launch sweeps ([`reclaim_abandoned_if_due`]): [`crate::sweep::RECLAIM`]'s
/// interval, which `FCVM_SWEEP_EVERY_MS` replaces (`reclaim=<milliseconds>`; `reclaim=0`
/// makes every launch sweep before it does anything else, whatever another launch is doing,
/// which is what a launch did before the interval existed).
///
/// The sweep's lock and stamp are in the owner directory (`crate::sweep::Place::new`). No
/// owner id begins with a dot, and neither name ends as a record's files do, so no sweep, of
/// this build or of one that kept its records in the owner directory, takes them for an
/// owner's.
pub const RECLAIM_EVERY: std::time::Duration = crate::sweep::RECLAIM.every;

fn lock_name(id: &str) -> String {
    format!("{id}.lock")
}

fn record_name(id: &str) -> String {
    format!("{id}.json")
}

fn record_temp_name(id: &str) -> String {
    format!("{id}.json.tmp")
}

/// Where the owner `id`'s record is, in the owner directory `dir`.
#[doc(hidden)]
pub fn record_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(crate::store_buckets::name(id))
        .join(record_name(id))
}

/// Every record and lock file in the owner directory `dir`, in its buckets and in the
/// directory itself, sorted. For tests and tools that look at what owners left.
#[doc(hidden)]
pub fn record_files(dir: &Path) -> Vec<PathBuf> {
    let is_record_file = |path: &PathBuf| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| !name.starts_with('.'))
            && path.is_file()
    };
    let list = |dir: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
            .unwrap_or_default()
    };
    let mut files: Vec<PathBuf> = list(dir).into_iter().filter(is_record_file).collect();
    for bucket in crate::store_buckets::names().chain(OLD_BUCKETS.chars().map(String::from)) {
        files.extend(list(&dir.join(bucket)).into_iter().filter(is_record_file));
    }
    files.sort();
    files
}

/// The file names of [`record_files`], sorted.
#[doc(hidden)]
pub fn record_file_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = record_files(dir)
        .iter()
        .filter_map(|path| Some(path.file_name()?.to_string_lossy().into_owned()))
        .collect();
    names.sort();
    names
}

/// Lock the owner `id`'s lock file exclusively, creating it if needed. `None` when `wait`
/// is false and someone holds it. A lock file is unlinked by whoever completes or reclaims
/// its owner while still holding it, so the lock is retaken until the inode held is the
/// one at the name.
fn lock_owner_file(dir: &OwnerDir, id: &str, wait: bool) -> Result<Option<Flock<File>>> {
    use nix::fcntl::OFlag;
    let name = lock_name(id);
    loop {
        let file = dir
            .open_file(&name, OFlag::O_CREAT | OFlag::O_WRONLY)
            .with_context(|| format!("opening {}", dir.display(&name)))?;
        let arg = if wait {
            FlockArg::LockExclusive
        } else {
            FlockArg::LockExclusiveNonblock
        };
        let guard = match Flock::lock(file, arg) {
            Ok(guard) => guard,
            Err((_, nix::errno::Errno::EWOULDBLOCK)) if !wait => return Ok(None),
            Err((_, error)) => {
                return Err(error).with_context(|| format!("locking {}", dir.display(&name)))
            }
        };
        let held = guard
            .metadata()
            .with_context(|| format!("reading the identity of {}", dir.display(&name)))?;
        if dir.identity(&name)? == Some((held.dev(), held.ino())) {
            return Ok(Some(guard));
        }
    }
}

/// Close this process's descriptor of an owner lock without unlocking it. An explicit
/// unlock would release the lock for every descriptor of it, including the ones helpers
/// inherited (`Holder`), as a process that dies does not.
fn release(lock: Flock<File>) {
    let lock = std::mem::ManuallyDrop::new(lock);
    // SAFETY: the wrapper is never dropped, so the file is read out of it exactly once.
    let file: File = unsafe { std::ptr::read(&**lock) };
    drop(file);
}

fn write_record(
    dir: &OwnerDir,
    id: &str,
    scope: Option<&str>,
    resources: &[Resource],
) -> Result<()> {
    use nix::fcntl::OFlag;
    use std::io::Write;
    let record = Record {
        pid: std::process::id(),
        boot_id: boot_id()?,
        user_namespace: current_user_namespace(),
        scope: scope.map(str::to_string),
        resources: resources.to_vec(),
    };
    let temp = record_temp_name(id);
    let mut file = dir
        .open_file(&temp, OFlag::O_CREAT | OFlag::O_WRONLY | OFlag::O_TRUNC)
        .with_context(|| format!("creating {}", dir.display(&temp)))?;
    file.write_all(&serde_json::to_vec(&record)?)
        .with_context(|| format!("writing {}", dir.display(&temp)))?;
    drop(file);
    nix::fcntl::renameat(&dir.fd, temp.as_str(), &dir.fd, record_name(id).as_str())
        .with_context(|| format!("publishing the owner record of {id}"))
}

/// Delete an owner's files. The caller holds `lock`, and the lock file goes last so that
/// no one can take a new lock on the id while its record still exists.
fn delete_owner_files(dir: &OwnerDir, id: &str, lock: Flock<File>) -> Result<()> {
    dir.remove(&record_name(id))
        .and_then(|()| dir.remove(&record_temp_name(id)))
        .and_then(|()| dir.remove(&lock_name(id)))
        .with_context(|| format!("deleting the owner record of {id}"))?;
    release(lock);
    Ok(())
}

struct OwnerState {
    /// Held until the owner completes or is dropped.
    lock: Option<Flock<File>>,
    resources: Vec<Resource>,
    completed: bool,
}

struct Inner {
    id: String,
    dir: OwnerDir,
    /// For an owner whose record is in this boot's runtime directory ([`Owner::begin_vm`]):
    /// that runtime directory. Such a record is gone after a reboot, so it may name only
    /// what goes with the boot or what the disk scan finds ([`Inner::check_boot_record`]).
    boot_runtime: Option<PathBuf>,
    /// [`SCOPE_ENV`] as this process had it when the owner began.
    scope: Option<String>,
    state: Mutex<OwnerState>,
}

/// Owners of this process, by id, for code that records a resource deep inside a VM's
/// setup and has only the vm_id to hand.
static OWNERS: LazyLock<Mutex<HashMap<String, Weak<Inner>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The live owner of a set of resources. Dropping it without [`Owner::complete`] (an early
/// return, a panic) releases its lock and keeps its record, so the next sweep reclaims
/// what it recorded.
pub struct Owner {
    inner: Arc<Inner>,
}

impl Owner {
    /// Begin owning resources under `id`, in this user's owner directory.
    pub fn begin(id: &str) -> Result<Owner> {
        Self::begin_in(&owner_dir()?, id)
    }

    /// [`Owner::begin`] in an explicit directory.
    pub fn begin_in(dir: &Path, id: &str) -> Result<Owner> {
        Self::begin_with(dir, id, None, scope_from_env())
    }

    /// Begin owning the resources of the VM `vm_id`, with the record in this boot's runtime
    /// directory (`crate::paths::runtime_dir`, bound for writing first) instead of the
    /// store: a VM start then writes no record on the store, whose directory operations wait
    /// out the btrfs commits of the clones' subvolume snapshots. The record goes with the
    /// boot, so it may name only the VM's kernel objects, directories in the runtime
    /// directory, and its disk directory, which the disk scan finds after a reboot
    /// ([`reclaim_abandoned`]).
    pub fn begin_vm(vm_id: &str) -> Result<Owner> {
        Self::begin_vm_in(&bound_runtime_dir()?, vm_id)
    }

    /// [`Owner::begin_vm`] for the runtime directory `runtime_dir`: the record is in
    /// `<runtime_dir>/reclaim/<this user>/`.
    pub fn begin_vm_in(runtime_dir: &Path, vm_id: &str) -> Result<Owner> {
        let dir = owner_dir_under(runtime_dir, AREA)?;
        Self::begin_with(
            &dir,
            vm_id,
            Some(runtime_dir.to_path_buf()),
            scope_from_env(),
        )
    }

    fn begin_with(
        dir: &Path,
        id: &str,
        boot_runtime: Option<PathBuf>,
        scope: Option<String>,
    ) -> Result<Owner> {
        anyhow::ensure!(
            !id.is_empty() && !id.starts_with('.') && !id.contains('/'),
            "invalid owner id {id:?}"
        );
        let mut owners = OWNERS.lock().unwrap_or_else(|e| e.into_inner());
        if owners.get(id).and_then(Weak::upgrade).is_some() {
            bail!("resources under {id} already have an owner in this process");
        }
        let owner_dir = OwnerDir::open(dir)?.bucket_of(id)?;
        let lock = lock_owner_file(&owner_dir, id, true)?
            .context("an owner lock taken with waiting returned none")?;
        if owner_dir.identity(&record_name(id))?.is_some() {
            bail!(
                "an owner record for {id} already exists in {}; ids are never reused",
                dir.display()
            );
        }
        let inner = Arc::new(Inner {
            id: id.to_string(),
            dir: owner_dir,
            boot_runtime,
            scope,
            state: Mutex::new(OwnerState {
                lock: Some(lock),
                resources: Vec::new(),
                completed: false,
            }),
        });
        owners.insert(id.to_string(), Arc::downgrade(&inner));
        Ok(Owner { inner })
    }

    /// Record `resource` before creating it.
    pub fn record(&self, resource: Resource) -> Result<()> {
        self.inner.record(resource)
    }

    /// Delete the record without undoing anything: the caller removed or published every
    /// resource it recorded.
    pub fn discard(self) -> Result<()> {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.completed = true;
        state.resources.clear();
        let lock = state
            .lock
            .take()
            .context("a discarded owner holds its lock")?;
        delete_owner_files(&self.inner.dir, &self.inner.id, lock)
    }

    /// Undo whatever is still recorded and delete the record (see [`complete`]).
    pub async fn complete(self) -> Result<()> {
        self.inner.complete().await
    }
}

impl Owner {
    /// A handle on this owner's lock that a child process can inherit (`Holder::hold_in`).
    /// The lock is one open file description, so it stays held while any process holds a
    /// descriptor of it: a helper that writes this owner's resources keeps the owner live
    /// until it exits, and nothing reclaims what it is still writing.
    pub fn holder(&self) -> Result<Holder> {
        self.inner.holder()
    }
}

impl Inner {
    fn holder(&self) -> Result<Holder> {
        use std::os::fd::AsFd;
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let lock = state
            .lock
            .as_ref()
            .context("a completed owner has no lock to hold")?;
        let fd = lock
            .as_fd()
            .try_clone_to_owned()
            .context("duplicating the owner lock")?;
        Ok(Holder(std::sync::Arc::new(fd)))
    }
}

/// A descriptor of an owner's lock (`Owner::holder`).
#[derive(Clone)]
pub struct Holder(std::sync::Arc<std::os::fd::OwnedFd>);

impl Holder {
    /// Let the process `command` starts inherit the lock, so the owner stays live until
    /// that process exits, whatever happens to this one.
    pub fn hold_in(&self, command: &mut tokio::process::Command) {
        use std::os::fd::AsRawFd;
        let fd = self.0.as_raw_fd();
        let keep = self.0.clone();
        // SAFETY: fcntl is async-signal-safe and touches only the child's descriptor table.
        unsafe {
            command.pre_exec(move || {
                let _ = &keep;
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        let mut owners = OWNERS.lock().unwrap_or_else(|e| e.into_inner());
        if owners
            .get(&self.inner.id)
            .is_some_and(|weak| weak.as_ptr() == Arc::as_ptr(&self.inner))
        {
            owners.remove(&self.inner.id);
        }
        drop(owners);
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.completed && !state.resources.is_empty() {
            debug!(
                owner = %self.inner.id,
                resources = state.resources.len(),
                "owner ended without completing; the next sweep reclaims what it recorded"
            );
        }
        if let Some(lock) = state.lock.take() {
            release(lock);
        }
    }
}

impl Inner {
    /// Refuse, for an owner whose record goes with the boot, a resource that outlives the
    /// boot and that no sweep of a later boot would find without the record.
    fn check_boot_record(&self, resource: &Resource) -> Result<()> {
        let Some(runtime) = &self.boot_runtime else {
            return Ok(());
        };
        let allowed = match resource {
            Resource::RuntimeDir { path } => {
                path.starts_with(runtime) || is_vm_disk_dir_of(path, &self.id)
            }
            other => other.is_kernel_object(),
        };
        if !allowed {
            bail!(
                "the owner {} keeps its record in the runtime directory {}, which a reboot \
                 empties, and {resource} would outlive the record; record it with an owner \
                 on the store (Owner::begin)",
                self.id,
                runtime.display()
            );
        }
        Ok(())
    }

    fn record(&self, resource: Resource) -> Result<()> {
        self.check_boot_record(&resource)?;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.completed {
            bail!(
                "the owner {} has completed; cannot record {resource}",
                self.id
            );
        }
        // Two published ports can append one rule twice (the same guest port), and each
        // copy needs its own delete.
        if !matches!(resource, Resource::Rule { .. }) && state.resources.contains(&resource) {
            return Ok(());
        }
        state.resources.push(resource);
        if let Err(error) =
            write_record(&self.dir, &self.id, self.scope.as_deref(), &state.resources)
        {
            state.resources.pop();
            return Err(error);
        }
        Ok(())
    }

    async fn complete(&self) -> Result<()> {
        let resources = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.completed {
                return Ok(());
            }
            std::mem::take(&mut state.resources)
        };
        let remaining = undo_all(&self.id, resources, true, |list| {
            write_record(&self.dir, &self.id, self.scope.as_deref(), list)
        })
        .await;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.completed = true;
        let lock = state
            .lock
            .take()
            .context("a completing owner holds its lock")?;
        if remaining.is_empty() {
            return delete_owner_files(&self.dir, &self.id, lock);
        }
        if remaining.iter().all(|(_, why)| why.starts_with(IN_USE)) {
            // Another VM still holds the lease of a routed address this one recorded. The
            // record stays, and the first launch after the lease ends removes it.
            let resources: Vec<Resource> = remaining.into_iter().map(|(r, _)| r).collect();
            write_record(&self.dir, &self.id, self.scope.as_deref(), &resources)?;
            release(lock);
            return Ok(());
        }
        let kept = remaining
            .iter()
            .map(|(resource, why)| format!("{resource}: {why}"))
            .collect::<Vec<_>>()
            .join("; ");
        let resources: Vec<Resource> = remaining.into_iter().map(|(r, _)| r).collect();
        write_record(&self.dir, &self.id, self.scope.as_deref(), &resources)?;
        release(lock);
        bail!(
            "{} resource(s) of {} remain for the next sweep to reclaim: {kept}",
            resources.len(),
            self.id
        )
    }
}

fn owner(id: &str) -> Result<Arc<Inner>> {
    OWNERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
        .and_then(Weak::upgrade)
        .with_context(|| format!("no owner records resources for {id} in this process"))
}

/// Record `resource` for the owner registered under `id`, before creating it. Fails when
/// no owner is registered: a resource that is created without a record leaks on SIGKILL.
pub fn record(id: &str, resource: Resource) -> Result<()> {
    owner(id)?.record(resource)
}

/// A handle on the lock of the owner registered under `id` (`Owner::holder`), for a helper
/// that writes one of its resources.
pub fn holder(id: &str) -> Result<Holder> {
    owner(id)?.holder()
}

/// Drop the records of the owner under `id` that `matches` selects, without undoing
/// them: teardown is about to remove those objects itself, after which their names can
/// belong to another VM. Nothing is recorded without an owner, so none is not an error.
pub fn forget(id: &str, matches: impl Fn(&Resource) -> bool) -> Result<()> {
    let Ok(inner) = owner(id) else {
        return Ok(());
    };
    let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
    if state.completed {
        return Ok(());
    }
    let kept: Vec<Resource> = state
        .resources
        .iter()
        .filter(|resource| !matches(resource))
        .cloned()
        .collect();
    if kept.len() == state.resources.len() {
        return Ok(());
    }
    // On disk first: until the write lands the objects are still recorded there, and
    // the caller must not delete them.
    write_record(&inner.dir, &inner.id, inner.scope.as_deref(), &kept)?;
    state.resources = kept;
    Ok(())
}

/// End the owner registered under `id`: undo every resource still
/// recorded, and delete its record. Teardown has removed most of them already, and undoing
/// a resource that is gone does nothing. A resource that cannot be undone stays recorded
/// for the next sweep and fails this call.
pub async fn complete(id: &str) -> Result<()> {
    owner(id)?.complete().await
}

/// Why an undo left a resource in place.
pub(crate) enum Undo {
    /// The resource is gone, or is not this owner's to remove.
    Done,
    /// Still there; a later launch tries again.
    Kept(String),
    /// Still there because a live process uses it: a lease or a lock on it is held. Not a
    /// failure; the record stays until a launch finds it unused.
    InUse(String),
}

/// How the reason of an [`Undo::InUse`] resource starts, in what `undo_all` returns.
const IN_USE: &str = "in use: ";

/// Undo `resources` newest first, returning the ones that stay. `same_boot` is false for
/// a record written before the last reboot, whose kernel objects are gone, or in another
/// user namespace, whose kernel objects are not this process's to name.
///
/// A kernel object's name can be another VM's once the object is deleted, so its record
/// is rewritten without it (`persist`) before it is deleted: a kill in between leaks the
/// object instead of leaving a record that would delete a namesake. When one cannot be
/// deleted, the older kernel objects stay as well, because they are what keeps its names
/// and addresses this owner's (the namespace and the veth outlive the rules that name
/// them).
async fn undo_all(
    id: &str,
    resources: Vec<Resource>,
    same_boot: bool,
    persist: impl Fn(&[Resource]) -> Result<()>,
) -> Vec<(Resource, String)> {
    let mut pending = resources;
    // Newest first.
    let mut remaining: Vec<(Resource, String)> = Vec::new();
    let mut hold_kernel: Option<String> = None;
    let record = |pending: &[Resource], remaining: &[(Resource, String)]| -> Vec<Resource> {
        pending
            .iter()
            .cloned()
            .chain(remaining.iter().rev().map(|(r, _)| r.clone()))
            .collect()
    };
    while let Some(resource) = pending.pop() {
        if !resource.is_kernel_object() {
            match undo(&resource).await {
                Undo::Done => debug!(owner = %id, %resource, "undone"),
                Undo::Kept(why) => remaining.push((resource, why)),
                Undo::InUse(why) => remaining.push((resource, format!("{IN_USE}{why}"))),
            }
            continue;
        }
        if !same_boot {
            debug!(owner = %id, %resource, "recorded before the last boot or in another user namespace; left alone");
            continue;
        }
        if let Some(why) = &hold_kernel {
            remaining.push((resource, why.clone()));
            continue;
        }
        if let Err(error) = persist(&record(&pending, &remaining)) {
            let why = format!("its record could not be retired first: {error:#}");
            hold_kernel = Some(why.clone());
            remaining.push((resource, why));
            continue;
        }
        let left = match undo(&resource).await {
            Undo::Done => {
                debug!(owner = %id, %resource, "undone");
                continue;
            }
            Undo::Kept(why) => why,
            Undo::InUse(why) => format!("{IN_USE}{why}"),
        };
        hold_kernel = Some(format!("{IN_USE}{resource} stays"));
        remaining.push((resource, left));
        // Still this owner's: record it again.
        let _ = persist(&record(&pending, &remaining));
    }
    remaining.reverse();
    remaining
}

async fn undo(resource: &Resource) -> Undo {
    match resource {
        Resource::RuntimeDir { path } => undo_runtime_dir(path).await,
        Resource::SnapshotStaging { path, lock } => undo_snapshot_staging(path, lock).await,
        Resource::Unknown => Undo::Done,
        Resource::Temp { path } => undo_temp(path).await,
        Resource::FetchedSnapshot { path, generation } => {
            undo_fetched_snapshot(path, *generation).await
        }
        Resource::LinkedMemory { path, link } => undo_linked_memory(path, link),
        Resource::Socket { path, inode } => match tokio::fs::symlink_metadata(path).await {
            Ok(found) if std::os::unix::fs::MetadataExt::ino(&found) != *inode => Undo::Done,
            _ => undo_temp(path).await,
        },
        Resource::Netns { name } => {
            undo_result(crate::network::namespace::delete_namespace(name).await)
        }
        Resource::Link { name } => undo_result(crate::network::veth::delete_veth_pair(name).await),
        Resource::Rule { program, args } => undo_rule(program, args).await,
        Resource::HostRoute { guest_ip, via } => {
            undo_result(crate::network::veth::delete_host_route_to_guest(guest_ip, via).await)
        }
        Resource::GlobalNat => {
            undo_result(crate::network::portmap::cleanup_global_nat_if_unused().await)
        }
        Resource::RoutedAddress {
            address,
            iface,
            masquerade,
        } => crate::network::routed::release_address(*address, iface, *masquerade).await,
    }
}

fn undo_result(result: Result<()>) -> Undo {
    match result {
        Ok(()) => Undo::Done,
        Err(error) => Undo::Kept(format!("{error:#}")),
    }
}

async fn undo_fetched_snapshot(path: &Path, generation: uuid::Uuid) -> Undo {
    if !path.exists() {
        // Never installed, or removed.
        return Undo::Done;
    }
    let Some((name, root)) = path.file_name().zip(path.parent()) else {
        return Undo::Kept(format!("{} is no snapshot's path", path.display()));
    };
    // The tag's lock, which a create of it takes and every VM of it shares.
    let mut lock = name.to_os_string();
    lock.push(".lock");
    let held = match crate::utils::open_shared_lock_file(&root.join(lock)) {
        Ok(file) => file,
        Err(error) => return Undo::Kept(format!("cannot open the snapshot's lock: {error}")),
    };
    match held.try_lock().map_err(std::io::Error::from) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
            return Undo::InUse(format!("a VM or a command uses {}", path.display()))
        }
        Err(error) => return Undo::Kept(format!("cannot lock the snapshot: {error}")),
    }
    let snapshots = crate::storage::SnapshotManager::new(root.to_path_buf());
    let installed = snapshots
        .load_snapshot_with_generation(&name.to_string_lossy())
        .await;
    let removed = match installed {
        // A snapshot is renamed to its place with its config, so this is the rest of one whose
        // removal was killed.
        _ if !path.join("config.json").exists() => crate::storage::disk::remove_snapshot_dir(path)
            .await
            .map_err(Into::into),
        Ok((_, installed)) if installed.generation_id() != generation => Ok(()),
        Ok(_) => crate::storage::disk::remove_snapshot_dir(path)
            .await
            .map_err(Into::into),
        Err(error) => Err(error),
    };
    drop(held);
    undo_result(removed)
}

/// Delete a rule recorded by the arguments that appended it.
async fn undo_rule(program: &str, args: &[String]) -> Undo {
    let mut delete = args.to_vec();
    let Some(append) = delete.iter().position(|arg| arg == "-A") else {
        return Undo::Kept(format!("{program} rule {args:?} has no -A"));
    };
    delete[append] = "-D".to_string();
    match crate::utils::helper_command(program)
        .args(&delete)
        .output()
        .await
    {
        Ok(output) if output.status.success() => Undo::Done,
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            // The rule is not there: never added, or removed already.
            if stderr.contains("Bad rule")
                || stderr.contains("does a matching rule exist")
                || stderr.contains("No chain")
                || stderr.contains("does not exist")
            {
                Undo::Done
            } else {
                Undo::Kept(stderr.trim().to_string())
            }
        }
        Err(error) => Undo::Kept(error.to_string()),
    }
}

async fn undo_runtime_dir(path: &Path) -> Undo {
    // A VM's disk directory goes the way teardown sends it, through its store.
    let Some((data_dir, vm_id)) = crate::paths::split_vm_disk_dir(path) else {
        return remove_tree(path).await;
    };
    match crate::storage::vm_disks::VmDiskStore::open(&data_dir, crate::utils::effective_uid())
        .retire(&vm_id)
        .await
    {
        Ok(()) => Undo::Done,
        Err(error) => Undo::Kept(format!("{error:#}")),
    }
}

/// Remove a directory tree. A directory without owner write (an image layer's
/// `/proc`, a `--disk-dir` copy that kept its modes) blocks the removal of what it holds,
/// and the tree is being deleted, so its modes go first.
async fn remove_tree(path: &Path) -> Undo {
    let path = path.to_path_buf();
    let removed = tokio::task::spawn_blocking(move || {
        crate::storage::disk_dir::make_removable(&path);
        std::fs::remove_dir_all(&path)
    })
    .await;
    match removed {
        Ok(Ok(())) => Undo::Done,
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => Undo::Done,
        Ok(Err(error)) => Undo::Kept(error.to_string()),
        Err(error) => Undo::Kept(error.to_string()),
    }
}

/// Remove `path`, a memory file of a create that did not finish, unless the published
/// snapshot's `link` names it. The check and the removal hold the snapshot's generation lock
/// (`<snapshot>.lock`), so a create replacing that snapshot meanwhile, whose rename leaves no
/// link for a moment, cannot make the check miss a published file; a busy snapshot is left
/// for a later reclaim. With the snapshots directory itself gone no link can name the file,
/// and it is removed.
fn undo_linked_memory(path: &Path, link: &Path) -> Undo {
    undo_linked_memory_with(path, link, &|link| std::fs::read_link(link))
}

/// [`undo_linked_memory`] with the link's read passed in, for the tests. A link that cannot be
/// read for another reason than being absent or not a link (a permission or I/O error) cannot
/// rule out that it names the file, which is then kept.
fn undo_linked_memory_with(
    path: &Path,
    link: &Path,
    read_link: &dyn Fn(&Path) -> std::io::Result<PathBuf>,
) -> Undo {
    let remove = || match std::fs::remove_file(path) {
        Ok(()) => Undo::Done,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Undo::Done,
        Err(error) => Undo::Kept(error.to_string()),
    };
    // a relative link (a relative FCVM_DATA_DIR) resolves against whatever directory this
    // process runs in, so it cannot say whether the published snapshot names the file
    if link.is_relative() {
        return Undo::Kept(format!("{} is a relative path", link.display()));
    }
    let Some(snapshot) = link.parent() else {
        return remove();
    };
    let lock_path = crate::commands::common::snapshot_sibling(snapshot, "lock");
    let lock = match crate::utils::open_shared_lock_file(&lock_path) {
        Ok(lock) => lock,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return remove(),
        Err(error) => return Undo::Kept(format!("opening {}: {error}", lock_path.display())),
    };
    if let Err(error) = lock.try_lock().map_err(std::io::Error::from) {
        return Undo::Kept(format!("{} is held: {error}", lock_path.display()));
    }
    match read_link(link) {
        Ok(target) if target == path => Undo::Done,
        Ok(_) => remove(),
        // absent, or a regular file: a snapshot published without --memory-dir took the tag
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::EINVAL) =>
        {
            remove()
        }
        Err(error) => Undo::Kept(format!("reading {}: {error}", link.display())),
    }
}

async fn undo_temp(path: &Path) -> Undo {
    let removed = match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.is_dir() => return remove_tree(path).await,
        Ok(_) => tokio::fs::remove_file(path).await,
        Err(error) => Err(error),
    };
    match removed {
        Ok(()) => Undo::Done,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Undo::Done,
        Err(error) => Undo::Kept(error.to_string()),
    }
}

/// Remove a snapshot staging directory that no create is using. A create holds the tag's
/// lock exclusively from before it makes the directory until it has renamed or removed it,
/// so the lock is taken here without waiting and held across the removal: a create that
/// holds it keeps its directory, and a create that starts meanwhile waits for the removal
/// to finish before it stages.
async fn undo_snapshot_staging(path: &Path, lock: &Path) -> Undo {
    match tokio::fs::symlink_metadata(path).await {
        Ok(_) => {}
        // Renamed into place, or removed by a later create of the tag. The lock is not
        // opened: that would make a lock file for a tag that may be gone.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Undo::Done,
        Err(error) => return Undo::Kept(format!("cannot stat {}: {error}", path.display())),
    }
    // Never truncated or unlinked: every holder locks this one inode.
    let held = match std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock)
    {
        Ok(file) => file,
        Err(error) => return Undo::Kept(format!("cannot open {}: {error}", lock.display())),
    };
    match held.try_lock().map_err(std::io::Error::from) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
            return Undo::InUse(format!(
                "{} is locked by a snapshot command that is running",
                lock.display()
            ))
        }
        Err(error) => return Undo::Kept(format!("cannot lock {}: {error}", lock.display())),
    }
    let removed = crate::storage::disk::remove_snapshot_dir(path).await;
    drop(held);
    match removed {
        Ok(()) => Undo::Done,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Undo::Done,
        Err(error) => Undo::Kept(error.to_string()),
    }
}

/// The record of a snapshot staging directory, for the create that makes it
/// ([`record_snapshot_staging_in`]).
///
/// Dropping it deletes the record when the directory is gone, which is how every create
/// leaves it: renamed into place, or removed on a failure. The create still holds the tag's
/// lock then, so no other create can have made the directory again. A directory that is
/// still there (an early return that removed nothing, a cancelled create) keeps its record,
/// and the next sweep removes both. A SIGKILLed create drops nothing, and the next sweep
/// does the same.
pub struct SnapshotStagingRecord {
    path: PathBuf,
    owner: Option<Owner>,
}

/// Record the staging directory `path` of a snapshot whose tag lock is `lock`, before
/// making it, in the owner directory `owners`. The caller holds `lock` exclusively, and
/// keeps the returned record until it has renamed `path` into place or removed it.
pub fn record_snapshot_staging_in(
    owners: &Path,
    path: &Path,
    lock: &Path,
) -> Result<SnapshotStagingRecord> {
    // An owner of its own: `snapshot create` runs in a process that owns no VM.
    let owner = Owner::begin_in(
        owners,
        &format!("snapshot-staging-{}", uuid::Uuid::new_v4().simple()),
    )?;
    owner.record(Resource::SnapshotStaging {
        path: path.to_path_buf(),
        lock: lock.to_path_buf(),
    })?;
    Ok(SnapshotStagingRecord {
        path: path.to_path_buf(),
        owner: Some(owner),
    })
}

impl Drop for SnapshotStagingRecord {
    fn drop(&mut self) {
        let Some(owner) = self.owner.take() else {
            return;
        };
        match std::fs::symlink_metadata(&self.path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Err(error) = owner.discard() {
                    warn!(path = %self.path.display(), error = %format!("{error:#}"),
                        "deleting a snapshot staging directory's record");
                }
            }
            // Still there, or unreadable: the record stays for the next sweep.
            _ => drop(owner),
        }
    }
}

/// What one [`reclaim_abandoned_in`] pass did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Reclaimed {
    /// Records of owners that exited without completing, now deleted.
    pub owners: usize,
    /// Resources undone.
    pub resources: usize,
    /// Resources that stay recorded for a later pass.
    pub remaining: usize,
    /// The part of `remaining` that belongs to records with a scope ([`SCOPE_ENV`]), by
    /// scope. Records without one are in `remaining` only.
    pub scoped: std::collections::BTreeMap<String, usize>,
    /// Disk directories no record names (a record in a runtime directory goes with the
    /// boot) that could not be removed. They carry no scope, so a module counts them as
    /// its own: they are the user's own leftovers, and ignoring them would call a sweep
    /// clean that left a disk behind.
    pub orphans_left: usize,
}

impl Reclaimed {
    fn add(&mut self, other: Reclaimed) {
        self.owners += other.owners;
        self.resources += other.resources;
        self.remaining += other.remaining;
        self.orphans_left += other.orphans_left;
        for (scope, n) in other.scoped {
            *self.scoped.entry(scope).or_default() += n;
        }
    }
}

/// One user's owner records: the store's directory and this boot's, and the data directory
/// whose VM disk directories the disk scan looks at.
#[derive(Debug, Clone)]
pub struct Records {
    /// `<data_dir>/reclaim/<this user>`: owners of files no enumeration finds ([`Owner::begin`]).
    /// None when it cannot be made or read, and then the disk scan does not run: it could
    /// not see a record kept there.
    pub store: Option<PathBuf>,
    /// `<runtime>/reclaim/<this user>`: VM owners ([`Owner::begin_vm`]). None when the store
    /// has no runtime directory in this boot, so no VM of this boot, or when that could not
    /// be read; then the disk scan does not run.
    pub boot: Option<PathBuf>,
    /// The data directory: the disk directories are in its `vm-disks`.
    pub data_dir: PathBuf,
}

impl Records {
    /// This user's records for a command that does not start a VM (setup, an import, the
    /// fleet's reap).
    fn for_reader() -> Self {
        Self::with_boot(reader_boot(|| {
            crate::paths::bind_runtime_dir(crate::runtime_dir::Access::Read)
                .map(|bound| bound.then(crate::paths::runtime_dir))
        }))
    }

    /// This user's records with this boot's owner directory `boot`.
    fn with_boot(boot: Option<PathBuf>) -> Self {
        let store = owner_dir()
            .map_err(|error| warn!(error = %format!("{error:#}"), "cannot read the store's owner records"))
            .ok();
        Self {
            store,
            boot,
            data_dir: crate::paths::data_dir(),
        }
    }

    /// Where a launch takes its turn to sweep: this boot's directory, so that a launch that
    /// does not sweep reads one file off the store.
    fn turn_dir(&self) -> Option<&Path> {
        self.boot.as_deref().or(self.store.as_deref())
    }
}

/// The area of a data directory, and of a runtime directory, that holds owner records.
pub(crate) const AREA: &str = "reclaim";

/// The runtime directory, bound for writing: where a VM start keeps its owner record.
fn bound_runtime_dir() -> Result<PathBuf> {
    crate::paths::bind_runtime_dir(crate::runtime_dir::Access::Write)
        .context("binding the runtime directory for the VM's owner record")?;
    Ok(crate::paths::runtime_dir())
}

/// This user's owner directory in this boot's runtime directory, for a launch.
fn boot_owner_dir() -> Result<PathBuf> {
    owner_dir_under(&bound_runtime_dir()?, AREA)
}

/// This user's owner directory in this boot's runtime directory, for a command that does not
/// start a VM. `read` reads the store's binding and returns its runtime directory, or `None`
/// when no VM has bound the store in this boot. A reader never binds the store: the first
/// command to bind it chooses the boot's runtime directory, and a setup that chose the
/// store's own place before `sudo fcvm setup --runtime-dir` made the tmpfs base would keep
/// every start of the boot on the store. With no binding, or one that cannot be read, there
/// is no owner directory of this boot and the disk scan does not run; the first VM start's
/// sweep runs it.
fn reader_boot(read: impl FnOnce() -> Result<Option<PathBuf>>) -> Option<PathBuf> {
    match read() {
        Ok(Some(runtime)) => owner_dir_under(&runtime, AREA)
            .map_err(|error| warn!(error = %format!("{error:#}"), "cannot read this boot's owner records"))
            .ok(),
        Ok(None) => None,
        Err(error) => {
            warn!(error = %format!("{error:#}"), "cannot locate this boot's owner records");
            None
        }
    }
}

/// Whether `name` is a VM id: `vm-` and 32 lowercase hex digits (`generate_vm_id`).
pub(crate) fn is_vm_id(name: &str) -> bool {
    name.strip_prefix("vm-").is_some_and(|hex| {
        hex.len() == 32
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// Whether `path` is the disk directory of the VM `id`, `.../vm-disks/<bucket>/<id>`
/// (`crate::paths::vm_disk_dir`): what the disk scan finds without a record.
fn is_vm_disk_dir_of(path: &Path, id: &str) -> bool {
    let bucket = path.parent();
    is_vm_id(id)
        && path.file_name() == Some(std::ffi::OsStr::new(id))
        && bucket.and_then(Path::file_name)
            == Some(std::ffi::OsStr::new(&crate::store_buckets::name(id)))
        && bucket.and_then(Path::parent).and_then(Path::file_name)
            == Some(std::ffi::OsStr::new("vm-disks"))
}

/// Reclaim what every owner that exited without completing recorded, in this user's
/// owner directories, the store's and this boot's, and remove the disk directories an
/// earlier boot left: the sweep. Called when a command that needs the room starts, and by a
/// VM launch through [`reclaim_abandoned_if_due`]. Never waits on a live owner, and never
/// fails its caller: what it cannot undo is logged and left for the next sweep.
pub async fn reclaim_abandoned() -> Reclaimed {
    collect_pmem_temps().await;
    reclaim_records(&Records::for_reader()).await
}

/// The sweep of `records`: both owner directories, then the disk scan.
pub async fn reclaim_records(records: &Records) -> Reclaimed {
    reclaim_records_as(records, DiskScan::new()).await
}

/// [`reclaim_records`] as `scan` says: for root, the earlier boots' directories root's owner
/// directories kept in a user's places go too.
async fn reclaim_records_as(records: &Records, scan: DiskScan) -> Reclaimed {
    let mut done = Reclaimed::default();
    for dir in [&records.store, &records.boot].into_iter().flatten() {
        done.add(reclaim_abandoned_in(dir).await);
    }
    remove_earlier_boots_as(records, scan.euid);
    done.add(reclaim_disk_dirs_with(records, scan, || {}).await);
    // What earlier retires of this user left goes here at the latest.
    crate::storage::vm_disks::VmDiskStore::open(&records.data_dir, scan.euid)
        .reclaim()
        .await;
    done
}

/// The runtime directory this boot's owner directory `boot` (`<runtime>/reclaim/<user>`) is
/// in.
fn runtime_of(boot: &Path) -> Option<&Path> {
    boot.parent().and_then(Path::parent)
}

/// [`crate::runtime_dir::remove_earlier_boots_as_root`] for the sweep of `records` run as
/// `euid`.
fn remove_earlier_boots_as(records: &Records, euid: u32) {
    if euid != 0 {
        return;
    }
    let host = match crate::runtime_dir::Host::current() {
        Ok(host) => crate::runtime_dir::Host { euid, ..host },
        Err(error) => {
            debug!(error = %format!("{error:#}"), "cannot read the boot id; earlier boots' directories left");
            return;
        }
    };
    crate::runtime_dir::remove_earlier_boots_as_root(
        &records.data_dir,
        records.boot.as_deref().and_then(runtime_of),
        &host,
    );
}

/// The pmem store keeps its own record of who is using `tmp/`: its lock.
async fn collect_pmem_temps() {
    let data_dir = crate::paths::data_dir();
    match tokio::task::spawn_blocking(move || {
        crate::storage::pmem_store::collect_abandoned_temps(&data_dir)
    })
    .await
    {
        Ok(Ok(0)) => {}
        Ok(Ok(removed)) => info!(removed, "removed temps of killed pmem ingests"),
        Ok(Err(error)) => warn!(error = %format!("{error:#}"), "cannot collect pmem store temps"),
        Err(error) => warn!(%error, "cannot collect pmem store temps"),
    }
}

/// [`reclaim_abandoned`] for a VM launch: the sweep, unless one began in this boot less
/// than [`RECLAIM_EVERY`] ago or another launch is sweeping now. A launch that does not
/// sweep opens and reads one stamp, in this boot's runtime directory, whatever the number of
/// VMs running.
pub async fn reclaim_abandoned_if_due() -> Reclaimed {
    let boot = match boot_owner_dir() {
        Ok(dir) => dir,
        Err(error) => {
            warn!(error = %format!("{error:#}"), "cannot reclaim resources of exited fcvm processes");
            return Reclaimed::default();
        }
    };
    // Only a launch that sweeps reads the store's owner directory.
    let Some(_sweeping) = take_turn(&boot, crate::sweep::RECLAIM.interval()) else {
        return Reclaimed::default();
    };
    collect_pmem_temps().await;
    reclaim_records(&Records::with_boot(Some(boot))).await
}

/// [`reclaim_abandoned_if_due`] for explicit records, with an explicit interval: the turn
/// is taken in [`Records::turn_dir`]. The pmem store's temps are collected with the sweep,
/// as [`reclaim_abandoned`] does.
pub async fn reclaim_abandoned_if_due_in(
    records: &Records,
    every: std::time::Duration,
) -> Reclaimed {
    let Some(turn_dir) = records.turn_dir() else {
        return Reclaimed::default();
    };
    let Some(_sweeping) = take_turn(turn_dir, every) else {
        return Reclaimed::default();
    };
    collect_pmem_temps().await;
    reclaim_records(records).await
}

/// Whether this launch sweeps: `Some` holds the turn (or nothing, when the turn could not be
/// read and the launch sweeps anyway); `None` when another launch swept lately or sweeps now.
fn take_turn(path: &Path, every: std::time::Duration) -> Option<Option<crate::sweep::Turn>> {
    // With a zero interval every launch has a turn, beside whichever launch is sweeping.
    match take_sweep(path, every) {
        Ok(Some(turn)) => Some(Some(turn)),
        // Swept lately, or being swept by another launch.
        Ok(None) => None,
        Err(error) => {
            warn!(dir = %path.display(), error = %format!("{error:#}"), "cannot tell whether a sweep is due; sweeping");
            Some(None)
        }
    }
}

/// Set the stamp of the owner directory `path` to a sweep that began `ago` before now, for
/// tests of what a launch does with a fresh stamp and with an old one.
#[doc(hidden)]
pub fn set_sweep_stamp(path: &Path, ago: std::time::Duration) -> Result<()> {
    let dir = OwnerDir::open(path)?;
    crate::sweep::set_stamp(&dir.sweep_place(), ago)
}

/// The turn to sweep the owner directory at `path` now ([`crate::sweep::turn_if_due`]):
/// `None` when a sweep began less than `every` ago or another launch is sweeping. Held for
/// the length of the sweep.
fn take_sweep(path: &Path, every: std::time::Duration) -> Result<Option<crate::sweep::Turn>> {
    let dir = OwnerDir::open(path)?;
    crate::sweep::turn_if_due(&dir.sweep_place(), every)
}

/// How long a launch that cannot go on without a sweep waits for the launch that is
/// sweeping ([`reclaim_abandoned_on_contention`]).
const CONTENTION_SWEEP_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// The sweep, for a launch that has just been refused something a killed VM may still
/// hold (a bridged launch that found no free subnet), whatever the stamp says. It waits for
/// a sweep in progress, for [`CONTENTION_SWEEP_WAIT`] at most, because that sweep may be
/// freeing what the launch needs and two sweeps at once undo the same records no faster;
/// then it sweeps itself, since the other listed the records before this launch was refused.
pub async fn reclaim_abandoned_on_contention() -> Reclaimed {
    let boot = match boot_owner_dir() {
        Ok(dir) => dir,
        Err(error) => {
            warn!(error = %format!("{error:#}"), "cannot reclaim resources of exited fcvm processes");
            return Reclaimed::default();
        }
    };
    reclaim_abandoned_on_contention_in(&Records::with_boot(Some(boot)), CONTENTION_SWEEP_WAIT).await
}

/// [`reclaim_abandoned_on_contention`] for explicit records, with an explicit wait.
pub async fn reclaim_abandoned_on_contention_in(
    records: &Records,
    wait: std::time::Duration,
) -> Reclaimed {
    let Some(path) = records.turn_dir() else {
        return reclaim_records(records).await;
    };
    let deadline = tokio::time::Instant::now() + wait;
    let _sweeping = loop {
        let taken = OwnerDir::open(path).and_then(|dir| crate::sweep::turn_now(&dir.sweep_place()));
        match taken {
            Ok(Some(lock)) => break Some(lock),
            Ok(None) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            // Still held after the wait: sweep beside it, as two launches always could.
            Ok(None) => break None,
            Err(error) => {
                warn!(dir = %path.display(), error = %format!("{error:#}"), "cannot take the sweep lock; sweeping without it");
                break None;
            }
        }
    };
    reclaim_records(records).await
}

/// In this boot's owner directory: `.disk-scan-done` once the disk scan has found the disk
/// directories no record names in this boot, and `.disk-scan-left` with the ids of those it
/// has not removed yet. The scan's lock and stamp are the sweep place keyed `disk-scan`.
/// Dotted, and ending in neither `.lock` nor `.json`, so no sweep takes them for an owner's.
const DISK_SCAN_DONE: &str = ".disk-scan-done";
const DISK_SCAN_LEFT: &str = ".disk-scan-left";
const DISK_SCAN_KEY: &str = "disk-scan";

/// How long after a disk scan began the next may begin, while the scan is not finished: it
/// could not read an owner directory, or it could not remove a disk directory. A sweep
/// that finds the scan unfinished inside this interval reads one stamp and goes on.
const DISK_SCAN_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// How a disk scan runs: as which uid, how long after an attempt that left work the next
/// may begin, and how a disk directory is removed. The tests stand in for each.
#[derive(Clone, Copy)]
struct DiskScan {
    euid: u32,
    every: std::time::Duration,
    /// None: retire it through its store, as teardown does
    /// (`crate::storage::vm_disks::VmDiskStore::retire`). A test stands in with a function.
    remove: Option<fn(&Path) -> std::io::Result<()>>,
}

impl DiskScan {
    fn new() -> Self {
        Self {
            euid: nix::unistd::geteuid().as_raw(),
            every: DISK_SCAN_EVERY,
            remove: None,
        }
    }
}

/// Remove the disk directories of this user's VMs that no owner record names: what VMs of
/// an earlier boot left, whose records went with that boot's runtime directory. Once a boot
/// per user, because a VM of this boot always has a record from before its disk directory
/// exists until after it is gone (see the module documentation).
#[cfg(test)]
async fn reclaim_disk_dirs(records: &Records) -> Reclaimed {
    reclaim_disk_dirs_with(records, DiskScan::new(), || {}).await
}

/// [`reclaim_disk_dirs`] run as `scan` says, running `between` after the disk directories
/// are listed and before the records are: the tests' hook into the window the order closes.
async fn reclaim_disk_dirs_with(
    records: &Records,
    scan: DiskScan,
    between: impl FnOnce(),
) -> Reclaimed {
    let Some(store) = records.store.as_deref() else {
        return Reclaimed::default();
    };
    match records.boot.as_deref() {
        // Only where the binding replaced one of an earlier boot is every VM of this boot's
        // record in this boot's owner directories (#2441).
        Some(boot) if runtime_of(boot).is_some_and(crate::runtime_dir::follows_an_earlier_boot) => {
            scan_in_boot(records, store, boot, scan, between).await
        }
        Some(_) => Reclaimed::default(),
        None => scan_before_any_start(records, store, scan, between).await,
    }
}

/// The disk scan of a command that does not start a VM, on a store no command has bound in
/// this boot (#2439): while the store's binding is of an earlier boot, under the binding
/// lock that keeps it so, every disk directory of this user is an earlier boot's VM's, or
/// one an older build recorded on the store. The two listings are made under the lock, in
/// the scan's order; the removals after it, since a VM's id is never used again. Nothing
/// is marked: the first VM start's scan of the boot lists again and finds what is left.
async fn scan_before_any_start(
    records: &Records,
    store: &Path,
    scan: DiskScan,
    between: impl FnOnce(),
) -> Reclaimed {
    let listed = (|| -> Result<Option<Vec<DiskDir>>> {
        let host = crate::runtime_dir::Host::current()?;
        let Some(_unbound) =
            crate::runtime_dir::hold_unbound_since_an_earlier_boot(&records.data_dir, &host)?
        else {
            return Ok(None);
        };
        let disks = disk_dirs_of(&records.data_dir, scan.euid)?;
        between();
        let area = store
            .parent()
            .context("an owner directory has a parent")?
            .to_path_buf();
        unrecorded(disks, &[area], scan.euid).map(Some)
    })();
    match listed {
        Ok(Some(orphans)) => remove_orphans(orphans, scan, false).await.0,
        Ok(None) => Reclaimed::default(),
        Err(error) => {
            warn!(error = %format!("{error:#}"), "cannot scan for disk directories of an earlier boot; removing none");
            Reclaimed::default()
        }
    }
}

/// The disk scan of a sweep with this boot's owner directory `boot`: the first attempt of
/// the boot lists the disk directories and the records, writes the ids of the disk
/// directories no record names to `.disk-scan-left` and marks the scan done; that attempt
/// and every later one remove what `.disk-scan-left` names and keep the rest there. A VM's
/// id is never reused, so a disk directory without a record stays without one. An attempt
/// that leaves work, whether it could not read an owner directory or could not remove a disk
/// directory, holds off the next for [`DiskScan::every`].
async fn scan_in_boot(
    records: &Records,
    store: &Path,
    boot: &Path,
    scan: DiskScan,
    between: impl FnOnce(),
) -> Reclaimed {
    let found = (|| -> Result<Option<Result<Attempt, usize>>> {
        let dir = OwnerDir::open(boot)?;
        let finished = |dir: &OwnerDir| -> Result<bool> {
            Ok(dir.identity(DISK_SCAN_DONE)?.is_some() && dir.identity(DISK_SCAN_LEFT)?.is_none())
        };
        if finished(&dir)? {
            return Ok(None);
        }
        let place = crate::sweep::Place::keyed(&dir.fd, &dir.path, DISK_SCAN_KEY);
        let Some(turn) = crate::sweep::turn_if_due(&place, scan.every)? else {
            // Inside the retry interval: report the disk directories the record names that
            // still exist, reading the record by name and retrying nothing.
            if dir.identity(DISK_SCAN_DONE)?.is_some() {
                let pending = read_left(&dir, &records.data_dir)?
                    .iter()
                    .filter(|(_, path)| std::fs::symlink_metadata(path).is_ok())
                    .count();
                if pending > 0 {
                    return Ok(Some(Err(pending)));
                }
            }
            return Ok(None);
        };
        if finished(&dir)? {
            return Ok(None);
        }
        if dir.identity(DISK_SCAN_DONE)?.is_some() {
            let left = read_left(&dir, &records.data_dir)?;
            return Ok(Some(Ok(Attempt {
                _turn: turn,
                dir,
                pending: left,
                retry: true,
            })));
        }
        // The disk directories first, the records after: see the module documentation.
        let disks = disk_dirs_of(&records.data_dir, scan.euid)?;
        between();
        let mut areas = Vec::new();
        for owners in [store, boot] {
            areas.push(
                owners
                    .parent()
                    .context("an owner directory has a parent")?
                    .to_path_buf(),
            );
        }
        let orphans = unrecorded(disks, &areas, scan.euid)?;
        write_left(&dir, &orphans)?;
        dir.open_file(
            DISK_SCAN_DONE,
            nix::fcntl::OFlag::O_CREAT | nix::fcntl::OFlag::O_WRONLY,
        )
        .with_context(|| format!("creating {}", dir.display(DISK_SCAN_DONE)))?;
        Ok(Some(Ok(Attempt {
            _turn: turn,
            dir,
            pending: orphans,
            retry: false,
        })))
    })();
    let attempt = match found {
        Ok(Some(Ok(found))) => found,
        Ok(Some(Err(pending))) => {
            return Reclaimed {
                remaining: pending,
                orphans_left: pending,
                ..Reclaimed::default()
            };
        }
        Ok(None) => return Reclaimed::default(),
        Err(error) => {
            warn!(error = %format!("{error:#}"), "cannot scan for disk directories of an earlier boot; removing none, and trying again in a minute");
            return Reclaimed::default();
        }
    };
    let (done, left) = remove_orphans(attempt.pending, scan, attempt.retry).await;
    let recorded = if left.is_empty() {
        attempt.dir.remove(DISK_SCAN_LEFT)
    } else {
        write_left(&attempt.dir, &left)
    };
    if let Err(error) = recorded {
        warn!(error = %format!("{error:#}"), "cannot record which disk directories of an earlier boot are left");
    }
    done
}

/// One attempt of a disk scan in this boot's owner directory: its turn, held until it is
/// done, the owner directory, the disk directories to remove, and whether they come from
/// `.disk-scan-left` rather than a listing.
struct Attempt {
    _turn: crate::sweep::Turn,
    dir: OwnerDir,
    pending: Vec<DiskDir>,
    retry: bool,
}

/// The disk directories in `disks` that no record of `euid` in the owner areas `areas`
/// names.
fn unrecorded(disks: Vec<DiskDir>, areas: &[PathBuf], euid: u32) -> Result<Vec<DiskDir>> {
    let mut recorded = std::collections::HashSet::new();
    for area in areas {
        recorded.extend(recorded_ids(area, euid)?);
    }
    Ok(disks
        .into_iter()
        .filter(|(id, _)| !recorded.contains(id))
        .collect())
}

/// What became of a disk directory the scan found without a record.
enum Removal {
    Removed,
    /// Not there by the time it was to be removed (its VM's teardown removed it between the
    /// two listings), or not a directory of this user's: nothing this scan did.
    Gone,
    Kept(String),
}

/// Remove `orphans`: what was done, and the ones still there. A failure is a warning on
/// the first attempt and debug on the retries (`quiet`).
async fn remove_orphans(
    orphans: Vec<DiskDir>,
    scan: DiskScan,
    quiet: bool,
) -> (Reclaimed, Vec<DiskDir>) {
    let mut done = Reclaimed::default();
    let mut left = Vec::new();
    for (id, path) in orphans {
        match remove_orphan(&path, scan).await {
            Removal::Removed => {
                info!(vm_id = %id, dir = %path.display(), "removed a disk directory no owner records, left by a VM of an earlier boot");
                done.resources += 1;
            }
            Removal::Gone => {
                debug!(vm_id = %id, dir = %path.display(), "a disk directory without a record went before the scan removed it");
            }
            Removal::Kept(why) => {
                if quiet {
                    debug!(vm_id = %id, dir = %path.display(), reason = %why, "cannot remove a disk directory of an earlier boot yet");
                } else {
                    warn!(vm_id = %id, dir = %path.display(), reason = %why, "cannot remove a disk directory of an earlier boot yet");
                }
                done.remaining += 1;
                done.orphans_left += 1;
                left.push((id, path));
            }
        }
    }
    (done, left)
}

async fn remove_orphan(path: &Path, scan: DiskScan) -> Removal {
    let path = path.to_path_buf();
    let checked = path.clone();
    let removed = tokio::task::spawn_blocking(move || -> std::io::Result<bool> {
        match std::fs::symlink_metadata(&checked) {
            Ok(metadata) if metadata.is_dir() && metadata.uid() == scan.euid => {}
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        }
        match scan.remove {
            Some(remove) => remove(&checked).map(|()| true),
            None => Ok(true),
        }
    })
    .await;
    let removed = match (removed, scan.remove) {
        (Ok(Ok(true)), None) => Ok(match crate::paths::split_vm_disk_dir(&path) {
            Some((data_dir, vm_id)) => {
                crate::storage::vm_disks::VmDiskStore::open(&data_dir, scan.euid)
                    .retire(&vm_id)
                    .await
                    .map(|()| true)
                    .map_err(|error| std::io::Error::other(format!("{error:#}")))
            }
            None => Ok(false),
        }),
        (other, _) => other,
    };
    match removed {
        Ok(Ok(true)) => Removal::Removed,
        Ok(Ok(false)) => Removal::Gone,
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => Removal::Gone,
        Ok(Err(error)) => Removal::Kept(error.to_string()),
        Err(error) => Removal::Kept(error.to_string()),
    }
}

/// The disk directories `.disk-scan-left` names, under `data_dir`.
fn read_left(dir: &OwnerDir, data_dir: &Path) -> Result<Vec<DiskDir>> {
    let bytes = dir.read(DISK_SCAN_LEFT)?.unwrap_or_default();
    Ok(String::from_utf8_lossy(&bytes)
        .lines()
        .filter(|id| is_vm_id(id))
        .map(|id| {
            (
                id.to_string(),
                crate::paths::vm_disk_dir_under(data_dir, id),
            )
        })
        .collect())
}

/// Write the ids of `left` to `.disk-scan-left`, whole: under a temporary name, renamed.
fn write_left(dir: &OwnerDir, left: &[DiskDir]) -> Result<()> {
    use std::io::Write;
    let temp = format!("{DISK_SCAN_LEFT}.tmp");
    let mut file = dir
        .open_file(
            &temp,
            nix::fcntl::OFlag::O_CREAT | nix::fcntl::OFlag::O_TRUNC | nix::fcntl::OFlag::O_WRONLY,
        )
        .with_context(|| format!("creating {}", dir.display(&temp)))?;
    let ids: String = left.iter().map(|(id, _)| format!("{id}\n")).collect();
    file.write_all(ids.as_bytes())
        .with_context(|| format!("writing {}", dir.display(&temp)))?;
    nix::fcntl::renameat(&dir.fd, temp.as_str(), &dir.fd, DISK_SCAN_LEFT)
        .with_context(|| format!("renaming {} onto {}", dir.display(&temp), DISK_SCAN_LEFT))
}

/// A VM's disk directory: its vm id and its path.
type DiskDir = (String, PathBuf);

/// The disk directories in `<data_dir>/vm-disks/<bucket>/` that are directories owned by
/// `euid`.
fn disk_dirs_of(data_dir: &Path, euid: u32) -> Result<Vec<DiskDir>> {
    let vm_disks = data_dir.join("vm-disks");
    let mut found = Vec::new();
    let buckets = match std::fs::read_dir(&vm_disks) {
        Ok(buckets) => buckets,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(found),
        Err(error) => return Err(error).with_context(|| format!("listing {}", vm_disks.display())),
    };
    for bucket in buckets {
        let bucket = bucket.with_context(|| format!("listing {}", vm_disks.display()))?;
        if !bucket
            .file_name()
            .to_str()
            .is_some_and(crate::store_buckets::is_name)
        {
            continue;
        }
        // A link at a bucket names directories elsewhere, none a VM's.
        if !bucket.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let entries = match std::fs::read_dir(bucket.path()) {
            Ok(entries) => entries,
            // A file, or a bucket that went: nothing of ours.
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::ENOTDIR) | Some(libc::ENOENT)
                ) =>
            {
                continue
            }
            Err(error) => {
                return Err(error).with_context(|| format!("listing {}", bucket.path().display()))
            }
        };
        for entry in entries {
            let entry = entry.with_context(|| format!("listing {}", bucket.path().display()))?;
            let Some(id) = entry
                .file_name()
                .to_str()
                .filter(|n| is_vm_id(n))
                .map(String::from)
            else {
                continue;
            };
            let path = entry.path();
            match std::fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_dir() && metadata.uid() == euid => {
                    found.push((id, path))
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("reading {}", path.display()))
                }
            }
        }
    }
    Ok(found)
}

/// The ids of every owner record in every owner directory owned by `euid` under `area`
/// (`<data_dir>/reclaim` or `<runtime>/reclaim`). A disk directory owned by `euid` was made
/// by a process of that uid, whose owner directory has the same owner, so these are all the
/// records that can name it. An owner directory of `euid` that cannot be opened is an error:
/// a record in it cannot be ruled out.
fn recorded_ids(area: &Path, euid: u32) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    let owners = match std::fs::read_dir(area) {
        Ok(owners) => owners,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(ids),
        Err(error) => return Err(error).with_context(|| format!("listing {}", area.display())),
    };
    for owner in owners {
        let owner = owner.with_context(|| format!("listing {}", area.display()))?;
        let path = owner.path();
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() && metadata.uid() == euid => {}
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
        }
        for dir in OwnerDir::open(&path)?.record_dirs() {
            for name in dir?.names()? {
                if let Some(id) = name
                    .strip_suffix(".lock")
                    .or_else(|| name.strip_suffix(".json"))
                    .or_else(|| name.strip_suffix(".json.tmp"))
                {
                    ids.push(id.to_string());
                }
            }
        }
    }
    Ok(ids)
}

/// [`reclaim_abandoned`] in an explicit owner directory: every bucket of it, and the
/// directory itself.
pub async fn reclaim_abandoned_in(path: &Path) -> Reclaimed {
    let mut done = Reclaimed::default();
    let unreadable = |error: anyhow::Error| warn!(dir = %path.display(), error = %format!("{error:#}"), "cannot read owner records");
    let owner = match OwnerDir::open(path) {
        Ok(owner) => owner,
        Err(error) => {
            unreadable(error);
            return done;
        }
    };
    let started = std::time::Instant::now();
    let (mut owners_seen, mut directories) = (0, 0);
    for dir in owner.record_dirs() {
        match dir {
            Ok(dir) => {
                directories += 1;
                owners_seen += reclaim_dir(&dir, &mut done).await;
            }
            Err(error) => unreadable(error),
        }
    }
    debug!(
        dir = %path.display(),
        owners_seen,
        directories,
        elapsed_us = started.elapsed().as_micros() as u64,
        "swept owner records"
    );
    if done != Reclaimed::default() {
        info!(
            owners = done.owners,
            resources = done.resources,
            remaining = done.remaining,
            "reclaimed resources of fcvm processes that exited without teardown"
        );
    }
    done
}

/// One directory of records in a sweep: a bucket, or the owner directory itself. Returns
/// how many owners it held, alive or not.
async fn reclaim_dir(dir: &OwnerDir, done: &mut Reclaimed) -> usize {
    let names = match dir.names() {
        Ok(names) => names,
        Err(error) => {
            warn!(dir = %dir.path.display(), error = %format!("{error:#}"), "cannot read owner records");
            return 0;
        }
    };
    let mut ids = std::collections::BTreeSet::new();
    for name in &names {
        if let Some(id) = name
            .strip_suffix(".lock")
            .or_else(|| name.strip_suffix(".json"))
        {
            ids.insert(id.to_string());
        }
    }
    let owners_seen = ids.len();
    for id in ids {
        let lock = match lock_owner_file(dir, &id, false) {
            Ok(Some(lock)) => lock,
            // Its owner is alive.
            Ok(None) => continue,
            Err(error) => {
                warn!(owner = %id, error = %format!("{error:#}"), "cannot lock owner record");
                continue;
            }
        };
        let record = match dir.read(&record_name(&id)) {
            Ok(Some(bytes)) => bytes,
            // An owner that recorded nothing, or one that is between creating its lock
            // and taking it (it finds the file gone and makes a new one).
            Ok(None) => {
                if let Err(error) = delete_owner_files(dir, &id, lock) {
                    warn!(owner = %id, error = %format!("{error:#}"), "cannot delete an empty owner lock");
                }
                continue;
            }
            Err(error) => {
                warn!(owner = %id, %error, "cannot read owner record");
                continue;
            }
        };
        let record: Record = match serde_json::from_slice(&record) {
            Ok(record) => record,
            Err(error) => {
                warn!(owner = %id, %error, "cannot parse owner record; leaving it");
                continue;
            }
        };
        let total = record.resources.len();
        // Which kernel objects are still there depends on the boot the record is from.
        let boot = match boot_id() {
            Ok(boot) => boot,
            Err(error) => {
                warn!(owner = %id, error = %format!("{error:#}"), "leaving an owner record");
                done.remaining += total;
                if let Some(scope) = record.scope {
                    *done.scoped.entry(scope).or_default() += total;
                }
                release(lock);
                continue;
            }
        };
        // Kernel objects are this process's to undo only when they were made in this
        // boot and in this user namespace's view of the host (a replaced container's
        // records share this directory; their objects went with it).
        let same_namespace = record.user_namespace.unwrap_or(INITIAL_USER_NAMESPACE)
            == current_user_namespace().unwrap_or(INITIAL_USER_NAMESPACE);
        let same_boot = record.boot_id == boot && same_namespace;
        let remaining = undo_all(&id, record.resources, same_boot, |list| {
            write_record(dir, &id, record.scope.as_deref(), list)
        })
        .await;
        done.resources += total - remaining.len();
        if remaining.is_empty() {
            match delete_owner_files(dir, &id, lock) {
                Ok(()) => done.owners += 1,
                Err(error) => {
                    warn!(owner = %id, error = %format!("{error:#}"), "cannot delete owner record")
                }
            }
            continue;
        }
        done.remaining += remaining.len();
        if let Some(scope) = &record.scope {
            *done.scoped.entry(scope.clone()).or_default() += remaining.len();
        }
        for (resource, why) in &remaining {
            if why.starts_with(IN_USE) {
                debug!(owner = %id, pid = record.pid, %resource, reason = %why, "still in use");
            } else {
                warn!(owner = %id, pid = record.pid, %resource, reason = %why, "cannot reclaim yet");
            }
        }
        let resources: Vec<Resource> = remaining.into_iter().map(|(r, _)| r).collect();
        if let Err(error) = write_record(dir, &id, record.scope.as_deref(), &resources) {
            warn!(owner = %id, error = %format!("{error:#}"), "cannot rewrite owner record");
        }
        release(lock);
    }
    owners_seen
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sweep::{Sweep, LOCK as SWEEP_LOCK, STAMP as SWEEP_STAMP};
    use std::os::unix::fs::PermissionsExt;

    /// The owner records as a caller of the sweep (`crate::sweep::testing`): a data
    /// directory with the store's owner directory and a runtime directory with this boot's,
    /// owners of both kinds that ended without completing, and what a launch does. The turn
    /// is taken in this boot's directory.
    struct RecordsOfALaunch {
        root: tempfile::TempDir,
        runtime: PathBuf,
        records: Records,
    }

    impl RecordsOfALaunch {
        /// Begin an owner that has recorded one resource: for an even `n` a VM owner in
        /// this boot's directory with a directory in the runtime directory, for an odd one
        /// an owner on the store with a temporary file.
        fn owner(&self, kind: &str, n: usize) -> (PathBuf, Owner) {
            if n.is_multiple_of(2) {
                let vm_id = format!("vm-{}", uuid::Uuid::new_v4().simple());
                let dir = crate::paths::vm_runtime_dir_under(&self.runtime, &vm_id);
                let owner = Owner::begin_vm_in(&self.runtime, &vm_id).unwrap();
                owner
                    .record(Resource::RuntimeDir { path: dir.clone() })
                    .unwrap();
                std::fs::create_dir_all(&dir).unwrap();
                return (dir, owner);
            }
            let temp = self.root.path().join(format!("{kind}-{n}.tmp"));
            std::fs::write(&temp, b"x").unwrap();
            let store = self.records.store.as_ref().unwrap();
            let owner = Owner::begin_in(
                store,
                &format!("{kind}-{n}-{}", uuid::Uuid::new_v4().simple()),
            )
            .unwrap();
            owner.record(Resource::Temp { path: temp.clone() }).unwrap();
            (temp, owner)
        }

        fn boot(&self) -> &Path {
            self.records.boot.as_deref().unwrap()
        }
    }

    impl crate::sweep::testing::Caller for RecordsOfALaunch {
        const SWEEP: &'static Sweep = &crate::sweep::RECLAIM;

        fn new() -> Self {
            let (root, runtime, records) = two_areas();
            Self {
                root,
                runtime,
                records,
            }
        }

        fn abandon(&self, n: usize) -> PathBuf {
            // Dropped without completing, as a killed fcvm leaves it.
            self.owner("dead", n).0
        }

        fn live(&self, n: usize) -> (PathBuf, Box<dyn std::any::Any>) {
            let (path, owner) = self.owner("live", n);
            (path, Box::new(owner))
        }

        fn start(&self, every: std::time::Duration) {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(reclaim_abandoned_if_due_in(&self.records, every));
        }

        fn with_place<R>(&self, f: impl FnOnce(&crate::sweep::Place) -> R) -> R {
            f(&OwnerDir::open(self.boot()).unwrap().sweep_place())
        }

        fn listed(&self) -> Vec<PathBuf> {
            let vm_disks = self.records.data_dir.join("vm-disks");
            let mut dirs = vec![vm_disks.clone()];
            for owners in [self.records.store.as_deref().unwrap(), self.boot()] {
                dirs.push(owners.to_path_buf());
                dirs.extend(
                    crate::store_buckets::names()
                        .chain(OLD_BUCKETS.chars().map(String::from))
                        .map(|bucket| owners.join(bucket))
                        .filter(|bucket| bucket.is_dir()),
                );
            }
            dirs
        }
    }

    /// A data directory whose store owner directory exists, a runtime directory in it with
    /// this boot's owner directory, and an empty `vm-disks`.
    fn two_areas() -> (tempfile::TempDir, PathBuf, Records) {
        let root = tempfile::tempdir().unwrap();
        // This boot's name: root's sweep removes every other boot's directory in the place.
        let runtime = root
            .path()
            .join("run")
            .join(crate::runtime_dir::Host::current().unwrap().boot_name());
        std::fs::create_dir_all(&runtime).unwrap();
        // Bound after a reboot: its binding replaced one of an earlier boot.
        std::fs::write(
            runtime.join(crate::runtime_dir::EARLIER_BOOT_FILE),
            b"boot-earlier\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.path().join("vm-disks")).unwrap();
        let records = Records {
            store: Some(owner_dir_in(root.path()).unwrap()),
            boot: Some(owner_dir_under(&runtime, AREA).unwrap()),
            data_dir: root.path().to_path_buf(),
        };
        (root, runtime, records)
    }

    /// Records with the one owner directory `dir`, on the store: no boot area and no binding
    /// read, so no disk scan, and the turn is taken in `dir`.
    fn only(dir: &Path) -> Records {
        Records {
            store: Some(dir.to_path_buf()),
            boot: None,
            data_dir: dir.join("no-data-dir"),
        }
    }

    crate::sweep::testing::caller_matrix!(RecordsOfALaunch);

    /// Every file and directory under `root`, but the runtime directory `run/` in it.
    fn store_tree(root: &Path) -> Vec<PathBuf> {
        fn walk(dir: &Path, skip: &Path, out: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path == skip {
                    continue;
                }
                out.push(path.clone());
                if entry.file_type().unwrap().is_dir() {
                    walk(&path, skip, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(root, &root.join("run"), &mut out);
        out.sort();
        out
    }

    /// A VM start's owner, from its first record to its completion, makes, renames and
    /// removes nothing on the store: its record is in this boot's runtime directory. On
    /// btrfs every such directory operation waited out the commit of the clones' subvolume
    /// snapshots (`.scratch/design.md`).
    #[tokio::test]
    async fn a_vm_owner_writes_nothing_on_the_store() {
        let (root, runtime, _records) = two_areas();
        let before = store_tree(root.path());
        let vm_id = format!("vm-{}", uuid::Uuid::new_v4().simple());
        let owner = Owner::begin_vm_in(&runtime, &vm_id).unwrap();
        owner
            .record(Resource::RuntimeDir {
                path: crate::paths::vm_runtime_dir_under(&runtime, &vm_id),
            })
            .unwrap();
        owner
            .record(Resource::RuntimeDir {
                path: crate::paths::vm_disk_dir_under(root.path(), &vm_id),
            })
            .unwrap();
        owner
            .record(Resource::Netns {
                name: "fcvm-none".into(),
            })
            .unwrap();
        assert_eq!(
            store_tree(root.path()),
            before,
            "a VM owner wrote on the store"
        );
        assert!(
            !record_files(&owner_dir_under(&runtime, AREA).unwrap()).is_empty(),
            "the VM owner's record is not in the runtime directory"
        );
        forget(&vm_id, Resource::is_network).unwrap();
        owner.complete().await.unwrap();
        assert_eq!(
            store_tree(root.path()),
            before,
            "completing wrote on the store"
        );
    }

    /// A record in the runtime directory goes with the boot, so it names only what goes
    /// with the boot too (kernel objects, directories in the runtime directory) and the VM's
    /// own disk directory, which the disk scan finds without a record. Anything else on the
    /// store would outlive its record after a reboot, and is refused.
    #[test]
    fn a_boot_owner_refuses_what_would_outlive_its_record() {
        let (root, runtime, records) = two_areas();
        let vm_id = format!("vm-{}", uuid::Uuid::new_v4().simple());
        let other = format!("vm-{}", uuid::Uuid::new_v4().simple());
        let owner = Owner::begin_vm_in(&runtime, &vm_id).unwrap();
        let elsewhere = root.path().join("elsewhere");
        for refused in [
            Resource::Temp {
                path: elsewhere.clone(),
            },
            Resource::Socket {
                path: elsewhere.clone(),
                inode: 1,
            },
            Resource::LinkedMemory {
                path: elsewhere.clone(),
                link: root.path().join("snapshots/s/memory.bin"),
            },
            Resource::SnapshotStaging {
                path: elsewhere.clone(),
                lock: root.path().join("s.lock"),
            },
            Resource::RuntimeDir {
                path: elsewhere.clone(),
            },
            Resource::RuntimeDir {
                path: crate::paths::vm_disk_dir_under(root.path(), &other),
            },
            Resource::RuntimeDir {
                path: root.path().join("vm-disks").join("zz").join(&vm_id),
            },
        ] {
            assert!(
                owner.record(refused.clone()).is_err(),
                "a VM owner recorded {refused} in the runtime directory"
            );
        }
        for allowed in [
            Resource::RuntimeDir {
                path: crate::paths::vm_runtime_dir_under(&runtime, &vm_id),
            },
            Resource::RuntimeDir {
                path: crate::paths::vm_disk_dir_under(root.path(), &vm_id),
            },
            Resource::Netns {
                name: "fcvm-none".into(),
            },
            Resource::GlobalNat,
        ] {
            owner.record(allowed).unwrap();
        }
        drop(owner);
        // An owner on the store records what it likes.
        let store = Owner::begin_in(records.store.as_ref().unwrap(), "store-temp").unwrap();
        store.record(Resource::Temp { path: elsewhere }).unwrap();
    }

    /// A VM owner killed in this boot leaves its record in this boot's directory, and an
    /// owner of temporaries on the store leaves its record there: one sweep of the launch
    /// removes what each recorded and both records.
    #[tokio::test]
    async fn a_killed_vm_owners_boot_record_is_reclaimed() {
        let (root, runtime, records) = two_areas();
        let vm_id = format!("vm-{}", uuid::Uuid::new_v4().simple());
        let vm_runtime = crate::paths::vm_runtime_dir_under(&runtime, &vm_id);
        let disk = crate::paths::vm_disk_dir_under(root.path(), &vm_id);
        let owner = Owner::begin_vm_in(&runtime, &vm_id).unwrap();
        owner
            .record(Resource::RuntimeDir {
                path: vm_runtime.clone(),
            })
            .unwrap();
        owner
            .record(Resource::RuntimeDir { path: disk.clone() })
            .unwrap();
        std::fs::create_dir_all(&vm_runtime).unwrap();
        std::fs::create_dir_all(disk.join("disks")).unwrap();
        let temp = root.path().join("image.tmp");
        let store = Owner::begin_in(records.store.as_ref().unwrap(), "image-temp-k").unwrap();
        store.record(Resource::Temp { path: temp.clone() }).unwrap();
        std::fs::write(&temp, b"x").unwrap();
        // As a SIGKILL leaves them: the locks go, the records stay.
        drop(owner);
        drop(store);
        let swept = reclaim_records(&records).await;
        assert_eq!(swept.owners, 2, "{swept:?}");
        assert!(!vm_runtime.exists() && !disk.exists() && !temp.exists());
        for dir in [
            records.store.as_ref().unwrap(),
            records.boot.as_ref().unwrap(),
        ] {
            assert_eq!(record_file_names(dir), Vec::<String>::new());
        }
    }

    /// Make a disk directory of the VM `vm_id` under the data directory `root`, with a file
    /// in it.
    fn disk_of(root: &Path, vm_id: &str) -> PathBuf {
        let disk = crate::paths::vm_disk_dir_under(root, vm_id);
        std::fs::create_dir_all(disk.join("disks")).unwrap();
        std::fs::write(disk.join("disks").join("rootfs.raw"), b"x").unwrap();
        disk
    }

    fn new_vm_id() -> String {
        format!("vm-{}", uuid::Uuid::new_v4().simple())
    }

    /// After a reboot the runtime directory is empty, and the disk directory of a VM the
    /// reboot killed has no record. The first sweep of the boot removes every disk directory
    /// no record names: none in this boot's directory, none on the store. A record of an
    /// earlier boot's runtime directory (the store place outlives a reboot until the boot's
    /// first writer removes it) names a dead VM and keeps nothing. A disk directory a live
    /// VM of this boot recorded stays, and so does one a VM of an older build recorded on
    /// the store. The scan runs once a boot: a later sweep lists no disk directories.
    #[tokio::test]
    async fn a_disk_dir_left_by_an_earlier_boot_is_removed_once() {
        let (root, runtime, records) = two_areas();
        let data = root.path();
        let rebooted = disk_of(data, &new_vm_id());

        let earlier_runtime = data.join("run").join("boot-earlier");
        std::fs::create_dir_all(&earlier_runtime).unwrap();
        let earlier_id = new_vm_id();
        let earlier = Owner::begin_vm_in(&earlier_runtime, &earlier_id).unwrap();
        let earlier_disk = crate::paths::vm_disk_dir_under(data, &earlier_id);
        earlier
            .record(Resource::RuntimeDir {
                path: earlier_disk.clone(),
            })
            .unwrap();
        disk_of(data, &earlier_id);
        drop(earlier);

        let live_id = new_vm_id();
        let live = Owner::begin_vm_in(&runtime, &live_id).unwrap();
        let live_disk = crate::paths::vm_disk_dir_under(data, &live_id);
        live.record(Resource::RuntimeDir {
            path: live_disk.clone(),
        })
        .unwrap();
        disk_of(data, &live_id);

        let old_build_id = new_vm_id();
        let old_build = Owner::begin_in(records.store.as_ref().unwrap(), &old_build_id).unwrap();
        let old_build_disk = crate::paths::vm_disk_dir_under(data, &old_build_id);
        old_build
            .record(Resource::RuntimeDir {
                path: old_build_disk.clone(),
            })
            .unwrap();
        disk_of(data, &old_build_id);

        let swept = reclaim_records(&records).await;
        assert!(
            !rebooted.exists(),
            "a disk directory no record names stayed"
        );
        assert!(
            !earlier_disk.exists(),
            "a record of an earlier boot kept its disk"
        );
        assert!(
            live_disk.exists(),
            "a live VM's recorded disk directory was removed"
        );
        assert!(
            old_build_disk.exists(),
            "a disk directory recorded on the store was removed"
        );
        assert_eq!(swept.resources, 2, "{swept:?}");
        let boot = records.boot.as_ref().unwrap();
        assert!(
            boot.join(DISK_SCAN_DONE).exists(),
            "the scan was not marked done"
        );

        // Done for this boot: the next sweep does not list the disk directories again.
        let unrecorded = disk_of(data, &new_vm_id());
        reclaim_records(&records).await;
        assert!(unrecorded.exists(), "the disk scan ran twice in one boot");
        drop((live, old_build));
    }

    /// The scan lists the disk directories before the records. A start that records its
    /// disk directory and makes it between the two listings is not in the first, so its
    /// directory stays; listed the other way round, it would be in the second listing
    /// without its record in the first, and be removed from under the running VM.
    #[tokio::test]
    async fn a_start_between_the_scans_two_listings_keeps_its_disk_dir() {
        let (root, runtime, records) = two_areas();
        let data = root.path().to_path_buf();
        let rebooted = disk_of(&data, &new_vm_id());
        let started = new_vm_id();
        let mut owner = None;
        reclaim_disk_dirs_with(&records, DiskScan::new(), || {
            let begun = Owner::begin_vm_in(&runtime, &started).unwrap();
            begun
                .record(Resource::RuntimeDir {
                    path: crate::paths::vm_disk_dir_under(&data, &started),
                })
                .unwrap();
            disk_of(&data, &started);
            owner = Some(begun);
        })
        .await;
        assert!(!rebooted.exists(), "the scan removed nothing");
        assert!(
            crate::paths::vm_disk_dir_under(&data, &started).exists(),
            "a start's disk directory, recorded and made during the scan, was removed"
        );
        drop(owner);
    }

    /// A VM of this boot that ends between the two listings removes its disk directory and
    /// then its record, so the second listing finds no record of a directory the first
    /// listed. That directory is gone, not removed by the scan, and is neither logged nor
    /// counted as an earlier boot's.
    #[tokio::test]
    async fn a_disk_dir_gone_between_the_two_listings_is_not_counted() {
        let (root, _runtime, records) = two_areas();
        let ended = disk_of(root.path(), &new_vm_id());
        let swept = reclaim_disk_dirs_with(&records, DiskScan::new(), || {
            std::fs::remove_dir_all(&ended).unwrap();
        })
        .await;
        assert_eq!(swept.resources, 0, "{swept:?}");
        assert_eq!(swept.remaining, 0, "{swept:?}");
    }

    /// Only this user's disk directories are scanned. Another user's records are in an
    /// owner directory this one may not read, so its disk directories are left to its scan.
    #[tokio::test]
    async fn another_users_disk_dirs_are_left_alone() {
        let (root, _runtime, records) = two_areas();
        let theirs = disk_of(root.path(), &new_vm_id());
        // With no interval, so it leaves no stamp to hold off the scan below.
        let other = DiskScan {
            euid: nix::unistd::geteuid().as_raw() + 1,
            every: std::time::Duration::ZERO,
            ..DiskScan::new()
        };
        reclaim_disk_dirs_with(&records, other, || {}).await;
        assert!(theirs.exists(), "another user's disk directory was removed");
        // The same directory as this user's own: removed. The scan as the other uid found
        // nothing of its own and marked the boot done, which this user's scan would read.
        std::fs::remove_file(records.boot.as_ref().unwrap().join(DISK_SCAN_DONE)).unwrap();
        reclaim_disk_dirs(&records).await;
        assert!(!theirs.exists());
    }

    /// Put the disk scan's stamp `ago` in the past, as if its last attempt began then.
    fn age_disk_scan(records: &Records, ago: std::time::Duration) {
        let dir = OwnerDir::open(records.boot.as_ref().unwrap()).unwrap();
        crate::sweep::set_stamp(
            &crate::sweep::Place::keyed(&dir.fd, &dir.path, DISK_SCAN_KEY),
            ago,
        )
        .unwrap();
    }

    /// An owner directory of this user that cannot be opened may hold the record of a disk
    /// directory, so the scan removes nothing and does not mark itself done. The next sweep
    /// does not scan again at once: not before [`DiskScan::every`] has passed.
    #[tokio::test]
    async fn the_scan_removes_nothing_when_an_owner_dir_cannot_be_read() {
        let (root, _runtime, records) = two_areas();
        let disk = disk_of(root.path(), &new_vm_id());
        let store = records.store.as_ref().unwrap();
        let unreadable = store.with_file_name(format!(
            "{}.7",
            store.file_name().unwrap().to_str().unwrap()
        ));
        std::fs::create_dir(&unreadable).unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o770)).unwrap();
        let mut scans = 0;
        reclaim_disk_dirs_with(&records, DiskScan::new(), || scans += 1).await;
        assert_eq!(scans, 1);
        assert!(disk.exists(), "removed with an owner directory unread");
        let boot = records.boot.as_ref().unwrap();
        assert!(
            !boot.join(DISK_SCAN_DONE).exists(),
            "marked done with an owner directory unread"
        );
        reclaim_disk_dirs_with(&records, DiskScan::new(), || scans += 1).await;
        assert_eq!(scans, 1, "the next sweep scanned again at once");

        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o700)).unwrap();
        age_disk_scan(&records, DISK_SCAN_EVERY * 2);
        reclaim_disk_dirs(&records).await;
        assert!(!disk.exists());
    }

    /// Stands in for the removal of a disk directory that holds a file `keep`: it fails,
    /// and counts the attempt in `keep`.
    fn refuse_kept(path: &Path) -> std::io::Result<()> {
        let keep = path.join("keep");
        if keep.exists() {
            let mut file = std::fs::OpenOptions::new().append(true).open(&keep)?;
            std::io::Write::write_all(&mut file, b"x")?;
            return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        }
        std::fs::remove_dir_all(path)
    }

    /// A disk directory the scan cannot remove is kept in `.disk-scan-left` and tried again
    /// once [`DiskScan::every`] has passed, alone: the scan is done for the boot and does not
    /// list the disk directories again, and a sweep inside the interval tries nothing.
    #[tokio::test]
    async fn a_disk_dir_the_scan_cannot_remove_is_tried_again_alone_later() {
        let (root, _runtime, records) = two_areas();
        let kept = disk_of(root.path(), &new_vm_id());
        std::fs::write(kept.join("keep"), b"").unwrap();
        let removable = disk_of(root.path(), &new_vm_id());
        let scan = DiskScan {
            remove: Some(refuse_kept),
            ..DiskScan::new()
        };
        let mut scans = 0;
        let swept = reclaim_disk_dirs_with(&records, scan, || scans += 1).await;
        assert_eq!((swept.resources, swept.remaining), (1, 1), "{swept:?}");
        assert!(!removable.exists() && kept.exists());
        let attempts = || std::fs::read(kept.join("keep")).unwrap().len();
        assert_eq!(attempts(), 1);

        // Inside the interval: no scan, no attempt.
        let inside = reclaim_disk_dirs_with(&records, scan, || scans += 1).await;
        assert_eq!(scans, 1, "the scan listed the disk directories again");
        assert_eq!(attempts(), 1, "the removal was tried again at once");
        assert_eq!(
            (inside.resources, inside.remaining, inside.orphans_left),
            (0, 1, 1),
            "a sweep inside the retry interval reported a clean disk scan: {inside:?}"
        );

        // Past it: the one left is tried again, and nothing else is listed.
        let unrecorded = disk_of(root.path(), &new_vm_id());
        std::fs::remove_file(kept.join("keep")).unwrap();
        age_disk_scan(&records, DISK_SCAN_EVERY * 2);
        let swept = reclaim_disk_dirs_with(&records, scan, || scans += 1).await;
        assert_eq!(scans, 1, "the scan listed the disk directories again");
        assert_eq!((swept.resources, swept.remaining), (1, 0), "{swept:?}");
        assert!(
            !kept.exists(),
            "the disk directory left was not tried again"
        );
        assert!(
            unrecorded.exists(),
            "a done scan listed the disk directories again"
        );
        assert!(!records.boot.as_ref().unwrap().join(DISK_SCAN_LEFT).exists());
    }

    /// `crate::runtime_dir::bind` of the data directory `data` for an access, with the runtime
    /// directory under `data/base`: the tests' `crate::paths::bind_runtime_dir`.
    fn binder(
        data: &Path,
    ) -> impl FnMut(crate::runtime_dir::Access) -> Result<Option<PathBuf>> + '_ {
        let host = crate::runtime_dir::Host::current().unwrap();
        let located = crate::runtime_dir::locate(
            Some(data.join("base").into_os_string()),
            None,
            data,
            &data.join("no-run"),
            &host,
        );
        move |access| {
            Ok(crate::runtime_dir::bind(data, &located, access, &host)?.map(|bound| bound.dir))
        }
    }

    /// A command that does not start a VM (setup, an import) never binds the store. On a
    /// store no VM has bound in this boot it gets no owner directory of this boot, writes no
    /// binding, makes no runtime directory, and its sweep removes no disk directory: the
    /// first VM start binds the store, and its sweep runs the scan.
    #[tokio::test]
    async fn a_reader_on_an_unbound_store_binds_nothing_and_removes_nothing() {
        let (root, _runtime, records) = two_areas();
        let data = root.path();
        let rebooted = disk_of(data, &new_vm_id());
        let mut read = binder(data);
        let boot = reader_boot(|| read(crate::runtime_dir::Access::Read));
        assert_eq!(boot, None);
        assert!(
            !data.join("state").join("runtime").exists(),
            "the reader bound the store"
        );
        assert!(
            !data.join("base").exists(),
            "the reader made a runtime directory"
        );
        reclaim_records(&Records {
            boot,
            ..records.clone()
        })
        .await;
        assert!(rebooted.exists(), "a reader removed a disk directory");
    }

    /// A start bound the store and holds the record of its disk directory, and then the
    /// runtime directory's record of the store is gone, so the binding names a directory
    /// this process cannot see serving the store (as in a container with its own /run). A
    /// reader gets no owner directory of this boot, and its sweep leaves the start's disk
    /// directory, whose record it cannot read.
    #[tokio::test]
    async fn a_reader_that_cannot_see_the_bound_runtime_dir_removes_no_disk_dir() {
        use crate::runtime_dir::Access;
        let (root, _runtime, records) = two_areas();
        let data = root.path();
        let mut bind = binder(data);
        let runtime = bind(Access::Write).unwrap().unwrap();
        let started = new_vm_id();
        let live = Owner::begin_vm_in(&runtime, &started).unwrap();
        let live_disk = crate::paths::vm_disk_dir_under(data, &started);
        live.record(Resource::RuntimeDir {
            path: live_disk.clone(),
        })
        .unwrap();
        disk_of(data, &started);
        std::fs::remove_file(runtime.join("store")).unwrap();
        let boot = reader_boot(|| bind(Access::Read));
        assert_eq!(boot, None);
        reclaim_records(&Records {
            boot,
            ..records.clone()
        })
        .await;
        assert!(
            live_disk.exists(),
            "a running VM's disk directory was removed"
        );
        drop(live);
    }

    /// Where a command with `FCVM_RUNTIME_DIR` set to `data/<base>` locates the runtime
    /// directory of `data` in the boot of `host`.
    fn located_at(
        data: &Path,
        base: &str,
        host: &crate::runtime_dir::Host,
    ) -> crate::runtime_dir::RuntimeDir {
        crate::runtime_dir::locate(
            Some(data.join(base).into_os_string()),
            None,
            data,
            &data.join("no-run"),
            host,
        )
    }

    /// This host, and a boot before this one.
    fn this_and_an_earlier_boot() -> (crate::runtime_dir::Host, crate::runtime_dir::Host) {
        let host = crate::runtime_dir::Host::current().unwrap();
        let earlier = crate::runtime_dir::Host {
            boot_id: "0123456789abcdef-earlier".into(),
            ..host.clone()
        };
        (host, earlier)
    }

    /// `records` with this boot's owner directory in the runtime directory `runtime`.
    fn in_runtime(records: &Records, runtime: &Path) -> Records {
        Records {
            boot: Some(owner_dir_under(runtime, AREA).unwrap()),
            ..records.clone()
        }
    }

    /// #2441: the disk scan runs only in a runtime directory whose binding replaced one of an
    /// earlier boot. The first start after a reboot binds so, and its scan removes what the
    /// earlier boot left. If the binding is then removed by hand while a VM runs, and the next
    /// start binds another place, that binding replaced none: a scan there would see none of
    /// the running VM's records and remove its disk directory, so none runs this boot.
    #[tokio::test]
    async fn a_binding_that_replaced_no_earlier_boots_runs_no_disk_scan() {
        use crate::runtime_dir::{bind, Access};
        let (root, _runtime, records) = two_areas();
        let data = root.path();
        let (host, earlier) = this_and_an_earlier_boot();
        bind(
            data,
            &located_at(data, "a", &earlier),
            Access::Write,
            &earlier,
        )
        .unwrap();
        let first = bind(data, &located_at(data, "a", &host), Access::Write, &host)
            .unwrap()
            .unwrap()
            .dir;
        let rebooted = disk_of(data, &new_vm_id());
        let started = new_vm_id();
        let live = Owner::begin_vm_in(&first, &started).unwrap();
        let live_disk = crate::paths::vm_disk_dir_under(data, &started);
        live.record(Resource::RuntimeDir {
            path: live_disk.clone(),
        })
        .unwrap();
        disk_of(data, &started);
        reclaim_disk_dirs(&in_runtime(&records, &first)).await;
        assert!(!rebooted.exists(), "the first start's scan removed nothing");
        assert!(live_disk.exists(), "a live VM's disk directory was removed");

        std::fs::remove_file(data.join("state").join("runtime")).unwrap();
        let second = bind(data, &located_at(data, "b", &host), Access::Write, &host)
            .unwrap()
            .unwrap()
            .dir;
        assert_ne!(second, first);
        let unrecorded = disk_of(data, &new_vm_id());
        reclaim_disk_dirs(&in_runtime(&records, &second)).await;
        assert!(
            live_disk.exists(),
            "a scan in a runtime directory bound with no earlier binding removed a running VM's disk directory"
        );
        assert!(
            unrecorded.exists(),
            "a scan ran in a runtime directory bound with no earlier binding"
        );
        drop(live);
    }

    /// #2441: a runtime directory bound again in this boot with no binding to replace runs no
    /// disk scan, though its first binding of the boot replaced an earlier boot's. Bound
    /// after a reboot to A, the binding removed, a VM started bound to B, the binding removed
    /// again and the store bound to A again: a scan in A sees none of the VM's records in B.
    #[tokio::test]
    async fn a_runtime_directory_bound_again_with_no_binding_to_replace_runs_no_disk_scan() {
        use crate::runtime_dir::{bind, Access};
        let (root, _runtime, records) = two_areas();
        let data = root.path();
        let (host, earlier) = this_and_an_earlier_boot();
        let binding = data.join("state").join("runtime");
        bind(
            data,
            &located_at(data, "a", &earlier),
            Access::Write,
            &earlier,
        )
        .unwrap();
        let first = bind(data, &located_at(data, "a", &host), Access::Write, &host)
            .unwrap()
            .unwrap()
            .dir;
        std::fs::remove_file(&binding).unwrap();
        let other = bind(data, &located_at(data, "b", &host), Access::Write, &host)
            .unwrap()
            .unwrap()
            .dir;
        let started = new_vm_id();
        let live = Owner::begin_vm_in(&other, &started).unwrap();
        let live_disk = crate::paths::vm_disk_dir_under(data, &started);
        live.record(Resource::RuntimeDir {
            path: live_disk.clone(),
        })
        .unwrap();
        disk_of(data, &started);
        std::fs::remove_file(&binding).unwrap();
        let again = bind(data, &located_at(data, "a", &host), Access::Write, &host)
            .unwrap()
            .unwrap()
            .dir;
        assert_eq!(again, first);
        reclaim_disk_dirs(&in_runtime(&records, &again)).await;
        assert!(
            live_disk.exists(),
            "a scan in a runtime directory bound again with no earlier binding removed a running VM's disk directory"
        );
        drop(live);
    }

    /// #2441: a bucket of `vm-disks` that is a link names directories elsewhere, and the scan
    /// leaves them.
    #[tokio::test]
    async fn a_bucket_that_is_a_link_is_not_scanned() {
        let (root, _runtime, records) = two_areas();
        let id = new_vm_id();
        let elsewhere = root.path().join("elsewhere");
        let target = elsewhere.join(&id);
        std::fs::create_dir_all(&target).unwrap();
        std::os::unix::fs::symlink(
            &elsewhere,
            root.path()
                .join("vm-disks")
                .join(crate::store_buckets::name(&id)),
        )
        .unwrap();
        reclaim_disk_dirs(&records).await;
        assert!(
            target.exists(),
            "the scan removed a directory through a link at a bucket"
        );
    }

    /// #2439: a command that does not start a VM, run after a reboot before any start, finds
    /// the store's binding of an earlier boot and removes the disk directories no record
    /// names, while it holds the binding lock that a start's binding takes exclusively. A
    /// disk directory an older build recorded on the store stays. Once a start has bound the
    /// store in this boot, such a command scans nothing.
    #[tokio::test]
    async fn a_command_before_the_boots_first_start_removes_an_earlier_boots_disk_dir() {
        use crate::runtime_dir::{bind, Access};
        let (root, _runtime, records) = two_areas();
        let data = root.path();
        let (host, earlier) = this_and_an_earlier_boot();
        bind(
            data,
            &located_at(data, "a", &earlier),
            Access::Write,
            &earlier,
        )
        .unwrap();
        let rebooted = disk_of(data, &new_vm_id());
        let old_build_id = new_vm_id();
        let old_build = Owner::begin_in(records.store.as_ref().unwrap(), &old_build_id).unwrap();
        let old_build_disk = crate::paths::vm_disk_dir_under(data, &old_build_id);
        old_build
            .record(Resource::RuntimeDir {
                path: old_build_disk.clone(),
            })
            .unwrap();
        disk_of(data, &old_build_id);

        let reader = Records {
            boot: None,
            ..records.clone()
        };
        let lock = data.join("state").join("runtime.lock");
        let mut a_start_could_bind = None;
        let swept = reclaim_disk_dirs_with(&reader, DiskScan::new(), || {
            let file = std::fs::File::open(&lock).unwrap();
            a_start_could_bind = Some(Flock::lock(file, FlockArg::LockExclusiveNonblock).is_ok());
        })
        .await;
        assert_eq!(
            a_start_could_bind,
            Some(false),
            "the scan listed without holding the binding lock"
        );
        assert!(
            !rebooted.exists(),
            "an earlier boot's disk directory stayed"
        );
        assert!(
            old_build_disk.exists(),
            "a disk directory recorded on the store was removed"
        );
        assert_eq!(swept.resources, 1, "{swept:?}");
        assert!(
            !located_at(data, "a", &host).dir.exists(),
            "the command made a runtime directory"
        );

        bind(data, &located_at(data, "a", &host), Access::Write, &host).unwrap();
        let unrecorded = disk_of(data, &new_vm_id());
        let mut scans = 0;
        reclaim_disk_dirs_with(&reader, DiskScan::new(), || scans += 1).await;
        assert_eq!(scans, 0, "a command scanned a store bound in this boot");
        assert!(unrecorded.exists());
        drop(old_build);
    }

    /// The fixture's runtime directory is this boot's, as a bound one is: root's sweep removes
    /// every other boot's directory in the place, and a unit suite run as root would lose it.
    #[tokio::test]
    async fn roots_sweep_keeps_the_fixtures_runtime_directory() {
        let (_root, runtime, records) = two_areas();
        reclaim_records_as(
            &records,
            DiskScan {
                euid: 0,
                ..DiskScan::new()
            },
        )
        .await;
        assert!(
            runtime.exists(),
            "root's sweep removed the fixture's runtime directory"
        );
    }

    /// #2438: with no base, a user's start binds the store to its own place, and root's
    /// start in the same boot makes root's owner directory in that boot's directory. In a
    /// later boot the user's binding cannot remove it, and root's sweep does: root removes
    /// earlier boots' directories in its places, under the place's lock. A user's sweep
    /// leaves them to the user's next first binding.
    #[tokio::test]
    async fn roots_sweep_removes_an_earlier_boots_directory_in_a_users_place() {
        use crate::runtime_dir::{bind, locate, Access, Place};
        let root = tempfile::tempdir().unwrap();
        let data = root.path();
        let records = Records {
            store: Some(owner_dir_in(data).unwrap()),
            boot: None,
            data_dir: data.to_path_buf(),
        };
        let (host, _) = this_and_an_earlier_boot();
        let user = crate::runtime_dir::Host {
            euid: 54321,
            ..host.clone()
        };
        let located = locate(None, None, data, &data.join("no-run"), &user);
        assert_eq!(located.place, Place::Store);
        let runtime = bind(data, &located, Access::Write, &host)
            .unwrap()
            .unwrap()
            .dir;
        let left = data.join("run").join("boot-0123456789abcdef");
        std::fs::create_dir_all(left.join("reclaim").join("0").join("ab")).unwrap();
        let records = in_runtime(&records, &runtime);

        reclaim_records_as(
            &records,
            DiskScan {
                euid: user.euid,
                ..DiskScan::new()
            },
        )
        .await;
        assert!(
            left.exists(),
            "a user's sweep removed an earlier boot's directory"
        );
        reclaim_records_as(
            &records,
            DiskScan {
                euid: 0,
                ..DiskScan::new()
            },
        )
        .await;
        assert!(
            !left.exists(),
            "root's sweep left an earlier boot's directory in the store's place"
        );
        assert!(
            runtime.exists(),
            "root's sweep removed this boot's directory"
        );
    }

    /// Every VM start begins its owner in this boot's runtime directory, not on the store.
    #[test]
    fn every_vm_start_records_off_the_store() {
        for (file, source, starts) in [
            (
                "commands/snapshot.rs",
                include_str!("commands/snapshot.rs"),
                2,
            ),
            (
                "commands/podman/mod.rs",
                include_str!("commands/podman/mod.rs"),
                1,
            ),
            ("commands/vm.rs", include_str!("commands/vm.rs"), 1),
        ] {
            let code = &source[..source
                .find("\n#[cfg(test)]\nmod tests {")
                .unwrap_or(source.len())];
            assert_eq!(
                code.matches("let reclaim_owner = crate::reclaim::Owner::begin_vm(&vm_id)?;")
                    .count(),
                starts,
                "{file}: a VM start that does not begin its owner with Owner::begin_vm"
            );
            assert!(
                !code.contains("Owner::begin(&vm_id)"),
                "{file}: a VM owner on the store"
            );
        }
    }

    /// A memory file of a create that did not finish is removed; one the published snapshot's
    /// memory.bin names (a create killed after publishing, before it discarded its record) is
    /// kept, and so the snapshot stays restorable. While another create holds the snapshot's
    /// generation lock (it may be between its two renames, with no link), nothing is removed;
    /// with the snapshots directory gone, the file is removed.
    #[test]
    fn a_linked_memory_file_is_kept_only_when_the_published_link_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("fcvm-memory-a.bin");
        std::fs::write(&file, b"m").unwrap();
        let snapshot = dir.path().join("snap");
        std::fs::create_dir(&snapshot).unwrap();
        let link = snapshot.join("memory.bin");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(matches!(undo_linked_memory(&file, &link), Undo::Done));
        assert!(
            file.exists(),
            "the published snapshot's memory file was removed"
        );
        std::fs::remove_file(&link).unwrap();
        let held = std::fs::File::create(dir.path().join("snap.lock")).unwrap();
        held.lock().unwrap();
        assert!(matches!(undo_linked_memory(&file, &link), Undo::Kept(_)));
        assert!(file.exists(), "removed while a create held the snapshot");
        drop(held);
        std::os::unix::fs::symlink(dir.path().join("fcvm-memory-b.bin"), &link).unwrap();
        assert!(matches!(undo_linked_memory(&file, &link), Undo::Done));
        assert!(!file.exists(), "an unpublished memory file was kept");
        assert!(
            matches!(undo_linked_memory(&file, &link), Undo::Done),
            "a gone file is done"
        );
        // a link that cannot be read keeps the file: it may name it
        std::fs::write(&file, b"m").unwrap();
        let unreadable = |_: &Path| Err(std::io::Error::from_raw_os_error(libc::EACCES));
        assert!(matches!(
            undo_linked_memory_with(&file, &link, &unreadable),
            Undo::Kept(_)
        ));
        assert!(file.exists(), "removed although the link could not be read");
        // a regular memory.bin (a later snapshot without --memory-dir) names no file of ours
        std::fs::remove_file(&link).unwrap();
        std::fs::write(&link, b"store memory").unwrap();
        assert!(matches!(undo_linked_memory(&file, &link), Undo::Done));
        assert!(
            !file.exists(),
            "kept although the snapshot's memory is on the store"
        );
        std::fs::write(&file, b"m").unwrap();
        // a relative link (a relative FCVM_DATA_DIR) names nothing reliably from another
        // working directory, so the file is kept rather than judged against the wrong path
        assert!(matches!(
            undo_linked_memory(&file, Path::new("data/snapshots/snap/memory.bin")),
            Undo::Kept(_)
        ));
        assert!(file.exists(), "removed through a relative link");
        let gone = dir
            .path()
            .join("no-snapshots")
            .join("snap")
            .join("memory.bin");
        assert!(matches!(undo_linked_memory(&file, &gone), Undo::Done));
        assert!(!file.exists(), "kept although no snapshot can name it");
    }

    use std::io::BufRead;

    const CHILD_DIR: &str = "FCVM_RECLAIM_TEST_CHILD_DIR";
    const CHILD_READY: &str = "reclaim-child: resources created";

    fn test_dir() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let dir = owner_dir_in(root.path()).unwrap();
        (root, dir)
    }

    /// The names of the record and lock files in an owner directory, in whichever of its
    /// directories they are.
    fn files_in(dir: &Path) -> Vec<String> {
        record_file_names(dir)
    }

    /// Put `record` where the owner `id`'s record goes, with no owner having begun.
    fn write_by_hand(dir: &Path, id: &str, record: &Record) {
        let path = record_path(dir, id);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(path.parent().unwrap())
            .unwrap();
        std::fs::write(path, serde_json::to_vec(record).unwrap()).unwrap();
    }

    /// The resources the child test process creates under `root`.
    fn child_resources(root: &Path) -> (PathBuf, PathBuf) {
        (
            root.join("vm-disks").join("vm-child"),
            root.join("image-cache").join("archive.docker.tar.1234.tmp"),
        )
    }

    /// The child half of `a_sigkilled_owners_resources_are_reclaimed`: record, create,
    /// report, and wait to be killed.
    fn run_child(root: &Path) -> ! {
        let dir = owner_dir_in(root).unwrap();
        let (runtime_dir, temp) = child_resources(root);
        let owner = Owner::begin_in(&dir, "vm-child").unwrap();
        owner
            .record(Resource::RuntimeDir {
                path: runtime_dir.clone(),
            })
            .unwrap();
        std::fs::create_dir_all(runtime_dir.join("disks")).unwrap();
        std::fs::write(runtime_dir.join("disks/rootfs.raw"), b"disk").unwrap();
        owner.record(Resource::Temp { path: temp.clone() }).unwrap();
        std::fs::create_dir_all(temp.parent().unwrap()).unwrap();
        std::fs::write(&temp, b"partial export").unwrap();
        // A setup store build (#1182): its uniquely named temp.
        let store_temp =
            crate::setup::StoreTemp::new_in(&dir, &root.join("kernels/vmlinux.bin")).unwrap();
        std::fs::create_dir_all(root.join("kernels")).unwrap();
        std::fs::write(store_temp.path(), b"partial kernel").unwrap();
        // A snapshot create: it holds the tag's lock and has staged the memory image.
        let (_, staging, lock) = snapshot_paths(root);
        let tag_lock = std::fs::File::create(&lock).unwrap();
        tag_lock.lock().unwrap();
        let _staging = record_snapshot_staging_in(&dir, &staging, &lock).unwrap();
        std::fs::create_dir(&staging).unwrap();
        std::fs::write(staging.join("memory.bin"), b"partial memory").unwrap();
        println!("{CHILD_READY}");
        loop {
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
    }

    /// An owner killed with SIGKILL runs no teardown. The next pass reclaims what it
    /// recorded, and leaves it alone while the owner lives.
    #[tokio::test]
    async fn a_sigkilled_owners_resources_are_reclaimed() {
        if let Some(root) = std::env::var_os(CHILD_DIR) {
            run_child(Path::new(&root));
        }
        let root = tempfile::tempdir().unwrap();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "reclaim::tests::a_sigkilled_owners_resources_are_reclaimed",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_DIR, root.path())
            .stdout(std::process::Stdio::piped());
        // The child dies with this test, so a failed assertion cannot leave it running.
        unsafe {
            use std::os::unix::process::CommandExt;
            command.pre_exec(|| {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let ready = std::io::BufReader::new(stdout)
            .lines()
            .map_while(|line| line.ok())
            .any(|line| line.contains(CHILD_READY));
        assert!(ready, "the child exited before creating its resources");

        let dir = owner_dir_in(root.path()).unwrap();
        let (runtime_dir, temp) = child_resources(root.path());
        let (_, staging, _) = snapshot_paths(root.path());
        assert_eq!(
            reclaim_abandoned_in(&dir).await,
            Reclaimed::default(),
            "a pass reclaimed resources of a live owner"
        );
        assert!(runtime_dir.join("disks/rootfs.raw").exists() && temp.exists());
        assert!(staging.join("memory.bin").exists());

        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(child.id() as i32),
            nix::sys::signal::Signal::SIGKILL,
        )
        .unwrap();
        child.wait().unwrap();
        let store_temps = || -> Vec<PathBuf> {
            std::fs::read_dir(root.path().join("kernels"))
                .map(|entries| entries.map(|e| e.unwrap().path()).collect())
                .unwrap_or_default()
        };
        assert!(
            runtime_dir.exists() && temp.exists() && store_temps().len() == 1 && staging.exists(),
            "the resources are gone before any pass ran"
        );

        // The kill released the tag's lock, so the staging directory goes too.
        assert_eq!(
            reclaim_abandoned_in(&dir).await,
            Reclaimed {
                owners: 3,
                resources: 4,
                remaining: 0,
                ..Default::default()
            }
        );
        assert!(
            !staging.exists(),
            "the killed create's staging directory is left"
        );
        assert!(
            store_temps().is_empty(),
            "the store temp is left: {:?}",
            store_temps()
        );
        assert!(!runtime_dir.exists(), "the runtime directory is left");
        assert!(!temp.exists(), "the temporary is left");
        assert!(
            files_in(&dir).is_empty(),
            "owner files left: {:?}",
            files_in(&dir)
        );
    }

    #[tokio::test]
    async fn complete_removes_what_teardown_left_and_the_record() {
        let (root, dir) = test_dir();
        let temp = root.path().join("left.tmp");
        let gone = root.path().join("vm-disks/vm-gone");
        let owner = Owner::begin_in(&dir, "vm-complete").unwrap();
        owner
            .record(Resource::RuntimeDir { path: gone.clone() })
            .unwrap();
        owner.record(Resource::Temp { path: temp.clone() }).unwrap();
        std::fs::write(&temp, b"x").unwrap();
        assert_eq!(
            files_in(&dir),
            ["vm-complete.json", "vm-complete.lock"],
            "the record is not on disk before the resource is created"
        );
        complete("vm-complete").await.unwrap();
        assert!(!temp.exists());
        assert!(files_in(&dir).is_empty());
        assert!(
            record("vm-complete", Resource::Temp { path: temp }).is_err(),
            "a completed owner accepted a record"
        );
        drop(owner);
    }

    /// A VM records its runtime directory and its disk directory with its owner, and the
    /// process ends without completing. A reboot then empties the runtime directory's tmpfs.
    /// The sweep after it finds the runtime directory gone, which is done, still removes the
    /// disk directory on the store, and deletes the record with nothing remaining.
    #[tokio::test]
    async fn a_sweep_after_a_reboot_frees_the_disk_dir_without_the_runtime_dir() {
        let (root, dir) = test_dir();
        let runtime_dir = root.path().join("run/boot-old/vm/0123456789abcdef");
        let disk_dir = root
            .path()
            .join("vm-disks/ab/vm-0123456789abcdef0123456789abcdef");
        let owner = Owner::begin_in(&dir, "vm-0123456789abcdef0123456789abcdef").unwrap();
        owner
            .record(Resource::RuntimeDir {
                path: runtime_dir.clone(),
            })
            .unwrap();
        owner
            .record(Resource::RuntimeDir {
                path: disk_dir.clone(),
            })
            .unwrap();
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::write(runtime_dir.join("firecracker.sock"), b"").unwrap();
        std::fs::create_dir_all(disk_dir.join("disks")).unwrap();
        std::fs::write(disk_dir.join("disks/rootfs.raw"), b"disk").unwrap();
        drop(owner);
        // The reboot: the runtime directory's tmpfs is empty again.
        std::fs::remove_dir_all(root.path().join("run")).unwrap();

        assert_eq!(
            reclaim_abandoned_in(&dir).await,
            Reclaimed {
                owners: 1,
                resources: 2,
                remaining: 0,
                ..Default::default()
            }
        );
        assert!(!disk_dir.exists(), "the disk directory is left");
        assert!(
            files_in(&dir).is_empty(),
            "owner files left: {:?}",
            files_in(&dir)
        );
    }

    /// A record that holds a resource of a kind this build does not know (here a
    /// `mount_target`, which fcvm wrote before #1311) is still reclaimed: the unknown entry
    /// is dropped and the runtime directory beside it is removed.
    #[tokio::test]
    async fn a_record_with_an_unknown_resource_kind_is_still_reclaimed() {
        let (root, dir) = test_dir();
        let runtime_dir = root.path().join("vm-disks/vm-old");
        std::fs::create_dir_all(runtime_dir.join("disks")).unwrap();
        let owner = Owner::begin_in(&dir, "vm-old").unwrap();
        owner
            .record(Resource::RuntimeDir {
                path: runtime_dir.clone(),
            })
            .unwrap();
        drop(owner);
        let path = record_path(&dir, "vm-old");
        let mut record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        record["resources"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"kind": "mount_target", "path": "/nonexistent/vm-src"}));
        std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();

        assert_eq!(reclaim_abandoned_in(&dir).await.owners, 1);
        assert!(
            !runtime_dir.exists(),
            "the runtime directory beside it was left"
        );
        assert!(files_in(&dir).is_empty());
    }

    #[test]
    fn record_without_an_owner_fails() {
        let error = record(
            "vm-nobody",
            Resource::Temp {
                path: PathBuf::from("/nonexistent"),
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("vm-nobody"), "{error}");
    }

    #[test]
    fn an_owner_directory_others_can_write_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let dir = owner_dir_in(root.path()).unwrap();
        assert_eq!(
            std::fs::metadata(root.path().join("reclaim"))
                .unwrap()
                .mode()
                & 0o7777,
            0o1777
        );
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let error = owner_dir_in(root.path()).unwrap_err().to_string();
        assert!(error.contains("no one else can write"), "{error}");
    }

    /// The initial user namespace keeps the directory name it had; any other carries the
    /// namespace.
    #[test]
    fn the_owner_directory_name_carries_a_user_namespace_other_than_the_initial_one() {
        assert_eq!(
            owner_dir_name(0, Some(INITIAL_USER_NAMESPACE), Some(0)),
            "0"
        );
        assert_eq!(owner_dir_name(1000, None, None), "1000");
        assert_eq!(
            owner_dir_name(0, Some(4026532301), Some(1000)),
            "0-host1000"
        );
        assert_eq!(
            owner_dir_name(0, Some(4026532301), None),
            "0-userns4026532301"
        );
        assert_eq!(
            host_uid_of("         0       1000          1\n", 0),
            Some(1000)
        );
        assert_eq!(host_uid_of("0 1000 1\n1 100000 65536\n", 5), Some(100004));
        assert_eq!(host_uid_of("0 1000 1\n", 7), None);
        assert_eq!(host_uid_of("0 0 4294967295\n", 1000), Some(1000));
    }

    /// Set in the child of `a_namespaced_root_has_an_owner_directory_of_its_own`: the
    /// data directory it makes its owner directory in.
    #[cfg(feature = "privileged-tests")]
    const NAMESPACED_ROOT_CHILD: &str = "FCVM_RECLAIM_NAMESPACED_ROOT_DATA_DIR";

    /// A container's root is uid 0 of a user namespace, not the host's root, and both use
    /// one store when the store is shared (CI runners keep /mnt/fcvm-btrfs between jobs).
    /// The host's root made `reclaim/0`; in the container that directory shows as owned by
    /// the overflow uid, and every launch and `fcvm setup` there failed with "refusing owner
    /// records in .../reclaim/0 ... (found uid 65534, mode 700)". Each must get a directory
    /// of its own. The child runs this test again as root of a new user namespace whose
    /// root is an unprivileged host uid (`setpriv` + `unshare -r`).
    #[cfg(feature = "privileged-tests")]
    #[test]
    fn a_namespaced_root_has_an_owner_directory_of_its_own() {
        if let Some(data_dir) = std::env::var_os(NAMESPACED_ROOT_CHILD) {
            let mine = owner_dir_in(Path::new(&data_dir)).expect("owner directory");
            Owner::begin_in(&mine, "namespaced-root").expect("an owner in it");
            println!("OWNER_DIR={}", mine.display());
            return;
        }
        assert!(
            nix::unistd::geteuid().is_root(),
            "privileged-tests run as root"
        );
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let host_root = owner_dir_in(root.path()).unwrap();
        // The child runs as nobody, who may not be able to reach this build's binary.
        let exe = root.path().join("test-binary");
        std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let child = || {
            let output = std::process::Command::new("setpriv")
                .args(["--reuid=65534", "--regid=65534", "--clear-groups"])
                .args(["unshare", "-U", "-r"])
                .arg(&exe)
                .args([
                    "--exact",
                    "reclaim::tests::a_namespaced_root_has_an_owner_directory_of_its_own",
                    "--nocapture",
                ])
                .env(NAMESPACED_ROOT_CHILD, root.path())
                .output()
                .expect("spawning the namespaced child");
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            assert!(
                output.status.success(),
                "the namespaced root could not use the shared store: {}\n{stdout}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            PathBuf::from(
                stdout
                    .lines()
                    .find_map(|line| line.strip_prefix("OWNER_DIR="))
                    .expect("the child names its owner directory"),
            )
        };
        let theirs = child();
        assert_ne!(theirs, host_root, "one directory for two roots");
        // A container replaced by another with the same uid mapping (a new user namespace)
        // finds the records its predecessor left, so what they name on disk is reclaimed.
        assert_eq!(
            child(),
            theirs,
            "a new user namespace with the same mapping lost its predecessor's records"
        );
        // The host's root still uses its own directory.
        assert_eq!(owner_dir_in(root.path()).unwrap(), host_root);
    }

    /// Two owners whose names collide get directories of their own, told apart by who the
    /// filesystem says owns each, and a later process of either finds its own again in
    /// whichever slot it is.
    #[test]
    fn an_owner_directory_another_uid_owns_is_passed_over() {
        let shared = tempfile::tempdir().unwrap();
        let me = nix::unistd::geteuid().as_raw();
        let other = me.wrapping_add(1);
        let theirs: std::collections::HashSet<PathBuf> = ["0-host0", "0-host0.2"]
            .map(|name| shared.path().join(name))
            .into();
        for path in &theirs {
            std::fs::create_dir(path).unwrap();
        }
        let owner_of = |path: &Path| {
            let found = std::fs::symlink_metadata(path).ok()?;
            Some(if theirs.contains(path) {
                other
            } else {
                found.uid()
            })
        };

        let mine = pick_owner_dir(shared.path(), "0-host0", me, owner_of).unwrap();
        assert_eq!(mine, shared.path().join("0-host0.1"));
        assert_eq!(
            pick_owner_dir(shared.path(), "0-host0", me, owner_of).unwrap(),
            mine
        );

        // Ours in a later slot than a free one: found, not a new one made.
        std::fs::remove_dir(&mine).unwrap();
        std::fs::create_dir(shared.path().join("0-host0.3")).unwrap();
        assert_eq!(
            pick_owner_dir(shared.path(), "0-host0", me, owner_of).unwrap(),
            shared.path().join("0-host0.3")
        );
        assert!(
            !mine.exists(),
            "a new directory was made while ours existed"
        );
    }

    /// Set in the children of `nested_namespaces_with_one_mapping_get_their_own_directories`:
    /// the data directory they make their owner directory in.
    #[cfg(feature = "privileged-tests")]
    const NESTED_ROOT_CHILD: &str = "FCVM_RECLAIM_NESTED_ROOT_DATA_DIR";

    /// #1465: two containers, each root of a user namespace nested in another non-initial one,
    /// both map uid 0 to their parent's uid 0 while the parents map to different host uids. Both
    /// get the name `0-host0`. The second used to refuse the first's directory, which it sees as
    /// owned by the overflow uid, and fail every launch. Each child runs this test again as
    /// root of `unshare -r` inside `unshare -r` under a different unprivileged host uid.
    #[cfg(feature = "privileged-tests")]
    #[test]
    fn nested_namespaces_with_one_mapping_get_their_own_directories() {
        if let Some(data_dir) = std::env::var_os(NESTED_ROOT_CHILD) {
            let mine = owner_dir_in(Path::new(&data_dir)).expect("owner directory");
            Owner::begin_in(&mine, &format!("nested-root-{}", std::process::id()))
                .expect("an owner in it");
            println!("OWNER_DIR={}", mine.display());
            return;
        }
        assert!(
            nix::unistd::geteuid().is_root(),
            "privileged-tests run as root"
        );
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        owner_dir_in(root.path()).unwrap();
        let exe = root.path().join("test-binary");
        std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let child = |host_uid: u32| {
            let output = std::process::Command::new("setpriv")
                .arg(format!("--reuid={host_uid}"))
                .arg(format!("--regid={host_uid}"))
                .arg("--clear-groups")
                .args(["unshare", "-U", "-r", "unshare", "-U", "-r"])
                .arg(&exe)
                .args([
                    "--exact",
                    "reclaim::tests::nested_namespaces_with_one_mapping_get_their_own_directories",
                    "--nocapture",
                ])
                .env(NESTED_ROOT_CHILD, root.path())
                .output()
                .expect("spawning the nested child");
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            assert!(
                output.status.success(),
                "a nested root as host uid {host_uid} could not use the shared store: {}\n{stdout}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            PathBuf::from(
                stdout
                    .lines()
                    .find_map(|line| line.strip_prefix("OWNER_DIR="))
                    .expect("the child names its owner directory"),
            )
        };
        let first = child(65534);
        let second = child(65533);
        assert_ne!(first, second, "one directory for two host owners");
        assert_eq!(child(65534), first, "the first owner lost its directory");
        assert_eq!(child(65533), second, "the second owner lost its directory");
    }

    /// A snapshot's directory under `root`, with its staging directory and its tag lock as
    /// `commands::common::snapshot_sibling` names them.
    fn snapshot_paths(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let snapshot = root.join("snapshots").join("app.v1");
        std::fs::create_dir_all(snapshot.parent().unwrap()).unwrap();
        let sibling = |suffix| crate::commands::common::snapshot_sibling(&snapshot, suffix);
        (snapshot.clone(), sibling("creating"), sibling("lock"))
    }

    /// What a create that was killed after it staged leaves: the staging directory with a
    /// memory file in it, and its record, with no owner alive.
    fn killed_create(dir: &Path, staging: &Path, lock: &Path) {
        let record = record_snapshot_staging_in(dir, staging, lock).unwrap();
        assert_eq!(
            files_in(dir).len(),
            2,
            "the record is not on disk before the staging directory is made"
        );
        std::fs::create_dir(staging).unwrap();
        std::fs::write(staging.join("memory.bin"), b"memory").unwrap();
        // The directory is still there, so the record stays, as after a SIGKILL.
        drop(record);
        assert_eq!(
            files_in(dir).len(),
            2,
            "the record of a left directory is gone"
        );
    }

    /// Every create of a tag stages in `<tag>.creating`. The record of a killed create names
    /// the directory a later create of the tag is writing, and a pass leaves that directory
    /// while the later create holds the tag's lock.
    ///
    /// RED WITHOUT THE LOCK: the pass removed the live create's staging directory, as it
    /// would with the directory recorded as a `Temp`.
    #[tokio::test]
    async fn a_staging_directory_stays_while_a_create_holds_its_tag_lock() {
        let (root, dir) = test_dir();
        let (snapshot, staging, lock) = snapshot_paths(root.path());
        killed_create(&dir, &staging, &lock);
        // A later create of the tag: it holds the lock and writes the same directory.
        let live_create = crate::commands::common::acquire_snapshot_dir_lock(&snapshot, true)
            .await
            .unwrap();
        let resource = Resource::SnapshotStaging {
            path: staging.clone(),
            lock: lock.clone(),
        };
        assert!(
            matches!(undo(&resource).await, Undo::InUse(_)),
            "the undo did not report a staging directory whose tag lock is held as in use"
        );
        assert_eq!(
            reclaim_abandoned_in(&dir).await,
            Reclaimed {
                owners: 0,
                resources: 0,
                remaining: 1,
                ..Default::default()
            },
            "a pass did not keep the record of a live create's staging directory"
        );
        assert!(
            staging.join("memory.bin").exists(),
            "a pass removed the staging directory a live create holds the tag lock for"
        );
        let files = record_files(&dir);
        let path = files
            .iter()
            .find(|path| path.extension().is_some_and(|e| e == "json"))
            .unwrap_or_else(|| panic!("the record did not stay: {files:?}"));
        let record: Record = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(record.resources, [resource]);
        drop(live_create);
    }

    /// With nobody holding the tag's lock, the pass removes a killed create's staging
    /// directory and its record. The lock file stays: its inode is what every holder locks.
    ///
    /// RED WITHOUT THE UNDO: the directory stayed, as it does in a build that does not
    /// know the resource kind.
    #[tokio::test]
    async fn a_staging_directory_nobody_holds_the_tag_lock_for_is_removed() {
        let (root, dir) = test_dir();
        let (snapshot, staging, lock) = snapshot_paths(root.path());
        // The killed create held the lock, and its death released it.
        let killed = crate::commands::common::acquire_snapshot_dir_lock(&snapshot, true)
            .await
            .unwrap();
        killed_create(&dir, &staging, &lock);
        drop(killed);
        assert_eq!(
            reclaim_abandoned_in(&dir).await,
            Reclaimed {
                owners: 1,
                resources: 1,
                remaining: 0,
                ..Default::default()
            }
        );
        assert!(!staging.exists(), "the staging directory is left");
        assert!(lock.exists(), "the tag's lock file was unlinked");
        assert!(
            files_in(&dir).is_empty(),
            "owner files left: {:?}",
            files_in(&dir)
        );
    }

    /// What a killed `snapshot run --from` installed goes, but not a snapshot that was made
    /// under its tag since, nor one that a VM or a command holds.
    #[tokio::test]
    async fn only_the_snapshot_that_a_killed_fetch_installed_is_removed() {
        let (root, _) = test_dir();
        let (snapshot, _, _) = snapshot_paths(root.path());
        let mut state = crate::state::VmState::new("vm".to_string(), "image".to_string(), 1, 512);
        state.config.source_vsock_socket_path = Some("/run/test-vsock/vsock.sock".into());
        let config = crate::commands::common::build_snapshot_config(
            &state,
            "app.v1",
            crate::storage::SnapshotType::User,
            &snapshot,
            Vec::new(),
            Vec::new(),
            None,
        )
        .unwrap();
        std::fs::create_dir(&snapshot).unwrap();
        let json = serde_json::to_vec(&config).unwrap();
        std::fs::write(snapshot.join("config.json"), json).unwrap();

        let another = undo_fetched_snapshot(&snapshot, uuid::Uuid::new_v4()).await;
        assert!(matches!(another, Undo::Done));
        assert!(snapshot.exists(), "a newer snapshot of the tag was removed");

        let held = crate::commands::common::acquire_snapshot_dir_lock(&snapshot, true)
            .await
            .unwrap();
        let in_use = undo_fetched_snapshot(&snapshot, config.generation_id).await;
        assert!(matches!(in_use, Undo::InUse(_)));
        assert!(snapshot.exists());
        drop(held);

        let own = undo_fetched_snapshot(&snapshot, config.generation_id).await;
        assert!(matches!(own, Undo::Done));
        assert!(!snapshot.exists());

        // One whose removal was killed when the config was gone already.
        std::fs::create_dir(&snapshot).unwrap();
        std::fs::write(snapshot.join("vmstate.bin"), "state").unwrap();
        let rest = undo_fetched_snapshot(&snapshot, config.generation_id).await;
        assert!(matches!(rest, Undo::Done));
        assert!(!snapshot.exists(), "no fetch of the tag can install it now");
    }

    /// A create that renamed its staging directory into place, or removed it, leaves no
    /// record. A record whose directory a later create already cleared is dropped without
    /// making a lock file for the tag.
    #[tokio::test]
    async fn a_staging_record_goes_with_its_directory() {
        let (root, dir) = test_dir();
        let (snapshot, staging, lock) = snapshot_paths(root.path());
        // Renamed into place.
        let record = record_snapshot_staging_in(&dir, &staging, &lock).unwrap();
        std::fs::create_dir(&staging).unwrap();
        std::fs::rename(&staging, &snapshot).unwrap();
        drop(record);
        assert!(
            files_in(&dir).is_empty(),
            "a published snapshot left its staging record: {:?}",
            files_in(&dir)
        );
        // Removed on a failure.
        let record = record_snapshot_staging_in(&dir, &staging, &lock).unwrap();
        std::fs::create_dir(&staging).unwrap();
        std::fs::remove_dir(&staging).unwrap();
        drop(record);
        assert!(
            files_in(&dir).is_empty(),
            "a failed create that removed its staging directory left its record: {:?}",
            files_in(&dir)
        );
        // Left by a killed create, then cleared by the next create of the tag.
        killed_create(&dir, &staging, &lock);
        std::fs::remove_dir_all(&staging).unwrap();
        assert_eq!(
            reclaim_abandoned_in(&dir).await,
            Reclaimed {
                owners: 1,
                resources: 1,
                remaining: 0,
                ..Default::default()
            }
        );
        assert!(files_in(&dir).is_empty());
        assert!(!lock.exists(), "the pass made a lock file for a tag");
    }

    /// The body of the function whose definition starts with `signature` in `source`.
    fn body_of<'a>(source: &'a str, signature: &str) -> &'a str {
        let start = source
            .find(signature)
            .unwrap_or_else(|| panic!("{signature} is gone"));
        let open = start + source[start..].find('{').expect("a body");
        let mut depth = 0;
        for (at, c) in source[open..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return &source[open..open + at + 1];
                    }
                }
                _ => {}
            }
        }
        panic!("{signature} has no end")
    }

    /// #1316: every helper a reclaim pass runs to undo a kernel object dies with the pass. A
    /// pass killed while its `iptables -D` was stopped left the delete to run later, after the
    /// names and addresses could belong to a new VM. Each function `undo` reaches spawns its
    /// commands with `crate::utils::helper_command`, and `undo` reaches no other. The same
    /// holds for a snapshot staging directory, whose name the next create of the tag takes:
    /// its removal spawns only `btrfs subvolume delete`, through `delete_subvolume`.
    ///
    /// RED BEFORE THE FIX: every one of them spawned with `Command::new`.
    #[test]
    fn every_undo_helper_dies_with_the_pass_that_runs_it() {
        let reclaim = include_str!("reclaim.rs");
        let undo = body_of(reclaim, "async fn undo(resource: &Resource) -> Undo {");
        let disk = include_str!("storage/disk.rs");
        assert!(
            body_of(
                reclaim,
                "async fn undo_snapshot_staging(path: &Path, lock: &Path) -> Undo {"
            )
            .contains("crate::storage::disk::remove_snapshot_dir(path)"),
            "a snapshot staging directory is not removed by remove_snapshot_dir"
        );
        let remove = body_of(disk, "pub async fn remove_snapshot_dir(");
        assert!(
            remove.contains("delete_subvolume(") && !remove.contains("Command"),
            "remove_snapshot_dir spawns a helper of its own: check it and list it here"
        );
        // These run no helper: the process that calls makes the system calls itself.
        for (source, function) in [
            (
                include_str!("network/namespace.rs"),
                "pub async fn delete_namespace(",
            ),
            (
                include_str!("network/veth.rs"),
                "pub async fn delete_veth_pair(",
            ),
        ] {
            assert!(!body_of(source, function).contains("ommand"), "{function}");
        }
        let checked: [(&str, &str, &[&str]); 5] = [
            ("reclaim", reclaim, &["async fn undo_rule("]),
            ("storage::disk", disk, &["async fn delete_subvolume("]),
            (
                "network::veth",
                include_str!("network/veth.rs"),
                &["pub async fn delete_host_route_to_guest("],
            ),
            (
                "network::portmap",
                include_str!("network/portmap.rs"),
                &["pub async fn cleanup_global_nat_if_unused("],
            ),
            (
                "network::routed",
                include_str!("network/routed.rs"),
                &["async fn remove_address_objects("],
            ),
        ];
        let mut reached: Vec<&str> = undo
            .match_indices("crate::network::")
            .map(|(at, _)| {
                let call = &undo[at..];
                &call[..call.find('(').expect("a call")]
            })
            .collect();
        reached.sort();
        assert_eq!(
            reached,
            [
                "crate::network::namespace::delete_namespace",
                "crate::network::portmap::cleanup_global_nat_if_unused",
                "crate::network::routed::release_address",
                "crate::network::veth::delete_host_route_to_guest",
                "crate::network::veth::delete_veth_pair",
            ],
            "undo reaches other network functions: check their helpers and list them here"
        );
        // release_address leases the address and calls remove_address_objects.
        assert!(body_of(
            include_str!("network/routed.rs"),
            "async fn release_address_in("
        )
        .contains("remove_address_objects("));
        for (module, source, functions) in checked {
            for function in functions {
                let body = body_of(source, function);
                assert!(
                    body.contains("crate::utils::helper_command("),
                    "{module} {function} spawns no helper_command"
                );
                assert!(
                    !body.contains("Command::new("),
                    "{module} {function} spawns a helper that outlives the pass"
                );
            }
        }
    }

    /// A helper that writes an owner's resources inherits its lock, so a pass leaves them
    /// while the helper runs, even after the owner itself is gone.
    #[tokio::test]
    async fn a_helper_holding_the_lock_keeps_its_owners_resources() {
        let (root, dir) = test_dir();
        let temp = root.path().join("being-written.tmp");
        std::fs::write(&temp, b"x").unwrap();
        let owner = Owner::begin_in(&dir, "image-temp-helper").unwrap();
        owner.record(Resource::Temp { path: temp.clone() }).unwrap();
        let mut command = tokio::process::Command::new("sleep");
        command.arg("600").kill_on_drop(true);
        owner.holder().unwrap().hold_in(&mut command);
        let mut helper = command.spawn().unwrap();
        // This process's copy of the descriptor goes with the command.
        drop(command);
        // The owner's process dies; its helper does not.
        drop(owner);
        assert_eq!(
            reclaim_abandoned_in(&dir).await,
            Reclaimed::default(),
            "a pass reclaimed what a running helper is writing"
        );
        assert!(temp.exists());
        helper.kill().await.unwrap();
        assert_eq!(reclaim_abandoned_in(&dir).await.resources, 1);
        assert!(!temp.exists());
    }

    /// The first launch with a new data directory creates it, as it did before owners.
    #[test]
    fn the_owner_directory_is_made_in_a_data_directory_that_does_not_exist_yet() {
        let root = tempfile::tempdir().unwrap();
        let dir = owner_dir_in(&root.path().join("new/data")).unwrap();
        assert!(dir.is_dir());
    }

    /// Teardown drops a network object's record before it deletes the object, after
    /// which another VM can take its name.
    #[tokio::test]
    async fn forget_drops_records_without_undoing_them() {
        let (root, dir) = test_dir();
        let kept = root.path().join("kept.tmp");
        std::fs::write(&kept, b"x").unwrap();
        let owner = Owner::begin_in(&dir, "vm-forget").unwrap();
        owner
            .record(Resource::Netns {
                name: "fcvm-vm-forget".into(),
            })
            .unwrap();
        owner.record(Resource::Temp { path: kept.clone() }).unwrap();
        forget("vm-forget", Resource::is_network).unwrap();
        drop(owner);
        let record: Record =
            serde_json::from_slice(&std::fs::read(record_path(&dir, "vm-forget")).unwrap())
                .unwrap();
        assert_eq!(record.resources, [Resource::Temp { path: kept.clone() }]);
        assert!(kept.exists(), "forget undid a resource");
        forget("vm-without-owner", |_| true).unwrap();
    }

    /// An abandoned owner whose resource cannot be undone yet, with `scope` in its record.
    fn stuck_record(scope: Option<&str>) -> Record {
        Record {
            pid: 1,
            boot_id: boot_id().unwrap(),
            user_namespace: current_user_namespace(),
            scope: scope.map(str::to_string),
            resources: vec![Resource::Rule {
                program: "/nonexistent/iptables".into(),
                args: vec!["-A".into(), "FORWARD".into()],
            }],
        }
    }

    /// A sweep reports what it could not undo by scope, so an embedding module counts its
    /// own run directory's leftovers and not another fcvm user's (#2148).
    #[tokio::test]
    async fn what_a_sweep_cannot_undo_is_counted_by_scope() {
        let (_root, dir) = test_dir();
        write_by_hand(&dir, "vm-other-user", &stuck_record(None));
        write_by_hand(&dir, "vm-module-a", &stuck_record(Some("run-a")));
        write_by_hand(&dir, "vm-module-b", &stuck_record(Some("run-b")));
        let done = reclaim_abandoned_in(&dir).await;
        assert_eq!(done.remaining, 3);
        assert_eq!(
            done.scoped,
            [("run-a".to_string(), 1), ("run-b".to_string(), 1)].into()
        );
    }

    /// The scope is read from the environment by the process that begins the owner and is
    /// written into the record, where a power loss does not remove it.
    #[test]
    fn an_owner_records_the_scope_its_process_names() {
        let (_root, dir) = test_dir();
        let owner = Owner::begin_with(&dir, "vm-scoped", None, Some("run-env".into())).unwrap();
        owner
            .record(Resource::Temp {
                path: dir.join("scoped.tmp"),
            })
            .unwrap();
        let record: Record =
            serde_json::from_slice(&std::fs::read(record_path(&dir, "vm-scoped")).unwrap())
                .unwrap();
        assert_eq!(record.scope.as_deref(), Some("run-env"));
    }

    /// A reboot discards kernel objects, and a later VM can hold their names, so a record
    /// from another boot is never acted on for them.
    #[tokio::test]
    async fn kernel_objects_recorded_before_the_last_boot_are_left_alone() {
        let (root, dir) = test_dir();
        let temp = root.path().join("before-reboot.tmp");
        std::fs::write(&temp, b"x").unwrap();
        let record = Record {
            pid: 1,
            boot_id: "a-boot-before-this-one".into(),
            user_namespace: current_user_namespace(),
            scope: None,
            resources: vec![
                // Its undo cannot run, so a pass that acted on it would keep it.
                Resource::Rule {
                    program: "/nonexistent/iptables".into(),
                    args: vec!["-A".into(), "FORWARD".into()],
                },
                Resource::Temp { path: temp.clone() },
            ],
        };
        write_by_hand(&dir, "vm-before-reboot", &record);
        assert_eq!(
            reclaim_abandoned_in(&dir).await,
            Reclaimed {
                owners: 1,
                resources: 2,
                remaining: 0,
                ..Default::default()
            }
        );
        assert!(!temp.exists());
        assert!(files_in(&dir).is_empty());
    }

    /// Kernel objects are named in the namespaces of the process that made them. A
    /// record another user namespace wrote (a container since replaced, sharing this
    /// store) names objects that are gone or are another VM's now, so a pass leaves them
    /// alone and still undoes the record's files.
    #[tokio::test]
    async fn kernel_objects_recorded_in_another_user_namespace_are_left_alone() {
        let (root, dir) = test_dir();
        let temp = root.path().join("other-namespace.tmp");
        std::fs::write(&temp, b"x").unwrap();
        let record = Record {
            pid: 1,
            boot_id: boot_id().unwrap(),
            user_namespace: Some(current_user_namespace().unwrap() + 1),
            scope: None,
            resources: vec![
                // Its undo cannot run, so a pass that acted on it would keep it.
                Resource::Rule {
                    program: "/nonexistent/iptables".into(),
                    args: vec!["-A".into(), "FORWARD".into()],
                },
                Resource::Temp { path: temp.clone() },
            ],
        };
        write_by_hand(&dir, "vm-other-namespace", &record);
        assert_eq!(
            reclaim_abandoned_in(&dir).await,
            Reclaimed {
                owners: 1,
                resources: 2,
                remaining: 0,
                ..Default::default()
            }
        );
        assert!(!temp.exists());
    }

    fn rule(program: &str, chain: &str) -> Resource {
        Resource::Rule {
            program: program.into(),
            args: vec!["-A".into(), chain.into()],
        }
    }

    /// A kernel object's record is rewritten without it before it is deleted, so a pass
    /// killed in between leaks it instead of later deleting a namesake.
    #[tokio::test]
    async fn a_kernel_object_is_retired_from_the_record_before_it_is_deleted() {
        let temp = PathBuf::from("/nonexistent/reclaim-test.tmp");
        let persisted = std::sync::Mutex::new(Vec::new());
        let remaining = undo_all(
            "vm-retire",
            vec![
                Resource::Temp { path: temp.clone() },
                rule("true", "FORWARD"),
            ],
            true,
            |list| {
                persisted.lock().unwrap().push(list.to_vec());
                Ok(())
            },
        )
        .await;
        assert!(remaining.is_empty());
        assert_eq!(
            persisted.into_inner().unwrap(),
            [vec![Resource::Temp { path: temp }]],
            "the rule was not retired before its delete"
        );
    }

    /// A kernel object that cannot be removed keeps the older ones that hold its names.
    #[tokio::test]
    async fn an_object_that_cannot_be_removed_keeps_the_ones_recorded_before_it() {
        let veth = Resource::Link {
            name: "veth0-vm-reclm0".into(),
        };
        let stuck = rule("/nonexistent/iptables", "FORWARD");
        let remaining = undo_all("vm-stuck", vec![veth.clone(), stuck.clone()], true, |_| {
            Ok(())
        })
        .await;
        let remaining: Vec<Resource> = remaining.into_iter().map(|(r, _)| r).collect();
        assert_eq!(remaining, [veth, stuck]);
    }

    /// Two published ports with one guest port append the same rule twice; each copy is
    /// recorded, so each gets a delete.
    #[tokio::test]
    async fn a_rule_recorded_twice_is_kept_twice() {
        let (_root, dir) = test_dir();
        let owner = Owner::begin_in(&dir, "vm-twice").unwrap();
        let twice = rule("iptables", "FORWARD");
        owner.record(twice.clone()).unwrap();
        owner.record(twice.clone()).unwrap();
        let record: Record =
            serde_json::from_slice(&std::fs::read(record_path(&dir, "vm-twice")).unwrap()).unwrap();
        assert_eq!(record.resources, [twice.clone(), twice]);
        drop(owner);
    }

    /// A forget whose write fails changes nothing, so the caller keeps the objects.
    #[tokio::test]
    async fn a_failed_forget_keeps_the_records() {
        let (_root, dir) = test_dir();
        let owner = Owner::begin_in(&dir, "vm-forget-fails").unwrap();
        let netns = Resource::Netns {
            name: "fcvm-vm-ffails".into(),
        };
        owner.record(netns.clone()).unwrap();
        // A directory in the record's place makes the rename onto it fail, as root too.
        let record = record_path(&dir, "vm-forget-fails");
        std::fs::remove_file(&record).unwrap();
        std::fs::create_dir_all(record.join("blocker")).unwrap();
        assert!(forget("vm-forget-fails", Resource::is_network).is_err());
        let state = owner.inner.state.lock().unwrap();
        assert_eq!(state.resources, [netns]);
        drop(state);
        drop(owner);
    }

    /// An owner's files are in the bucket of its id and nowhere else, and the bucket is a
    /// directory of this user's that no one else can write.
    #[tokio::test]
    async fn an_owners_files_are_in_the_bucket_of_its_id() {
        let (root, dir) = test_dir();
        let owner = Owner::begin_in(&dir, "vm-bucketed").unwrap();
        owner
            .record(Resource::Temp {
                path: root.path().join("t.tmp"),
            })
            .unwrap();
        let bucket = dir.join(crate::store_buckets::name("vm-bucketed"));
        assert_eq!(
            record_files(&dir),
            [
                bucket.join("vm-bucketed.json"),
                bucket.join("vm-bucketed.lock")
            ]
        );
        let metadata = std::fs::metadata(&bucket).unwrap();
        assert_eq!(metadata.mode() & 0o777, 0o700);
        assert_eq!(metadata.uid(), nix::unistd::geteuid().as_raw());
        owner.complete().await.unwrap();
        assert!(record_files(&dir).is_empty());
    }

    /// The sweep reclaims a record in any bucket, one in a one-digit bucket, where the builds
    /// before the 256 buckets kept their records, and one in the owner directory itself,
    /// where an fcvm before the buckets kept its records. The sweep's own lock and stamp
    /// are not taken for an owner's files, by this sweep or by that fcvm's.
    #[tokio::test]
    async fn the_sweep_reads_every_bucket_and_the_owner_directory_itself() {
        let (root, dir) = test_dir();
        let mut temps = Vec::new();
        for n in 0..64 {
            let temp = root.path().join(format!("{n}.tmp"));
            std::fs::write(&temp, b"x").unwrap();
            let owner = Owner::begin_in(&dir, &format!("vm-{n}")).unwrap();
            owner.record(Resource::Temp { path: temp.clone() }).unwrap();
            drop(owner);
            temps.push(temp);
        }
        let buckets: std::collections::BTreeSet<_> = record_files(&dir)
            .iter()
            .map(|path| path.parent().unwrap().to_path_buf())
            .collect();
        assert!(
            buckets.len() > 8,
            "64 ids fell in {} buckets",
            buckets.len()
        );
        // A record of an older fcvm, beside the buckets.
        let old = root.path().join("old.tmp");
        std::fs::write(&old, b"x").unwrap();
        let record = Record {
            pid: 1,
            boot_id: boot_id().unwrap(),
            user_namespace: current_user_namespace(),
            scope: None,
            resources: vec![Resource::Temp { path: old.clone() }],
        };
        std::fs::write(
            dir.join("vm-flat.json"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        std::fs::write(dir.join("vm-flat.lock"), b"").unwrap();
        // A record of a build with the one-digit buckets, in one of them.
        let one_digit = root.path().join("one-digit.tmp");
        std::fs::write(&one_digit, b"x").unwrap();
        let old_bucket = dir.join("a");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&old_bucket)
            .unwrap();
        let record = Record {
            pid: 1,
            boot_id: boot_id().unwrap(),
            user_namespace: current_user_namespace(),
            scope: None,
            resources: vec![Resource::Temp {
                path: one_digit.clone(),
            }],
        };
        std::fs::write(
            old_bucket.join("vm-one-digit.json"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        std::fs::write(old_bucket.join("vm-one-digit.lock"), b"").unwrap();

        // A launch's sweep, which leaves its lock and stamp in the owner directory.
        let swept =
            reclaim_abandoned_if_due_in(&only(&dir), std::time::Duration::from_secs(3600)).await;
        assert_eq!(
            (swept.owners, swept.resources, swept.remaining),
            (66, 66, 0)
        );
        assert!(temps.iter().all(|temp| !temp.exists()) && !old.exists() && !one_digit.exists());
        assert!(record_files(&dir).is_empty());
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.len() > 1 && !crate::store_buckets::is_name(name))
            .collect();
        left.sort();
        assert_eq!(left, [SWEEP_LOCK, SWEEP_STAMP]);
        for name in [SWEEP_LOCK, SWEEP_STAMP] {
            assert!(!name.ends_with(".lock") && !name.ends_with(".json"));
        }
        // An unconditional sweep leaves them where they are.
        assert_eq!(reclaim_abandoned_in(&dir).await, Reclaimed::default());
        assert!(dir.join(SWEEP_LOCK).exists() && dir.join(SWEEP_STAMP).exists());
    }

    /// A sweep opens its 256 buckets one after another. A process that holds them all at once
    /// grows its descriptor table three times, and each growth waits for an RCU grace period.
    ///
    /// RED BEFORE THE CHANGE: 257 different descriptors.
    #[test]
    fn a_sweep_does_not_hold_its_directories_open_together() {
        let root = tempfile::tempdir().unwrap();
        let owner = root.path().join("0");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&owner)
            .unwrap();
        for name in crate::store_buckets::names() {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(owner.join(name))
                .unwrap();
        }
        let (mut opened, mut descriptors) = (0, std::collections::HashSet::new());
        for dir in OwnerDir::open(&owner).unwrap().record_dirs() {
            opened += 1;
            descriptors.insert(std::os::fd::AsRawFd::as_raw_fd(&dir.unwrap().fd));
        }
        assert_eq!(opened, 257);
        assert!(descriptors.len() < 64, "{} descriptors", descriptors.len());
    }

    /// A launch sweeps when no sweep began in this boot within the interval, and otherwise
    /// reclaims nothing and leaves the records for the sweep that is due next. A stamp of
    /// another boot, a stamp later than now, an unreadable stamp and a missing one all make
    /// a sweep due.
    #[tokio::test]
    async fn a_launch_sweeps_only_when_a_sweep_is_due() {
        let (root, dir) = test_dir();
        let hour = std::time::Duration::from_secs(3600);
        let abandon = |id: &str| {
            let temp = root.path().join(format!("{id}.tmp"));
            std::fs::write(&temp, b"x").unwrap();
            let owner = Owner::begin_in(&dir, id).unwrap();
            owner.record(Resource::Temp { path: temp.clone() }).unwrap();
            drop(owner);
            temp
        };
        let stamp = dir.join(SWEEP_STAMP);

        // No stamp: due. The sweep stamps this boot and a time not after now.
        let first = abandon("vm-first");
        assert_eq!(
            reclaim_abandoned_if_due_in(&only(&dir), hour).await.owners,
            1
        );
        assert!(!first.exists());
        let written = std::fs::read_to_string(&stamp).unwrap();
        let (boot, began) = written.split_once(' ').unwrap();
        assert_eq!(boot, boot_id().unwrap());
        assert!(began.parse::<u64>().unwrap() <= crate::sweep::boottime_ns());

        // Swept within the interval: not due, and the record stays whole.
        let second = abandon("vm-second");
        assert_eq!(
            reclaim_abandoned_if_due_in(&only(&dir), hour).await,
            Reclaimed::default()
        );
        assert!(second.exists() && record_path(&dir, "vm-second").exists());

        // The interval has passed: due. The stamp is a few milliseconds old at most, so the
        // interval is a nanosecond: an hour ago may be before this host booted.
        assert_eq!(
            reclaim_abandoned_if_due_in(&only(&dir), std::time::Duration::from_nanos(1))
                .await
                .owners,
            1
        );
        assert!(!second.exists());

        // A sweep longer ago than the host has been up is one of the boot before: due.
        let before_boot = abandon("vm-before-boot");
        set_sweep_stamp(&dir, std::time::Duration::from_secs(40 * 365 * 86_400)).unwrap();
        assert!(std::fs::read_to_string(&stamp)
            .unwrap()
            .starts_with("the-boot-before "));
        assert_eq!(
            reclaim_abandoned_if_due_in(&only(&dir), hour).await.owners,
            1
        );
        assert!(!before_boot.exists());
        // One that began this instant is this boot's and fresh.
        set_sweep_stamp(&dir, std::time::Duration::ZERO).unwrap();
        let kept = abandon("vm-kept");
        assert_eq!(
            reclaim_abandoned_if_due_in(&only(&dir), hour).await,
            Reclaimed::default()
        );
        assert!(kept.exists());
        assert_eq!(
            reclaim_abandoned_if_due_in(&only(&dir), std::time::Duration::from_nanos(1))
                .await
                .owners,
            1
        );

        // Another boot's stamp, one later than now, and one that does not parse: due.
        for (id, text) in [
            (
                "vm-third",
                crate::sweep::stamp_text("another-boot", crate::sweep::boottime_ns()),
            ),
            (
                "vm-fourth",
                crate::sweep::stamp_text(
                    &boot_id().unwrap(),
                    crate::sweep::boottime_ns() + 3_600_000_000_000,
                ),
            ),
            ("vm-fifth", "not a stamp".to_string()),
        ] {
            let temp = abandon(id);
            std::fs::write(&stamp, text).unwrap();
            assert_eq!(
                reclaim_abandoned_if_due_in(&only(&dir), hour).await.owners,
                1,
                "{id}"
            );
            assert!(!temp.exists());
        }
    }

    /// A sweep that cannot read the boot id does not take a record of this boot for another
    /// boot's: the record stays as it is, and the next sweep reclaims it. Nor is a record
    /// written then.
    #[tokio::test]
    async fn a_record_is_left_alone_and_none_is_written_without_the_boot_id() {
        use crate::sweep::testing::BOOT_ID_UNREADABLE;
        let (root, dir) = test_dir();
        let temp = root.path().join("left.tmp");
        std::fs::write(&temp, b"x").unwrap();
        let owner = Owner::begin_in(&dir, "vm-left").unwrap();
        owner.record(Resource::Temp { path: temp.clone() }).unwrap();
        drop(owner);
        let record = std::fs::read(record_path(&dir, "vm-left")).unwrap();

        BOOT_ID_UNREADABLE.set(true);
        let swept = reclaim_abandoned_in(&dir).await;
        let next = Owner::begin_in(&dir, "vm-next").unwrap();
        let written = next.record(Resource::Temp { path: temp.clone() });
        BOOT_ID_UNREADABLE.set(false);

        assert_eq!((swept.owners, swept.resources, swept.remaining), (0, 0, 1));
        assert!(temp.exists());
        assert_eq!(std::fs::read(record_path(&dir, "vm-left")).unwrap(), record);
        assert!(written.is_err() && !record_path(&dir, "vm-next").exists());
        drop(next);
        assert_eq!(reclaim_abandoned_in(&dir).await.resources, 1);
        assert!(!temp.exists());
    }

    /// While one launch holds the sweep lock, another launch does not sweep and does not
    /// wait, although no sweep has stamped; a sweeper that is killed gives the lock back.
    #[tokio::test]
    async fn a_launch_does_not_sweep_or_wait_while_another_sweeps() {
        use std::os::unix::process::CommandExt;
        let (root, dir) = test_dir();
        let temp = root.path().join("left.tmp");
        std::fs::write(&temp, b"x").unwrap();
        let owner = Owner::begin_in(&dir, "vm-left").unwrap();
        owner.record(Resource::Temp { path: temp.clone() }).unwrap();
        drop(owner);

        let mut sweeper = std::process::Command::new("flock")
            .args(["-x", "-o"])
            .arg(dir.join(SWEEP_LOCK))
            .args(["sh", "-c", "echo held; exec sleep 60"])
            .stdout(std::process::Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufReader::new(sweeper.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line.trim(), "held");
        // Any interval finds a sweep due: nothing has stamped.
        let hour = std::time::Duration::from_secs(3600);
        assert_eq!(
            reclaim_abandoned_if_due_in(&only(&dir), hour).await,
            Reclaimed::default()
        );
        assert!(temp.exists(), "swept beside the launch that holds the lock");
        assert!(!dir.join(SWEEP_STAMP).exists(), "stamped without sweeping");

        nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(sweeper.id() as i32),
            nix::sys::signal::Signal::SIGKILL,
        )
        .unwrap();
        sweeper.wait().unwrap();
        assert_eq!(
            reclaim_abandoned_if_due_in(&only(&dir), hour).await.owners,
            1
        );
        assert!(!temp.exists());

        // With the interval set to nothing a launch sweeps whatever the lock and the stamp.
        let again = root.path().join("again.tmp");
        std::fs::write(&again, b"x").unwrap();
        let owner = Owner::begin_in(&dir, "vm-again").unwrap();
        owner
            .record(Resource::Temp {
                path: again.clone(),
            })
            .unwrap();
        drop(owner);
        let _held = take_sweep(&dir, std::time::Duration::from_nanos(1))
            .unwrap()
            .expect("the sweep lock");
        assert_eq!(
            reclaim_abandoned_if_due_in(&only(&dir), hour).await,
            Reclaimed::default()
        );
        let zero = std::time::Duration::ZERO;
        assert_eq!(
            reclaim_abandoned_if_due_in(&only(&dir), zero).await.owners,
            1
        );
        assert!(!again.exists());
        // The interval a launch uses is the reclaim sweep's, a second unless
        // FCVM_SWEEP_EVERY_MS names it.
        let reclaim = &crate::sweep::RECLAIM;
        assert_eq!(RECLAIM_EVERY, std::time::Duration::from_secs(1));
        assert_eq!(reclaim.interval_from(None), RECLAIM_EVERY);
        assert_eq!(reclaim.interval_from(Some("reclaim=0")), zero);
        assert_eq!(reclaim.interval_from(Some("reclaim=250")).as_millis(), 250);
        assert_eq!(reclaim.interval_from(Some("reclaim=soon")), RECLAIM_EVERY);
    }

    /// A launch refused something a killed VM may hold sweeps whatever the stamp says. It
    /// waits for a launch that is sweeping, then sweeps; when that launch is still at it
    /// after the wait, it sweeps beside it.
    #[tokio::test]
    async fn a_refused_launch_sweeps_at_once_and_waits_only_so_long() {
        let (root, dir) = test_dir();
        let abandon = |id: &str| {
            let temp = root.path().join(format!("{id}.tmp"));
            std::fs::write(&temp, b"x").unwrap();
            let owner = Owner::begin_in(&dir, id).unwrap();
            owner.record(Resource::Temp { path: temp.clone() }).unwrap();
            drop(owner);
            temp
        };
        let hour = std::time::Duration::from_secs(3600);
        // A fresh stamp keeps an ordinary launch from sweeping, not a refused one.
        set_sweep_stamp(&dir, std::time::Duration::ZERO).unwrap();
        let first = abandon("vm-first");
        assert_eq!(
            reclaim_abandoned_if_due_in(&only(&dir), hour).await,
            Reclaimed::default()
        );
        assert_eq!(
            reclaim_abandoned_on_contention_in(&only(&dir), hour)
                .await
                .owners,
            1
        );
        assert!(!first.exists());

        // Another launch holds the sweep lock and lets go of it 100 ms in: the refused
        // launch waits for it, well inside its hour.
        let second = abandon("vm-second");
        let held = crate::sweep::turn_now(&OwnerDir::open(&dir).unwrap().sweep_place())
            .unwrap()
            .expect("the sweep lock");
        let releaser = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            drop(held);
        });
        let started = std::time::Instant::now();
        assert_eq!(
            reclaim_abandoned_on_contention_in(&only(&dir), hour)
                .await
                .owners,
            1
        );
        assert!(started.elapsed() >= std::time::Duration::from_millis(90));
        assert!(!second.exists());
        releaser.await.unwrap();

        // The lock is held for longer than the wait: the launch sweeps beside it.
        let third = abandon("vm-third");
        let _held = crate::sweep::turn_now(&OwnerDir::open(&dir).unwrap().sweep_place())
            .unwrap()
            .expect("the sweep lock");
        let wait = std::time::Duration::from_millis(50);
        let started = std::time::Instant::now();
        assert_eq!(
            reclaim_abandoned_on_contention_in(&only(&dir), wait)
                .await
                .owners,
            1
        );
        assert!(started.elapsed() >= wait);
        assert!(!third.exists());
    }

    /// The launch commands sweep through the gate, and the commands that need the room a
    /// killed process left sweep whenever they start.
    #[test]
    fn launches_sweep_when_due_and_the_rest_always() {
        let gated = "crate::reclaim::reclaim_abandoned_if_due().await";
        let always = "crate::reclaim::reclaim_abandoned().await";
        for (name, source, gated_calls, always_calls) in [
            ("podman", include_str!("commands/podman/mod.rs"), 1, 0),
            ("snapshot", include_str!("commands/snapshot.rs"), 2, 0),
            ("vm", include_str!("commands/vm.rs"), 1, 0),
            ("setup", include_str!("commands/setup.rs"), 0, 2),
            ("import", include_str!("commands/snapshot_import.rs"), 0, 1),
        ] {
            let shipped = &source[..source
                .find("\n#[cfg(test)]\nmod tests {")
                .unwrap_or(source.len())];
            assert_eq!(
                (
                    shipped.matches(gated).count(),
                    shipped.matches(always).count()
                ),
                (gated_calls, always_calls),
                "{name}: sweeps through the gate, and sweeps always"
            );
        }
        let export = include_str!("commands/snapshot_export.rs");
        assert!(export.contains("crate::reclaim::reclaim_abandoned_in(&owner_dir).await"));
    }

    /// Records are read through the owner directory's own descriptor, opened without
    /// following a symlink, so a directory put in its place (a symlink to one another
    /// user wrote) is refused instead of read.
    #[tokio::test]
    async fn an_owner_directory_replaced_by_a_symlink_is_refused() {
        let (root, _dir) = test_dir();
        let victim = root.path().join("victim");
        std::fs::write(&victim, b"keep").unwrap();
        let forged = root.path().join("forged");
        std::fs::create_dir(&forged).unwrap();
        let record = Record {
            pid: 1,
            boot_id: boot_id().unwrap(),
            user_namespace: current_user_namespace(),
            scope: None,
            resources: vec![Resource::Temp {
                path: victim.clone(),
            }],
        };
        std::fs::write(forged.join("x.json"), serde_json::to_vec(&record).unwrap()).unwrap();
        let link = root.path().join("swapped");
        std::os::unix::fs::symlink(&forged, &link).unwrap();
        assert_eq!(reclaim_abandoned_in(&link).await, Reclaimed::default());
        assert!(
            victim.exists(),
            "a record read through a symlink removed its path"
        );
    }
}

#[cfg(test)]
mod owner_dir_chmod_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A data directory that can be written and searched but not read still takes the shared
    /// directory: the descriptor made to reach it needs no read permission.
    #[test]
    fn owner_dir_under_needs_no_read_permission_on_the_data_directory() {
        if nix::unistd::geteuid().is_root() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        std::fs::create_dir(&data).unwrap();
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o300)).unwrap();
        let made = owner_dir_under(&data, "owners-test");
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
        made.unwrap();
    }

    /// The shared directory's mode is set through a descriptor: a symlink put where it was
    /// made, between the mkdir and the mode change, must not have its target chmodded
    /// (#2471).
    #[test]
    fn owner_dir_under_does_not_chmod_through_a_symlink_swapped_in_after_the_mkdir() {
        let root = tempfile::tempdir().unwrap();
        let victim = root.path().join("victim");
        std::fs::create_dir(&victim).unwrap();
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o700)).unwrap();
        let data = root.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let (watch, target) = (data.clone(), victim.clone());
        crate::paths::tests_seam::HOOKS
            .lock()
            .unwrap()
            .push(Box::new(move |made| {
                if made.starts_with(&watch) {
                    std::fs::remove_dir(made).unwrap();
                    std::os::unix::fs::symlink(&target, made).unwrap();
                }
            }));
        let result = owner_dir_under(&data, "owners-test");
        assert!(result.is_err(), "the swapped entry must be refused");
        assert_eq!(
            std::fs::metadata(&victim).unwrap().permissions().mode() & 0o7777,
            0o700
        );
    }
}
