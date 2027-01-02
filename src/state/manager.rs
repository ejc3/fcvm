use crate::storage::handover::{write_new_file, STAGED_PREFIX};
use anyhow::{bail, Context, Result};
use nix::fcntl::{Flock, FlockArg, RenameFlags};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::held::{read_at, remove_at, HeldDir};
use super::types::VmState;

/// The abstract socket name that leases loopback address `ip` (`allocate_loopback_ip`).
pub const LOOPBACK_LEASE_PREFIX: &str = "fcvm-loopback-";

/// The file in the state directory that says which layout it holds (`LAYOUT`).
const LAYOUT_FILE: &str = "layout";

/// The layout this build reads and writes:
///
/// ```text
/// layout                                      this number
/// vms/<bb>/<vm_id>.json  .json.tmp  .json.lock
/// names/<bb>/<sha256(name)>/<pid>.<start>.<vm_id>    a name slot and its one token
/// names/<bb>/.claim.<pid>.<start>.<vm_id>/           a claim being built
/// pids/<bb>/<pid>.<vm_id>
/// sweep.lock  sweep.stamp
/// ```
///
/// `<bb>` is a bucket (`bucket_of`), so no directory takes every VM's writes: a create or a
/// rename holds its directory's lock exclusively, and with every VM's state in one directory
/// that lock was what a thousand clones starting together waited on. Layout 2 had the same
/// families with 16 buckets, `<b>` one hex digit (`LAYOUT_2`); layout 1 kept `<vm_id>.json`
/// in the state directory itself, with `name/`, `pid/` and a host-wide `names.lock`.
/// Layout 3 had this layout's files, and its fcvm took a VM's snapshot lock in the VM's
/// disk directory, not its runtime directory (`LAYOUT_3`).
/// `StateManager::refuse_other_layouts` refuses a store that still has running VMs of
/// any of them, and a writer converts one that has none (`check_layout_for_write`).
const LAYOUT: &str = "4";

/// The marker of layout 3, which this build converts. Its files are this layout's, so only
/// the marker tells its VMs apart: the fcvm of one of them takes the per-VM snapshot lock
/// in the VM's disk directory, and this build takes it in the VM's runtime directory
/// (`crate::commands::common::vm_snapshot_lock_path`). A snapshot or balloon command of
/// this build on such a VM would not wait for that fcvm's snapshot, so the store is refused
/// while one runs. Layout 3's build refuses a store marked with this layout.
const LAYOUT_3: &str = "3";

/// The marker of layout 2, which this build converts: the families of this layout, each in
/// 16 buckets named by one hex digit (`LAYOUT_2_BUCKETS`).
const LAYOUT_2: &str = "2";

/// Layout 2's bucket names, `0` to `f`. Looked up by name, never listed: a start lists no
/// directory that grows with the VMs alive.
const LAYOUT_2_BUCKETS: &str = "0123456789abcdef";

/// The VMs' states, under the state directory, in buckets.
const VMS_DIR: &str = "vms";

/// The name slots, under the state directory, in buckets: a directory per name in use,
/// holding the token of the VM that has it (`StateManager::claim_name`).
const NAMES_DIR: &str = "names";

/// The PID index, under the state directory, in buckets: an empty file `<pid>.<vm_id>` per
/// saved state with a PID (`StateManager::save_state`, `StateManager::load_state_by_pid`).
const PIDS_DIR: &str = "pids";

/// The prefix of a claim being built in a name bucket, before it is renamed onto its slot.
const CLAIM_PREFIX: &str = ".claim.";

/// How many times a claim retries its rename after removing a dead holder's token. Each
/// retry means another claimer took the slot in between, and that one is live.
const CLAIM_ATTEMPTS: usize = 16;

/// The bucket of `key`: the first byte of its SHA-256 as two hex digits
/// (`crate::store_buckets::name`). The same in every process and every build, which a
/// hasher keyed per process would not be: two fcvm processes must look for one VM in one
/// directory.
///
/// 256 buckets, so where the state directory is a store directory (the runtime directory's
/// fallback place, `<data_dir>/run`) a bucket's inode lock is shared by one start in 256,
/// not one in 16 (#2240). A listing opens only the buckets that exist, each made by the
/// first state that needs it, one at a time on up to `LIST_THREADS` threads
/// (`scan_vm_buckets`).
pub fn bucket_of(key: &str) -> String {
    crate::store_buckets::name(key)
}

/// Whether `name` is a bucket directory's name.
fn is_bucket(name: &str) -> bool {
    crate::store_buckets::is_name(name)
}

/// How often a claim sweeps the state directory for what SIGKILLed VMs left
/// (`StateManager::maybe_sweep`).
const SWEEP_EVERY: std::time::Duration = crate::sweep::STATE.every;

/// The prefix of an index directory being made, before it is renamed into place
/// (`StateManager::index_dir`).
const INDEX_STAGING_PREFIX: &str = ".index-staging.";

/// Whether what is at `name` in `dir` was last changed longer ago than a sweep's interval, so
/// that nobody is still making it.
fn is_old(dir: &HeldDir, name: &str) -> bool {
    let Ok(stat) = dir.stat(name) else {
        return false;
    };
    let now = crate::utils::host_clock_now().as_secs();
    u64::try_from(stat.st_mtime).is_ok_and(|changed| {
        now.checked_sub(changed)
            .is_some_and(|age| age > SWEEP_EVERY.as_secs())
    })
}

/// Make the directory `name` in `parent`, the state directory or one below it, mode 0755 for
/// `parent`'s owner, `heir`, who is not this process. That is the state directory's owner,
/// whom every directory below it was made for. It is theirs before it has its name, and
/// nothing they put at the private name or at `name` is given away
/// (`storage::handover::make_dir_for_with`): what is already at `name` stands as it is, for the
/// caller to look at.
///
/// An error when it could not be made that way: a fuse-pipe mapped store refuses chown, an NFS
/// client RENAME_NOREPLACE.
fn make_dir_for_owner(
    parent: &HeldDir,
    name: &str,
    heir: crate::storage::handover::Heir,
) -> Result<()> {
    let path = parent.path().join(name);
    let made = |_staged: &str| {
        #[cfg(all(test, feature = "privileged-tests"))]
        crate::storage::handover::made_dir_hook::run(&parent.path().join(_staged));
    };
    crate::storage::handover::make_dir_for_with(
        parent,
        name.as_ref(),
        &path,
        heir,
        Some(0o755),
        made,
        || {},
    )
}

/// Publish the state written at `temp` as `state`, both in `dir`, atomically: a reader of
/// `state` gets the state before this write or the one after it, whole.
///
/// On tmpfs (`rename_replaces`) that is a rename over the old state: one
/// directory operation, and nothing to write out.
///
/// Anywhere else, when `state` exists the two files are exchanged and the old state, now at
/// `temp`, is unlinked, which is one directory operation more. A plain rename over an
/// existing file would publish the same way, but btrfs answers it by starting the
/// write-out of the new file's data inside the rename ("we're using rename to replace one
/// file with another, start IO on it now"), with the directory locked, and ext4 does the
/// same for a file with delayed allocation. A state is rewritten several times in a start,
/// and with many clones starting together each of those renames slept in the block layer
/// (55 to 108 ms each on btrfs), which held the writes back behind the VMs' own disk
/// reads. An exchange starts no I/O: the data goes out with the filesystem's periodic
/// writeback, or never, when the state is replaced or its VM exits first.
///
/// A kill between the exchange and the unlink leaves the new state published and the old
/// one at `temp`. No reader opens that name; the next write replaces it, `delete_state`
/// removes it, and the sweep removes it with the state of a VM whose owner is gone. A
/// filesystem without `RENAME_EXCHANGE` gets the plain rename.
///
/// Nothing here is synced: a state is rewritten within seconds for as long as its VM runs,
/// and no VM outlives a host crash. What a crash can leave is a state file that is empty or
/// cut short, which the sweep removes once it predates the boot (`cleanup_stale_state`).
fn publish_state(
    dir: &impl AsFd,
    temp: &Path,
    state: &Path,
    rename_replaces: bool,
) -> std::io::Result<()> {
    if rename_replaces {
        return Ok(nix::fcntl::renameat(dir, temp, dir, state)?);
    }
    let exchanged = exchange_or_rename(dir, temp, state, || {
        rename_with_flags(dir, temp, state, RenameFlags::RENAME_EXCHANGE)
    })?;
    if exchanged {
        if let Err(error) = remove_at(dir, temp) {
            tracing::warn!(
                path = %temp.display(),
                %error,
                "cannot remove the state a write replaced; the next write replaces it"
            );
        }
    }
    Ok(())
}

/// Whether a rename over a file in `dir` writes nothing out: `dir` is on tmpfs, where a
/// file has no blocks to allocate or flush. False when that cannot be read.
fn rename_replaces(dir: &Path) -> bool {
    use nix::sys::statfs::{statfs, TMPFS_MAGIC};
    statfs(dir).is_ok_and(|stat| stat.filesystem_type() == TMPFS_MAGIC)
}

/// The first half of `publish_state`: `exchange` the two names, or rename `temp` onto
/// `state` when there is no state yet (a VM's first write) or the filesystem has no
/// exchange. `Ok(true)` when the names were exchanged, so `temp` now holds the state that
/// was replaced. `exchange` is `RENAME_EXCHANGE`; a test passes one that fails.
fn exchange_or_rename(
    dir: &impl AsFd,
    temp: &Path,
    state: &Path,
    exchange: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<bool> {
    match exchange() {
        Ok(()) => Ok(true),
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::ENOENT)
                    | Some(libc::EINVAL)
                    | Some(libc::ENOSYS)
                    | Some(libc::EOPNOTSUPP)
            ) =>
        {
            nix::fcntl::renameat(dir, temp, dir, state)?;
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

/// Make the claim directory `claim` in `bucket` with its token in it, for the owner of the
/// bucket when this process is root and the owner is not: they must be able to remove the token
/// once this process is gone, as root can remove the owner's. The token is in the claim
/// before the claim changes hands (`storage::handover::make_dir_with_file`).
///
/// Something can be at the claim's name already. An earlier attempt of this process is: no
/// other process has this PID, start time and vm_id. That, and a link, is removed and the
/// claim made once more. Nothing that is there is written to, and what cannot be removed
/// fails the claim.
fn make_claim_dir(
    bucket: &HeldDir,
    claim: &str,
    token: &NameToken,
    contents: &[u8],
) -> std::io::Result<()> {
    let make = || {
        crate::storage::handover::make_dir_with_file(
            bucket,
            Path::new(claim),
            bucket.heir(),
            Path::new(&token.file_name()),
            contents,
            || {
                #[cfg(all(test, feature = "privileged-tests"))]
                crate::storage::handover::made_dir_hook::run(&bucket.path().join(claim));
            },
        )
    };
    match make() {
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            remove_claim_dir(bucket, claim);
            make()
        }
        made => made,
    }
}

/// Write `contents` to a new file `name` in `dir`, mode 0644 whatever the umask, in place of
/// what a killed writer left there. Whatever is at the name is unlinked, never written to.
fn write_fresh(dir: &HeldDir, name: &str, contents: &[u8]) -> std::io::Result<()> {
    let write = || write_new_file(dir, Path::new(name), contents).map(drop);
    match write() {
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            dir.remove_file(name)?;
            write()
        }
        written => written,
    }
}

/// `renameat2(dir, from, dir, to, flags)`.
fn rename_with_flags(
    dir: &impl AsFd,
    from: &Path,
    to: &Path,
    flags: RenameFlags,
) -> std::io::Result<()> {
    Ok(nix::fcntl::renameat2(dir, from, dir, to, flags)?)
}

/// The token of the VM that holds a name: the one file in the name's slot. Its file name
/// is `<pid>.<start>.<vm_id>`, the owner's PID and start time and the VM, so who holds the
/// name, and whether that process is still running, is read from the directory alone. A
/// token a claimer was killed while writing identifies its owner all the same. The content
/// repeats the name for whoever inspects the store by hand; nothing reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct NameToken {
    pid: u32,
    start: u64,
    vm_id: String,
}

impl NameToken {
    fn file_name(&self) -> String {
        format!("{}.{}.{}", self.pid, self.start, self.vm_id)
    }

    fn parse(file_name: &str) -> Option<Self> {
        let mut parts = file_name.splitn(3, '.');
        let pid = parts.next()?.parse().ok()?;
        let start = parts.next()?.parse().ok()?;
        let vm_id = parts.next().filter(|vm_id| !vm_id.is_empty())?.to_string();
        Some(Self { pid, start, vm_id })
    }

    /// Whether the owner is running: `Ok(false)` only when it is known to be gone.
    fn owner_liveness(&self) -> std::io::Result<bool> {
        process_liveness(self.pid, Some(self.start))
    }
}

/// The name of `name`'s slot in its bucket.
fn slot_name(name: &str) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(name.as_bytes()))
}

/// What a claim has made and not yet handed to a published state
/// (`StateManager::claim_name_with_hooks`): its claim directory, and its token once the claim
/// is renamed onto the name's slot. Dropped while armed, on an error return or when the
/// claim's future is dropped, it removes both, and the slot when that leaves it empty, so
/// the name is free again without this process exiting. Everything it removes carries this
/// claim's own identity in its name, and a slot with another claim's token in it is not
/// removed. The undo is a few unlinks and an rmdir, blocking calls made from `drop`, as
/// the error path made them before.
struct ClaimUndo {
    bucket: Arc<HeldDir>,
    claim: String,
    slot: String,
    token: String,
    armed: bool,
}

impl Drop for ClaimUndo {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        remove_claim_dir(&self.bucket, &self.claim);
        remove_dir_with(&self.bucket, &self.slot, &self.token);
    }
}

/// Remove the claim directory `claim` of `bucket` and the token in it, which has the claim's
/// own name less [`CLAIM_PREFIX`]. A link at the claim's name is unlinked and not followed.
/// Best effort: what a failure leaves names its owner, and the sweep removes it once that
/// process is gone.
fn remove_claim_dir(bucket: &HeldDir, claim: &str) {
    let token = claim.strip_prefix(CLAIM_PREFIX).unwrap_or_default();
    if !remove_dir_with(bucket, claim, token) {
        // Not a directory, or one that is not empty, which this leaves.
        let _ = bucket.remove_file(claim);
    }
}

/// Unlink `file` in the directory `name` of `parent`, then remove that directory, which
/// succeeds only if it is empty. Whether it is gone.
fn remove_dir_with(parent: &HeldDir, name: &str, file: &str) -> bool {
    if let Ok(Some(dir)) = parent.below(name) {
        let _ = dir.remove_file(file);
    }
    parent.remove_dir(name).is_ok()
}

/// The loopback addresses this process's VMs lease, by vm_id, each an abstract Unix socket
/// bound to `LOOPBACK_LEASE_PREFIX` + the address. Released by `delete_state`, and by the
/// kernel when the process exits however it exits.
static LOOPBACK_LEASES: std::sync::Mutex<Vec<(String, std::os::unix::net::UnixDatagram)>> =
    std::sync::Mutex::new(Vec::new());

/// Lease `ip` on this host: bind its abstract socket, or `None` when another process holds it.
///
/// A loopback address belongs to the network namespace: every fcvm process in it, whatever
/// its data directory and whatever user runs it, publishes ports on the same 127.0.0.0/8.
/// The abstract socket namespace has the same scope, takes no file permissions, so a root
/// VM and a user's VM see each other's leases, and is released by the kernel when the
/// process that bound it dies.
fn lease_loopback_ip(ip: &str) -> Result<Option<std::os::unix::net::UnixDatagram>> {
    use std::os::linux::net::SocketAddrExt;
    let name = format!("{}{ip}", lease_prefix());
    let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())
        .with_context(|| format!("naming the lease of loopback address {ip}"))?;
    match std::os::unix::net::UnixDatagram::bind_addr(&addr) {
        Ok(socket) => Ok(Some(socket)),
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => Ok(None),
        Err(e) => Err(e).with_context(|| format!("leasing loopback address {ip}")),
    }
}

/// The prefix of every lease name: `LOOPBACK_LEASE_PREFIX`. A unit test that must contend
/// with nothing but its own child process sets a private one (`TEST_LEASE_PREFIX`, and
/// `FCVM_TEST_LEASE_PREFIX` for the child); no other build reads either.
fn lease_prefix() -> String {
    #[cfg(test)]
    {
        let private = TEST_LEASE_PREFIX
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .or_else(|| std::env::var("FCVM_TEST_LEASE_PREFIX").ok());
        if let Some(prefix) = private {
            return prefix;
        }
    }
    LOOPBACK_LEASE_PREFIX.to_string()
}

#[cfg(test)]
static TEST_LEASE_PREFIX: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// The lock of a state file by its path, for a caller that does not hold its directory open.
#[cfg(test)]
pub(crate) fn lock_state_file(path: &Path, arg: FlockArg) -> Result<Flock<std::fs::File>> {
    let dir = HeldDir::open(path.parent().unwrap())?;
    lock_state_file_at(&dir, Path::new(path.file_name().unwrap()), arg)
}

/// Lock the state file's lock at `path` in the open directory `dir`, made when missing. Root
/// and the store's owner both take these locks
/// ([`crate::utils::open_lock_file_for_all_users`]).
fn lock_state_file_at(dir: &HeldDir, path: &Path, arg: FlockArg) -> Result<Flock<std::fs::File>> {
    let file = crate::utils::open_lock_file_for_all_users_at(dir, path)?;
    lock_opened_state_file(dir, path, file, arg)
}

/// The device and inode of what is at `path` in `dir` now, a link itself. None when nothing is.
fn identity_at(dir: &impl AsFd, path: &Path) -> Result<Option<(u64, u64)>> {
    match nix::sys::stat::fstatat(dir, path, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some((stat.st_dev, stat.st_ino))),
        Err(nix::errno::Errno::ENOENT) => Ok(None),
        Err(errno) => Err(std::io::Error::from(errno)).context("reading state lock path identity"),
    }
}

/// Lock `file`, which was opened at `path` in `dir`, waiting when `arg` says so. Returned with the
/// device and inode that are held.
fn flock_state_lock(
    dir: &HeldDir,
    path: &Path,
    file: std::fs::File,
    arg: FlockArg,
) -> Result<(Flock<std::fs::File>, (u64, u64))> {
    use std::os::unix::fs::MetadataExt;
    let guard = match Flock::lock(file, nonblocking(arg)) {
        Ok(guard) => guard,
        Err((file, nix::errno::Errno::EWOULDBLOCK)) if nonblocking(arg) != arg => {
            failpoint::note("lock.wait", dir.path().join(path).display());
            Flock::lock(file, arg)
                .map_err(|(_, error)| error)
                .context("acquiring state lock")?
        }
        Err((_, error)) => return Err(error).context("acquiring state lock"),
    };
    let held = guard
        .metadata()
        .context("reading held state lock identity")?;
    Ok((guard, (held.dev(), held.ino())))
}

fn lock_opened_state_file(
    dir: &HeldDir,
    path: &Path,
    mut file: std::fs::File,
    arg: FlockArg,
) -> Result<Flock<std::fs::File>> {
    loop {
        let (guard, held) = flock_state_lock(dir, path, file, arg)?;
        if identity_at(dir, path)? == Some(held) {
            return Ok(guard);
        }
        // Cleanup can unlink a lock after this waiter opened it. No payload
        // may be touched until we hold the inode now published at the path.
        drop(guard);
        file = crate::utils::open_lock_file_for_all_users_at(dir, path)?;
    }
}

/// Lock a state file's existing lock, never creating one. `Ok(None)` when there is no lock
/// at `path` in `dir`: every saved state has one until `delete_state` removes it, so its
/// absence means the state is gone. A reader that created the lock instead would leave a lock
/// for a deleted state behind.
fn lock_existing_state_file(
    dir: &HeldDir,
    path: &Path,
    arg: FlockArg,
) -> Result<Option<Flock<std::fs::File>>> {
    use nix::fcntl::OFlag;
    // An NFS client grants an exclusive lock on a file open for writing only.
    let access = match nonblocking(arg) {
        FlockArg::LockExclusiveNonblock => OFlag::O_WRONLY,
        _ => OFlag::O_RDONLY,
    };
    // Nonblocking: the open of a FIFO at the lock's name would wait for its other end.
    let flags = access | OFlag::O_NONBLOCK | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    loop {
        let file: std::fs::File =
            match nix::fcntl::openat(dir, path, flags, nix::sys::stat::Mode::empty()) {
                Ok(file) => file.into(),
                Err(nix::errno::Errno::ENOENT) => return Ok(None),
                Err(errno) => {
                    return Err(std::io::Error::from(errno)).context("opening state lock")
                }
            };
        if !file.metadata().context("looking at state lock")?.is_file() {
            bail!(
                "the state lock {} is not a regular file",
                dir.path().join(path).display()
            );
        }
        let (guard, held) = flock_state_lock(dir, path, file, arg)?;
        match identity_at(dir, path)? {
            Some(current) if current == held => return Ok(Some(guard)),
            Some(_) => continue,
            None => return Ok(None),
        }
    }
}

/// The non-blocking form of a blocking lock request, so a wait can be recorded first.
fn nonblocking(arg: FlockArg) -> FlockArg {
    match arg {
        FlockArg::LockShared => FlockArg::LockSharedNonblock,
        FlockArg::LockExclusive => FlockArg::LockExclusiveNonblock,
        other => other,
    }
}

pub(crate) fn remove_if_exists(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

use crate::utils::process_start_time;

/// What a state file says that no later write of the same process may take back: the two flags
/// that only ever go from false to true, `vsock_epoch`, which only grows, and the process they
/// were written for.
///
/// `snapshot create` admits a restored VM on `restore_acknowledged` (or, for a state from
/// before that field, `lifecycle_ready`) without holding a lock against the VM's owner. It
/// can do that only because a state that reads true never reads false again, so
/// [`StateManager::save_state`] carries both flags over from the file it replaces when
/// that file is the same process's. An exec that waits for output learns only from the epoch
/// that a snapshot has cut its connection.
#[derive(serde::Deserialize)]
struct Published {
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default)]
    pid_start_time: Option<u64>,
    #[serde(default)]
    lifecycle_ready: bool,
    #[serde(default)]
    restore_acknowledged: bool,
    #[serde(default)]
    vsock_epoch: u64,
}

impl Published {
    /// The flags of the state file `name` in `dir`; None when there is none or it does not parse.
    fn read(dir: &HeldDir, name: &str) -> Option<Self> {
        serde_json::from_str(&dir.read_to_string(name).ok()?).ok()
    }

    /// What `state` says of itself, to carry over a write of it.
    fn of(state: &VmState) -> Self {
        Self {
            pid: state.pid,
            pid_start_time: state.pid_start_time,
            lifecycle_ready: state.lifecycle_ready,
            restore_acknowledged: state.restore_acknowledged,
            vsock_epoch: state.vsock_epoch,
        }
    }

    /// Carry the flags into `state` when it is the state of the same process: the same
    /// PID with the same start time, both recorded. A state without a start time names no
    /// process that can be told from a later one with its PID, and inherits nothing.
    fn keep(&self, state: &mut VmState) {
        let same_process = self.pid.is_some()
            && self.pid_start_time.is_some()
            && (self.pid, self.pid_start_time) == (state.pid, state.pid_start_time);
        if same_process {
            state.lifecycle_ready |= self.lifecycle_ready;
            state.restore_acknowledged |= self.restore_acknowledged;
            state.vsock_epoch = state.vsock_epoch.max(self.vsock_epoch);
        }
    }
}

/// Check whether the process recorded in a state file is still the same
/// process that wrote it. Returns false when the state records a start time
/// and the process currently at that PID has a different one (PID reuse by an
/// unrelated process). States without a recorded start time fall back to a
/// PID-only match.
fn pid_identity_matches(state: &VmState) -> bool {
    match (state.pid, state.pid_start_time) {
        (Some(pid), Some(recorded)) => process_start_time(pid) == Some(recorded),
        _ => true,
    }
}

/// Whether the process a state file names is still running and is still the process
/// that wrote it: its PID exists, has not exited (a zombie has), and has the recorded
/// start time. A state without a PID names no process, and every state this fcvm
/// writes has one from its first save (`StateManager::claim_name`).
pub fn owner_is_live(state: &VmState) -> bool {
    match state.pid {
        Some(pid) => process_is_live(pid, state.pid_start_time),
        None => false,
    }
}

/// Whether `pid` is running (not exited, not a zombie) and, when `start_time` is given, is
/// the process that started then and not a later one with a reused PID. A process whose
/// liveness cannot be read counts as running: nothing may be deleted, and no name taken,
/// on the strength of a read that failed.
pub(crate) fn process_is_live(pid: u32, start_time: Option<u64>) -> bool {
    process_liveness(pid, start_time).unwrap_or(true)
}

#[cfg(test)]
thread_local! {
    /// An errno every read of a process's stat fails with on this thread, for tests.
    static PROC_STAT_ERROR: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
}

fn read_proc_stat(pid: u32) -> std::io::Result<String> {
    #[cfg(test)]
    if let Some(errno) = PROC_STAT_ERROR.with(|error| error.get()) {
        return Err(std::io::Error::from_raw_os_error(errno));
    }
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
}

/// `process_is_live`, telling "gone" from "could not be read". `Ok(false)` only when
/// /proc says there is no such process, it has exited, or its start time is another's.
/// Any other failure to read it (out of descriptors, no permission) is an error: the
/// process may well be running.
///
/// /proc is this process's own, so the answer holds for processes of its PID namespace. A
/// state directory is used from one PID namespace: each nesting level has a data directory
/// of its own (`paths.data_dir`), and what levels share is the content-addressed assets.
pub(crate) fn process_liveness(pid: u32, start_time: Option<u64>) -> std::io::Result<bool> {
    let stat = match read_proc_stat(pid) {
        Ok(stat) => stat,
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ESRCH) =>
        {
            return Ok(false)
        }
        Err(error) => return Err(error),
    };
    // Fields after the last ')' start at field 3 (state); starttime is field 22.
    let Some((_, after_comm)) = stat.rsplit_once(')') else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("/proc/{pid}/stat has no command name"),
        ));
    };
    let mut fields = after_comm.split_whitespace();
    if matches!(fields.next(), None | Some("Z") | Some("X")) {
        return Ok(false);
    }
    Ok(match start_time {
        Some(recorded) => fields.nth(18).and_then(|t| t.parse::<u64>().ok()) == Some(recorded),
        None => true,
    })
}

/// When this boot began, from /proc/stat's `btime`.
fn boot_time() -> Option<std::time::SystemTime> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let seconds = stat
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds))
}

/// Whether `path` was last written before this boot. No VM outlives a boot, so a state
/// file that old belongs to none that is running. False when either time cannot be read.
pub(crate) fn written_before_this_boot(path: &Path) -> bool {
    written_before_this_boot_at(&nix::fcntl::AT_FDCWD, path)
}

/// [`written_before_this_boot`] of `path` in the open directory `dir`.
fn written_before_this_boot_at(dir: &impl AsFd, path: &Path) -> bool {
    let written = nix::sys::stat::fstatat(dir, path, nix::fcntl::AtFlags::empty());
    match (written, boot_time()) {
        (Ok(stat), Some(boot)) => boot
            .duration_since(std::time::UNIX_EPOCH)
            .is_ok_and(|boot| stat.st_mtime < boot.as_secs() as i64),
        _ => false,
    }
}

/// Warn that `path` does not parse as a state, once per path in this process: a state a
/// host crash cut short stays until the sweep removes it, and every listing reads it.
fn warn_unparsable_state(path: &Path, error: &dyn std::fmt::Display, context: &str) {
    static WARNED: std::sync::Mutex<Option<std::collections::HashSet<PathBuf>>> =
        std::sync::Mutex::new(None);
    let first = WARNED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get_or_insert_with(Default::default)
        .insert(path.to_path_buf());
    if first {
        tracing::warn!(path = %path.display(), %error, "{context}: failed to parse state file");
    } else {
        tracing::debug!(path = %path.display(), %error, "{context}: failed to parse state file");
    }
}

/// How long a launch waits for layout 1's `names.lock` before it fails
/// (`StateManager::lock_old_names`).
const OLD_NAMES_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

#[cfg(test)]
thread_local! {
    /// `OLD_NAMES_LOCK_WAIT` for launches made from this thread, for tests.
    static OLD_NAMES_LOCK_WAIT_FOR_TEST: std::cell::Cell<Option<std::time::Duration>> =
        const { std::cell::Cell::new(None) };
}

fn old_names_lock_wait() -> std::time::Duration {
    #[cfg(test)]
    if let Some(wait) = OLD_NAMES_LOCK_WAIT_FOR_TEST.with(|wait| wait.get()) {
        return wait;
    }
    OLD_NAMES_LOCK_WAIT
}

/// The PID /proc/locks names as the holder of a flock on the file at `path`, for a
/// message. `None` when it names none (or the holder is outside this PID namespace).
fn flock_holder(path: &Path) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    let inode = std::fs::metadata(path).ok()?.ino();
    flock_holder_in(&std::fs::read_to_string("/proc/locks").ok()?, inode)
}

/// The one PID that `locks`, the text of /proc/locks, names as holding a flock on an inode
/// numbered `inode`. /proc/locks gives the superblock's device, which on btrfs is not the
/// device stat reports for a file in a subvolume, so only the inode number is compared. Two
/// files on different filesystems can share it, so when the flocks on that number are held
/// by more than one process, none is named.
fn flock_holder_in(locks: &str, inode: u64) -> Option<u32> {
    let inode = inode.to_string();
    // "1: FLOCK  ADVISORY  WRITE 1234 fd:01:5678 0 EOF"
    let mut holders = locks
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let held = fields.get(1) == Some(&"FLOCK")
                && fields.get(5)?.rsplit(':').next() == Some(inode.as_str());
            held.then(|| fields.get(4)?.parse::<u32>().ok()).flatten()
        })
        .filter(|pid| *pid > 0);
    let first = holders.next()?;
    holders.all(|pid| pid == first).then_some(first)
}

/// Write the `layout` marker of `state_dir`: under a name of its own, world-readable
/// whatever the umask, synced, and renamed, with the directory synced after.
///
/// Every command reads the marker, root's and the store owner's alike, so its mode is set
/// and not left to the umask of whichever user wrote it first. It is the one file on the
/// state path that is synced: it is written once per store, and an empty marker after a
/// host crash would have every command refuse the store until someone removed it.
fn write_layout_marker(state_dir: &HeldDir) -> std::io::Result<()> {
    let temp = format!(
        "{INDEX_STAGING_PREFIX}{LAYOUT_FILE}.{}",
        uuid::Uuid::new_v4()
    );
    let written = (|| {
        let marker = format!("{LAYOUT}\n");
        let file = write_new_file(state_dir, Path::new(&temp), marker.as_bytes())?;
        file.sync_all()?;
        nix::fcntl::renameat(state_dir, temp.as_str(), state_dir, LAYOUT_FILE)?;
        // The descriptor held can be `O_PATH`, which cannot be synced.
        let listed = nix::fcntl::openat(
            state_dir,
            ".",
            nix::fcntl::OFlag::O_RDONLY | nix::fcntl::OFlag::O_CLOEXEC,
            nix::sys::stat::Mode::empty(),
        )?;
        std::fs::File::from(listed).sync_all()
    })();
    if written.is_err() {
        let _ = state_dir.remove_file(&temp);
    }
    written
}

/// Remove from layout 2's `buckets` what belongs to no running VM, then each bucket that is
/// then empty. Nothing is removed whole: a launch of layout 2 that checked the marker
/// before it changed can still write into a bucket after the last scan, and its entries
/// are those of a running VM, so they stay, and so does their bucket, which the next
/// command finds and refuses the store over while that VM runs (`scan_layout`). What
/// cannot be removed now is left for a later launch.
///
/// - `vms/<b>`: a state whose VM is not running (`older_state_running`), with its lock and
///   temporary files; a lock or temporary file with no state, only while this process
///   holds that lock, which a save holds.
/// - `names/<b>`: a token whose process is gone, then its slot when that left it empty;
///   a claim directory of a process that is gone.
/// - `pids/<b>`: an entry whose VM has no state that is running.
fn remove_what_layout_2_left(state_dir: &HeldDir, buckets: &[LayoutBucket]) {
    let live = |pid: &str, start: Option<&str>| {
        let Ok(pid) = pid.parse::<u32>() else {
            return true;
        };
        let start = match start.map(str::parse::<u64>) {
            Some(Ok(start)) => Some(start),
            Some(Err(_)) => return true,
            None => None,
        };
        process_is_live(pid, start)
    };
    // A token or claim name: `<pid>.<start time>.<vm_id>`, with `.claim.` before a claim's.
    let token_is_live = |name: &str| {
        let mut parts = name.trim_start_matches(CLAIM_PREFIX).splitn(3, '.');
        match (parts.next(), parts.next()) {
            (Some(pid), Some(start)) => live(pid, Some(start)),
            _ => true,
        }
    };
    let state_is_running = |vm_id: &str| {
        let bucket = &crate::store_buckets::name(vm_id)[..1];
        match state_dir.below(&format!("{VMS_DIR}/{bucket}")) {
            Ok(Some(vms)) => !matches!(
                older_state_running(&vms, Path::new(&format!("{vm_id}.json")), vms.path()),
                Ok(None)
            ),
            Ok(None) => false,
            Err(_) => true,
        }
    };
    for (family, bucket_name) in buckets {
        let Ok(Some(family_dir)) = state_dir.below(family) else {
            continue;
        };
        let Ok(Some(bucket)) = family_dir.below(bucket_name) else {
            continue;
        };
        let Ok(names) = bucket.names() else {
            continue;
        };
        for name in names {
            let Some(name) = name.to_str() else {
                continue;
            };
            if *family == VMS_DIR {
                if let Some(vm_id) = name.strip_suffix(".json") {
                    if matches!(
                        older_state_running(&bucket, Path::new(name), bucket.path()),
                        Ok(None)
                    ) {
                        let _ = bucket.remove_file(name);
                        let _ = bucket.remove_file(&format!("{vm_id}.json.tmp"));
                        let _ = bucket.remove_file(&format!("{vm_id}.json.lock"));
                    }
                } else if let Some(vm_id) = name.strip_suffix(".json.lock") {
                    // The lock now at the path: one another converter unlinked can be
                    // held here while a launch saves under its replacement.
                    if let Ok(Some(_held)) = lock_existing_state_file(
                        &bucket,
                        Path::new(name),
                        FlockArg::LockExclusiveNonblock,
                    ) {
                        if !bucket.exists(&format!("{vm_id}.json")) {
                            let _ = bucket.remove_file(&format!("{vm_id}.json.tmp"));
                            let _ = bucket.remove_file(name);
                        }
                    }
                }
            } else if *family == NAMES_DIR {
                if name.starts_with(CLAIM_PREFIX) {
                    if !token_is_live(name) {
                        remove_claim_dir(&bucket, name);
                    }
                    continue;
                }
                let _ = remove_tokens(&bucket, name, |token| !token_is_live(token));
            } else if *family == PIDS_DIR {
                let vm_id = name.split_once('.').map(|(_, vm_id)| vm_id);
                if vm_id.is_some_and(|vm_id| !state_is_running(vm_id)) {
                    let _ = bucket.remove_file(name);
                }
            }
        }
        let _ = family_dir.remove_dir(bucket_name);
    }
}

/// Unlink every token of the name slot `slot` in `bucket` that `goes` says of, by its own
/// name, then remove the slot if that left it empty. A failure other than a token already
/// gone is passed to the caller, after the rest was tried.
fn remove_tokens(bucket: &HeldDir, slot: &str, goes: impl Fn(&str) -> bool) -> std::io::Result<()> {
    let (dir, tokens) = bucket.list(slot)?;
    let mut removed = Ok(());
    for token in tokens {
        if token.to_str().is_some_and(&goes) {
            removed = removed.and(remove_at(&dir, Path::new(&token)));
        }
    }
    // Fails while a token is in it.
    let _ = bucket.remove_dir(slot);
    removed
}

/// A bucket of layout 2: its family (`VMS_DIR`, `NAMES_DIR` or `PIDS_DIR`) and its name.
type LayoutBucket = (&'static str, String);

/// Whether the VM of the state `name` in `dir`, of an older layout, is running (`at` is the
/// path of `dir`, for the errors): `Some` with its name
/// and PID when it is, `None` when it is not or the file is gone, and an error when that
/// cannot be told.
fn older_state_running(dir: &impl AsFd, name: &Path, at: &Path) -> Result<Option<String>> {
    let path = &at.join(name);
    // A state whose liveness cannot be established is not skipped: a running older VM's
    // state is whole, so a file that cannot be read or parsed is either a leftover of a
    // host crash (written before this boot) or a state this build must not convert over.
    let text = match read_at(dir, name) {
        Ok(text) => text,
        // Not text, so not a state that parses.
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => String::new(),
        // Removed between the scan and this read: its VM has finished.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "reading {}, a state of an older fcvm: whether its VM is running is not \
                     known, so this store is not converted",
                    path.display()
                )
            })
        }
    };
    let state = match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(state) => state,
        Err(_) if written_before_this_boot_at(dir, name) => return Ok(None),
        Err(error) => bail!(
            "{}, a state of an older fcvm, does not parse ({error}), so whether its VM is \
             running is not known and this store is not converted. When no fcvm VM is \
             running on this store, remove that file and run this command again",
            path.display()
        ),
    };
    let pid = state
        .get("pid")
        .and_then(|pid| pid.as_u64())
        .and_then(|pid| u32::try_from(pid).ok());
    let start = state.get("pid_start_time").and_then(|start| start.as_u64());
    // One whose liveness cannot be read counts as running.
    Ok(pid.filter(|pid| process_is_live(*pid, start)).map(|pid| {
        let name = state
            .get("name")
            .and_then(|name| name.as_str())
            .unwrap_or("(unnamed)");
        format!("'{name}' (pid {pid})")
    }))
}

/// The state a layout 2 bucket's entry `name` stands for: `<vm_id>.json` for itself and for
/// its VM's lock file. A state is published by a rename or an exchange, which on btrfs gives
/// it a new directory index, and a scan that opened the bucket before that does not see
/// it; the lock file is made before the first save and never renamed, so every VM whose
/// state was there when the bucket was opened is named by one or the other (as in
/// `list_vms`).
fn layout_2_state_named_by(bucket: &Path, name: &std::ffi::OsStr) -> Option<PathBuf> {
    let name = name.to_str()?;
    let vm_id = name
        .strip_suffix(".json.lock")
        .or_else(|| name.strip_suffix(".json"))?;
    Some(bucket.join(format!("{vm_id}.json")))
}

/// The states in the bucket `bucket` (`vms/<b>`) of the state directory `state_dir`, as paths
/// from there: the store is marked through that descriptor, so its running VMs are looked for
/// through it too, not at its path. A link at `vms` is followed and one at the bucket is not.
/// A bucket that cannot be listed is returned as itself, which `refuse_other_layouts` then
/// cannot read.
fn older_states_in(state_dir: &HeldDir, bucket: &str) -> Vec<PathBuf> {
    let path = Path::new(bucket);
    match state_dir.list(bucket) {
        Ok((_, names)) => names
            .iter()
            .filter_map(|name| layout_2_state_named_by(path, name))
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(_) => vec![path.to_path_buf()],
    }
}

/// The states in `vms/` of the state directory `state_dir`, marked with layout 3, whose files
/// are this layout's: each `<vm_id>.json`, or `.json.lock` for a state a rename hid from the
/// listing (as in `list_vms`). Read only while the store is marked `3`, which the first
/// writer of this build changes.
fn layout_3_states(state_dir: &HeldDir) -> Result<Vec<PathBuf>> {
    let buckets = match state_dir.list(VMS_DIR) {
        Ok((_, names)) => names,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            let vms = state_dir.path().join(VMS_DIR);
            return Err(error).with_context(|| format!("listing {} of layout 3", vms.display()));
        }
    };
    let mut states: Vec<_> = buckets
        .iter()
        .filter_map(|bucket| bucket.to_str().filter(|name| is_bucket(name)))
        .flat_map(|bucket| older_states_in(state_dir, &format!("{VMS_DIR}/{bucket}")))
        .collect();
    states.sort();
    states.dedup();
    Ok(states)
}

/// What the state directory's own entries say about its layout (`StateManager::scan_layout`).
#[derive(Default)]
struct LayoutScan {
    /// The directory that was scanned, which every name and path here is in.
    dir: Option<Arc<HeldDir>>,
    /// The content of the `layout` file, when there is one.
    marker: Option<String>,
    /// Layout 1: `<vm_id>.json` in the state directory itself.
    old_states: Vec<String>,
    /// Layout 1: the states' lock and temporary files.
    old_files: Vec<String>,
    /// Layout 1: `name/` and `pid/`.
    old_dirs: Vec<String>,
    /// Layout 2: the states in its buckets of `vms/`, and a bucket that cannot be listed
    /// as itself, which `refuse_other_layouts` then cannot read and so takes for running.
    layout_2_states: Vec<PathBuf>,
    /// Layout 2: its buckets of `vms/`, `names/` and `pids/` that are there.
    layout_2_buckets: Vec<LayoutBucket>,
    /// Layout 3: the states in `vms/` of a store marked `3`, and a bucket that cannot be
    /// listed, which `refuse_other_layouts` then takes for running.
    layout_3_states: Vec<PathBuf>,
}

impl LayoutScan {
    fn has_layout_1(&self) -> bool {
        !(self.old_states.is_empty() && self.old_files.is_empty() && self.old_dirs.is_empty())
    }

    fn has_old_entries(&self) -> bool {
        self.has_layout_1() || !self.layout_2_buckets.is_empty()
    }

    /// The marker's layout, without the newline it is written with.
    fn marked(&self) -> Option<&str> {
        self.marker
            .as_deref()
            .map(|marker| marker.trim_end_matches('\n'))
    }
}

struct WatchFd(nix::sys::inotify::Inotify);

impl std::os::fd::AsRawFd for WatchFd {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        use std::os::fd::AsFd;
        self.0.as_fd().as_raw_fd()
    }
}

/// A watch on one VM's state file ([`StateManager::watch_state`]).
pub struct StateWatch {
    inotify: tokio::io::unix::AsyncFd<WatchFd>,
    file: std::ffi::OsString,
}

impl StateWatch {
    /// Resolves once the state file has been replaced or removed since the watch began or
    /// since this last resolved. A watch that fails never resolves; its caller's own
    /// timer is the fallback.
    pub async fn changed(&mut self) {
        use nix::sys::inotify::AddWatchFlags;
        loop {
            let Ok(mut ready) = self.inotify.readable().await else {
                return std::future::pending().await;
            };
            match ready.get_inner().0.read_events() {
                Ok(events) => {
                    // An overflowed queue dropped events, this file's perhaps among them.
                    if events.iter().any(|event| {
                        event.mask.contains(AddWatchFlags::IN_Q_OVERFLOW)
                            || event.name.as_deref() == Some(self.file.as_os_str())
                    }) {
                        return;
                    }
                }
                Err(nix::errno::Errno::EAGAIN) => ready.clear_ready(),
                Err(_) => return std::future::pending().await,
            }
        }
    }
}

/// A bucket a manager holds open: its kind, its name and the directory.
type KeptBucket = (&'static str, String, Arc<HeldDir>);

fn is_not_found(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

/// One VM's files in its bucket, which is held open.
struct VmFiles {
    bucket: Arc<HeldDir>,
    state: String,
    temp: String,
    lock: String,
}

impl VmFiles {
    fn new(bucket: Arc<HeldDir>, vm_id: &str) -> Self {
        Self {
            bucket,
            state: format!("{vm_id}.json"),
            temp: format!("{vm_id}.json.tmp"),
            lock: format!("{vm_id}.json.lock"),
        }
    }

    /// The state's path, for messages.
    fn path(&self) -> PathBuf {
        self.bucket.path().join(&self.state)
    }

    /// Take the VM's lock, made when missing.
    fn lock(&self, arg: FlockArg) -> Result<Flock<std::fs::File>> {
        lock_state_file_at(&self.bucket, Path::new(&self.lock), arg)
    }

    /// Write `json` as the VM's state, whole (`publish_state`), under its lock. The file is
    /// world-readable, so that non-root can list VMs.
    fn write(&self, json: &str, rename_replaces: bool) -> Result<()> {
        write_fresh(&self.bucket, &self.temp, json.as_bytes())
            .context("writing temp state file")?;
        publish_state(
            &self.bucket,
            Path::new(&self.temp),
            Path::new(&self.state),
            rename_replaces,
        )
        .context("renaming temp state file")
    }

    /// Remove the VM's state, its temporary file and its lock, under that lock, which goes
    /// last: if a payload stays, so does its lock, for a later sweep.
    fn remove_all(&self) -> std::io::Result<()> {
        [&self.state, &self.temp, &self.lock]
            .into_iter()
            .try_for_each(|name| self.bucket.remove_file(name))
    }
}

/// Remove the state of `files` if the process it names is gone, with its lock and temporary
/// file, and a temporary file with no state. `None` when that could not be told, or the state
/// is locked: it stays. Otherwise whether it was removed.
fn sweep_state(files: &VmFiles) -> Option<bool> {
    let _guard = match files.lock(FlockArg::LockExclusiveNonblock) {
        Ok(guard) => guard,
        Err(error) => {
            if error.downcast_ref::<nix::errno::Errno>() != Some(&nix::errno::Errno::EWOULDBLOCK) {
                tracing::warn!(path = %files.path().display(), %error, "cleanup_stale_state: lock failed");
            }
            return None;
        }
    };
    // Read identity only after acquiring the writer's lock. A missing
    // sibling makes a temp orphaned; an unreadable sibling proves nothing.
    let stale = match files.bucket.read_to_string(&files.state) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => return None,
        Ok(content) => match serde_json::from_str::<serde_json::Value>(&content) {
            // Empty or cut short: a host crash caught a write. One written
            // before this boot belongs to no running VM and goes, with its
            // lock and temporary file here and its PID entry in the index
            // sweep. A younger one may be a VM's and stays.
            Err(_) => {
                if !written_before_this_boot_at(&files.bucket, Path::new(&files.state)) {
                    return None;
                }
                true
            }
            Ok(state) => {
                let pid = state.get("pid").and_then(|p| p.as_u64())?;
                let pid = u32::try_from(pid).ok()?;
                let exists = Path::new(&format!("/proc/{pid}")).try_exists().ok()?;
                let replaced = state
                    .get("pid_start_time")
                    .and_then(|t| t.as_u64())
                    .zip(process_start_time(pid))
                    .is_some_and(|(recorded, current)| recorded != current);
                !exists || replaced
            }
        },
    };
    if !stale {
        return Some(false);
    }
    // The guard is kept through the final unlink.
    match files.remove_all() {
        Ok(()) => Some(true),
        Err(error) => {
            tracing::warn!(path = %files.path().display(), %error, "cleanup_stale_state: removal failed");
            Some(false)
        }
    }
}

/// Manages VM state persistence
///
/// PID Tracking Note:
/// The `pid` field in VmState stores the fcvm process PID (from std::process::id()),
/// NOT the Firecracker child process PID. This allows external tools and monitors
/// to track the fcvm management process that controls the VM lifecycle.
pub struct StateManager {
    /// The directory this manager was given ([`Self::dir`] is the one it works in).
    state_dir: PathBuf,
    /// Whether that was the state directory of this process's own data directory.
    of_store: bool,
    /// For such a manager, the state directory the store is bound to, once
    /// `bind_runtime_dir` has found or made the binding.
    bound_dir: std::sync::OnceLock<PathBuf>,
    /// Set once this manager has found nothing in the state directory that a reader must
    /// refuse (`check_layout_for_read`).
    layout_readable: std::sync::OnceLock<()>,
    /// Set once this manager has found the state directory marked with this build's
    /// layout and free of another's files (`check_layout_for_write`).
    layout_written: std::sync::OnceLock<()>,
    /// Whether a state is replaced by a plain rename here (`rename_replaces`), read at the
    /// first write.
    rename_replaces: std::sync::OnceLock<bool>,
    /// The state directory, held open for good from the layout check, which is its first use
    /// (`StateManager::held`).
    kept: std::sync::OnceLock<Arc<HeldDir>>,
    /// The bucket each kind was last used in, held open (`StateManager::bucket`). A start
    /// works in one bucket of each, so it opens each once; one per kind is kept, so a manager
    /// that goes through many VMs holds no more.
    ///
    /// The store's owner can move a bucket away and put another directory at its path. A
    /// manager goes on in the one it holds, name claims included, until it uses another bucket
    /// of that kind, and the sweeps, which judge every VM's entries, open what is at the path.
    /// Checking the path before each use would not keep a name to one VM: its token went away
    /// with the bucket, so any later claim of it succeeds. Buckets are moved only while no VM
    /// of the store runs.
    buckets: std::sync::Mutex<Vec<KeptBucket>>,
    /// Set once the state directory's filesystem has refused to give a directory to its owner
    /// (`StateManager::shared_dir`): the next one is not tried.
    refuses_owner: std::sync::atomic::AtomicBool,
}

/// The most threads a listing reads on.
const LIST_THREADS: usize = 8;

/// The fewest items a listing thread is started for.
const LIST_CHUNK: usize = 32;

/// `work` over `items`, on up to `LIST_THREADS` threads when there are enough of them,
/// with the results in the items' order. A listing opens and reads every bucket and then
/// every state file, which is most of what `fcvm ls` costs with a thousand VMs up.
fn on_listing_threads<T: Send, R: Send>(items: Vec<T>, work: impl Fn(T) -> R + Sync) -> Vec<R> {
    let cores = std::thread::available_parallelism().map_or(1, |cores| cores.get());
    let threads = LIST_THREADS.min(cores).min(items.len() / LIST_CHUNK).max(1);
    if threads == 1 {
        return items.into_iter().map(work).collect();
    }
    let per_thread = items.len().div_ceil(threads);
    let mut items = items.into_iter();
    let mut chunks = Vec::with_capacity(threads);
    loop {
        let chunk: Vec<T> = items.by_ref().take(per_thread).collect();
        if chunk.is_empty() {
            break;
        }
        chunks.push(chunk);
    }
    let work = &work;
    std::thread::scope(|scope| {
        let running: Vec<_> = chunks
            .into_iter()
            .map(|chunk| scope.spawn(move || chunk.into_iter().map(work).collect::<Vec<R>>()))
            .collect();
        running
            .into_iter()
            .flat_map(|thread| thread.join().expect("a listing thread panicked"))
            .collect()
    })
}

/// The entries of every bucket of `vms_dir`, as paths. Each bucket is opened, read and
/// closed in turn on blocking threads, with `after_open` called with the bucket between
/// the open and the read: a test seam for the window a rename has to land in to be missed
/// by a btrfs scan (`list_vms_after_open`).
///
/// A bucket is closed before the next one is opened, so a listing holds at most one
/// directory open per thread. Holding all 256 open at once grew the descriptor table of a
/// process with threads from 64 entries to 512, and every growth of a shared table waits
/// for an RCU grace period (`expand_files`): `fcvm ls` on an empty store took 30 to 40 ms
/// instead of 3 (#2240).
async fn scan_vm_buckets(
    vms_dir: &Path,
    after_open: impl Fn(&Path) + Send + Sync + 'static,
) -> Result<Vec<PathBuf>> {
    let vms_dir = vms_dir.to_path_buf();
    tokio::task::spawn_blocking(move || -> std::io::Result<Vec<PathBuf>> {
        let mut buckets = Vec::new();
        match std::fs::read_dir(&vms_dir) {
            Ok(entries) => {
                for bucket in entries {
                    let bucket = bucket?;
                    if bucket.file_name().to_str().is_some_and(is_bucket) {
                        buckets.push(bucket.path());
                    }
                }
            }
            // No VM was ever saved here.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let read = on_listing_threads(buckets, |bucket| {
            let entries = match std::fs::read_dir(&bucket) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Vec::new());
                }
                Err(error) => return Err(error),
            };
            after_open(&bucket);
            entries
                .map(|entry| entry.map(|entry| entry.path()))
                .collect::<std::io::Result<Vec<PathBuf>>>()
        });
        let mut paths = Vec::new();
        for bucket in read {
            paths.extend(bucket?);
        }
        Ok(paths)
    })
    .await
    .context("scanning state directory")?
    .context("reading state directory")
}

/// Record a health observation: an observation without an exit code keeps the one there.
fn set_health(state: &mut VmState, health_status: super::HealthStatus, exit_code: Option<i32>) {
    state.health_status = health_status;
    if exit_code.is_some() {
        state.exit_code = exit_code;
    }
}

impl StateManager {
    pub fn new(state_dir: PathBuf) -> Self {
        Self {
            of_store: crate::paths::is_store_state_dir(&state_dir),
            bound_dir: std::sync::OnceLock::new(),
            state_dir,
            layout_readable: std::sync::OnceLock::new(),
            layout_written: std::sync::OnceLock::new(),
            rename_replaces: std::sync::OnceLock::new(),
            kept: std::sync::OnceLock::new(),
            buckets: std::sync::Mutex::new(Vec::new()),
            refuses_owner: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// The state directory, held open. Opened once; until this manager knows which directory
    /// the store is bound to, every call opens it again. NotFound when there is none yet.
    fn held(&self) -> std::io::Result<Arc<HeldDir>> {
        match self.kept.get() {
            Some(kept) => Ok(kept.clone()),
            None => Ok(self.hold(HeldDir::open(self.dir())?)),
        }
    }

    /// Keep `held`, the state directory just opened, for [`Self::held`], once it is known to
    /// be the one the store is bound to. When another thread kept one first, that one is
    /// returned: a manager works in one directory.
    fn hold(&self, held: HeldDir) -> Arc<HeldDir> {
        let held = Arc::new(held);
        if (!self.of_store || self.bound_dir.get().is_some()) && held.path() == self.dir() {
            return self.kept.get_or_init(|| held).clone();
        }
        held
    }

    /// The bucket `bucket` of `kind` (`VMS_DIR`, `NAMES_DIR` or `PIDS_DIR`), held open and
    /// looked at ([`Self::look_below`]). `None` when there is none, which is also so when
    /// there is no state directory.
    fn bucket(&self, kind: &'static str, bucket: &str) -> Result<Option<Arc<HeldDir>>> {
        let known = |(of, name, _): &&KeptBucket| *of == kind && name == bucket;
        if let Some((.., held)) = self.kept_buckets().iter().find(known) {
            return Ok(Some(held.clone()));
        }
        let state_dir = match self.held() {
            Ok(held) => held,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("opening {}", self.dir().display()))
            }
        };
        let held = self.look_below(&state_dir, &format!("{kind}/{bucket}"))?;
        Ok(held.map(|held| self.keep_bucket(&state_dir, kind, bucket, held)))
    }

    /// Keep `held`, the bucket `bucket` of `kind` just opened below `state_dir`, for
    /// [`Self::bucket`]. Not when `state_dir` is not the one kept: the store can turn out to
    /// be bound to another.
    fn keep_bucket(
        &self,
        state_dir: &Arc<HeldDir>,
        kind: &'static str,
        bucket: &str,
        held: HeldDir,
    ) -> Arc<HeldDir> {
        let held = Arc::new(held);
        let kept = self.kept.get();
        if kept.is_some_and(|kept| Arc::ptr_eq(kept, state_dir)) {
            let mut buckets = self.kept_buckets();
            // Another thread kept one first: a manager works in one directory.
            let known = |(of, name, _): &&KeptBucket| *of == kind && name == bucket;
            if let Some((.., first)) = buckets.iter().find(known) {
                return first.clone();
            }
            buckets.retain(|(of, ..)| *of != kind);
            buckets.push((kind, bucket.to_string(), held.clone()));
        }
        held
    }

    fn kept_buckets(&self) -> std::sync::MutexGuard<'_, Vec<KeptBucket>> {
        self.buckets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// [`Self::bucket`], made when missing along with `kind` itself.
    fn bucket_to_write(&self, kind: &'static str, bucket: &str) -> Result<Arc<HeldDir>> {
        if let Some(held) = self.bucket(kind, bucket)? {
            return Ok(held);
        }
        let state_dir = self
            .held()
            .with_context(|| format!("opening {}", self.dir().display()))?;
        let kind_dir = self.shared_dir(&state_dir, kind)?;
        let held = self.shared_dir(&kind_dir, bucket)?;
        Ok(self.keep_bucket(&state_dir, kind, bucket, held))
    }

    /// The state directory: the one given, except that the manager of this process's own
    /// data directory works where the store is bound once that is known. The two differ
    /// when this manager was made before the store was bound in this boot and another
    /// first writer chose another place (`crate::runtime_dir::bind`).
    fn dir(&self) -> &Path {
        self.bound_dir.get().unwrap_or(&self.state_dir)
    }

    /// Whether the states are on tmpfs (`rename_replaces`), where no write waits for a disk.
    fn on_tmpfs(&self) -> bool {
        *self
            .rename_replaces
            .get_or_init(|| rename_replaces(self.dir()))
    }

    /// Initialize state directory
    pub async fn init(&self) -> Result<()> {
        // For this process's data directory the bind makes the state directory, with its
        // owner and mode; any other directory a caller names is made here.
        self.bind_runtime_dir(crate::runtime_dir::Access::Write)?;
        if std::fs::symlink_metadata(self.dir()).is_err() {
            use nix::fcntl::OFlag;
            crate::paths::ensure_dir(self.dir()).context("creating state directory")?;
            // Whatever the umask: root and the store's owner both list this directory.
            if let Ok(dir) = nix::fcntl::open(
                self.dir(),
                OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                nix::sys::stat::Mode::empty(),
            ) {
                let mode = nix::sys::stat::Mode::from_bits_truncate(0o755);
                let _ = nix::sys::stat::fchmod(&dir, mode);
            }
        }
        self.check_layout_for_write().await
    }

    /// The bucket directory of VM `vm_id`'s state, lock and temporary file.
    fn vm_bucket(&self, vm_id: &str) -> PathBuf {
        self.dir().join(VMS_DIR).join(bucket_of(vm_id))
    }

    /// The bucket of VM `vm_id`, held open, and its files' names there. `None` when no VM of
    /// that bucket was ever saved.
    fn vm_files(&self, vm_id: &str) -> Result<Option<VmFiles>> {
        let bucket = self.bucket(VMS_DIR, &bucket_of(vm_id))?;
        Ok(bucket.map(|bucket| VmFiles::new(bucket, vm_id)))
    }

    /// Where VM `vm_id`'s state file is, whether or not it exists. For a caller that
    /// watches the file; everything else goes through `load_state` and `update_state`.
    pub fn state_file(&self, vm_id: &str) -> PathBuf {
        self.vm_bucket(vm_id).join(format!("{vm_id}.json"))
    }

    #[cfg(test)]
    fn temp_file(&self, vm_id: &str) -> PathBuf {
        self.vm_bucket(vm_id).join(format!("{vm_id}.json.tmp"))
    }

    /// Where VM `vm_id`'s lock file is: made before its first save, kept until its state
    /// is deleted, never renamed.
    #[doc(hidden)]
    pub fn lock_file(&self, vm_id: &str) -> PathBuf {
        self.vm_bucket(vm_id).join(format!("{vm_id}.json.lock"))
    }

    /// The slot of `name`: the directory that holds the token of the VM that has the name.
    #[doc(hidden)]
    pub fn name_slot(&self, name: &str) -> PathBuf {
        self.dir()
            .join(NAMES_DIR)
            .join(bucket_of(name))
            .join(slot_name(name))
    }

    /// The state directory's own entries, sorted into this layout's marker and what
    /// layout 1 keeps there, and layout 2's buckets. `Ok(None)` when there is no state
    /// directory.
    ///
    /// Layout 2's buckets of `vms/` are looked up by name (16 lookups), so a VM a layout 2
    /// launch started after this store was converted is found by the next command, which
    /// refuses the store while it runs. Its buckets of `names/` and `pids/` are looked up
    /// only when there is something of layout 2 to convert.
    fn scan_layout(&self) -> Result<Option<LayoutScan>> {
        // The directory kept, once there is one: what is refused, removed and marked is in it.
        let listed = match self.kept.get() {
            Some(kept) => kept.names().map(|names| (kept.clone(), names)),
            None => HeldDir::open_and_list(self.dir()).map(|(dir, names)| (self.hold(dir), names)),
        };
        let (held, names) = match listed {
            Ok(listed) => listed,
            // Nothing was ever written here; the first write makes it.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("reading the state directory {}", self.dir().display())
                })
            }
        };
        let mut scan = LayoutScan::default();
        for name in names {
            let Ok(name) = name.into_string() else {
                continue;
            };
            if name == LAYOUT_FILE {
                let marker = held.read_to_string(&name).with_context(|| {
                    let marker = held.path().join(&name);
                    format!("reading the layout marker {}", marker.display())
                })?;
                scan.marker = Some(marker);
            } else if name.ends_with(".json") {
                scan.old_states.push(name);
            } else if name.ends_with(".json.lock") || name.ends_with(".json.tmp") {
                scan.old_files.push(name);
            } else if name == "name" || name == "pid" {
                scan.old_dirs.push(name);
            }
        }
        // Only "no such file" means a bucket is absent: any other error could hide a
        // layout 2 VM from the refusal, and the launch would then mark the store converted.
        let layout_2_buckets = |kind: &'static str| -> Result<Vec<LayoutBucket>> {
            let mut found = Vec::new();
            for bucket in LAYOUT_2_BUCKETS.chars() {
                match held.stat(&format!("{kind}/{bucket}")) {
                    Ok(_) => found.push((kind, bucket.to_string())),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        let bucket = self.dir().join(kind).join(bucket.to_string());
                        return Err(error).with_context(|| {
                            format!("looking for the layout 2 bucket {}", bucket.display())
                        });
                    }
                }
            }
            Ok(found)
        };
        let vms = layout_2_buckets(VMS_DIR)?;
        for (kind, bucket) in &vms {
            let states = older_states_in(&held, &format!("{kind}/{bucket}"));
            scan.layout_2_states.extend(states);
        }
        scan.layout_2_states.sort();
        scan.layout_2_states.dedup();
        if scan.marked() == Some(LAYOUT_2) || !vms.is_empty() {
            scan.layout_2_buckets = vms;
            scan.layout_2_buckets.extend(layout_2_buckets(NAMES_DIR)?);
            scan.layout_2_buckets.extend(layout_2_buckets(PIDS_DIR)?);
        }
        if scan.marked() == Some(LAYOUT_3) {
            scan.layout_3_states = layout_3_states(&held)?;
        }
        scan.dir = Some(held);
        Ok(Some(scan))
    }

    /// Fail when the state directory is not one this build may use as `scan` found it: its
    /// marker names a layout other than this one and layout 2 (or is empty or cut short),
    /// or a VM of layout 1, 2 or 3 is running in it.
    ///
    /// A layout 1 store keeps each VM's state as `<vm_id>.json` in the state directory. The
    /// fcvm process that owns such a VM keeps writing that path, and claims names under
    /// `names.lock`, so this build cannot take the VM over: moving its state would leave
    /// two copies, each written by one of the two builds. While any of them is running the
    /// store is refused, and the error names them. An older build pointed at this layout
    /// sees no VMs and cannot tell.
    fn refuse_other_layouts(&self, scan: &LayoutScan) -> Result<()> {
        if let (Some(marker), Some(marked)) = (&scan.marker, scan.marked()) {
            let known = [LAYOUT, LAYOUT_2, LAYOUT_3].contains(&marked);
            if !known && marked.parse::<u32>().is_ok() {
                bail!(
                    "the state directory {} is marked as layout {:?}, and this fcvm reads and \
                     writes layout {LAYOUT:?} (converting one of layout {LAYOUT_2:?} or \
                     {LAYOUT_3:?}) only; use the fcvm that wrote it",
                    self.dir().display(),
                    marked
                );
            }
            if !known {
                // Not a layout number at all. The marker is synced when it is first
                // written, so this is not what a host crash leaves, but a store must
                // not be refused for ever with advice to use another fcvm.
                bail!(
                    "the layout marker {} is empty or damaged (it holds {:?}, not a layout \
                     number). When no fcvm VM is running on this store, remove that file and \
                     run this command again: fcvm writes it anew",
                    self.dir().join(LAYOUT_FILE).display(),
                    marker
                );
            }
        }
        let mut running = Vec::new();
        if let Some(dir) = &scan.dir {
            let old_states = scan.old_states.iter().map(Path::new);
            let bucketed = scan.layout_2_states.iter().chain(&scan.layout_3_states);
            for state in old_states.chain(bucketed.map(PathBuf::as_path)) {
                running.extend(older_state_running(dir, state, dir.path())?);
            }
        }
        if !running.is_empty() {
            running.sort();
            bail!(
                "the state directory {} holds {} running VM(s) started by an older fcvm, whose \
                 state this fcvm does not read or write: {}. Stop them with the fcvm binary \
                 that started them, then run this command again",
                self.dir().display(),
                running.len(),
                running.join(", ")
            );
        }
        Ok(())
    }

    /// For the state directory of this process's data directory, the check that its
    /// runtime directory is the one the store is bound to, which a writer makes when the
    /// store has none in this boot (`crate::runtime_dir::bind`). It comes before anything
    /// here is read: a state directory in another mount namespace's tmpfs is empty beside
    /// running VMs. A manager given any other directory (tests, the fleet's tools) has no
    /// store to check against.
    fn bind_runtime_dir(&self, access: crate::runtime_dir::Access) -> Result<()> {
        if self.of_store
            && self.bound_dir.get().is_none()
            && crate::paths::bind_runtime_dir(access)?
        {
            let _ = self.bound_dir.set(crate::paths::state_dir());
        }
        Ok(())
    }

    /// The layout check of everything that reads or changes states that exist: refuse or
    /// proceed, and write nothing. A command that only reads (`fcvm ls`) works without
    /// write access to the state directory, and removes nothing an older build's launch is
    /// in the middle of writing. What layout 1 left with no VM running is not a state of
    /// this layout and is simply not listed; a writer removes it
    /// (`check_layout_for_write`). Once per manager.
    fn check_layout_for_read(&self) -> Result<()> {
        if self.layout_readable.get().is_some() {
            return Ok(());
        }
        self.bind_runtime_dir(crate::runtime_dir::Access::Read)?;
        let Some(scan) = self.scan_layout()? else {
            return Ok(());
        };
        self.refuse_other_layouts(&scan)?;
        let _ = self.layout_readable.set(());
        Ok(())
    }

    /// The layout check of everything that creates a state (`init`, `save_state`,
    /// `claim_name`): refuse as a reader does, then leave the state directory marked with
    /// this layout and free of layout 1's files and of what layout 2 left. Once per
    /// manager, and one read of the directory's own entries and 16 lookups when it is
    /// already so.
    ///
    /// The marker is written before anything is removed, so a build of layout 2 refuses the
    /// store from then on. A launch of that build that checked the marker before can still
    /// write a state afterwards, so layout 2's buckets are not removed whole: only what
    /// belongs to no running VM goes, and a bucket only once that left it empty
    /// (`remove_what_layout_2_left`). What such a launch wrote is in a bucket of layout 2,
    /// which the next command finds, and refuses the store while that VM runs. Converters
    /// of this build remove only from layout 2's one-digit buckets, never from one of this
    /// layout's, so two of them at once need no lock.
    ///
    /// Layout 1's files are removed only under layout 1's own `names.lock`, held
    /// exclusively across a second scan and the removal. A launch of the older build holds
    /// that lock from before it writes its name entry until its state is in place, so it is
    /// either finished, and its running VM refuses the store, or it has not begun, and
    /// then writes into a store this build refuses from then on. Nothing of a launch in
    /// progress is removed. The lock file itself stays: unlinking it would give the next
    /// conversion a lock that excludes nobody.
    async fn check_layout_for_write(&self) -> Result<()> {
        if self.layout_written.get().is_some() {
            return Ok(());
        }
        self.bind_runtime_dir(crate::runtime_dir::Access::Write)?;
        let Some(mut scan) = self.scan_layout()? else {
            return Ok(());
        };
        self.refuse_other_layouts(&scan)?;
        let mut _names = None;
        if scan.has_old_entries() {
            if scan.has_layout_1() {
                _names = Some(self.lock_old_names().await?);
            }
            // What an older launch wrote meanwhile.
            scan = self
                .scan_layout()?
                .context("the state directory vanished during the layout check")?;
            self.refuse_other_layouts(&scan)?;
        }
        let state_dir = scan.dir.take().context("a scan without its directory")?;
        if scan.marked() != Some(LAYOUT) {
            write_layout_marker(&state_dir)
                .with_context(|| format!("marking the layout of {}", self.dir().display()))?;
        }
        if scan.has_old_entries() {
            let removing = |name: &String| {
                let path = state_dir.path().join(name);
                format!("removing {} of an older layout", path.display())
            };
            for name in scan.old_states.iter().chain(&scan.old_files) {
                state_dir
                    .remove_file(name)
                    .with_context(|| removing(name))?;
            }
            remove_what_layout_2_left(&state_dir, &scan.layout_2_buckets);
            for name in &scan.old_dirs {
                match state_dir.remove_tree(name) {
                    // Another converter of this build removed it at the same time.
                    Err(_) if !state_dir.exists(name) => {}
                    removed => removed.with_context(|| removing(name))?,
                }
            }
        }
        let _ = self.layout_written.set(());
        let _ = self.layout_readable.set(());
        Ok(())
    }

    /// Layout 1's `names.lock`, exclusively, for the conversion. An older build's launch
    /// holds it for milliseconds; an older fcvm that is stopped or hung holds it for good,
    /// and a launch of this build must then fail with a reason, not hang. So: one try
    /// without waiting, then a warning that names the lock and its holder, then further
    /// tries for `OLD_NAMES_LOCK_WAIT` on a blocking thread, then an error.
    async fn lock_old_names(&self) -> Result<Flock<std::fs::File>> {
        const NAMES_LOCK: &str = "names.lock";
        let path = self.dir().join(NAMES_LOCK);
        let state_dir = self
            .held()
            .with_context(|| format!("opening {}", self.dir().display()))?;
        let try_lock = |dir: &HeldDir| -> Result<Option<Flock<std::fs::File>>> {
            let file = crate::utils::open_lock_file_for_all_users_at(dir, Path::new(NAMES_LOCK))
                .context("opening the older layout's name lock")?;
            match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
                Ok(lock) => Ok(Some(lock)),
                Err((_, nix::errno::Errno::EWOULDBLOCK)) => Ok(None),
                Err((_, error)) => Err(error).context("acquiring the older layout's name lock"),
            }
        };
        if let Some(lock) = try_lock(&state_dir)? {
            return Ok(lock);
        }
        let wait = old_names_lock_wait();
        let holder = || {
            flock_holder(&path)
                .map_or_else(|| "another process".to_string(), |pid| format!("pid {pid}"))
        };
        tracing::warn!(
            lock = %path.display(),
            holder = %holder(),
            wait_s = wait.as_secs_f64(),
            "waiting for an older fcvm's name lock before removing what its layout left"
        );
        let deadline = std::time::Instant::now() + wait;
        let locked = tokio::task::spawn_blocking(move || loop {
            match try_lock(&state_dir) {
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(50))
                }
                other => return other,
            }
        })
        .await
        .context("waiting for the older layout's name lock")??;
        locked.with_context(|| {
            format!(
                "the state directory {} holds files of an older fcvm's layout, and {} has held \
                 that layout's name lock {} for {:.0?}. An older fcvm holds it while it starts \
                 a VM; one that is stopped or hung holds it for good. End that process, then \
                 run this command again",
                self.dir().display(),
                holder(),
                path.display(),
                wait
            )
        })
    }

    /// Save VM state atomically (write to temp file, then rename)
    /// Uses file locking to prevent concurrent writes
    ///
    /// This overwrites the entire state file with the caller's copy. It is
    /// intended for initial creation and for saves where the in-memory state
    /// is authoritative (single writer). To change individual fields after the
    /// VM is running (when the health monitor or another process may also be
    /// writing), use `update_state` so concurrent updates are not clobbered.
    ///
    /// It reads no other VM's state, so its cost does not grow with the number of VMs. A
    /// state another VM left with the same PID (that process died and the OS reused its
    /// PID) is told apart by its start time (`pid_identity_matches`) and removed by the
    /// periodic sweep (`maybe_sweep`).
    ///
    /// With a PID, the state is also entered in the PID index (`pid/<pid>.<vm_id>`), under
    /// the same lock, which is what lets `load_state_by_pid` find it without a scan.
    pub async fn save_state(&self, state: &VmState) -> Result<()> {
        self.check_layout_for_write().await?;
        self.write_state(state)
    }

    /// `save_state` after its layout check. It has no await, so a claim cannot be dropped
    /// between taking its name and publishing its state (`claim_name`). The write is a few
    /// kilobytes into the page cache; the flock and the rename that publishes already block
    /// the calling thread.
    fn write_state(&self, state: &VmState) -> Result<()> {
        tracing::debug!(
            vm_id = %state.vm_id,
            pid = ?state.pid,
            state_dir = %self.dir().display(),
            "save_state: starting save"
        );

        let bucket = self
            .bucket_to_write(VMS_DIR, &bucket_of(&state.vm_id))
            .context("making the VM's state bucket")?;
        let files = VmFiles::new(bucket, &state.vm_id);

        // Acquire exclusive lock (blocks if another process has lock).
        // NOTE: Flock::lock() is technically blocking I/O in an async context, but
        // the lock is held for microseconds with near-zero contention (only this
        // process writes its own state file). Using spawn_blocking would add more
        // overhead than the lock itself. If contention becomes an issue, switch to
        // FlockArg::LockExclusiveNonblock with retry + tokio::task::yield_now().
        let flock = files
            .lock(FlockArg::LockExclusive)
            .context("acquiring exclusive lock on state file")?;

        // Now we have exclusive access, perform the write
        let result = (|| -> Result<()> {
            // Update last_updated timestamp before saving
            let mut state = state.clone();
            state.last_updated = jiff::Timestamp::now();
            // Record the start time of the process at `pid` so later lookups
            // can detect PID reuse by an unrelated process (see pid_identity_matches).
            state.pid_start_time = state.pid.and_then(process_start_time);
            // What this process has published stays published: a save from a copy made
            // before the publication must not take it back (`Published`).
            if let Some(published) = Published::read(&files.bucket, &files.state) {
                published.keep(&mut state);
            }

            let state_json = serde_json::to_string_pretty(&state)?;

            files.write(&state_json, self.on_tmpfs())?;

            // The state is published; the index only speeds up `load_state_by_pid`, which
            // scans when it finds nothing, so a failure to index is logged and the save
            // stands.
            if let Some(pid) = state.pid {
                if let Err(error) = self.enter_pid_index(pid, &state.vm_id) {
                    tracing::warn!(
                        vm_id = %state.vm_id,
                        pid,
                        error = format!("{error:#}"),
                        "save_state: cannot enter the VM in the PID index; lookups by PID scan"
                    );
                }
            }

            tracing::debug!(
                vm_id = %state.vm_id,
                pid = ?state.pid,
                path = %files.path().display(),
                "save_state: successfully saved state"
            );

            Ok::<(), anyhow::Error>(())
        })();

        // Release lock (happens automatically when flock is dropped, but being explicit)
        // NOTE: We intentionally do NOT delete lock files - see allocate_loopback_ip comment
        flock
            .unlock()
            .map_err(|(_, err)| err)
            .context("releasing lock on state file")?;

        result
    }

    /// Write a new VM's first state, under its name, while no other live VM has that name.
    ///
    /// A name in use is a directory, its slot (`names/<b>/<sha256(name)>`), holding one
    /// file, the token of the VM that has it. A claim builds a directory of its own with its
    /// token inside and renames it onto the slot. The kernel lets a directory replace
    /// another only when the other is absent or empty, so of any number of launches with one
    /// name exactly one rename succeeds, with no lock. That holds for racing claimers of a
    /// free slot whatever mount each reaches the store through, where a flock, granted per
    /// kernel, does not.
    ///
    /// Whether the holder of a taken slot is still running is read from the claimer's own
    /// /proc (`process_liveness`), so a state directory is used from one PID namespace: a
    /// claimer in another would take a running holder for a dead one. Each nesting level
    /// has its own data directory (`paths.data_dir`), which is what keeps it so.
    ///
    /// A slot that is taken says who has it in the token's file name: the owner's PID and
    /// start time. A live owner keeps the name. A dead one's state is deleted here, so
    /// lookups by name never see it beside the new VM, and its token is unlinked by its own
    /// name, which cannot remove a token another claimer put there since; the rename is then
    /// tried again. A VM holds its name from the rename until `delete_state` unlinks its
    /// token or its process exits, so a SIGKILLed VM frees its name without any cleanup.
    ///
    /// The state is written after the name is held, with this process's PID and start time.
    /// Nothing here reads another VM's state unless that VM holds the name and is dead, so
    /// the cost does not grow with the number of VMs.
    ///
    /// A claim that returns an error or whose future is dropped gives back what it made
    /// (`ClaimUndo`), so the name is free again while this process runs on. What there is
    /// depends on where it stopped:
    /// - `check_layout_for_write`, which awaits only while it converts a store of layout 1:
    ///   nothing of the claim exists yet.
    /// - from creating the claim directory through publishing the state
    ///   (`rename_claim_onto_slot`, `write_state`): synchronous, with no await, so a future
    ///   drop cannot land there. An error or a panic there runs `ClaimUndo`, removing the
    ///   claim directory, this claim's token, and the slot when that empties it; no state
    ///   file or PID index entry exists before the state is published.
    /// - `maybe_sweep`, after the state is published: the claim is complete, and the VM
    ///   keeps its name and state until `delete_state`.
    pub async fn claim_name(&self, vm_state: &mut VmState) -> Result<()> {
        self.claim_name_with_hooks(vm_state, || {}, || {}).await
    }

    /// `claim_name` with a seam for tests: `before_rename` runs once the claim directory
    /// and its token exist, before the rename onto the slot.
    #[doc(hidden)]
    pub async fn claim_name_before_rename(
        &self,
        vm_state: &mut VmState,
        before_rename: impl FnOnce(),
    ) -> Result<()> {
        self.claim_name_with_hooks(vm_state, before_rename, || {})
            .await
    }

    /// `claim_name` with both of its test seams: `before_rename` as in
    /// `claim_name_before_rename`, and `after_rename` once the name is held and before the
    /// state is written.
    #[doc(hidden)]
    pub async fn claim_name_with_hooks(
        &self,
        vm_state: &mut VmState,
        before_rename: impl FnOnce(),
        after_rename: impl FnOnce(),
    ) -> Result<()> {
        self.check_layout_for_write().await?;
        let name = vm_state
            .name
            .clone()
            .context("a VM must have a name before it claims one")?;
        let pid = std::process::id();
        let start = process_start_time(pid)
            .context("reading this process's start time, which its name token carries")?;
        let token = NameToken {
            pid,
            start,
            vm_id: vm_state.vm_id.clone(),
        };
        let bucket = self
            .bucket_to_write(NAMES_DIR, &bucket_of(&name))
            .context("making the name's bucket")?;
        let slot = slot_name(&name);
        let claim = format!("{CLAIM_PREFIX}{}", token.file_name());

        // From here until the state is published, an error return or a drop of this future
        // gives back what the claim made.
        let mut undo = ClaimUndo {
            bucket: bucket.clone(),
            claim: claim.clone(),
            slot: slot.clone(),
            token: token.file_name(),
            armed: true,
        };
        self.rename_claim_onto_slot(&name, &token, &bucket, &claim, &slot, before_rename)?;
        after_rename();

        vm_state.pid = Some(pid);
        vm_state.pid_start_time = Some(start);
        // Not `save_state`: the layout is checked above, and `write_state` has no await, so
        // this future cannot be dropped while it holds the name without a state.
        self.write_state(vm_state)?;
        undo.armed = false;

        self.maybe_sweep().await;
        Ok(())
    }

    /// Build `claim` with `token` in it and rename it onto `slot`, both in `bucket`,
    /// removing a dead holder first. `Ok` means `slot` holds `token`.
    fn rename_claim_onto_slot(
        &self,
        name: &str,
        token: &NameToken,
        bucket: &HeldDir,
        claim: &str,
        slot: &str,
        before_rename: impl FnOnce(),
    ) -> Result<()> {
        let slot_path = || bucket.path().join(slot).display().to_string();
        let content = serde_json::json!({
            "name": name,
            "vm_id": token.vm_id,
            "pid": token.pid,
            "pid_start_time": token.start,
        });
        make_claim_dir(bucket, claim, token, &serde_json::to_vec(&content)?).with_context(
            || {
                let claim = bucket.path().join(claim);
                format!("making the claim directory {}", claim.display())
            },
        )?;
        before_rename();

        for _ in 0..CLAIM_ATTEMPTS {
            match nix::fcntl::renameat(bucket, claim, bucket, slot) {
                Ok(()) => return Ok(()),
                Err(nix::errno::Errno::ENOTEMPTY | nix::errno::Errno::EEXIST) => {}
                Err(errno) => {
                    return Err(std::io::Error::from(errno)).with_context(|| {
                        format!("renaming the claim onto the name slot {}", slot_path())
                    })
                }
            }
            let (slot_dir, holders) = match bucket.list(slot) {
                Ok(listed) => listed,
                // Released between the rename and this read.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("reading the name slot {}", slot_path()))
                }
            };
            for file_name in holders {
                let Some(holder) = file_name.to_str().and_then(NameToken::parse) else {
                    bail!(
                        "the name slot {} holds {:?}, which is not a name token",
                        slot_path(),
                        file_name
                    );
                };
                if holder == *token {
                    // An earlier attempt of this claim already holds the slot.
                    remove_claim_dir(bucket, claim);
                    return Ok(());
                }
                if holder.vm_id != token.vm_id {
                    let live = |pid: u32, vm_id: &str| {
                        anyhow::anyhow!(
                            "a live VM is already named '{}' (pid {}, vm_id {}); VM names \
                             are unique among running VMs, so stop that VM or choose \
                             another --name",
                            name,
                            pid,
                            vm_id
                        )
                    };
                    // Only a holder known to be gone gives up its name: a /proc read
                    // that failed says nothing, and the claim fails.
                    match holder.owner_liveness() {
                        Ok(false) => {}
                        Ok(true) => return Err(live(holder.pid, &holder.vm_id)),
                        Err(error) => {
                            return Err(error).with_context(|| {
                                format!(
                                    "cannot tell whether pid {} (vm_id {}), which holds the \
                                     name '{}', is still running",
                                    holder.pid, holder.vm_id, name
                                )
                            })
                        }
                    }
                    // The dead holder's state goes with its name, so a lookup by name
                    // never finds it beside the new VM. Only the state that still names
                    // this name and whose own owner is gone: the token says who claimed
                    // the name, not what the state file under that vm_id holds now.
                    match self.load_state_sync(&holder.vm_id) {
                        Ok(state) if state.name.as_deref() == Some(name) => {
                            if owner_is_live(&state) {
                                return Err(live(state.pid.unwrap_or(holder.pid), &state.vm_id));
                            }
                            self.delete_state_sync(&holder.vm_id).with_context(|| {
                                format!(
                                    "deleting the state of exited VM {} that was named '{}'",
                                    holder.vm_id, name
                                )
                            })?;
                        }
                        // Gone, renamed, or unreadable: it holds no name.
                        Ok(_) | Err(_) => {}
                    }
                }
                // A dead holder's token, or this VM's own from another process of it. By
                // its own name: a token put there since has another.
                remove_at(&slot_dir, Path::new(&file_name)).with_context(|| {
                    format!("removing the name token of exited VM {}", holder.vm_id)
                })?;
            }
        }
        bail!(
            "could not take the name '{name}': its slot was taken again {CLAIM_ATTEMPTS} times \
             while this claim removed exited holders"
        )
    }

    /// Give back the name `state` holds: unlink this VM's token, by its own name, and
    /// remove the slot if that left it empty. A claim that renamed onto the slot in between
    /// keeps it, because a directory with a token in it is not removed. The token is found
    /// by the vm_id in its file name, so a state that lost its PID still gives its name
    /// back.
    fn release_name(&self, state: &VmState) {
        let Some(name) = state.name.as_deref() else {
            return;
        };
        let Ok(Some(bucket)) = self.bucket(NAMES_DIR, &bucket_of(name)) else {
            return;
        };
        let mine =
            |token: &str| NameToken::parse(token).is_some_and(|token| token.vm_id == state.vm_id);
        match remove_tokens(&bucket, &slot_name(name), mine) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => tracing::warn!(
                vm_id = %state.vm_id,
                slot = %self.name_slot(name).display(),
                %error,
                "cannot remove the VM's name token; the sweep removes it once its owner is gone"
            ),
            _ => {}
        }
    }

    /// Enter VM `vm_id` of process `pid` in the PID index. An entry that exists is never
    /// reopened: it may be another user's file.
    fn enter_pid_index(&self, pid: u32, vm_id: &str) -> Result<()> {
        let bucket = self.bucket_to_write(PIDS_DIR, &bucket_of(&pid.to_string()))?;
        let entry = format!("{pid}.{vm_id}");
        if !bucket.exists(&entry) {
            match write_new_file(&bucket, Path::new(&entry), b"") {
                Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                    let entry = bucket.path().join(entry);
                    return Err(error)
                        .with_context(|| format!("entering {} in the PID index", entry.display()));
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Where VM `vm_id` of process `pid` is entered in the PID index.
    #[cfg(test)]
    fn pid_entry(&self, pid: u32, vm_id: &str) -> PathBuf {
        let bucket = self.dir().join(PIDS_DIR).join(bucket_of(&pid.to_string()));
        bucket.join(format!("{pid}.{vm_id}"))
    }

    /// [`Self::bucket_to_write`], as a path.
    #[cfg(test)]
    fn bucket_dir(&self, kind: &'static str, bucket: &str) -> Result<PathBuf> {
        Ok(self.bucket_to_write(kind, bucket)?.path().to_path_buf())
    }

    /// The directory `name` in `parent`, made when missing.
    ///
    /// Root and the state directory's owner share one state directory (CI runs the
    /// privileged tests as root beside the unprivileged ones in one data directory), and
    /// every launch writes into these directories, so they must stay writable by the
    /// owner whoever made them. One made by root is handed to the owner of the state
    /// directory before it appears at its path: it is made under a name of its own, given
    /// away, and renamed into place without replacing one another process made first, which
    /// is then looked at. A name claim and its token are handed too (`make_claim_dir`); no
    /// other file here is, and no directory is made world-writable.
    ///
    /// A filesystem that refuses to give a directory away gets a plain one: root's, where the
    /// owner's next write fails with a clear EACCES. Once the chown itself was refused, this
    /// manager does not try again: each try makes a directory and removes it.
    fn shared_dir(&self, parent: &HeldDir, name: &str) -> Result<HeldDir> {
        use std::sync::atomic::Ordering::Relaxed;
        if let Some(dir) = self.look_below(parent, name)? {
            return Ok(dir);
        }
        let path = parent.path().join(name);
        // Made, or another process was first and what it put there stands.
        let made = || {
            self.look_below(parent, name)?
                .with_context(|| format!("{} was removed while it was being made", path.display()))
        };
        if let Some(heir) = parent.heir().filter(|_| !self.refuses_owner.load(Relaxed)) {
            match make_dir_for_owner(parent, name, heir) {
                Ok(()) => return made(),
                Err(error) => {
                    if error.is::<crate::storage::handover::ChownRefused>() {
                        self.refuses_owner.store(true, Relaxed);
                    }
                    tracing::warn!(
                        dir = %path.display(),
                        error = %format!("{error:#}"),
                        "cannot make an index directory for the state directory's owner, so it \
                         is root's"
                    );
                }
            }
        }
        let staging = format!("{INDEX_STAGING_PREFIX}{name}.{}", uuid::Uuid::new_v4());
        // 0755 whatever the umask: under 077 the other of the two users was shut out.
        crate::paths::mkdir_exact_at(parent, staging.as_ref(), 0o755, || {})
            .with_context(|| format!("making the directory {}", path.display()))?;
        let published = rename_with_flags(
            parent,
            Path::new(&staging),
            Path::new(name),
            RenameFlags::RENAME_NOREPLACE,
        );
        // Gone after a rename; left when another process published the directory first.
        let _ = parent.remove_dir(&staging);
        match published {
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                Err(error).with_context(|| format!("publishing {}", path.display()))
            }
            _ => made(),
        }
    }

    /// The directory at `names` below `parent`, held open, for root and the state directory's
    /// owner to share. `None` when there is none. An error when something else is there: a link,
    /// which is not followed, or, to root, a directory that is neither root's nor that owner's.
    /// What is looked at is the open directory, and the callers work in that one.
    fn look_below(&self, parent: &HeldDir, names: &str) -> Result<Option<HeldDir>> {
        let path = || parent.path().join(names).display().to_string();
        let dir = match parent.below(names) {
            Ok(Some(dir)) => dir,
            Ok(None) => return Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => bail!(
                "{} is not a directory. fcvm keeps VM states in one there: remove what is at that \
                 name, then run this command again",
                path()
            ),
            Err(error) => return Err(error).with_context(|| format!("opening {}", path())),
        };
        if let Some(found) = dir.heir() {
            let state_dir = self
                .held()
                .with_context(|| format!("opening {}", self.dir().display()))?;
            let owner = state_dir.owner().map_or(0, |owner| owner.uid);
            anyhow::ensure!(
                found.uid == owner,
                "{} is uid {}'s, not the state directory's owner's (uid {owner}) or root's, so \
                 root does not write in it. fcvm did not make it so: stop this store's VMs (it \
                 can hold their name claims), look at what is in it, then remove it or give it \
                 to uid {owner} (chown -R), and run this command again",
                path(),
                found.uid
            );
        }
        Ok(Some(dir))
    }

    /// Sweep the state directory (`cleanup_stale_state`) at most once an interval per
    /// state directory, from the one launch that has the turn (`crate::sweep::STATE`,
    /// behind `sweep.stamp` and `sweep.lock`), after its claim. A
    /// claim scans no other VM's state, so this is what removes the states SIGKILLed VMs
    /// leave and the index entries that outlive them; until it runs they
    /// hold nothing (a dead owner is not live, and a stale index entry names a state that
    /// is gone). Best effort: a sweep that cannot take its turn leaves it to the next.
    async fn maybe_sweep(&self) {
        self.maybe_sweep_every(crate::sweep::STATE.interval()).await
    }

    /// [`StateManager::maybe_sweep`] with the interval given.
    async fn maybe_sweep_every(&self, every: std::time::Duration) {
        let turn = self.with_sweep_place(|place| crate::sweep::turn_if_due(place, every));
        let _turn = match turn {
            Ok(Some(turn)) => turn,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "maybe_sweep: cannot take the sweep's turn");
                return;
            }
        };
        self.cleanup_stale_state().await;
    }

    /// Run `f` with the place of this state directory's sweep. Root and the directory's
    /// owner both launch in it, so its files are everyone's to rewrite
    /// (`crate::sweep::Place::shared`).
    fn with_sweep_place<R>(&self, f: impl FnOnce(&crate::sweep::Place) -> Result<R>) -> Result<R> {
        let dir = self
            .held()
            .with_context(|| format!("opening {}", self.dir().display()))?;
        f(&crate::sweep::Place::shared(
            dir.file(),
            self.dir(),
            "sweep.stamp",
            "sweep.lock",
        ))
    }

    /// Set the sweep's stamp to a sweep that began `ago` before now, for tests of what a
    /// launch does with a fresh stamp and with an old one.
    #[doc(hidden)]
    pub fn set_sweep_stamp(&self, ago: std::time::Duration) -> Result<()> {
        self.with_sweep_place(|place| crate::sweep::set_stamp(place, ago))
    }

    /// Load VM state
    pub async fn load_state(&self, vm_id: &str) -> Result<VmState> {
        self.load_state_sync(vm_id)
    }

    fn load_state_sync(&self, vm_id: &str) -> Result<VmState> {
        self.check_layout_for_read()?;
        let state_json = match self.vm_files(vm_id)? {
            Some(files) => files.bucket.read_to_string(&files.state),
            // No VM of its bucket was ever saved.
            None => Err(std::io::ErrorKind::NotFound.into()),
        }
        .context("reading VM state")?;
        let state: VmState = serde_json::from_str(&state_json).context("parsing VM state")?;
        Ok(state)
    }

    /// Delete VM state and associated lock/temp files
    ///
    /// Holds the same per-VM lock used by `save_state`/`update_state` while
    /// removing the state file. A concurrent locked read-modify-write (e.g.
    /// the health monitor's `update_health_status`) therefore either completes
    /// before the deletion (and its result is removed), or acquires the lock
    /// afterwards, finds no state file, and becomes a no-op — it can never
    /// resurrect the state file of a deleted VM.
    ///
    /// The VM's PID index entry goes with its state, under that lock. Its name is given
    /// back after the lock is released (`release_name`), which takes no lock: a lookup by
    /// name never finds the name free while the VM is still listed.
    pub async fn delete_state(&self, vm_id: &str) -> Result<()> {
        self.delete_state_sync(vm_id)
    }

    fn delete_state_sync(&self, vm_id: &str) -> Result<()> {
        self.check_layout_for_read()?;
        LOOPBACK_LEASES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|(id, _)| id != vm_id);
        let Some(files) = self.vm_files(vm_id)? else {
            // No state was ever saved in this bucket, so this VM has none, and no lock to
            // retire.
            return Ok(());
        };

        // Who the VM is, for its index entries. A VM's name and PID are set by its claim
        // and never change, so this read needs no lock. With no readable state there is
        // nothing to look up by; the sweep removes any entry left behind.
        let known = files
            .bucket
            .read_to_string(&files.state)
            .ok()
            .and_then(|json| serde_json::from_str::<VmState>(&json).ok());
        tracing::debug!(
            vm_id = vm_id,
            path = %files.path().display(),
            "delete_state: deleting state file"
        );

        // Acquire the per-VM lock so deletion is serialized against in-flight
        // locked writes (save_state / update_state / update_health_status).
        let flock = match files.lock(FlockArg::LockExclusive) {
            // The bucket itself was removed since it was opened, and its states with it.
            Err(error) if is_not_found(&error) => return Ok(()),
            locked => locked.context("acquiring exclusive lock for state delete")?,
        };

        let result = (|| -> Result<()> {
            // Gone already is not an error (concurrent cleanup).
            files
                .bucket
                .remove_file(&files.state)
                .context("deleting VM state")?;
            files
                .bucket
                .remove_file(&files.temp)
                .context("deleting temporary VM state")?;
            // Independent of what follows: a failure is logged and the sweep retries it,
            // since the lock and the name entry must still go.
            if let Some(pid) = known.as_ref().and_then(|state| state.pid) {
                let removed = self
                    .bucket(PIDS_DIR, &bucket_of(&pid.to_string()))
                    .and_then(|bucket| match bucket {
                        Some(bucket) => Ok(bucket.remove_file(&format!("{pid}.{vm_id}"))?),
                        None => Ok(()),
                    });
                if let Err(error) = removed {
                    tracing::warn!(
                        vm_id,
                        pid,
                        error = %format!("{error:#}"),
                        "delete_state: cannot remove the VM's PID index entry"
                    );
                }
            }
            // Retire the lock while still holding it, after the last payload
            // operation. Waiters must validate their inode before proceeding.
            files
                .bucket
                .remove_file(&files.lock)
                .context("deleting VM state lock")?;

            Ok(())
        })();

        flock
            .unlock()
            .map_err(|(_, err)| err)
            .context("releasing lock after state delete")?;
        result?;

        // The state is gone, so the VM gives its name back. After the state, so a lookup
        // by name never finds the name free while the VM is still listed.
        if let Some(state) = known.as_ref() {
            self.release_name(state);
        }
        Ok(())
    }

    /// Remove the state files of processes that no longer exist, now. For a caller that
    /// has just killed a set of VMs and must leave nothing of them behind.
    /// Takes the sweep's turn, waiting up to 30 s for a launch's own sweep to finish, so two
    /// sweeps never scan at once, and stamps it as any sweep is. Returns whether the sweep
    /// ran: false when the lock could not be opened or the turn did not come in 30 s. A
    /// state directory that does not exist yet (the first start of a boot) holds nothing
    /// to sweep, which counts as a sweep that ran.
    pub async fn sweep_stale(&self) -> bool {
        if matches!(std::fs::symlink_metadata(self.dir()), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        {
            return true;
        }
        let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let _turn = loop {
            match self.with_sweep_place(crate::sweep::turn_now) {
                Ok(Some(turn)) => break turn,
                Ok(None) if std::time::Instant::now() < until => {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                Ok(None) => {
                    tracing::warn!(state_dir = %self.dir().display(), "stale-state sweep: another sweep held the turn for 30 s");
                    return false;
                }
                Err(error) => {
                    tracing::warn!(state_dir = %self.dir().display(), error = %format!("{error:#}"), "stale-state sweep: cannot take the turn");
                    return false;
                }
            }
        };
        self.cleanup_stale_state().await;
        true
    }

    /// Clean up stale state files from processes that no longer exist.
    ///
    /// This frees up loopback IPs that were allocated but not properly cleaned up
    /// (e.g., due to crashes or SIGKILL). Called lazily during IP allocation.
    async fn cleanup_stale_state(&self) {
        tracing::debug!(
            state_dir = %self.dir().display(),
            "cleanup_stale_state: starting scan"
        );

        let mut examined = 0;
        let mut removed = 0;

        self.for_each_bucket(VMS_DIR, |bucket, names| {
            let vm_ids: std::collections::BTreeSet<&str> = names
                .iter()
                .filter_map(|name| {
                    let name = name.to_str()?;
                    name.strip_suffix(".tmp")
                        .unwrap_or(name)
                        .strip_suffix(".json")
                })
                .collect();
            for vm_id in vm_ids {
                let files = VmFiles::new(bucket.clone(), vm_id);
                match sweep_state(&files) {
                    None => {}
                    Some(gone) => {
                        examined += 1;
                        removed += usize::from(gone);
                    }
                }
            }
        });

        tracing::debug!(
            examined = examined,
            removed = removed,
            "cleanup_stale_state: scan complete"
        );

        // Last, the index entries whose state is now gone: removed above, or deleted by a
        // VM that died between removing its state and its entries.
        self.sweep_pid_index();
        self.sweep_name_index();
        self.sweep_index_staging();
        if self.of_store {
            crate::runtime_dir::remove_orphans(&crate::paths::runtime());
        }
    }

    /// Remove index directories a process died making (`index_dir`) before it renamed
    /// them into place. Only ones older than a sweep interval: a younger one may be about
    /// to be renamed. They are empty, and `remove_dir` removes nothing else.
    fn sweep_index_staging(&self) {
        let Ok(state_dir) = self.held() else {
            return;
        };
        let kinds = [VMS_DIR, NAMES_DIR, PIDS_DIR]
            .into_iter()
            .filter_map(|kind| {
                self.look_below(&state_dir, kind)
                    .ok()
                    .flatten()
                    .map(Arc::new)
            });
        for dir in std::iter::once(state_dir.clone()).chain(kinds) {
            for name in dir.names().unwrap_or_default() {
                let Some(name) = name.to_str() else {
                    continue;
                };
                let is_staging =
                    name.starts_with(INDEX_STAGING_PREFIX) || name.starts_with(STAGED_PREFIX);
                // A directory being made, or the layout marker's temporary file.
                if is_staging && is_old(&dir, name) && dir.remove_dir(name).is_err() {
                    let _ = dir.remove_file(name);
                }
            }
        }
    }

    /// The path of every state file there is now, in every bucket. For tests and tools
    /// that inspect the store without loading it; `list_vms` is the listing to act on.
    ///
    /// An error when `vms/` or one of its buckets cannot be listed: a caller that checks the
    /// store for what a VM left must not pass because it could not look. A store with no
    /// `vms/` has no state files. The sweeps pass over such a bucket instead
    /// (`bucket_entries`), since they run again.
    #[doc(hidden)]
    pub fn state_files(&self) -> Result<Vec<PathBuf>> {
        self.bind_runtime_dir(crate::runtime_dir::Access::Read)?;
        let vms = self.dir().join(VMS_DIR);
        let buckets = match std::fs::read_dir(&vms) {
            Ok(buckets) => buckets,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error).with_context(|| format!("listing {}", vms.display())),
        };
        let mut files = Vec::new();
        for bucket in buckets {
            let bucket = bucket.with_context(|| format!("listing {}", vms.display()))?;
            if !bucket.file_name().to_str().is_some_and(is_bucket) {
                continue;
            }
            let path = bucket.path();
            let entries = match std::fs::read_dir(&path) {
                Ok(entries) => entries,
                Err(error) => {
                    return Err(error).with_context(|| format!("listing {}", path.display()))
                }
            };
            for entry in entries {
                let entry = entry.with_context(|| format!("listing {}", path.display()))?;
                if entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "json")
                {
                    files.push(entry.path());
                }
            }
        }
        Ok(files)
    }

    /// Run `work` with every bucket of `kind`, held open, and the names in it, one bucket at a
    /// time. A bucket that cannot be read is passed over: the sweeps that use this run again.
    fn for_each_bucket(
        &self,
        kind: &str,
        mut work: impl FnMut(Arc<HeldDir>, Vec<std::ffi::OsString>),
    ) {
        let Ok(Some(kind_dir)) = self
            .held()
            .map_err(anyhow::Error::from)
            .and_then(|state_dir| self.look_below(&state_dir, kind))
        else {
            return;
        };
        for bucket in kind_dir.names().unwrap_or_default() {
            let Some(bucket) = bucket.to_str().filter(|name| is_bucket(name)) else {
                continue;
            };
            match self.look_below(&kind_dir, bucket) {
                Ok(Some(bucket)) => {
                    if let Ok(names) = bucket.names() {
                        work(Arc::new(bucket), names);
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(error = %format!("{error:#}"), "the sweep passes a bucket over")
                }
            }
        }
    }

    /// Remove PID index entries whose state is gone or names another PID. Each is checked
    /// and removed under its VM's state lock, the lock `save_state` enters it under, so an
    /// entry of a state being saved is never removed. A lock held by someone else skips
    /// that entry until the next sweep.
    fn sweep_pid_index(&self) {
        self.for_each_bucket(PIDS_DIR, |bucket, names| {
            for name in names {
                let Some(name) = name.to_str() else {
                    continue;
                };
                let Some((pid, vm_id)) = name.split_once('.') else {
                    continue;
                };
                let Ok(pid) = pid.parse::<u32>() else {
                    continue;
                };
                // What is at the path now, not the bucket kept for this manager's own VM. If
                // that one was moved away, its own entry is removed too: its state is not at
                // the path, where every other process looks for it.
                let vms = self.held().map_err(anyhow::Error::from).and_then(|held| {
                    self.look_below(&held, &format!("{VMS_DIR}/{}", bucket_of(vm_id)))
                });
                let files = match vms {
                    Ok(Some(vms)) => VmFiles::new(Arc::new(vms), vm_id),
                    Ok(None) => {
                        // No VM of that bucket was ever saved, so there is no state for the
                        // entry.
                        let _ = bucket.remove_file(name);
                        continue;
                    }
                    Err(_) => continue,
                };
                let Ok(_guard) = files.lock(FlockArg::LockExclusiveNonblock) else {
                    continue;
                };
                match files.bucket.read_to_string(&files.state) {
                    Ok(json) => match serde_json::from_str::<VmState>(&json) {
                        Ok(state) if state.pid != Some(pid) => {
                            let _ = bucket.remove_file(name);
                        }
                        _ => {}
                    },
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        // No state: the lock is this sweep's own (or an orphan); retire it with
                        // the entry, still under the guard, as `cleanup_stale_state` does.
                        let _ = bucket.remove_file(name);
                        let _ = files.bucket.remove_file(&files.lock);
                    }
                    Err(_) => {}
                }
            }
        });
    }

    /// Remove what dead processes left in the name slots: the token of an owner that is
    /// gone, a slot that is empty, and a claim directory whose builder is gone. Every
    /// removal is one a claim of that name could make itself: a token by its own name, and
    /// a directory only if empty, so a sweep and a claim never undo each other.
    fn sweep_name_index(&self) {
        let dead = |token: &str| {
            NameToken::parse(token).is_some_and(|token| matches!(token.owner_liveness(), Ok(false)))
        };
        self.for_each_bucket(NAMES_DIR, |bucket, names| {
            for name in names {
                let Some(name) = name.to_str() else {
                    continue;
                };
                if let Some(builder) = name.strip_prefix(CLAIM_PREFIX) {
                    if dead(builder) {
                        remove_claim_dir(&bucket, name);
                    }
                } else if !name.starts_with(INDEX_STAGING_PREFIX) {
                    let _ = remove_tokens(&bucket, name, dead);
                }
            }
        });
    }

    /// Load VM state by name
    ///
    /// A state whose owner is proven dead is no VM: an fcvm killed without teardown leaves
    /// its state until the next claim of the name or the next sweep, and a caller that took
    /// it would talk to a socket nobody listens on. A state without a recorded start time
    /// proves nothing, so it counts, but not beside one proven live.
    pub async fn load_state_by_name(&self, name: &str) -> Result<VmState> {
        let vms = self.list_vms().await?;
        let mut matches: Vec<_> = vms
            .into_iter()
            .filter(|vm| vm.name.as_deref() == Some(name))
            .collect();
        // Live here means proven live: a recorded start time that matches, which every
        // claimed state has. A PID alone may be anyone's.
        let proven_live = |vm: &VmState| vm.pid_start_time.is_some() && owner_is_live(vm);
        let found = matches.len();
        matches.retain(|vm| vm.pid_start_time.is_none() || owner_is_live(vm));
        if matches.len() > 1 && matches.iter().filter(|vm| proven_live(vm)).count() == 1 {
            matches.retain(proven_live);
        }
        match matches.len() {
            0 if found > 0 => anyhow::bail!(
                "VM not found: {} (the fcvm process that had the name is gone)",
                name
            ),
            0 => anyhow::bail!("VM not found: {}", name),
            1 => Ok(matches.into_iter().next().unwrap()),
            n => {
                let pids: Vec<String> = matches
                    .iter()
                    .map(|vm| {
                        vm.pid
                            .map(|p| p.to_string())
                            .unwrap_or_else(|| "none".to_string())
                    })
                    .collect();
                anyhow::bail!(
                    "Multiple VMs named '{}' ({}). Use --pid to specify: {}",
                    name,
                    n,
                    pids.join(", ")
                )
            }
        }
    }

    /// Load VM state by PID
    ///
    /// The PID index (`save_state`) names the states saved with `pid`, so a live VM is
    /// found by reading its own state and nothing else. Only when the index names no state
    /// of the process at `pid` are all states read, as before the index: a state written
    /// without `save_state` is found that way, and so is the sweep it triggers.
    pub async fn load_state_by_pid(&self, pid: u32) -> Result<VmState> {
        self.check_layout_for_read()?;
        tracing::debug!(pid = pid, "load_state_by_pid: searching for VM");

        if let Some(vm) = self.indexed_state_of_pid(pid).await {
            return Ok(vm);
        }

        let vms = self.list_vms().await?;
        let vm_count = vms.len();

        tracing::debug!(
            pid = pid,
            vm_count = vm_count,
            "load_state_by_pid: found {} VMs to search",
            vm_count
        );

        // Log each VM we're checking
        for vm in &vms {
            tracing::trace!(
                search_pid = pid,
                vm_pid = ?vm.pid,
                vm_id = %vm.vm_id,
                vm_name = ?vm.name,
                "load_state_by_pid: checking VM"
            );
        }

        // A state file matching the PID is only trusted if the process at that
        // PID is still the process that wrote it (start time matches). A stale
        // file whose PID was reused by an unrelated process is skipped here and
        // removed by cleanup_stale_state below.
        if let Some(vm) = vms
            .into_iter()
            .find(|vm| vm.pid == Some(pid) && pid_identity_matches(vm))
        {
            tracing::debug!(
                pid = pid,
                vm_id = %vm.vm_id,
                vm_name = ?vm.name,
                "load_state_by_pid: found matching VM"
            );
            return Ok(vm);
        }

        // PID not found. Clean stale state files (dead or replaced PIDs) and
        // retry once. Stale files from killed VMs can shadow the target if the
        // stale PID was reused by the OS — save_state deletes the collision,
        // but cleanup_stale_state handles the general case.
        self.cleanup_stale_state().await;
        let vms = self.list_vms().await?;
        let available_pids: Vec<u32> = vms.iter().filter_map(|v| v.pid).collect();
        if let Some(vm) = vms
            .into_iter()
            .find(|vm| vm.pid == Some(pid) && pid_identity_matches(vm))
        {
            tracing::debug!(
                pid = pid,
                vm_id = %vm.vm_id,
                "load_state_by_pid: found VM after stale cleanup"
            );
            return Ok(vm);
        }

        // Still not found after cleanup

        tracing::error!(
            search_pid = pid,
            available_pids = ?available_pids,
            state_dir = %self.dir().display(),
            "load_state_by_pid: VM not found - no state file has this PID"
        );
        Err(anyhow::anyhow!("No VM found with PID: {}", pid))
    }

    /// The state the PID index names for `pid` whose process is still the one that wrote
    /// it, the lowest vm_id of them as the scan would pick. `None` when there is none.
    async fn indexed_state_of_pid(&self, pid: u32) -> Option<VmState> {
        self.indexed_states_of_pid(pid)
            .await
            .into_iter()
            .find(pid_identity_matches)
    }

    /// Every state the PID index names for `pid` that still says `pid`, in vm_id order,
    /// whichever process wrote it. This reads the index directory and those states; no
    /// other VM's state is opened. Empty when the index names none: a state written
    /// without `save_state`, or one `save_state` could not enter, is not in it.
    pub async fn indexed_states_of_pid(&self, pid: u32) -> Vec<VmState> {
        if self.check_layout_for_read().is_err() {
            return Vec::new();
        }
        let prefix = format!("{pid}.");
        let Ok(Some(bucket)) = self.bucket(PIDS_DIR, &bucket_of(&pid.to_string())) else {
            return Vec::new();
        };
        let mut vm_ids: Vec<String> = bucket
            .names()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|name| {
                name.to_str()
                    .and_then(|name| name.strip_prefix(&prefix))
                    .map(str::to_string)
            })
            .collect();
        vm_ids.sort();
        let mut states = Vec::new();
        for vm_id in vm_ids {
            if let Ok(state) = self.load_state(&vm_id).await {
                if state.pid == Some(pid) {
                    states.push(state);
                }
            }
        }
        states
    }

    /// List all VMs
    pub async fn list_vms(&self) -> Result<Vec<VmState>> {
        self.list_vms_after_open(|_| {}).await
    }

    /// `list_vms` with a seam for tests: `after_open` runs with each bucket once it is
    /// open and before any of its entries are read, which is the window a state-file
    /// rename has to land in to be missed by a btrfs directory scan.
    #[doc(hidden)]
    pub async fn list_vms_after_open(
        &self,
        after_open: impl Fn(&Path) + Send + Sync + 'static,
    ) -> Result<Vec<VmState>> {
        self.check_layout_for_read()?;
        let mut vms = Vec::new();

        if !self.dir().exists() {
            tracing::trace!(
                state_dir = %self.dir().display(),
                "list_vms: state directory does not exist"
            );
            return Ok(vms);
        }

        tracing::trace!(
            state_dir = %self.dir().display(),
            "list_vms: scanning directory"
        );

        let paths = scan_vm_buckets(&self.dir().join(VMS_DIR), after_open).await?;

        // A state file is replaced by rename on every update. On btrfs a scan that
        // overlaps the rename can miss the name: since Linux 6.5 btrfs readdir stops at
        // the last directory index that existed when the scan began, and the rename
        // gives the file a new, higher index. A VM's lock file (`<vm_id>.json.lock`) is
        // made before its first save, kept until its state is deleted, and never
        // renamed, so every VM that existed when the scan began shows up through its
        // state file, its lock file, or both. Each state file is then read by path,
        // which always finds the current one.
        let mut vm_ids = std::collections::BTreeSet::new();
        for path in paths {
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if let Some(vm_id) = name
                .strip_suffix(".json.lock")
                .or_else(|| name.strip_suffix(".json"))
            {
                vm_ids.insert(vm_id.to_string());
            }
        }

        // Read and parsed on blocking threads; reported here, on the caller's own.
        let paths: Vec<PathBuf> = vm_ids.iter().map(|vm_id| self.state_file(vm_id)).collect();
        let read = tokio::task::spawn_blocking(move || {
            on_listing_threads(paths, |path| {
                let state = std::fs::read_to_string(&path)
                    .map(|json| serde_json::from_str::<VmState>(&json));
                (path, state)
            })
        })
        .await
        .context("reading state files")?;
        for (path, state) in read {
            match state {
                Ok(Ok(state)) => {
                    tracing::trace!(
                        path = %path.display(),
                        vm_id = %state.vm_id,
                        pid = ?state.pid,
                        "list_vms: parsed state file"
                    );
                    vms.push(state);
                }
                Ok(Err(e)) => warn_unparsable_state(&path, &e, "list_vms"),
                // A VM that exits deletes its state file before its lock file, and a new
                // VM makes its lock file before its state file, so a name from the scan
                // can have no state file by the time it is read. Not an error.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    tracing::debug!(
                        path = %path.display(),
                        "list_vms: no state file for this name (VM starting or gone)"
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        path = %path.display(),
                        error = %e,
                        "list_vms: failed to read state file"
                    );
                }
            }
        }

        tracing::trace!(vm_count = vms.len(), "list_vms: scan complete");

        Ok(vms)
    }

    /// Update VM state atomically by holding the per-VM lock across read-modify-write.
    ///
    /// Loads the current on-disk state, applies `mutate`, and writes the result
    /// back while holding the per-VM flock for the entire operation. This is the
    /// safe way to change individual fields once a VM is running: a whole-state
    /// `save_state` from a stale in-memory copy would silently revert fields
    /// written by other tasks/processes (e.g. the health monitor) in the meantime.
    ///
    /// Returns `Ok(None)` without writing anything if the state file does not
    /// exist (e.g. the VM was deleted concurrently by `delete_state`), so a
    /// late update cannot resurrect a deleted VM's state file.
    ///
    /// The health monitor calls this at every check. The files are worked on off the calling
    /// thread, unless they are on tmpfs: a disk can keep a write waiting, and the thread may be
    /// the one that carries the VM's network.
    pub async fn update_state<F>(&self, vm_id: &str, mutate: F) -> Result<Option<VmState>>
    where
        F: FnOnce(&mut VmState) + Send + 'static,
    {
        self.check_layout_for_read()?;
        let gone = |path: &Path| {
            tracing::debug!(
                path = %path.display(),
                "update_state: state file does not exist, skipping update"
            );
            Ok(None)
        };
        let Some(files) = self.vm_files(vm_id)? else {
            return gone(&self.state_file(vm_id));
        };

        let on_tmpfs = self.on_tmpfs();
        let vm_id = vm_id.to_string();
        let update = move || -> Result<Option<VmState>> {
            // Acquire exclusive lock (blocks if another process has lock)
            // A saved state has its lock until it is deleted, so no lock is made here for a
            // VM that is gone, unless its state is there after all.
            let lock = Path::new(&files.lock);
            let locked = lock_existing_state_file(&files.bucket, lock, FlockArg::LockExclusive);
            let flock = match locked.context("acquiring exclusive lock for state update")? {
                Some(flock) => flock,
                None if !files.bucket.exists(&files.state) => return gone(&files.path()),
                None => files
                    .lock(FlockArg::LockExclusive)
                    .context("acquiring exclusive lock for state update")?,
            };

            // CRITICAL: Hold lock across entire read-modify-write
            let result: Result<Option<VmState>> = (|| {
                // Load current state. The file may have been deleted while we
                // waited for the lock (delete_state holds the same lock) - treat
                // that as "nothing to update" rather than recreating it.
                let state_json = match files.bucket.read_to_string(&files.state) {
                    Ok(json) => json,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        // We may have reopened the lock after a deleter retired
                        // its inode. Retire this no-op lock under the same guard.
                        files
                            .remove_all()
                            .context("deleting an orphan temporary state and its lock")?;
                        tracing::debug!(
                            vm_id,
                            path = %files.path().display(),
                            "update_state: state file deleted concurrently, skipping update"
                        );
                        return Ok(None);
                    }
                    Err(e) => return Err(e).context("reading VM state for update"),
                };
                let mut state: VmState =
                    serde_json::from_str(&state_json).context("parsing VM state for update")?;

                // Apply caller's modification. An acknowledged restore stays acknowledged
                // whatever the closure does, unless it made the state another process's:
                // `snapshot create` relies on it never going back.
                let mut before = Published::of(&state);
                before.lifecycle_ready = false;
                mutate(&mut state);
                before.keep(&mut state);
                state.last_updated = jiff::Timestamp::now();

                files.write(&serde_json::to_string_pretty(&state)?, on_tmpfs)?;

                Ok(Some(state))
            })();

            // Release lock (held until this point)
            // NOTE: We intentionally do NOT delete lock files - see allocate_loopback_ip comment
            flock
                .unlock()
                .map_err(|(_, err)| err)
                .context("releasing lock after state update")?;

            result
        };
        if on_tmpfs {
            // Nothing here waits for a disk.
            return update();
        }
        // One piece of work: with the lock held across an await, another task of this process
        // could wait for it on the only runtime thread, and the holder would never go on.
        crate::utils::off_thread(update)
            .await
            .context("updating a VM's state")?
    }

    /// Read VM state under the per-VM lock and hand it to `inspect`, still under the lock.
    ///
    /// For a decision another process's locked write must not slip between: `inspect` sees
    /// the state as it is on disk, and no `update_state` of this VM can land until it
    /// returns. Nothing is written, not even a lock. Returns `Ok(None)` when the state, or its
    /// lock, is gone.
    pub async fn with_locked_state<T, F>(&self, vm_id: &str, inspect: F) -> Result<Option<T>>
    where
        F: FnOnce(&VmState) -> T,
    {
        self.check_layout_for_read()?;
        let Some(files) = self.vm_files(vm_id)? else {
            return Ok(None);
        };
        let lock = Path::new(&files.lock);
        let Some(flock) = lock_existing_state_file(&files.bucket, lock, FlockArg::LockShared)
            .context("acquiring shared lock to read VM state")?
        else {
            return Ok(None);
        };
        let result: Result<Option<T>> = (|| {
            let state_json = match files.bucket.read_to_string(&files.state) {
                Ok(json) => json,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e).context("reading VM state under its lock"),
            };
            let state: VmState =
                serde_json::from_str(&state_json).context("parsing VM state under its lock")?;
            Ok(Some(inspect(&state)))
        })();
        flock
            .unlock()
            .map_err(|(_, err)| err)
            .context("releasing lock after reading VM state")?;
        result
    }

    /// Watch one VM's state file for its next replacement or removal.
    ///
    /// Every write of a state is a rename onto `<vm_id>.json` (an exchange with its
    /// temporary file where the filesystem has one, which raises the same event under that
    /// name) and its removal an unlink, so a waiter that holds a watch from before it read
    /// the state misses no change. The watch is on the VM's bucket, the one directory its
    /// state file is ever in, made when missing so that a watch can begin before the VM's
    /// first state is written.
    pub fn watch_state(&self, vm_id: &str) -> Result<StateWatch> {
        use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};
        let bucket = self.bucket_to_write(VMS_DIR, &bucket_of(vm_id))?;
        let inotify = Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC)
            .context("creating an inotify instance for the state directory")?;
        use std::os::fd::AsRawFd;
        // Through the held descriptor, which is where the writes go, whatever is at the path.
        let held = format!("/proc/self/fd/{}", bucket.as_fd().as_raw_fd());
        inotify
            .add_watch(
                held.as_str(),
                AddWatchFlags::IN_MOVED_TO | AddWatchFlags::IN_DELETE | AddWatchFlags::IN_ONLYDIR,
            )
            .with_context(|| format!("watching {}", bucket.path().display()))?;
        // SAFETY: `WatchFd` owns the inotify descriptor and returns that same open
        // descriptor from every `as_raw_fd` for as long as the `AsyncFd` holds it.
        let inotify = unsafe { tokio::io::unix::AsyncFd::register(WatchFd(inotify)) }
            .map_err(std::io::Error::from)
            .context("registering the state watch")?;
        Ok(StateWatch {
            inotify,
            file: format!("{vm_id}.json").into(),
        })
    }

    /// Update health status atomically by holding lock across read-modify-write.
    ///
    /// This prevents the race condition where concurrent health monitor updates
    /// could overwrite each other's changes. The lock is held from load through save.
    ///
    /// # Arguments
    /// * `vm_id` - VM identifier
    /// * `health_status` - New health status to set
    /// * `exit_code` - Optional exit code (for Stopped status)
    ///
    /// # Returns
    /// The previous health status before update, or None if the state file no
    /// longer exists (e.g. the VM was deleted concurrently — nothing is written).
    pub async fn update_health_status(
        &self,
        vm_id: &str,
        health_status: super::HealthStatus,
        exit_code: Option<i32>,
    ) -> Result<Option<super::HealthStatus>> {
        let (previous, previous_status) = std::sync::mpsc::channel();
        self.update_state(vm_id, move |state| {
            let _ = previous.send(state.health_status);
            set_health(state, health_status, exit_code);
        })
        .await?;
        Ok(previous_status.try_recv().ok())
    }

    /// [`Self::update_health_status`] that returns the state as written, or None if the
    /// state file no longer exists.
    pub async fn persist_health(
        &self,
        vm_id: &str,
        health_status: super::HealthStatus,
        exit_code: Option<i32>,
    ) -> Result<Option<VmState>> {
        self.update_state(vm_id, move |state| {
            set_health(state, health_status, exit_code)
        })
        .await
    }

    /// Record a host-side vsock transport reset for this VM by bumping the
    /// persisted `vsock_epoch` (locked read-modify-write via `update_state`).
    ///
    /// Ordering contract: call this AFTER a snapshot pause/save and BEFORE the
    /// VM is resumed. Exec clients capture the epoch right after their vsock
    /// connection is established — which is only possible against a running
    /// guest — so bumping while the VM is still paused guarantees that every
    /// connection from before the pause observes the change (loud orphan abort
    /// instead of an indefinite hang) and every post-resume connection reads
    /// the already-bumped value (no false abort).
    ///
    /// Returns the new epoch, or `None` if the state file no longer exists
    /// (VM mid-teardown — its exec sessions get a socket error when the
    /// hypervisor exits, so no epoch signal is needed).
    pub async fn bump_vsock_epoch(&self, vm_id: &str) -> Result<Option<u64>> {
        let updated = self
            .update_state(vm_id, |state| {
                state.vsock_epoch += 1;
            })
            .await?;
        Ok(updated.map(|state| state.vsock_epoch))
    }

    /// Lease a unique loopback IP for rootless networking and set it on `vm_state`.
    ///
    /// The address is leased host-wide (`lease_loopback_ip`): a bind of its abstract
    /// socket, which exactly one process wins, held until `delete_state` removes the VM or
    /// the process exits however it exits. Every VM that holds an address holds its lease,
    /// across data directories and users (#1882), so the lease alone decides: no lock, and
    /// no other VM's state is read. The search starts at an address picked from the
    /// vm_id, so with a thousand VMs up a new one tries about one address, not a thousand.
    ///
    /// Nothing is written here: a save of its own was one of six state writes in a start.
    /// The state file is a copy of the address for whoever lists the VM, and a start puts
    /// it there with its first write, by leasing before it claims its name
    /// ([`Self::lease_loopback_ip_for_claim`]).
    ///
    /// Returns an IP in the 127.0.0.2 - 127.0.255.254 range.
    pub fn allocate_loopback_ip(&self, vm_state: &mut VmState) -> Result<String> {
        // We don't check if a port is free on the address because wildcard binds
        // (0.0.0.0:8080) would cause false negatives. Real port conflicts are detected at
        // pasta bind time.
        let (ip, lease) = loopback_candidates(&vm_state.vm_id)
            .find_map(|ip| match lease_loopback_ip(&ip) {
                Ok(Some(lease)) => Some(Ok((ip, lease))),
                Ok(None) => None,
                Err(error) => Some(Err(error)),
            })
            .unwrap_or_else(|| Err(anyhow::anyhow!("all loopback IPs exhausted (64,000+ VMs)")))?;
        LOOPBACK_LEASES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((vm_state.vm_id.clone(), lease));

        vm_state.config.network.loopback_ip = Some(ip.clone());
        Ok(ip)
    }

    /// [`Self::allocate_loopback_ip`] for a start, before its name claim, so that the VM's
    /// first state carries the address. A restore's published port listens on the address
    /// before the restore's next state write, and whoever lists the VM in between must
    /// find where it listens.
    ///
    /// Who gives the address back:
    ///
    /// 1. From here until the claim has written the state, the returned [`LoopbackLease`]:
    ///    dropped unkept (the claim failed, or the start's future was dropped at an await
    ///    of it), it releases the address.
    /// 2. Once the state is written the start calls [`LoopbackLease::keep`], and the
    ///    address goes with the state: `delete_state` releases it.
    /// 3. A process that exits, however it exits, releases what it holds.
    ///
    /// Both releases remove the vm_id's entry from one list under one mutex, so a failed
    /// start that also deletes its state releases once and finds nothing the second time.
    pub fn lease_loopback_ip_for_claim(&self, vm_state: &mut VmState) -> Result<LoopbackLease> {
        self.allocate_loopback_ip(vm_state)?;
        Ok(LoopbackLease {
            vm_id: vm_state.vm_id.clone(),
            kept: false,
        })
    }

    /// Whether this process holds a loopback address for `vm_id`, for the tests of who
    /// gives one back.
    #[doc(hidden)]
    pub fn holds_loopback_lease(vm_id: &str) -> bool {
        LOOPBACK_LEASES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .any(|(id, _)| id == vm_id)
    }
}

/// A loopback address leased for a VM whose first state is not written yet
/// (`StateManager::lease_loopback_ip_for_claim`).
#[must_use = "dropped unkept, the lease gives the address back"]
pub struct LoopbackLease {
    vm_id: String,
    kept: bool,
}

impl LoopbackLease {
    /// The VM's state holds the address now: `delete_state` releases it.
    pub fn keep(mut self) {
        self.kept = true;
    }
}

impl Drop for LoopbackLease {
    fn drop(&mut self) {
        if !self.kept {
            LOOPBACK_LEASES
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .retain(|(id, _)| id != &self.vm_id);
        }
    }
}

/// Every loopback address a VM may be given, 127.0.0.2 to 127.0.255.254 skipping each
/// block's .0, .1 and .255, starting from one picked from `vm_id` and wrapping around.
fn loopback_candidates(vm_id: &str) -> impl Iterator<Item = String> {
    const PER_BLOCK: u32 = 253;
    const COUNT: u32 = 256 * PER_BLOCK;
    // FNV-1a: stable across builds and processes, which `DefaultHasher` does not promise.
    let hash = vm_id.bytes().fold(0x811c_9dc5u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    let start = hash % COUNT;
    (0..COUNT).map(move |offset| {
        let index = (start + offset) % COUNT;
        format!("127.0.{}.{}", index / PER_BLOCK, 2 + index % PER_BLOCK)
    })
}

#[cfg(test)]
mod tests {

    /// A lock file is a regular file. The owner of a state directory can put a FIFO at a
    /// lock's name, and opening one to read waits for a writer: a locked read by another
    /// user would never return.
    #[tokio::test]
    async fn a_fifo_at_a_locks_name_fails_a_locked_read_and_does_not_hold_it() {
        let dir = tempfile::tempdir().unwrap();
        let manager = StateManager::new(dir.path().to_path_buf());
        manager.init().await.unwrap();
        let state = VmState::new("vm-fifo".to_string(), "alpine".to_string(), 1, 128);
        write_state_file(dir.path(), &state);
        let lock = manager.lock_file("vm-fifo");
        nix::unistd::mkfifo(&lock, nix::sys::stat::Mode::from_bits_truncate(0o644)).unwrap();
        let (sent, answer) = std::sync::mpsc::channel();
        for arg in [FlockArg::LockShared, FlockArg::LockExclusive] {
            let (sent, path) = (sent.clone(), lock.clone());
            std::thread::spawn(move || {
                let bucket = HeldDir::open(path.parent().unwrap()).unwrap();
                let name = Path::new(path.file_name().unwrap());
                let _ = sent.send(lock_existing_state_file(&bucket, name, arg).map(|_| ()));
            });
            let result = answer
                .recv_timeout(std::time::Duration::from_secs(60))
                .expect("the open of a FIFO at the lock's name did not return");
            assert!(result.is_err(), "a FIFO was taken for a state lock");
        }
    }

    /// Writes go through the bucket this manager holds open, so the watch is on that
    /// directory too, not on whatever is at its path now.
    #[tokio::test]
    async fn a_watch_sees_a_write_to_a_held_bucket_whose_path_was_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let manager = StateManager::new(dir.path().to_path_buf());
        manager.init().await.unwrap();
        let state = VmState::new("vm-watch".to_string(), "alpine".to_string(), 1, 128);
        manager.save_state(&state).await.unwrap();
        let bucket = manager
            .lock_file("vm-watch")
            .parent()
            .unwrap()
            .to_path_buf();
        let moved = dir.path().join("moved");
        std::fs::rename(&bucket, &moved).unwrap();
        std::fs::create_dir(&bucket).unwrap();
        let mut watch = manager.watch_state("vm-watch").unwrap();
        // What a write through the held bucket does to the directory it holds.
        std::fs::write(moved.join("next"), "{}").unwrap();
        std::fs::rename(moved.join("next"), moved.join("vm-watch.json")).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(60), watch.changed())
            .await
            .expect("the watch did not see a write to the bucket the manager holds");
    }

    /// Two first users that opened the state directory at once go on with one directory.
    #[test]
    fn a_state_directory_opened_twice_at_once_is_kept_once_and_both_get_that_one() {
        let dir = tempfile::tempdir().unwrap();
        let manager = StateManager::new(dir.path().to_path_buf());
        let (first, second) = (
            HeldDir::open(dir.path()).unwrap(),
            HeldDir::open(dir.path()).unwrap(),
        );
        let (first, second) = (manager.hold(first), manager.hold(second));
        assert!(Arc::ptr_eq(&first, &second));
    }

    /// A locked read creates no lock. A state deleted between a reader's look and its
    /// lock used to leave the reader's freshly created lock behind for good; with no lock
    /// at the path the state is gone and the read says so. A saved state is read as usual.
    #[tokio::test]
    async fn a_locked_read_never_creates_a_lock() {
        let dir = tempfile::tempdir().unwrap();
        let manager = StateManager::new(dir.path().to_path_buf());
        manager.init().await.unwrap();
        let orphan = VmState::new("vm-orphan".to_string(), "alpine".to_string(), 1, 128);
        write_state_file(dir.path(), &orphan);
        let read = manager
            .with_locked_state("vm-orphan", |state| state.vm_id.clone())
            .await
            .unwrap();
        assert_eq!(read, None);
        assert!(
            !manager.lock_file("vm-orphan").exists(),
            "a locked read created a lock"
        );

        let mut saved = VmState::new("vm-saved".to_string(), "alpine".to_string(), 1, 128);
        saved.pid = Some(std::process::id());
        manager.save_state(&saved).await.unwrap();
        let read = manager
            .with_locked_state("vm-saved", |state| state.vm_id.clone())
            .await
            .unwrap();
        assert_eq!(read.as_deref(), Some("vm-saved"));
    }

    use super::*;
    use crate::sweep::Sweep;

    /// Everything `list_vms` logs at WARN or above while scanning `dir`.
    fn warnings_from_listing(dir: &std::path::Path) -> (usize, String) {
        #[derive(Clone, Default)]
        struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Captured {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
            type Writer = Captured;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }
        let captured = Captured::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(captured.clone())
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish();
        let manager = StateManager::new(dir.to_path_buf());
        let listed = tracing::subscriber::with_default(subscriber, || {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(manager.list_vms())
                .expect("list_vms")
                .len()
        });
        let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        (listed, log)
    }

    /// A VM that exits deletes its state file, and another process may be
    /// listing the directory at that moment. That is not worth a warning: the
    /// default log level prints warnings, and `fcvm exec` shares its stderr
    /// with the command it runs.
    #[test]
    fn a_state_file_that_vanishes_during_a_listing_is_not_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        // Listed by read_dir, gone by the time it is read.
        let manager = StateManager::new(dir.path().to_path_buf());
        let gone = manager.state_file("vm-gone");
        std::fs::create_dir_all(gone.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(dir.path().join("deleted"), gone).unwrap();
        let (listed, log) = warnings_from_listing(dir.path());
        assert_eq!(listed, 0);
        assert_eq!(log, "", "a vanished state file was reported");
    }

    /// Control for the test above: the capture does see `list_vms` warn.
    #[test]
    fn an_unparsable_state_file_is_still_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let bad = StateManager::new(dir.path().to_path_buf()).state_file("vm-bad");
        std::fs::create_dir_all(bad.parent().unwrap()).unwrap();
        std::fs::write(bad, "not json").unwrap();
        let (listed, log) = warnings_from_listing(dir.path());
        assert_eq!(listed, 0);
        assert!(log.contains("failed to parse state file"), "{log:?}");
    }

    #[test]
    fn state_lock_waiter_rejects_unlinked_inode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vm.json.lock");
        let holder = lock_state_file(&path, FlockArg::LockExclusive).unwrap();
        // A waiter has opened A but has not acquired its lock when cleanup
        // unlinks it. A new writer then opens and locks B at the same path.
        let waiter = crate::utils::open_lock_file_for_all_users(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let replacement = lock_state_file(&path, FlockArg::LockExclusive).unwrap();
        drop(holder);
        let held = HeldDir::open(dir.path()).unwrap();
        let (name, arg) = (Path::new("vm.json.lock"), FlockArg::LockExclusiveNonblock);
        let result = lock_opened_state_file(&held, name, waiter, arg);
        assert!(
            result.is_err(),
            "waiter acquired retired inode A while B was held"
        );
        assert_eq!(
            result.unwrap_err().downcast_ref::<nix::errno::Errno>(),
            Some(&nix::errno::Errno::EWOULDBLOCK)
        );
        drop(replacement);
        let current = lock_state_file(&path, FlockArg::LockExclusiveNonblock).unwrap();
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            current.metadata().unwrap().ino(),
            std::fs::metadata(path).unwrap().ino()
        );
    }

    /// Whether `error` has a missing file at its root, as a caller that reads "no state" from
    /// `load_state` looks for it (`commands::common::owed_boundary_token`).
    fn not_found_at_root(error: &anyhow::Error) -> bool {
        error
            .root_cause()
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
    }

    /// `load_state` of a VM that has no state fails with `io::ErrorKind::NotFound` at the
    /// root of its error, and with nothing else there when the store cannot be read: a
    /// caller tells "this VM has no state" from "the state could not be read" by that alone.
    #[tokio::test]
    async fn a_missing_state_is_not_found_at_the_root_and_a_refused_store_is_not() {
        // No state directory at all, an empty store, and a store with another VM in the
        // missing VM's bucket: no state.
        let dir = tempfile::tempdir().unwrap();
        let nowhere = StateManager::new(dir.path().join("never-made"));
        assert!(not_found_at_root(
            &nowhere.load_state("vm-absent").await.unwrap_err()
        ));
        let manager = StateManager::new(dir.path().to_path_buf());
        manager.init().await.unwrap();
        assert!(not_found_at_root(
            &manager.load_state("vm-absent").await.unwrap_err()
        ));
        let neighbour = (0..)
            .map(|n| format!("vm-neighbour-{n}"))
            .find(|id| bucket_of(id) == bucket_of("vm-absent"))
            .unwrap();
        manager
            .save_state(&named_state(&neighbour, "neighbour"))
            .await
            .unwrap();
        assert!(manager.vm_bucket("vm-absent").is_dir());
        assert!(not_found_at_root(
            &manager.load_state("vm-absent").await.unwrap_err()
        ));

        // A state that is there and does not parse: an error, not "no state".
        std::fs::create_dir_all(manager.vm_bucket("vm-damaged")).unwrap();
        std::fs::write(manager.state_file("vm-damaged"), "{ not a state").unwrap();
        assert!(!not_found_at_root(
            &manager.load_state("vm-damaged").await.unwrap_err()
        ));

        // A store this build refuses (another layout's marker), and one whose marker cannot
        // be read: an error for every VM, missing or not.
        let other = tempfile::tempdir().unwrap();
        std::fs::write(other.path().join(LAYOUT_FILE), "5\n").unwrap();
        let refused = StateManager::new(other.path().to_path_buf())
            .load_state("vm-absent")
            .await
            .unwrap_err();
        assert!(!not_found_at_root(&refused), "{refused:#}");
        let unreadable = tempfile::tempdir().unwrap();
        std::fs::create_dir(unreadable.path().join(LAYOUT_FILE)).unwrap();
        let refused = StateManager::new(unreadable.path().to_path_buf())
            .load_state("vm-absent")
            .await
            .unwrap_err();
        assert!(!not_found_at_root(&refused), "{refused:#}");
    }

    fn named_state(vm_id: &str, name: &str) -> VmState {
        let mut state = VmState::new(vm_id.to_string(), "alpine:latest".to_string(), 1, 512);
        state.name = Some(name.to_string());
        state
    }

    /// Write a state file as it is, bypassing `save_state`, which records the start time
    /// of whatever process is at the PID now.
    /// A state directory as a caller of the sweep (`crate::sweep::testing`): states of
    /// dead and of live processes, and what a claim does about sweeping.
    struct StatesOfADirectory {
        dir: tempfile::TempDir,
        manager: StateManager,
    }

    impl StatesOfADirectory {
        /// Write the state of a VM owned by `pid`, and return its file.
        fn state_of(&self, vm_id: &str, pid: u32) -> PathBuf {
            let mut state = VmState::new(vm_id.to_string(), "alpine:latest".to_string(), 1, 512);
            state.pid = Some(pid);
            state.pid_start_time = process_start_time(pid);
            write_state_file(self.dir.path(), &state);
            self.manager.state_file(vm_id)
        }
    }

    impl crate::sweep::testing::Caller for StatesOfADirectory {
        const SWEEP: &'static Sweep = &crate::sweep::STATE;

        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let manager = StateManager::new(dir.path().to_path_buf());
            std::fs::create_dir_all(dir.path().join(VMS_DIR)).unwrap();
            Self { dir, manager }
        }

        fn abandon(&self, n: usize) -> PathBuf {
            // No process has a pid this high.
            self.state_of(&format!("vm-dead-{n}"), 4_000_000_000 + n as u32)
        }

        fn live(&self, n: usize) -> (PathBuf, Box<dyn std::any::Any>) {
            (
                self.state_of(&format!("vm-live-{n}"), std::process::id()),
                Box::new(()),
            )
        }

        fn start(&self, every: std::time::Duration) {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(self.manager.maybe_sweep_every(every));
        }

        fn with_place<R>(&self, f: impl FnOnce(&crate::sweep::Place) -> R) -> R {
            self.manager.with_sweep_place(|place| Ok(f(place))).unwrap()
        }

        fn listed(&self) -> Vec<PathBuf> {
            let vms = self.dir.path().join(VMS_DIR);
            let mut dirs = vec![vms.clone()];
            dirs.extend(
                std::fs::read_dir(&vms)
                    .unwrap()
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| path.is_dir()),
            );
            dirs
        }
    }

    crate::sweep::testing::caller_matrix!(StatesOfADirectory);

    fn write_state_file(dir: &Path, state: &VmState) {
        let path = StateManager::new(dir.to_path_buf()).state_file(&state.vm_id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, serde_json::to_string(state).unwrap()).unwrap();
    }

    /// The tokens in `name`'s slot, as file names.
    fn tokens_of(manager: &StateManager, name: &str) -> Vec<String> {
        let mut tokens: Vec<String> = std::fs::read_dir(manager.name_slot(name))
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.file_name().into_string().unwrap())
                    .collect()
            })
            .unwrap_or_default();
        tokens.sort();
        tokens
    }

    /// Put a token in `name`'s slot as a claimer with this identity would have left it:
    /// `content` is what it had written when it was killed.
    fn plant_token(manager: &StateManager, name: &str, token: &NameToken, content: &[u8]) {
        let slot = manager.name_slot(name);
        std::fs::create_dir_all(&slot).unwrap();
        std::fs::write(slot.join(token.file_name()), content).unwrap();
    }

    /// An identity no running process has: a PID above the kernel's PID_MAX_LIMIT.
    fn dead_token(vm_id: &str) -> NameToken {
        NameToken {
            pid: 4_000_000_000,
            start: 1,
            vm_id: vm_id.to_string(),
        }
    }

    /// The bucket of a key is the first byte of its SHA-256 as two hex digits, in every
    /// process and every build. A hasher keyed per process would send two fcvm processes to two directories
    /// for one VM.
    #[test]
    fn a_key_has_one_bucket_in_every_process() {
        for (key, bucket) in [
            ("vm-1", "2d"),
            ("vm-0123456789abcdef0123456789abcdef", "ae"),
            ("web", "4b"),
            ("4242", "03"),
            ("", "e3"),
        ] {
            assert_eq!(bucket_of(key), bucket, "bucket of {key:?}");
        }
        let manager = StateManager::new(PathBuf::from("/s"));
        assert_eq!(
            manager.state_file("vm-1"),
            PathBuf::from("/s/vms/2d/vm-1.json")
        );
        assert_eq!(
            manager.lock_file("vm-1"),
            PathBuf::from("/s/vms/2d/vm-1.json.lock")
        );
        assert_eq!(
            manager.pid_entry(4242, "vm-1"),
            PathBuf::from("/s/pids/03/4242.vm-1")
        );
        assert_eq!(
            manager.name_slot("web"),
            PathBuf::from(
                "/s/names/4b/4b5e57f6eb2f42b9039b3d1e13929295f231749c510cbe341cd68036d9af97e2"
            )
        );
    }

    /// A token's file name is its owner's identity, whatever its content.
    #[test]
    fn a_token_is_read_from_its_file_name() {
        let token = NameToken {
            pid: 71,
            start: 9_000_000_001,
            vm_id: "vm-a.b".to_string(),
        };
        assert_eq!(token.file_name(), "71.9000000001.vm-a.b");
        assert_eq!(NameToken::parse(&token.file_name()), Some(token));
        for not_a_token in [
            "",
            "71",
            "71.9",
            "71.9.",
            "x.9.vm",
            "71.y.vm",
            ".claim.71.9.vm",
        ] {
            assert_eq!(NameToken::parse(not_a_token), None, "{not_a_token:?}");
        }
    }

    #[tokio::test]
    async fn a_live_vm_keeps_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let manager = StateManager::new(dir.path().to_path_buf());
        let mut first = named_state("vm-first", "slot-3");
        manager.claim_name(&mut first).await.unwrap();
        assert_eq!(first.pid, Some(std::process::id()));

        let mut second = named_state("vm-second", "slot-3");
        let error = format!("{:#}", manager.claim_name(&mut second).await.unwrap_err());
        assert!(
            error.contains("'slot-3'")
                && error.contains(&format!("pid {}", std::process::id()))
                && error.contains("vm-first"),
            "the refusal must name the live VM and its pid: {error}"
        );
        assert!(
            !manager.state_file("vm-second").exists(),
            "a refused claim must write no state"
        );
        assert_eq!(
            tokens_of(&manager, "slot-3"),
            vec![format!(
                "{}.{}.vm-first",
                std::process::id(),
                first.pid_start_time.unwrap()
            )],
            "a refused claim must leave the holder's token alone"
        );
        let bucket = manager.name_slot("slot-3");
        let left: Vec<_> = std::fs::read_dir(bucket.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().into_string().unwrap())
            .filter(|name| name.starts_with(CLAIM_PREFIX))
            .collect();
        assert!(left.is_empty(), "a refused claim left {left:?}");
        let mut other = named_state("vm-other", "slot-4");
        manager.claim_name(&mut other).await.unwrap();
    }

    /// Two data directories on one host share its 127.0.0.0/8: a VM of one must not be
    /// handed the loopback address a VM of the other holds (#1882). Before the lease each
    /// manager saw only its own state files, and both returned 127.0.0.2.
    #[tokio::test]
    async fn two_data_directories_get_different_loopback_addresses() {
        let (first_dir, second_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let first_manager = StateManager::new(first_dir.path().to_path_buf());
        let second_manager = StateManager::new(second_dir.path().to_path_buf());
        let mut first = named_state("vm-data-dir-a", "dir-a");
        let mut second = named_state("vm-data-dir-b", "dir-b");
        let first_ip = first_manager.allocate_loopback_ip(&mut first).unwrap();
        let second_ip = second_manager.allocate_loopback_ip(&mut second).unwrap();
        assert_ne!(
            first_ip, second_ip,
            "a VM in another data directory was handed the loopback address {first_ip} a \
             running VM holds"
        );
        first_manager.delete_state("vm-data-dir-a").await.unwrap();
        second_manager.delete_state("vm-data-dir-b").await.unwrap();
    }

    /// Several VMs of one process (`fcvm serve`, the library API) share a PID. Claiming
    /// one must not delete another's state, which holds its name and its loopback IP.
    #[tokio::test]
    async fn vms_of_one_process_keep_their_names_and_loopback_ips() {
        let dir = tempfile::tempdir().unwrap();
        let manager = StateManager::new(dir.path().to_path_buf());
        let mut first = named_state("vm-first", "slot-1");
        manager.claim_name(&mut first).await.unwrap();
        let first_ip = manager.allocate_loopback_ip(&mut first).unwrap();
        let mut second = named_state("vm-second", "slot-2");
        manager.claim_name(&mut second).await.unwrap();
        let second_ip = manager.allocate_loopback_ip(&mut second).unwrap();

        assert_ne!(first_ip, second_ip);
        assert_eq!(
            manager
                .load_state("vm-first")
                .await
                .unwrap()
                .name
                .as_deref(),
            Some("slot-1"),
            "claiming slot-2 deleted slot-1's state"
        );
        let mut again = named_state("vm-again", "slot-1");
        assert!(manager.claim_name(&mut again).await.is_err());
    }

    /// A VM whose process exited, or whose PID now belongs to another process, does not
    /// hold its name, and its state is removed so a lookup by name finds one VM. Each holder
    /// claims the name the way a launch does; its token is then renamed to the identity of
    /// a process that is gone, which is what the slot holds once its owner has died, and the
    /// next claim takes the name from it.
    #[tokio::test]
    async fn an_exited_vm_frees_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let manager = StateManager::new(dir.path().to_path_buf());
        type MakeStale = fn(&mut NameToken);
        let cases: [(&str, MakeStale); 2] = [
            // Above the kernel's PID_MAX_LIMIT (4194304), so no process has it.
            ("vm-exited", |token| token.pid = 4_000_000_000),
            ("vm-replaced", |token| token.start += 1),
        ];
        for (vm_id, make_stale) in cases {
            let mut holder = named_state(vm_id, "slot-3");
            manager.claim_name(&mut holder).await.unwrap();
            let live = NameToken {
                pid: holder.pid.unwrap(),
                start: holder.pid_start_time.unwrap(),
                vm_id: vm_id.to_string(),
            };
            let mut stale = live.clone();
            make_stale(&mut stale);
            let slot = manager.name_slot("slot-3");
            std::fs::rename(slot.join(live.file_name()), slot.join(stale.file_name())).unwrap();
            holder.pid = Some(stale.pid);
            holder.pid_start_time = Some(stale.start);
            write_state_file(dir.path(), &holder);
        }

        let mut new = named_state("vm-new", "slot-3");
        manager.claim_name(&mut new).await.unwrap();
        let named: Vec<String> = manager
            .list_vms()
            .await
            .unwrap()
            .into_iter()
            .filter(|vm| vm.name.as_deref() == Some("slot-3"))
            .map(|vm| vm.vm_id)
            .collect();
        assert_eq!(named, vec!["vm-new".to_string()]);
        assert_eq!(
            manager.load_state_by_name("slot-3").await.unwrap().vm_id,
            "vm-new"
        );
        assert_eq!(tokens_of(&manager, "slot-3").len(), 1);
    }

    /// A dead holder's token frees its name whatever the state under its vm_id says of a
    /// process: here that state records no PID at all. The token is what names the holder
    /// that is gone; a state with no PID names no process and is no live owner, so the claim
    /// deletes it with the name and publishes the new holder.
    #[tokio::test]
    async fn a_dead_holders_state_with_no_pid_goes_with_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let manager = StateManager::new(dir.path().to_path_buf());
        let mut old = named_state("vm-no-pid", "slot-5");
        old.pid = None;
        old.pid_start_time = None;
        write_state_file(dir.path(), &old);
        plant_token(&manager, "slot-5", &dead_token("vm-no-pid"), b"");
        assert!(manager.state_file("vm-no-pid").exists());

        let mut new = named_state("vm-new", "slot-5");
        manager.claim_name(&mut new).await.unwrap();
        assert!(
            !manager.state_file("vm-no-pid").exists(),
            "the dead holder's state outlived its name"
        );
        let listed: Vec<String> = manager
            .list_vms()
            .await
            .unwrap()
            .into_iter()
            .map(|vm| vm.vm_id)
            .collect();
        assert_eq!(listed, vec!["vm-new".to_string()]);
        let me = std::process::id();
        let holder = NameToken {
            pid: me,
            start: process_start_time(me).unwrap(),
            vm_id: "vm-new".to_string(),
        };
        assert_eq!(tokens_of(&manager, "slot-5"), vec![holder.file_name()]);
    }

    /// A claimer killed between creating its token and writing it leaves an empty file.
    /// Its file name still says who owned it, so the slot is not wedged: a dead owner's is
    /// taken over, a live owner's keeps the name, and neither needs the content.
    #[tokio::test]
    async fn a_token_left_empty_by_a_kill_still_names_its_owner() {
        let dir = tempfile::tempdir().unwrap();
        let manager = StateManager::new(dir.path().to_path_buf());
        plant_token(&manager, "torn", &dead_token("vm-killed"), b"");
        let mut next = named_state("vm-next", "torn");
        manager.claim_name(&mut next).await.unwrap();
        assert_eq!(
            tokens_of(&manager, "torn"),
            vec![format!(
                "{}.{}.vm-next",
                std::process::id(),
                next.pid_start_time.unwrap()
            )]
        );

        let live = NameToken {
            pid: std::process::id(),
            start: process_start_time(std::process::id()).unwrap(),
            vm_id: "vm-writing".to_string(),
        };
        plant_token(&manager, "being-written", &live, b"{\"name\":");
        let mut late = named_state("vm-late", "being-written");
        let error = format!("{:#}", manager.claim_name(&mut late).await.unwrap_err());
        assert!(
            error.contains("vm-writing") && error.contains(&format!("pid {}", live.pid)),
            "{error}"
        );
    }

    /// The steps of a claim a SIGKILL can land after (`claim_holder_child`): the claim
    /// directory and its token built, the name held, the state written.
    const CLAIM_STEPS: [&str; 3] = ["built", "held", "claimed"];

    /// Not a test of its own: the child `a_claim_holder_killed_at_any_step_blocks_nothing`
    /// runs. With `FCVM_TEST_CLAIM_HOLDER_DIR` set it claims the name `held` in that
    /// directory, stops at step `FCVM_TEST_CLAIM_HOLDER_STEP`, prints `READY <ip>` and waits
    /// to be killed; without it, it returns at once.
    #[tokio::test]
    async fn claim_holder_child() {
        let Ok(dir) = std::env::var("FCVM_TEST_CLAIM_HOLDER_DIR") else {
            return;
        };
        let step = std::env::var("FCVM_TEST_CLAIM_HOLDER_STEP").unwrap();
        assert!(
            lease_prefix().starts_with("fcvm-test-"),
            "the holder's leases are not in the test's private namespace"
        );
        let ready = |ip: &str| {
            use std::io::Write;
            println!("READY {ip}");
            std::io::stdout().flush().unwrap();
            std::thread::sleep(std::time::Duration::from_secs(600));
        };
        let manager = StateManager::new(PathBuf::from(dir));
        // The address is leased first, by an unnamed VM of the same process, so the holder
        // holds a lease at every step it can be killed at.
        let mut lease = VmState::new("vm-lease".to_string(), "alpine:latest".to_string(), 1, 512);
        let ip = manager.allocate_loopback_ip(&mut lease).unwrap();
        let mut holder = named_state("vm-killed", "held");
        manager
            .claim_name_with_hooks(
                &mut holder,
                || {
                    if step == "built" {
                        ready(&ip)
                    }
                },
                || {
                    if step == "held" {
                        ready(&ip)
                    }
                },
            )
            .await
            .unwrap();
        ready(&ip);
    }

    /// A process SIGKILLed after each step of a claim, holding a leased loopback address,
    /// leaves nothing that blocks: the next claim of its name does not wait and succeeds,
    /// the killed VM's state is gone, its address can be leased again, and after a sweep
    /// nothing of it is left among the names.
    ///
    /// The holder and this test lease in a namespace of their own (a lease prefix named
    /// after this process), so between the kill and the re-lease no other test on the host
    /// can take the address: they contend only with each other, on one real socket.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_claim_holder_killed_at_any_step_blocks_nothing() {
        use std::io::BufRead;
        let private = format!("fcvm-test-{}-loopback-", std::process::id());
        *TEST_LEASE_PREFIX
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(private.clone());
        assert_eq!(
            lease_prefix(),
            private,
            "this test's leases are not private"
        );
        for step in CLAIM_STEPS {
            let dir = tempfile::tempdir().unwrap();
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "state::manager::tests::claim_holder_child",
                    "--nocapture",
                ])
                .env("FCVM_TEST_LEASE_PREFIX", &private)
                .env("FCVM_TEST_CLAIM_HOLDER_DIR", dir.path())
                .env("FCVM_TEST_CLAIM_HOLDER_STEP", step)
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let mut lines = std::io::BufReader::new(child.stdout.take().unwrap()).lines();
            let held_ip = loop {
                let line = lines
                    .next()
                    .unwrap_or_else(|| panic!("the holder exited before step {step}"))
                    .unwrap();
                if let Some(ip) = line.strip_prefix("READY ") {
                    break ip.to_string();
                }
            };
            child.kill().unwrap();
            child.wait().unwrap();

            let manager = StateManager::new(dir.path().to_path_buf());
            let mut next = named_state("vm-next", "held");
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                manager.claim_name(&mut next),
            )
            .await
            .unwrap_or_else(|_| panic!("a holder killed at step {step} still blocks the claim"))
            .unwrap_or_else(|error| {
                panic!("a holder killed at step {step} still holds the name: {error:#}")
            });
            assert!(
                manager.load_state("vm-killed").await.is_err(),
                "the state of the holder killed at step {step} was kept beside the new VM"
            );
            // What the dead claimer built and did not rename goes with the sweep.
            manager.cleanup_stale_state().await;
            let bucket = manager.name_slot("held");
            let mut left: Vec<String> = std::fs::read_dir(bucket.parent().unwrap())
                .unwrap()
                .flatten()
                .map(|entry| entry.file_name().into_string().unwrap())
                .collect();
            left.sort();
            assert_eq!(
                left,
                vec![slot_name("held")],
                "a holder killed at step {step} left something among the names"
            );
            assert_eq!(
                tokens_of(&manager, "held"),
                vec![format!(
                    "{}.{}.vm-next",
                    std::process::id(),
                    next.pid_start_time.unwrap()
                )],
                "after a holder killed at step {step}"
            );
            // The same vm_id starts its search at the same address, so it is handed the
            // killed holder's address exactly when that lease is free.
            let mut again =
                VmState::new("vm-lease".to_string(), "alpine:latest".to_string(), 1, 512);
            assert_eq!(
                manager.allocate_loopback_ip(&mut again).unwrap(),
                held_ip,
                "the address of the holder killed at step {step} is still leased"
            );
            manager.delete_state("vm-lease").await.unwrap();
            manager.delete_state("vm-next").await.unwrap();
            assert!(
                !manager.name_slot("held").exists(),
                "deleting the last holder left its slot"
            );
        }
    }

    /// The listing of state files fails when it cannot look, so a test that checks the store
    /// for what a VM left cannot pass on a bucket it could not read. A store with no `vms/`,
    /// or an empty one, lists nothing and is no error.
    #[test]
    fn listing_state_files_fails_when_a_bucket_cannot_be_listed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let manager = StateManager::new(dir.path().to_path_buf());
        assert!(
            manager.state_files().unwrap().is_empty(),
            "a store with no vms/"
        );
        std::fs::create_dir(dir.path().join(VMS_DIR)).unwrap();
        assert!(manager.state_files().unwrap().is_empty(), "an empty vms/");
        write_state_file(dir.path(), &named_state("vm-listed", "listed"));
        assert_eq!(
            manager.state_files().unwrap(),
            vec![manager.state_file("vm-listed")]
        );

        let bucket = manager.vm_bucket("vm-listed");
        let unreadable = if nix::unistd::geteuid().is_root() {
            // Root lists a directory whatever its mode, so the bucket is replaced by a file
            // of its name, which cannot be listed.
            std::fs::remove_dir_all(&bucket).unwrap();
            std::fs::write(&bucket, b"").unwrap();
            "a bucket that is a file (run as root)"
        } else {
            std::fs::set_permissions(&bucket, std::fs::Permissions::from_mode(0o000)).unwrap();
            "a bucket of mode 000 (run as a user other than root)"
        };
        let listed = manager.state_files();
        if bucket.is_dir() {
            // So the temporary directory can be removed.
            std::fs::set_permissions(&bucket, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let Err(error) = listed else {
            panic!("listed a store with {unreadable} without an error");
        };
        assert!(
            format!("{error:#}").contains(&bucket.display().to_string()),
            "the error does not name the bucket: {error:#}"
        );
    }

    /// Wakes the thread that polls a future by hand (`poll_then_drop`).
    struct Woken(std::sync::Mutex<bool>, std::sync::Condvar);

    impl std::task::Wake for Woken {
        fn wake(self: std::sync::Arc<Self>) {
            *self.0.lock().unwrap() = true;
            self.1.notify_all();
        }
    }

    /// Poll `future` up to `polls` times, each poll after the await it stopped at has woken
    /// it, then drop it. Its output when it completed within those polls. Each poll takes it
    /// past every await that is ready, so after `n` polls it is stopped at its `n`th await
    /// that was not.
    fn poll_then_drop<F: std::future::Future>(future: F, polls: usize) -> Option<F::Output> {
        let woken = std::sync::Arc::new(Woken(
            std::sync::Mutex::new(false),
            std::sync::Condvar::new(),
        ));
        let waker = std::task::Waker::from(woken.clone());
        let mut context = std::task::Context::from_waker(&waker);
        let mut future = std::pin::pin!(future);
        for poll in 0..polls {
            if poll > 0 {
                let flag = woken.0.lock().unwrap();
                let (mut flag, wait) = woken
                    .1
                    .wait_timeout_while(flag, std::time::Duration::from_secs(10), |woken| !*woken)
                    .unwrap();
                assert!(!wait.timed_out(), "not woken within 10 s of poll {poll}");
                *flag = false;
            }
            if let std::task::Poll::Ready(output) =
                std::future::Future::poll(future.as_mut(), &mut context)
            {
                return Some(output);
            }
        }
        None
    }

    /// A claim aborted or dropped before its state is published leaves nothing of itself,
    /// so this process can claim the name again at once under another vm_id.
    ///
    /// Covers both halves of `ClaimUndo`:
    /// 1. Unwinding at `before_rename` (claim directory created, not yet renamed) and at
    ///    `after_rename` (token renamed into the slot, state not yet written) leaves no
    ///    claim directory, token, empty slot, state file, or PID index entry.
    /// 2. Polling `claim_name` with a dead holder completes on its first poll (zero awaits
    ///    between creating the claim directory and publishing state); if any future change
    ///    adds an await, dropping after each poll must also leave nothing behind.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_claim_dropped_at_any_await_leaves_nothing_of_it() {
        let me = std::process::id();
        let assert_clean_and_reclaimable = |manager: &StateManager, label: &str| {
            let bucket = manager.name_slot("dropped").parent().unwrap().to_path_buf();
            let claims: Vec<String> = std::fs::read_dir(&bucket)
                .unwrap()
                .flatten()
                .map(|entry| entry.file_name().into_string().unwrap())
                .filter(|name| name.starts_with(CLAIM_PREFIX))
                .collect();
            assert!(
                claims.is_empty(),
                "a claim {label} left its claim directory: {claims:?}"
            );
            let tokens = tokens_of(manager, "dropped");
            assert!(
                !tokens.iter().any(|token| token.ends_with(".vm-dropped")),
                "a claim {label} left its token: {tokens:?}"
            );
            assert!(
                !manager.state_file("vm-dropped").exists()
                    && !manager.pid_entry(me, "vm-dropped").exists(),
                "a claim {label} left a state or a PID index entry"
            );
        };

        // Exercise ClaimUndo::drop at both seams (pre-rename claim dir and post-rename token).
        for seam in ["before_rename", "after_rename"] {
            let dir = tempfile::tempdir().unwrap();
            let manager = StateManager::new(dir.path().to_path_buf());
            let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut vm = named_state("vm-dropped", "dropped");
                let _ = poll_then_drop(
                    manager.claim_name_with_hooks(
                        &mut vm,
                        || {
                            if seam == "before_rename" {
                                panic!("abort at {seam}");
                            }
                        },
                        || {
                            if seam == "after_rename" {
                                panic!("abort at {seam}");
                            }
                        },
                    ),
                    1,
                );
            }));
            assert!(unwind.is_err(), "expected unwind at {seam}");
            assert_clean_and_reclaimable(&manager, &format!("aborted at {seam}"));
            assert!(
                !manager.name_slot("dropped").exists(),
                "a claim aborted at {seam} left an empty slot"
            );
            let mut next = named_state("vm-next", "dropped");
            manager
                .claim_name(&mut next)
                .await
                .unwrap_or_else(|error| panic!("after a claim aborted at {seam}: {error:#}"));
            manager.delete_state("vm-next").await.unwrap();
        }

        // Poll-and-drop across any await points (with a dead holder in the slot).
        for polls in 1..=32 {
            let dir = tempfile::tempdir().unwrap();
            let manager = StateManager::new(dir.path().to_path_buf());
            let dead_holder = dead_token("vm-dead");
            let mut dead = named_state("vm-dead", "dropped");
            dead.pid = Some(dead_holder.pid);
            dead.pid_start_time = Some(dead_holder.start);
            write_state_file(dir.path(), &dead);
            plant_token(&manager, "dropped", &dead_holder, b"");

            let mut vm = named_state("vm-dropped", "dropped");
            if let Some(claimed) = poll_then_drop(manager.claim_name(&mut vm), polls) {
                claimed.unwrap();
                assert_eq!(
                    polls, 1,
                    "rename_claim_onto_slot + write_state are synchronous and must complete on the first poll"
                );
                assert_eq!(
                    tokens_of(&manager, "dropped"),
                    vec![format!("{me}.{}.vm-dropped", vm.pid_start_time.unwrap())]
                );
                let mut other = named_state("vm-other", "dropped");
                assert!(
                    manager.claim_name(&mut other).await.is_err(),
                    "a claim that completed lost its name"
                );
                return;
            }

            assert_clean_and_reclaimable(&manager, &format!("dropped after {polls} polls"));
            let mut next = named_state("vm-next", "dropped");
            manager.claim_name(&mut next).await.unwrap_or_else(|error| {
                panic!("after a claim dropped after {polls} polls: {error:#}")
            });
            manager.delete_state("vm-next").await.unwrap();
        }
        panic!("the claim did not complete within 32 polls");
    }

    /// One claim running inside another's window, at each seam.
    fn claim_on_a_thread(
        state_dir: PathBuf,
        vm_id: &'static str,
        name: &'static str,
    ) -> std::thread::JoinHandle<Result<()>> {
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let mut state = named_state(vm_id, name);
                    StateManager::new(state_dir).claim_name(&mut state).await
                })
        })
    }

    /// Two claims of one name at once, the second run to its end inside the first's window
    /// at each seam. Before the first's rename the second takes the name and the first is
    /// refused; after it the first has the name and the second is refused. Exactly one
    /// succeeds either way, and no lock decides it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn of_two_concurrent_claims_of_one_name_exactly_one_wins() {
        // The second claim runs between the first's token and its rename.
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().to_path_buf();
        let manager = StateManager::new(state_dir.clone());
        let mut first = named_state("vm-first", "slot-3");
        let mut second = None;
        let first_result = manager
            .claim_name_before_rename(&mut first, || {
                second = Some(claim_on_a_thread(state_dir, "vm-second", "slot-3").join());
            })
            .await;
        second
            .unwrap()
            .unwrap()
            .expect("the claim that renamed first must have the name");
        let error = format!("{:#}", first_result.unwrap_err());
        assert!(error.contains("vm-second"), "{error}");
        assert_eq!(tokens_of(&manager, "slot-3").len(), 1);
        assert!(
            !manager.state_file("vm-first").exists(),
            "the refused claim wrote a state"
        );
        assert_eq!(
            manager.load_state_by_name("slot-3").await.unwrap().vm_id,
            "vm-second"
        );

        // The second claim runs between the first's rename and its state write.
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().to_path_buf();
        let manager = StateManager::new(state_dir.clone());
        let mut first = named_state("vm-first", "slot-3");
        let mut second = None;
        manager
            .claim_name_with_hooks(
                &mut first,
                || {},
                || {
                    second = Some(claim_on_a_thread(state_dir, "vm-second", "slot-3").join());
                },
            )
            .await
            .expect("the claim that renamed first must have the name");
        let error = format!("{:#}", second.unwrap().unwrap().unwrap_err());
        assert!(error.contains("vm-first"), "{error}");
        assert_eq!(tokens_of(&manager, "slot-3").len(), 1);
        assert_eq!(
            manager.load_state_by_name("slot-3").await.unwrap().vm_id,
            "vm-first"
        );
    }

    /// Many claims of one name released together: exactly one has it. Run on a free name
    /// and on one whose holder is dead, where every claimer also removes the dead token.
    #[test]
    fn of_many_claims_released_together_exactly_one_wins() {
        const CLAIMERS: usize = 16;
        for dead_holder in [false, true] {
            for round in 0..20 {
                let dir = tempfile::tempdir().unwrap();
                let manager = StateManager::new(dir.path().to_path_buf());
                if dead_holder {
                    let mut gone = named_state("vm-gone", "contested");
                    let token = dead_token("vm-gone");
                    gone.pid = Some(token.pid);
                    gone.pid_start_time = Some(token.start);
                    write_state_file(dir.path(), &gone);
                    plant_token(&manager, "contested", &token, b"{}");
                }
                let barrier = std::sync::Arc::new(std::sync::Barrier::new(CLAIMERS));
                let claimers: Vec<_> = (0..CLAIMERS)
                    .map(|n| {
                        let (barrier, state_dir) = (barrier.clone(), dir.path().to_path_buf());
                        std::thread::spawn(move || {
                            let runtime = tokio::runtime::Builder::new_current_thread()
                                .enable_all()
                                .build()
                                .unwrap();
                            let mut state = named_state(&format!("vm-{n}"), "contested");
                            barrier.wait();
                            runtime
                                .block_on(StateManager::new(state_dir).claim_name(&mut state))
                                .map(|()| state.vm_id)
                        })
                    })
                    .collect();
                let results: Vec<_> = claimers
                    .into_iter()
                    .map(|claimer| claimer.join().unwrap())
                    .collect();
                let winners: Vec<&String> = results.iter().flatten().collect();
                assert_eq!(
                    winners.len(),
                    1,
                    "round {round}, dead holder {dead_holder}: {results:?}"
                );
                for refused in results.iter().filter_map(|result| result.as_ref().err()) {
                    let error = format!("{refused:#}");
                    assert!(
                        error.contains(winners[0].as_str()),
                        "a refused claim must name the VM that has the name: {error}"
                    );
                }
                let tokens = tokens_of(&manager, "contested");
                assert_eq!(tokens.len(), 1, "{tokens:?}");
                assert!(
                    tokens[0].ends_with(&format!(".{}", winners[0])),
                    "{tokens:?}"
                );
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let named: Vec<String> = runtime
                    .block_on(manager.list_vms())
                    .unwrap()
                    .into_iter()
                    .filter(|vm| vm.name.as_deref() == Some("contested"))
                    .map(|vm| vm.vm_id)
                    .collect();
                assert_eq!(&named, &[winners[0].clone()]);
            }
        }
    }

    /// Deleting a VM gives its name back while another claim of that name runs: the slot
    /// ends holding the new claimer's token and nothing else, or nothing at all when the
    /// claim was refused because the old holder was still there.
    #[test]
    fn a_delete_racing_a_claim_of_its_name_leaves_one_holder_or_none() {
        for round in 0..50 {
            let dir = tempfile::tempdir().unwrap();
            let state_dir = dir.path().to_path_buf();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let manager = StateManager::new(state_dir.clone());
            let mut old = named_state("vm-old", "moving");
            runtime.block_on(manager.claim_name(&mut old)).unwrap();
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let claimer = {
                let (barrier, state_dir) = (barrier.clone(), state_dir.clone());
                std::thread::spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap();
                    let mut new = named_state("vm-new", "moving");
                    barrier.wait();
                    runtime.block_on(StateManager::new(state_dir).claim_name(&mut new))
                })
            };
            barrier.wait();
            runtime.block_on(manager.delete_state("vm-old")).unwrap();
            let claimed = claimer.join().unwrap();
            let tokens = tokens_of(&manager, "moving");
            match claimed {
                Ok(()) => {
                    assert_eq!(tokens.len(), 1, "round {round}: {tokens:?}");
                    assert!(tokens[0].ends_with(".vm-new"), "round {round}: {tokens:?}");
                }
                Err(error) => {
                    let error = format!("{error:#}");
                    assert!(error.contains("vm-old"), "round {round}: {error}");
                    assert!(tokens.is_empty(), "round {round}: {tokens:?}");
                }
            }
            assert!(
                runtime.block_on(manager.load_state("vm-old")).is_err(),
                "round {round}: the deleted state is back"
            );
        }
    }

    /// The claim takes no file lock for the name: a flock is granted per kernel, and a store
    /// mapped into guests through fuse-pipe is written from several. With every flock of the
    /// thread refused, a claim takes a free name, a dead holder's name and not a live one's,
    /// and a release and a sweep of the names do their work.
    #[test]
    fn a_claim_takes_no_lock_for_the_name() {
        let dir = tempfile::tempdir().unwrap();
        let manager = StateManager::new(dir.path().to_path_buf());
        let bucket = manager
            .bucket_to_write(NAMES_DIR, &bucket_of("held"))
            .unwrap();
        let me = std::process::id();
        let token = |pid: u32, vm_id: &str| NameToken {
            pid,
            start: process_start_time(pid).unwrap_or(1),
            vm_id: vm_id.to_string(),
        };
        let claim = |token: &NameToken| {
            let claim = format!("{CLAIM_PREFIX}{}", token.file_name());
            manager.rename_claim_onto_slot(
                "held",
                token,
                &bucket,
                &claim,
                &slot_name("held"),
                || {},
            )
        };
        std::thread::scope(|scope| {
            scope.spawn(|| {
                forbid_with_eperm(&[libc::SYS_flock]);
                let file = std::fs::File::open(dir.path()).unwrap();
                assert!(Flock::lock(file, FlockArg::LockShared).is_err(), "control");

                // No process has this PID.
                claim(&token(4_000_000_000, "vm-dead")).unwrap();
                claim(&token(me, "vm-live")).unwrap();
                claim(&token(me, "vm-late")).unwrap_err();
                assert_eq!(tokens_of(&manager, "held").len(), 1);
                manager.release_name(&named_state("vm-live", "held"));
                assert_eq!(tokens_of(&manager, "held"), Vec::<String>::new());
                claim(&token(4_000_000_000, "vm-dead")).unwrap();
                manager.sweep_name_index();
                assert!(!manager.name_slot("held").exists());
            });
        });
    }

    /// A store written by the layout before this one, with a VM of it still running, is
    /// refused by every command: that VM's fcvm keeps writing the old paths, so this build
    /// would neither see its state nor keep its name. The refusal names the VM and its
    /// PID. With no such VM running, what the old layout left is removed.
    #[tokio::test]
    async fn a_store_with_running_vms_of_the_old_layout_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let me = std::process::id();
        let mut running = named_state("vm-old-running", "old-web");
        running.pid = Some(me);
        running.pid_start_time = process_start_time(me);
        let mut exited = named_state("vm-old-exited", "old-db");
        exited.pid = Some(4_000_000_000);
        exited.pid_start_time = Some(1);
        for state in [&running, &exited] {
            std::fs::write(
                dir.path().join(format!("{}.json", state.vm_id)),
                serde_json::to_string(state).unwrap(),
            )
            .unwrap();
            std::fs::write(dir.path().join(format!("{}.json.lock", state.vm_id)), "").unwrap();
        }
        std::fs::write(dir.path().join("names.lock"), "").unwrap();
        std::fs::create_dir(dir.path().join("name")).unwrap();
        std::fs::write(dir.path().join("name").join("abc.json"), "{}").unwrap();
        std::fs::create_dir(dir.path().join("pid")).unwrap();

        let refusals = [
            format!(
                "{:#}",
                StateManager::new(dir.path().to_path_buf())
                    .list_vms()
                    .await
                    .unwrap_err()
            ),
            format!(
                "{:#}",
                StateManager::new(dir.path().to_path_buf())
                    .init()
                    .await
                    .unwrap_err()
            ),
            format!(
                "{:#}",
                StateManager::new(dir.path().to_path_buf())
                    .claim_name(&mut named_state("vm-new", "new"))
                    .await
                    .unwrap_err()
            ),
            format!(
                "{:#}",
                StateManager::new(dir.path().to_path_buf())
                    .load_state_by_pid(me)
                    .await
                    .unwrap_err()
            ),
        ];
        for refusal in &refusals {
            assert!(
                refusal.contains("'old-web'")
                    && refusal.contains(&format!("pid {me}"))
                    && refusal.contains("older fcvm")
                    && !refusal.contains("old-db"),
                "{refusal}"
            );
        }
        assert!(
            dir.path().join("vm-old-running.json").exists() && dir.path().join("name").exists(),
            "a refused store must be left as it was"
        );

        // The running VM is stopped with the binary that started it, which removes its
        // state; here only its file goes.
        std::fs::remove_file(dir.path().join("vm-old-running.json")).unwrap();
        // A reader lists nothing of the old layout and removes nothing.
        let before = top_level(dir.path());
        let manager = StateManager::new(dir.path().to_path_buf());
        assert!(manager.list_vms().await.unwrap().is_empty());
        assert_eq!(top_level(dir.path()), before, "a listing changed the store");
        // A launch converts: the old layout's files go, its lock file stays.
        let mut new = named_state("vm-new", "old-web");
        manager.claim_name(&mut new).await.unwrap();
        assert_eq!(
            top_level(dir.path()),
            [
                LAYOUT_FILE,
                "names",
                "names.lock",
                "pids",
                "sweep.lock",
                "sweep.stamp",
                "vms"
            ],
            "the old layout's files stay, or its lock file went"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join(LAYOUT_FILE)).unwrap(),
            format!("{LAYOUT}\n")
        );
    }

    /// A layout 1 state this build cannot read or parse is not a VM known to be gone: the
    /// store is refused and left as it was. One a host crash cut short (written before
    /// this boot) belongs to no running VM and is converted over as before.
    #[tokio::test]
    async fn an_older_state_whose_liveness_is_unknown_refuses_the_store() {
        for unreadable in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("vm-old.json");
            if unreadable {
                // A directory where the state file should be: reading it fails.
                std::fs::create_dir(&path).unwrap();
            } else {
                std::fs::write(&path, "{\"pid\": 12").unwrap();
            }
            let before = top_level(dir.path());
            let manager = StateManager::new(dir.path().to_path_buf());
            for refusal in [
                format!("{:#}", manager.list_vms().await.unwrap_err()),
                format!(
                    "{:#}",
                    StateManager::new(dir.path().to_path_buf())
                        .claim_name(&mut named_state("vm-new", "new"))
                        .await
                        .unwrap_err()
                ),
            ] {
                assert!(
                    refusal.contains("vm-old.json") && refusal.contains("not known"),
                    "{refusal}"
                );
            }
            assert_eq!(top_level(dir.path()), before, "a refused store was changed");
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vm-cut.json");
        std::fs::write(&path, "{\"pid\": 12").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1))
            .unwrap();
        let manager = StateManager::new(dir.path().to_path_buf());
        manager
            .claim_name(&mut named_state("vm-new", "new"))
            .await
            .unwrap();
        assert!(!path.exists(), "a state from before this boot was kept");
    }

    /// The names in `dir`, sorted.
    /// An older build's VM that was killed leaves its state where layout 1 kept it: its
    /// fcvm ran no teardown. That file is not a running VM. While the process lives the
    /// store is refused by name and PID; once it is killed (before it is reaped, and
    /// after), and when another process has taken its PID since, a reader lists nothing
    /// and removes nothing, and a launch takes the dead VM's name and clears what layout
    /// 1 left. A store is never refused over a dead VM.
    #[tokio::test]
    async fn a_killed_older_vms_state_refuses_nothing_and_a_launch_clears_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .unwrap();
        let pid = child.id();
        let mut old = named_state("vm-old-killed", "old-web");
        old.pid = Some(pid);
        old.pid_start_time = process_start_time(pid);
        assert!(old.pid_start_time.is_some(), "the child has no start time");
        let old_state = dir.path().join("vm-old-killed.json");
        std::fs::write(&old_state, serde_json::to_string(&old).unwrap()).unwrap();
        std::fs::write(dir.path().join("vm-old-killed.json.lock"), "").unwrap();
        std::fs::write(dir.path().join("names.lock"), "").unwrap();
        std::fs::create_dir(dir.path().join("name")).unwrap();
        std::fs::write(dir.path().join("name").join("abc.json"), "{}").unwrap();
        let list = || async {
            // A manager of its own each time: one that has passed the layout check does
            // not check again.
            StateManager::new(dir.path().to_path_buf()).list_vms().await
        };

        let refusal = format!("{:#}", list().await.unwrap_err());
        assert!(
            refusal.contains("'old-web'") && refusal.contains(&format!("pid {pid}")),
            "{refusal}"
        );

        // SIGKILL. Until its parent waits for it the process is a zombie, which runs
        // nothing.
        child.kill().unwrap();
        let zombie = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !read_proc_stat(pid).is_ok_and(|stat| {
            stat.rsplit(')')
                .next()
                .is_some_and(|rest| rest.trim_start().starts_with('Z'))
        }) {
            assert!(
                std::time::Instant::now() < zombie,
                "the killed child never became a zombie"
            );
            std::thread::yield_now();
        }
        assert!(
            list().await.unwrap().is_empty(),
            "a killed VM, not yet reaped"
        );
        child.wait().unwrap();
        assert!(list().await.unwrap().is_empty(), "a killed VM, reaped");

        // The dead VM's PID, taken by another process since: this test's own PID with
        // another start time.
        let me = std::process::id();
        let mut reused = named_state("vm-old-reused", "old-db");
        reused.pid = Some(me);
        reused.pid_start_time = process_start_time(me).map(|start| start + 1);
        std::fs::write(
            dir.path().join("vm-old-reused.json"),
            serde_json::to_string(&reused).unwrap(),
        )
        .unwrap();
        let before = top_level(dir.path());
        assert!(list().await.unwrap().is_empty(), "a dead VM's PID, reused");
        assert_eq!(top_level(dir.path()), before, "a listing changed the store");

        // A launch takes the dead VM's name, and what layout 1 left is gone.
        let manager = StateManager::new(dir.path().to_path_buf());
        let mut new = named_state("vm-new", "old-web");
        manager.claim_name(&mut new).await.unwrap();
        assert!(
            !old_state.exists()
                && !dir.path().join("vm-old-reused.json").exists()
                && !dir.path().join("name").exists(),
            "a launch left files of layout 1: {:?}",
            top_level(dir.path())
        );
        let listed = manager.list_vms().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].vm_id, "vm-new");
    }

    fn top_level(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// Every path under `dir` with its size, sorted: what a reader must leave as it was.
    fn tree(dir: &Path) -> Vec<(PathBuf, u64)> {
        let mut found = Vec::new();
        let mut dirs = vec![dir.to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let metadata = entry.metadata().unwrap();
                if metadata.is_dir() {
                    dirs.push(entry.path());
                    found.push((entry.path(), 0));
                } else {
                    found.push((entry.path(), metadata.len()));
                }
            }
        }
        found.sort();
        found
    }

    /// An older build's launch that has taken `names.lock`, written its name entry and its
    /// state's lock and temporary file, and not yet renamed its state into place. Returns
    /// the held lock.
    fn old_launch_in_progress(dir: &Path) -> Flock<std::fs::File> {
        let names = Flock::lock(
            crate::utils::open_lock_file_for_all_users(&dir.join("names.lock")).unwrap(),
            FlockArg::LockExclusive,
        )
        .unwrap();
        std::fs::create_dir(dir.join("name")).unwrap();
        std::fs::write(
            dir.join("name").join("abc.json"),
            r#"{"name":"old-web","vm_id":"vm-old"}"#,
        )
        .unwrap();
        std::fs::write(dir.join("vm-old.json.lock"), "").unwrap();
        let mut state = named_state("vm-old", "old-web");
        state.pid = Some(std::process::id());
        state.pid_start_time = process_start_time(std::process::id());
        std::fs::write(
            dir.join("vm-old.json.tmp"),
            serde_json::to_string(&state).unwrap(),
        )
        .unwrap();
        names
    }

    /// A launch of this build, on a thread of its own: it may have to wait for a lock.
    fn init_on_a_thread(dir: PathBuf) -> std::sync::mpsc::Receiver<Result<()>> {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(StateManager::new(dir).init());
            let _ = done_tx.send(result);
        });
        done_rx
    }

    /// While an older build's launch is between taking `names.lock` and publishing its
    /// state, no command of this build removes anything of it: a reader proceeds and
    /// writes nothing, and a launch waits for the lock and then finds the running VM. The
    /// first layout check removed the older layout's files whenever no state named a
    /// running process, from any command, `fcvm ls` included, and took no lock.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_older_launch_in_progress_loses_nothing_to_this_build() {
        let dir = tempfile::tempdir().unwrap();
        let names = old_launch_in_progress(dir.path());
        let in_progress = tree(dir.path());

        let reader = StateManager::new(dir.path().to_path_buf());
        assert!(reader.list_vms().await.unwrap().is_empty());
        assert!(reader.load_state("vm-old").await.is_err());
        assert_eq!(tree(dir.path()), in_progress, "a reader changed the store");

        let launch = init_on_a_thread(dir.path().to_path_buf());
        assert!(
            launch
                .recv_timeout(std::time::Duration::from_millis(500))
                .is_err(),
            "a launch did not wait for the older launch that holds names.lock"
        );
        assert_eq!(
            tree(dir.path()),
            in_progress,
            "a launch changed the store before it held names.lock"
        );

        // The older launch publishes its state and releases the lock.
        std::fs::rename(
            dir.path().join("vm-old.json.tmp"),
            dir.path().join("vm-old.json"),
        )
        .unwrap();
        let published = tree(dir.path());
        drop(names);
        let refusal = launch
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the launch never returned")
            .unwrap_err();
        let refusal = format!("{refusal:#}");
        assert!(
            refusal.contains("'old-web'") && refusal.contains("older fcvm"),
            "{refusal}"
        );
        assert_eq!(
            tree(dir.path()),
            published,
            "the refused launch changed the store"
        );
    }

    /// An older launch that died holding `names.lock` (the kernel released it) left files
    /// that belong to no VM: the next launch of this build removes them, under that lock,
    /// and keeps the lock file, so a later older launch and a later conversion still
    /// exclude each other.
    #[tokio::test]
    async fn what_a_dead_older_launch_left_is_removed_by_a_launch() {
        let dir = tempfile::tempdir().unwrap();
        drop(old_launch_in_progress(dir.path()));
        let manager = StateManager::new(dir.path().to_path_buf());
        manager.init().await.unwrap();
        assert_eq!(top_level(dir.path()), [LAYOUT_FILE, "names.lock"]);
        let mut vm = named_state("vm-new", "old-web");
        manager.claim_name(&mut vm).await.unwrap();
    }

    /// A command that only reads writes nothing into the state directory, whatever is in
    /// it, and lists a store it cannot write to.
    #[tokio::test]
    async fn a_reader_writes_nothing_and_needs_no_write_access() {
        use std::os::unix::fs::PermissionsExt;
        let read = |dir: PathBuf| async move {
            let reader = StateManager::new(dir);
            let listed = reader.list_vms().await.unwrap().len();
            let _ = reader.load_state("vm-none").await;
            let _ = reader.with_locked_state("vm-none", |_| ()).await.unwrap();
            assert!(reader.indexed_states_of_pid(1).await.is_empty());
            listed
        };

        // A directory nothing was written to: not even the marker appears.
        let fresh = tempfile::tempdir().unwrap();
        assert_eq!(read(fresh.path().to_path_buf()).await, 0);
        assert!(
            top_level(fresh.path()).is_empty(),
            "a reader marked the store"
        );

        // What a dead older launch left: listed as nothing, left as it is.
        let old = tempfile::tempdir().unwrap();
        drop(old_launch_in_progress(old.path()));
        let before = tree(old.path());
        assert_eq!(read(old.path().to_path_buf()).await, 0);
        assert_eq!(tree(old.path()), before);

        // A store of this layout with a VM in it, with every directory read-only.
        let store = tempfile::tempdir().unwrap();
        let writer = StateManager::new(store.path().to_path_buf());
        let mut vm = named_state("vm-listed", "listed");
        writer.claim_name(&mut vm).await.unwrap();
        let before = tree(store.path());
        let mut dirs: Vec<PathBuf> = before
            .iter()
            .map(|(path, _)| path.clone())
            .filter(|path| path.is_dir())
            .collect();
        dirs.push(store.path().to_path_buf());
        for dir in &dirs {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        let listed = read(store.path().to_path_buf()).await;
        for dir in &dirs {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(listed, 1);
        assert_eq!(tree(store.path()), before);
    }

    /// The marker's content is read: this layout's value is accepted, with or without its
    /// newline, and anything else is refused by readers and writers alike, a newer
    /// layout's number and an empty or cut-short file included.
    #[tokio::test]
    async fn a_marker_that_is_not_this_layouts_is_refused() {
        for other in ["5\n", "", "\n", "4x\n", "44", " 4\n", "1\n"] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join(LAYOUT_FILE), other).unwrap();
            let refusals = [
                format!(
                    "{:#}",
                    StateManager::new(dir.path().to_path_buf())
                        .list_vms()
                        .await
                        .unwrap_err()
                ),
                format!(
                    "{:#}",
                    StateManager::new(dir.path().to_path_buf())
                        .init()
                        .await
                        .unwrap_err()
                ),
                format!(
                    "{:#}",
                    StateManager::new(dir.path().to_path_buf())
                        .claim_name(&mut named_state("vm-new", "new"))
                        .await
                        .unwrap_err()
                ),
            ];
            // Another layout's number: use the fcvm that wrote it. Anything else is a
            // damaged marker, and the refusal says how to get the store back.
            let expected = if other.trim_end_matches('\n').parse::<u32>().is_ok() {
                "writes layout \"4\" (converting one of layout \"2\" or \"3\") only; use the \
                 fcvm that wrote it"
            } else {
                "is empty or damaged"
            };
            for refusal in refusals {
                assert!(refusal.contains(expected), "marker {other:?}: {refusal}");
                assert_eq!(
                    refusal.contains("remove that file"),
                    expected == "is empty or damaged",
                    "marker {other:?}: {refusal}"
                );
            }
            assert_eq!(
                std::fs::read_to_string(dir.path().join(LAYOUT_FILE)).unwrap(),
                other,
                "a refused store's marker was rewritten"
            );
            assert_eq!(top_level(dir.path()), [LAYOUT_FILE]);
        }
        for this in ["4\n", "4"] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join(LAYOUT_FILE), this).unwrap();
            let manager = StateManager::new(dir.path().to_path_buf());
            assert!(manager.list_vms().await.unwrap().is_empty());
            manager.init().await.unwrap();
            assert_eq!(
                std::fs::read_to_string(dir.path().join(LAYOUT_FILE)).unwrap(),
                this
            );
        }
    }

    /// Every start creates entries in one bucket of each of `vms/`, `names/` and `pids/`,
    /// and a create holds its bucket's lock: on btrfs, across whatever transaction commit
    /// another start forced. So each family is spread over 256 buckets, a bucket shared by
    /// one start in 256, and the buckets are the store's shared ones (`crate::store_buckets`).
    /// RED with 16 buckets (#2240).
    #[test]
    fn a_family_of_state_buckets_spreads_starts_over_256() {
        let buckets: std::collections::BTreeSet<String> =
            (0..20_000).map(|n| bucket_of(&format!("vm-{n}"))).collect();
        assert_eq!(buckets.len(), crate::store_buckets::COUNT, "{buckets:?}");
        assert!(buckets.iter().all(|bucket| is_bucket(bucket)));
        assert!(buckets
            .iter()
            .eq(crate::store_buckets::names().collect::<Vec<_>>().iter()));
        assert!(
            !is_bucket("a"),
            "a bucket of layout 2 is not one of this layout"
        );
    }

    /// A listing holds at most one bucket open per thread. It used to open all of them
    /// before reading the first, and with 256 buckets that grew the descriptor table of a
    /// process with threads from 64 entries to 512, each growth an RCU grace period: an
    /// `fcvm ls` of an empty store took 30 to 40 ms (#2240). The seam counts the buckets
    /// open while each one is open, leaving 16 of the table's first 64 entries to the
    /// process's other descriptors.
    #[tokio::test]
    async fn a_listing_holds_at_most_one_bucket_open_per_thread() {
        let dir = tempfile::tempdir().unwrap();
        // /proc/self/fd names the resolved path, so compare against one (TMPDIR can be a
        // symlink).
        let vms = dir.path().canonicalize().unwrap().join(VMS_DIR);
        for bucket in crate::store_buckets::names() {
            std::fs::create_dir_all(vms.join(&bucket)).unwrap();
            std::fs::write(vms.join(&bucket).join(format!("vm-{bucket}.json.lock")), "").unwrap();
        }
        let most_open = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = most_open.clone();
        let root = vms.clone();
        let paths = scan_vm_buckets(&vms, move |_| {
            let open = std::fs::read_dir("/proc/self/fd")
                .unwrap()
                .flatten()
                .filter(|fd| {
                    std::fs::read_link(fd.path())
                        .is_ok_and(|target| target.parent() == Some(root.as_path()))
                })
                .count();
            seen.fetch_max(open, std::sync::atomic::Ordering::SeqCst);
        })
        .await
        .unwrap();
        assert_eq!(paths.len(), crate::store_buckets::COUNT);
        let most_open = most_open.load(std::sync::atomic::Ordering::SeqCst);
        // A read of /proc/self/fd is not one instant: a thread that closes a bucket and
        // opens the next during it can be counted twice. The property is that the table
        // never has to grow past the 64 entries it starts with.
        assert!(
            (1..64 - 16).contains(&most_open),
            "{most_open} buckets were open at once; a listing holds about one per thread \
             ({LIST_THREADS} threads)"
        );
    }

    /// A store of layout 2 (16 buckets named by one hex digit, marked `2`) with a VM of it
    /// still running is refused by every command, and the refusal names the VM. With none
    /// running, a reader lists nothing and changes nothing, and a launch converts it: the
    /// marker first, then layout 2's buckets go, and the launch's own state is in a bucket
    /// of this layout.
    #[tokio::test]
    async fn a_store_of_layout_2_is_refused_while_its_vm_runs_and_converted_after() {
        let dir = tempfile::tempdir().unwrap();
        let me = std::process::id();
        let mut running = named_state("vm-two-running", "two-web");
        running.pid = Some(me);
        running.pid_start_time = process_start_time(me);
        let mut exited = named_state("vm-two-exited", "two-db");
        exited.pid = Some(4_000_000_000);
        exited.pid_start_time = Some(1);
        std::fs::write(dir.path().join(LAYOUT_FILE), "2\n").unwrap();
        for (state, bucket) in [(&running, "a"), (&exited, "3")] {
            let vms = dir.path().join(VMS_DIR).join(bucket);
            std::fs::create_dir_all(&vms).unwrap();
            std::fs::write(
                vms.join(format!("{}.json", state.vm_id)),
                serde_json::to_string(state).unwrap(),
            )
            .unwrap();
            std::fs::write(vms.join(format!("{}.json.lock", state.vm_id)), "").unwrap();
        }
        std::fs::create_dir_all(dir.path().join(NAMES_DIR).join("7").join("slot")).unwrap();
        std::fs::create_dir_all(dir.path().join(PIDS_DIR).join("0")).unwrap();
        std::fs::write(
            dir.path()
                .join(PIDS_DIR)
                .join("0")
                .join(format!("{me}.vm-two-running")),
            "",
        )
        .unwrap();
        let before = tree(dir.path());

        let refusals = [
            format!(
                "{:#}",
                StateManager::new(dir.path().to_path_buf())
                    .list_vms()
                    .await
                    .unwrap_err()
            ),
            format!(
                "{:#}",
                StateManager::new(dir.path().to_path_buf())
                    .init()
                    .await
                    .unwrap_err()
            ),
            format!(
                "{:#}",
                StateManager::new(dir.path().to_path_buf())
                    .claim_name(&mut named_state("vm-new", "new"))
                    .await
                    .unwrap_err()
            ),
        ];
        for refusal in &refusals {
            assert!(
                refusal.contains("'two-web'")
                    && refusal.contains(&format!("pid {me}"))
                    && refusal.contains("older fcvm")
                    && !refusal.contains("two-db"),
                "{refusal}"
            );
        }
        assert_eq!(
            tree(dir.path()),
            before,
            "a refused store must be left as it was"
        );

        std::fs::remove_file(
            dir.path()
                .join(VMS_DIR)
                .join("a")
                .join("vm-two-running.json"),
        )
        .unwrap();
        let before = tree(dir.path());
        let manager = StateManager::new(dir.path().to_path_buf());
        assert!(manager.list_vms().await.unwrap().is_empty());
        assert_eq!(tree(dir.path()), before, "a listing changed the store");

        let mut new = named_state("vm-new", "two-web");
        manager.claim_name(&mut new).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(LAYOUT_FILE)).unwrap(),
            format!("{LAYOUT}\n")
        );
        for kind in [VMS_DIR, NAMES_DIR, PIDS_DIR] {
            let left: Vec<String> = top_level(&dir.path().join(kind))
                .into_iter()
                .filter(|bucket| !is_bucket(bucket))
                .collect();
            assert!(
                left.is_empty(),
                "layout 2's buckets of {kind} stay: {left:?}"
            );
        }
        assert!(manager.state_file("vm-new").exists());
        assert_eq!(manager.list_vms().await.unwrap().len(), 1);
    }

    /// A store of layout 3 (this layout's files, marked `3`) with a VM of it still running is
    /// refused by every command, and the refusal names the VM: that VM's fcvm takes the
    /// per-VM snapshot lock in the VM's disk directory, and this build's snapshot and balloon
    /// commands take it in the runtime directory, so they would not wait for its snapshot.
    /// With none running, a launch marks the store with this layout, which layout 3's build
    /// refuses, and keeps the states of exited VMs for the sweep.
    ///
    /// RED BEFORE THE FIX: this build was layout 3, read the store as its own, and listed the
    /// running VM.
    #[tokio::test]
    async fn a_store_of_layout_3_is_refused_while_its_vm_runs_and_marked_after() {
        let dir = tempfile::tempdir().unwrap();
        let me = std::process::id();
        let mut running = named_state("vm-three-running", "three-web");
        running.pid = Some(me);
        running.pid_start_time = process_start_time(me);
        let mut exited = named_state("vm-three-exited", "three-db");
        exited.pid = Some(4_000_000_000);
        exited.pid_start_time = Some(1);
        std::fs::write(dir.path().join(LAYOUT_FILE), "3\n").unwrap();
        for state in [&running, &exited] {
            let vms = dir.path().join(VMS_DIR).join(bucket_of(&state.vm_id));
            std::fs::create_dir_all(&vms).unwrap();
            std::fs::write(
                vms.join(format!("{}.json", state.vm_id)),
                serde_json::to_string(state).unwrap(),
            )
            .unwrap();
            std::fs::write(vms.join(format!("{}.json.lock", state.vm_id)), "").unwrap();
        }
        let before = tree(dir.path());
        let refusals = [
            format!(
                "{:#}",
                StateManager::new(dir.path().to_path_buf())
                    .list_vms()
                    .await
                    .unwrap_err()
            ),
            format!(
                "{:#}",
                StateManager::new(dir.path().to_path_buf())
                    .init()
                    .await
                    .unwrap_err()
            ),
            format!(
                "{:#}",
                StateManager::new(dir.path().to_path_buf())
                    .load_state("vm-three-running")
                    .await
                    .unwrap_err()
            ),
        ];
        for refusal in &refusals {
            assert!(
                refusal.contains("'three-web'")
                    && refusal.contains(&format!("pid {me}"))
                    && refusal.contains("older fcvm")
                    && !refusal.contains("three-db"),
                "{refusal}"
            );
        }
        assert_eq!(
            tree(dir.path()),
            before,
            "a refused store must be left as it was"
        );

        std::fs::remove_file(
            dir.path()
                .join(VMS_DIR)
                .join(bucket_of("vm-three-running"))
                .join("vm-three-running.json"),
        )
        .unwrap();
        let manager = StateManager::new(dir.path().to_path_buf());
        manager.init().await.unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(LAYOUT_FILE)).unwrap(),
            format!("{LAYOUT}\n")
        );
    }

    /// A conversion removes nothing of a layout 2 launch that writes between the
    /// conversion's last scan and its removal: only what belongs to no running VM goes, and
    /// a bucket that still holds something stays.
    #[tokio::test]
    async fn a_conversion_keeps_what_a_layout_2_launch_wrote_after_its_scan() {
        let dir = tempfile::tempdir().unwrap();
        let me = std::process::id();
        let start = process_start_time(me).unwrap();
        let mut exited = named_state("vm-two-exited", "two-db");
        exited.pid = Some(4_000_000_000);
        exited.pid_start_time = Some(1);
        std::fs::write(dir.path().join(LAYOUT_FILE), "2\n").unwrap();
        // Layout 2's bucket of the late VM, which the exited one shares here.
        let vms = dir
            .path()
            .join(VMS_DIR)
            .join(&crate::store_buckets::name("vm-two-late")[..1]);
        let names = dir.path().join(NAMES_DIR).join("7");
        let pids = dir.path().join(PIDS_DIR).join("0");
        for bucket in [&vms, &names, &pids] {
            std::fs::create_dir_all(bucket).unwrap();
        }
        std::fs::write(
            vms.join("vm-two-exited.json"),
            serde_json::to_string(&exited).unwrap(),
        )
        .unwrap();
        std::fs::write(vms.join("vm-two-exited.json.lock"), "").unwrap();
        std::fs::create_dir(names.join("dead-slot")).unwrap();
        std::fs::write(
            names.join("dead-slot").join("4000000000.1.vm-two-exited"),
            "",
        )
        .unwrap();
        std::fs::write(pids.join("4000000000.vm-two-exited"), "").unwrap();
        let manager = StateManager::new(dir.path().to_path_buf());
        let scan = manager.scan_layout().unwrap().unwrap();
        manager.refuse_other_layouts(&scan).unwrap();

        // The late launch, after the scan: its state, lock, name token and PID entry.
        let mut late = named_state("vm-two-late", "late");
        late.pid = Some(me);
        late.pid_start_time = Some(start);
        let written = [
            vms.join("vm-two-late.json"),
            vms.join("vm-two-late.json.lock"),
            names
                .join("late-slot")
                .join(format!("{me}.{start}.vm-two-late")),
            pids.join(format!("{me}.vm-two-late")),
        ];
        std::fs::write(&written[0], serde_json::to_string(&late).unwrap()).unwrap();
        std::fs::create_dir(names.join("late-slot")).unwrap();
        for path in &written[1..] {
            std::fs::write(path, "").unwrap();
        }
        remove_what_layout_2_left(&manager.held().unwrap(), &scan.layout_2_buckets);

        for path in &written {
            assert!(path.exists(), "the conversion removed {}", path.display());
        }
        for path in [
            vms.join("vm-two-exited.json"),
            vms.join("vm-two-exited.json.lock"),
            names.join("dead-slot"),
            pids.join("4000000000.vm-two-exited"),
        ] {
            assert!(!path.exists(), "{} of an exited VM stays", path.display());
        }
    }

    /// The conversion removes a lock file with no state only while it holds the lock that is
    /// at that path now (`lock_existing_state_file`): a lock it opened before another
    /// converter unlinked it is held by nobody else, and the launch saving under its
    /// replacement would lose its temporary file and its lock. No runtime test reaches the
    /// window between the open and the lock, so this reads the function.
    #[test]
    fn a_conversion_removes_a_lock_only_under_the_lock_at_its_path() {
        let source = include_str!("manager.rs");
        let start = source
            .find("fn remove_what_layout_2_left(")
            .expect("remove_what_layout_2_left");
        let body = &source[start..];
        let body = &body[..body.find("\n}\n").expect("the end of the function")];
        assert!(
            body.contains("lock_existing_state_file(")
                && body.contains("FlockArg::LockExclusiveNonblock"),
            "remove_what_layout_2_left does not lock through lock_existing_state_file"
        );
        assert!(
            !body.contains("Flock::lock("),
            "remove_what_layout_2_left locks a lock file it opened itself"
        );
    }

    /// A layout 2 state the scan did not see, because an exchange moved it to a new
    /// directory index while the bucket was open, is still found through its lock file,
    /// and its running VM refuses the store.
    #[tokio::test]
    async fn a_layout_2_state_seen_only_through_its_lock_file_refuses_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let me = std::process::id();
        std::fs::write(dir.path().join(LAYOUT_FILE), "2\n").unwrap();
        let vms = dir.path().join(VMS_DIR).join("5");
        std::fs::create_dir_all(&vms).unwrap();
        std::fs::write(vms.join("vm-two-hidden.json.lock"), "").unwrap();
        let manager = StateManager::new(dir.path().to_path_buf());
        let scan = manager.scan_layout().unwrap().unwrap();

        let mut hidden = named_state("vm-two-hidden", "hidden");
        hidden.pid = Some(me);
        hidden.pid_start_time = process_start_time(me);
        std::fs::write(
            vms.join("vm-two-hidden.json"),
            serde_json::to_string(&hidden).unwrap(),
        )
        .unwrap();
        let refusal = format!("{:#}", manager.refuse_other_layouts(&scan).unwrap_err());
        assert!(
            refusal.contains("'hidden'") && refusal.contains("older fcvm"),
            "{refusal}"
        );
    }

    /// Only "no such file" says a bucket of layout 2 is absent. Any other error looking for
    /// one (here `vms` is a file, so every lookup fails with ENOTDIR; a `vms` the caller
    /// cannot search fails with EACCES) fails the scan, so a launch does not mark the store
    /// as converted over a layout 2 VM it could not see.
    #[tokio::test]
    async fn a_layout_2_bucket_that_cannot_be_looked_up_fails_the_scan() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(LAYOUT_FILE), "2\n").unwrap();
        std::fs::write(dir.path().join(VMS_DIR), "").unwrap();
        let manager = StateManager::new(dir.path().to_path_buf());
        let Err(error) = manager.scan_layout() else {
            panic!("the scan took a store whose layout 2 buckets it could not look up");
        };
        let error = format!("{error:#}");
        assert!(error.contains(VMS_DIR), "{error}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join(LAYOUT_FILE)).unwrap(),
            "2\n"
        );
    }

    /// A launch of layout 2 that checked the marker before the store was converted can
    /// still write its state afterwards, into a bucket of layout 2 it makes again. The next
    /// command finds it and refuses the store while that VM runs; once it has stopped, a
    /// launch removes what it left.
    #[tokio::test]
    async fn a_layout_2_launch_that_lands_after_the_conversion_refuses_the_store() {
        let dir = tempfile::tempdir().unwrap();
        StateManager::new(dir.path().to_path_buf())
            .init()
            .await
            .unwrap();
        let me = std::process::id();
        let mut late = named_state("vm-two-late", "late");
        late.pid = Some(me);
        late.pid_start_time = process_start_time(me);
        let bucket = dir.path().join(VMS_DIR).join("c");
        std::fs::create_dir_all(&bucket).unwrap();
        std::fs::write(
            bucket.join("vm-two-late.json"),
            serde_json::to_string(&late).unwrap(),
        )
        .unwrap();
        let refusal = format!(
            "{:#}",
            StateManager::new(dir.path().to_path_buf())
                .claim_name(&mut named_state("vm-new", "late"))
                .await
                .unwrap_err()
        );
        assert!(
            refusal.contains("'late'") && refusal.contains("older fcvm"),
            "{refusal}"
        );

        std::fs::remove_file(bucket.join("vm-two-late.json")).unwrap();
        StateManager::new(dir.path().to_path_buf())
            .claim_name(&mut named_state("vm-new", "late"))
            .await
            .unwrap();
        assert!(
            !bucket.exists(),
            "the late launch's bucket of layout 2 stays"
        );
    }

    /// The marker is readable by every user whatever umask its first writer had: every
    /// command reads it, and root with umask 077 writing it first on a store shared with
    /// its unprivileged owner would otherwise lock that owner out of `fcvm ls`.
    /// The umask is the process's; nextest runs each test in a process of its own.
    #[tokio::test]
    async fn the_marker_is_world_readable_whatever_the_umask() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let old = nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o077));
        let made = StateManager::new(state_dir.clone()).init().await;
        nix::sys::stat::umask(old);
        made.unwrap();
        let mode = std::fs::metadata(state_dir.join(LAYOUT_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o644, "the marker's mode follows the umask");
    }

    /// A flock's holder is named from /proc/locks only when one process holds every flock
    /// on an inode of that number: a file on another filesystem can have the same number,
    /// and naming its holder would tell the operator to end the wrong process.
    #[test]
    fn a_lock_holder_is_named_only_when_one_process_holds_that_inode() {
        let one = "1: FLOCK  ADVISORY  WRITE 1234 fd:01:5678 0 EOF\n\
                   2: POSIX  ADVISORY  WRITE 99 fd:01:5678 0 EOF\n\
                   3: FLOCK  ADVISORY  WRITE 77 fd:01:56789 0 EOF\n";
        assert_eq!(flock_holder_in(one, 5678), Some(1234));
        assert_eq!(flock_holder_in(one, 1), None);
        let two = "1: FLOCK  ADVISORY  WRITE 1234 fd:01:5678 0 EOF\n\
                   2: FLOCK  ADVISORY  WRITE 4321 00:2c:5678 0 EOF\n";
        assert_eq!(
            flock_holder_in(two, 5678),
            None,
            "a holder was named although two processes hold flocks on inodes numbered 5678"
        );
    }

    /// The marker's temporary is synced before the rename that publishes it and the
    /// directory after, in that order: a host crash must not leave an empty marker.
    #[test]
    fn the_marker_is_synced_before_and_after_its_rename() {
        let source = include_str!("manager.rs");
        let start = source.find("\nfn write_layout_marker(").unwrap();
        let body = &source[start..start + source[start..].find("\n}\n").unwrap()];
        let syncs: Vec<usize> = body.match_indices(".sync_all()").map(|at| at.0).collect();
        let renames: Vec<usize> = body.match_indices("rename").map(|at| at.0).collect();
        let ([file, dir], [rename]) = (&syncs[..], &renames[..]) else {
            panic!("not two syncs and one rename: {body}");
        };
        assert!(file < rename && rename < dir, "{body}");
    }

    /// An older fcvm that is stopped or hung while holding `names.lock` does not hang a
    /// launch of this build: after a bounded wait the launch fails, names the lock and its
    /// holder, and has removed nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_launch_does_not_wait_for_ever_for_an_older_builds_lock() {
        let dir = tempfile::tempdir().unwrap();
        let names = old_launch_in_progress(dir.path());
        let in_progress = tree(dir.path());
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let state_dir = dir.path().to_path_buf();
        std::thread::spawn(move || {
            OLD_NAMES_LOCK_WAIT_FOR_TEST
                .with(|wait| wait.set(Some(std::time::Duration::from_millis(300))));
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(StateManager::new(state_dir).init());
            let _ = done_tx.send(result);
        });
        let refusal = done_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the launch is still waiting for names.lock")
            .unwrap_err();
        let refusal = format!("{refusal:#}");
        assert!(
            refusal.contains("names.lock")
                && refusal.contains(&format!("pid {}", std::process::id()))
                && refusal.contains("End that process"),
            "{refusal}"
        );
        assert_eq!(
            tree(dir.path()),
            in_progress,
            "the refused launch changed the store"
        );
        drop(names);
    }

    /// A holder whose /proc entry cannot be read (out of descriptors, no permission) is not
    /// known to be gone: the claim fails, and the holder keeps its name, its token and its
    /// state. Only "no such process" frees a name.
    #[tokio::test]
    async fn a_holder_whose_liveness_cannot_be_read_keeps_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let manager = StateManager::new(dir.path().to_path_buf());
        let mut holder = named_state("vm-holder", "kept");
        manager.claim_name(&mut holder).await.unwrap();
        // One whose owner is gone as well: a failed read must not take that for granted.
        let mut gone = named_state("vm-gone", "kept-too");
        let token = dead_token("vm-gone");
        gone.pid = Some(token.pid);
        gone.pid_start_time = Some(token.start);
        write_state_file(dir.path(), &gone);
        plant_token(&manager, "kept-too", &token, b"{}");

        for errno in [libc::EMFILE, libc::EACCES, libc::EIO] {
            PROC_STAT_ERROR.with(|error| error.set(Some(errno)));
            let live = manager
                .claim_name(&mut named_state("vm-late", "kept"))
                .await;
            let dead = manager
                .claim_name(&mut named_state("vm-later", "kept-too"))
                .await;
            PROC_STAT_ERROR.with(|error| error.set(None));
            for refused in [live, dead] {
                let refusal = format!("{:#}", refused.unwrap_err());
                assert!(
                    refusal.contains("cannot tell whether pid"),
                    "errno {errno}: {refusal}"
                );
            }
            assert_eq!(tokens_of(&manager, "kept").len(), 1);
            assert_eq!(tokens_of(&manager, "kept-too"), [token.file_name()]);
            assert!(manager.load_state("vm-holder").await.is_ok());
            assert!(manager.load_state("vm-gone").await.is_ok());
            assert!(manager.load_state("vm-late").await.is_err());
        }
        // "No such process" still frees the name.
        PROC_STAT_ERROR.with(|error| error.set(Some(libc::ESRCH)));
        let taken = manager
            .claim_name(&mut named_state("vm-later", "kept-too"))
            .await;
        PROC_STAT_ERROR.with(|error| error.set(None));
        taken.unwrap();
    }

    /// The state deleted with a dead holder's name is the one that still carries that name
    /// and whose own owner is gone. A token says who claimed the name; the state under its
    /// vm_id may by now be another's (another name), or have a running owner.
    #[tokio::test]
    async fn a_dead_token_does_not_delete_a_state_that_is_not_its_holders() {
        let dir = tempfile::tempdir().unwrap();
        let manager = StateManager::new(dir.path().to_path_buf());
        // The state under the dead token's vm_id carries another name and a live owner.
        let mut other = named_state("vm-reused", "db");
        manager.claim_name(&mut other).await.unwrap();
        plant_token(&manager, "web", &dead_token("vm-reused"), b"{}");
        let mut new = named_state("vm-new", "web");
        manager.claim_name(&mut new).await.unwrap();
        assert_eq!(
            manager
                .load_state("vm-reused")
                .await
                .expect("the claim deleted a state that does not hold the name")
                .name
                .as_deref(),
            Some("db")
        );
        assert_eq!(tokens_of(&manager, "web").len(), 1);
        assert_eq!(tokens_of(&manager, "db").len(), 1);

        // The state under the dead token's vm_id carries the name and has a live owner:
        // a live VM has the name, whatever the token says.
        let mut live = named_state("vm-live", "api");
        live.pid = Some(std::process::id());
        live.pid_start_time = process_start_time(std::process::id());
        write_state_file(dir.path(), &live);
        plant_token(&manager, "api", &dead_token("vm-live"), b"{}");
        let refusal = manager
            .claim_name(&mut named_state("vm-late", "api"))
            .await
            .unwrap_err();
        assert!(format!("{refusal:#}").contains("vm-live"), "{refusal:#}");
        assert!(manager.load_state("vm-live").await.is_ok());
    }

    /// A host crash can leave a state file empty or cut short. The sweep removes one
    /// written before this boot, which no running VM can own, with its lock and temporary
    /// file; one written since may be a VM's and stays. Without this an unparsable state
    /// was skipped by every sweep and reported by every listing for good.
    #[tokio::test]
    async fn an_unparsable_state_from_before_this_boot_is_swept() {
        let dir = tempfile::tempdir().unwrap();
        let manager = StateManager::new(dir.path().to_path_buf());
        manager.init().await.unwrap();
        let before_boot =
            boot_time().expect("reading the boot time") - std::time::Duration::from_secs(3600);
        for (vm_id, content) in [("vm-cut-old", "{\"vm_id\": \"vm-cu"), ("vm-empty-old", "")] {
            let path = manager.state_file(vm_id);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, content).unwrap();
            std::fs::write(manager.temp_file(vm_id), "older").unwrap();
            std::fs::write(manager.lock_file(vm_id), "").unwrap();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(before_boot)
                .unwrap();
        }
        let young = manager.state_file("vm-cut-young");
        std::fs::create_dir_all(young.parent().unwrap()).unwrap();
        std::fs::write(&young, "{\"vm_id\": \"vm-cu").unwrap();

        manager.cleanup_stale_state().await;
        for vm_id in ["vm-cut-old", "vm-empty-old"] {
            for path in [
                manager.state_file(vm_id),
                manager.temp_file(vm_id),
                manager.lock_file(vm_id),
            ] {
                assert!(!path.exists(), "the sweep left {}", path.display());
            }
        }
        assert!(
            young.exists(),
            "the sweep removed a state written in this boot"
        );
    }

    /// A link at a state's temporary name is replaced, not written through, by a save and by an
    /// update. RED BEFORE THE FIX: the file it led to was overwritten and made readable by
    /// everyone.
    #[tokio::test]
    async fn a_link_at_a_states_temporary_name_is_not_written_through() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, elsewhere) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let manager = StateManager::new(dir.path().to_path_buf());
        let state = named_state("vm-link", "link");
        manager.save_state(&state).await.unwrap();
        let mut wrong = Vec::new();
        for write in ["save", "update"] {
            let kept = elsewhere.path().join(write);
            std::fs::write(&kept, "kept").unwrap();
            std::fs::set_permissions(&kept, PermissionsExt::from_mode(0o600)).unwrap();
            let _ = std::fs::remove_file(manager.temp_file("vm-link"));
            std::os::unix::fs::symlink(&kept, manager.temp_file("vm-link")).unwrap();
            if write == "save" {
                manager.save_state(&state).await.unwrap();
            } else {
                manager.update_state("vm-link", |_| {}).await.unwrap();
            }
            let mode = std::fs::metadata(&kept).unwrap().permissions().mode() & 0o7777;
            let published = std::fs::symlink_metadata(manager.state_file("vm-link")).unwrap();
            let found = (
                std::fs::read_to_string(&kept).unwrap() == "kept",
                mode,
                published.is_file(),
            );
            if found != (true, 0o600, true) {
                wrong.push(format!(
                    "{write}: kept, its mode, state is a file: {found:?}"
                ));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The sweep of a dead process's claim removes the claim and its token. A link at a claim's
    /// name goes too, and nothing where it leads. RED BEFORE THE FIX: every file in the
    /// directory behind the link was removed, and the link stayed.
    #[test]
    fn the_sweep_of_a_claim_follows_no_link() {
        let (dir, elsewhere) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let manager = StateManager::new(dir.path().to_path_buf());
        let bucket = manager.bucket_dir(NAMES_DIR, "ab").unwrap();
        // No process has this PID.
        let (real, link) = (
            bucket.join(".claim.4000000000.1.vm-a"),
            bucket.join(".claim.4000000000.1.vm-b"),
        );
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("4000000000.1.vm-a"), "").unwrap();
        std::fs::write(elsewhere.path().join("kept"), "").unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), &link).unwrap();
        manager.sweep_name_index();
        let left = (
            real.exists(),
            link.is_symlink(),
            elsewhere.path().join("kept").exists(),
        );
        assert_eq!(left, (false, false, true), "the claim, the link, the file");
    }

    /// An unparsable state is reported once per process, not by every listing.
    #[test]
    fn an_unparsable_state_is_warned_about_once() {
        let dir = tempfile::tempdir().unwrap();
        let bad = StateManager::new(dir.path().to_path_buf()).state_file("vm-bad-twice");
        std::fs::create_dir_all(bad.parent().unwrap()).unwrap();
        std::fs::write(bad, "not json").unwrap();
        let (_, first) = warnings_from_listing(dir.path());
        let (_, second) = warnings_from_listing(dir.path());
        assert_eq!(
            first.matches("failed to parse state file").count(),
            1,
            "{first}"
        );
        assert_eq!(second, "", "the second listing warned again");
    }

    /// The health monitor's update of the state, which a disk or the state's lock can keep
    /// waiting, leaves the runtime's thread to the other tasks. `snapshot run` has one, and its VM's network is one
    /// of those tasks.
    #[tokio::test]
    async fn a_state_write_that_waits_for_the_disk_stops_no_other_task() {
        let dir = tempfile::tempdir().unwrap();
        let manager = StateManager::new(dir.path().to_path_buf());
        // As on a disk, wherever the test's directory is.
        manager.rename_replaces.set(false).unwrap();
        let state = named_state("vm-waits", "waits");
        manager.save_state(&state).await.unwrap();
        // The update waits until this lock is let go.
        let held =
            lock_state_file(&manager.lock_file("vm-waits"), FlockArg::LockExclusive).unwrap();
        let (go_on, wait) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let told = wait
                .recv_timeout(std::time::Duration::from_secs(10))
                .is_ok();
            drop(held);
            told
        });
        let (previous, ()) = tokio::join!(
            manager.update_health_status("vm-waits", crate::state::HealthStatus::Healthy, None),
            async {
                let _ = go_on.send(());
            }
        );
        let others_ran = holder.join().unwrap();
        assert!(
            others_ran,
            "the write of the state held the runtime's thread"
        );
        assert_eq!(previous.unwrap(), Some(state.health_status));
        let written = manager.load_state("vm-waits").await.unwrap();
        assert_eq!(written.health_status, crate::state::HealthStatus::Healthy);
    }

    /// A writer killed between the exchange and the unlink leaves the new state published
    /// and the state it replaced at the temporary name. No reader takes that for the
    /// current state; the next write removes it, and so does the sweep once the VM's
    /// owner is gone.
    #[tokio::test]
    async fn a_writer_killed_after_the_exchange_leaves_the_old_state_where_no_reader_looks() {
        let dir = tempfile::tempdir().unwrap();
        let manager = StateManager::new(dir.path().to_path_buf());
        let mut vm = named_state("vm-swapped", "swapped");
        manager.claim_name(&mut vm).await.unwrap();
        let (state, temp) = (
            manager.state_file("vm-swapped"),
            manager.temp_file("vm-swapped"),
        );
        let old = std::fs::read_to_string(&state).unwrap();
        let mut newer = vm.clone();
        newer.exit_code = Some(7);
        std::fs::write(&temp, serde_json::to_string_pretty(&newer).unwrap()).unwrap();
        let cwd = nix::fcntl::AT_FDCWD;
        let exchanged = exchange_or_rename(&cwd, &temp, &state, || {
            rename_with_flags(&cwd, &temp, &state, RenameFlags::RENAME_EXCHANGE)
        })
        .unwrap();
        assert!(exchanged);
        assert_eq!(
            std::fs::read_to_string(&temp).unwrap(),
            old,
            "after the exchange the temporary name holds the replaced state"
        );
        let me = std::process::id();
        for (reader, read) in [
            (
                "load_state",
                manager.load_state("vm-swapped").await.unwrap(),
            ),
            (
                "load_state_by_pid",
                manager.load_state_by_pid(me).await.unwrap(),
            ),
            (
                "load_state_by_name",
                manager.load_state_by_name("swapped").await.unwrap(),
            ),
            ("list_vms", manager.list_vms().await.unwrap().remove(0)),
        ] {
            assert_eq!(read.exit_code, Some(7), "{reader} read the replaced state");
        }
        assert_eq!(manager.list_vms().await.unwrap().len(), 1);

        // The next write removes what the killed one left.
        manager
            .update_state("vm-swapped", |state| state.exit_code = Some(8))
            .await
            .unwrap();
        assert!(!temp.exists(), "the next write left the replaced state");
        assert_eq!(
            manager.load_state("vm-swapped").await.unwrap().exit_code,
            Some(8)
        );

        // With its owner gone, the sweep removes the state and the leftover with it.
        let mut dead = manager.load_state("vm-swapped").await.unwrap();
        dead.pid = Some(4_000_000_000);
        dead.pid_start_time = Some(1);
        write_state_file(dir.path(), &dead);
        std::fs::write(&temp, &old).unwrap();
        manager.cleanup_stale_state().await;
        assert!(!state.exists() && !temp.exists() && !manager.lock_file("vm-swapped").exists());
    }

    /// Where the filesystem has no exchange (EINVAL, ENOSYS, EOPNOTSUPP), or there is no
    /// state yet (ENOENT), a state is published by a plain rename. Any other failure of
    /// the exchange fails the write and leaves the published state as it was.
    #[test]
    fn a_state_is_published_by_rename_where_there_is_no_exchange() {
        let dir = tempfile::tempdir().unwrap();
        let (state, temp) = (dir.path().join("vm.json"), dir.path().join("vm.json.tmp"));
        let cwd = nix::fcntl::AT_FDCWD;
        for errno in [libc::EINVAL, libc::ENOSYS, libc::EOPNOTSUPP, libc::ENOENT] {
            std::fs::write(&state, "old").unwrap();
            std::fs::write(&temp, format!("new after {errno}")).unwrap();
            let exchanged = exchange_or_rename(&cwd, &temp, &state, || {
                Err(std::io::Error::from_raw_os_error(errno))
            })
            .unwrap();
            assert!(!exchanged, "errno {errno}");
            assert_eq!(
                std::fs::read_to_string(&state).unwrap(),
                format!("new after {errno}")
            );
            assert!(!temp.exists(), "errno {errno}: the temporary file stayed");
        }
        for errno in [libc::EACCES, libc::EIO, libc::ENOSPC] {
            std::fs::write(&state, "old").unwrap();
            std::fs::write(&temp, "new").unwrap();
            let error = exchange_or_rename(&cwd, &temp, &state, || {
                Err(std::io::Error::from_raw_os_error(errno))
            })
            .unwrap_err();
            assert_eq!(error.raw_os_error(), Some(errno));
            assert_eq!(std::fs::read_to_string(&state).unwrap(), "old");
        }
        // The real exchange, on this filesystem, and the first write of a state.
        std::fs::write(&state, "old").unwrap();
        std::fs::write(&temp, "new").unwrap();
        publish_state(&cwd, &temp, &state, false).unwrap();
        assert_eq!(std::fs::read_to_string(&state).unwrap(), "new");
        assert!(!temp.exists());
        std::fs::remove_file(&state).unwrap();
        std::fs::write(&temp, "first").unwrap();
        publish_state(&cwd, &temp, &state, false).unwrap();
        assert_eq!(std::fs::read_to_string(&state).unwrap(), "first");
        assert!(!temp.exists());
    }

    /// Everything a claim does is in the bucket it opened. Its bucket is moved away and a link
    /// to another directory put at its name while the claim is under way: the claim changes
    /// nothing there. RED BEFORE THE FIX: it renamed that directory's entry of its claim's name.
    #[tokio::test]
    async fn a_bucket_swapped_during_a_claim_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let manager = StateManager::new(dir.path().to_path_buf());
        let bucket = dir.path().join(NAMES_DIR).join(bucket_of("swapped"));
        let elsewhere = dir.path().join("elsewhere");
        let names = |of: &Path| -> Vec<std::ffi::OsString> {
            let entries = std::fs::read_dir(of).unwrap();
            entries.map(|entry| entry.unwrap().file_name()).collect()
        };
        let mut claim = Vec::new();
        let mut vm = named_state("vm-swapped", "swapped");
        let claimed = manager
            .claim_name_with_hooks(
                &mut vm,
                || {
                    claim = names(&bucket);
                    std::fs::create_dir_all(elsewhere.join(&claim[0])).unwrap();
                    std::fs::rename(&bucket, dir.path().join("moved")).unwrap();
                    std::os::unix::fs::symlink(&elsewhere, &bucket).unwrap();
                },
                || {},
            )
            .await;
        assert_eq!(claim.len(), 1, "the claim's directory alone: {claim:?}");
        assert_eq!(names(&elsewhere), claim, "{claimed:?}");
    }

    /// A lookup by PID and a listing read the state directory the store is bound to, wherever
    /// that is. RED BEFORE THE FIX: they read the one this process would have made, and found
    /// nothing.
    #[tokio::test]
    async fn the_pid_index_and_the_listing_are_the_bound_directorys() {
        let (made, bound) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let me = std::process::id();
        let mut vm = named_state("vm-bound", "bound");
        vm.pid = Some(me);
        StateManager::new(bound.path().to_path_buf())
            .save_state(&vm)
            .await
            .unwrap();
        let manager = StateManager::new(made.path().to_path_buf());
        manager.bound_dir.set(bound.path().to_path_buf()).unwrap();
        let indexed = manager.indexed_states_of_pid(me).await;
        assert_eq!(indexed.len(), 1, "by PID");
        assert_eq!(manager.state_files().unwrap().len(), 1, "the listing");
    }

    /// A bucket opened before this manager knows where the store is bound is not used after.
    /// RED BEFORE THE FIX: the bucket of the directory it would have made was kept.
    #[test]
    fn a_bucket_opened_before_the_store_is_bound_is_not_kept() {
        let (made, bound) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut manager = StateManager::new(made.path().to_path_buf());
        manager.of_store = true;
        let before = manager.bucket_to_write(VMS_DIR, "ab").unwrap();
        assert!(before.path().starts_with(made.path()));
        manager.bound_dir.set(bound.path().to_path_buf()).unwrap();
        for _ in 0..2 {
            let after = manager.bucket_to_write(VMS_DIR, "ab").unwrap();
            assert!(after.path().starts_with(bound.path()), "{after:?}");
        }
    }

    /// Two threads that open one bucket at once go on in one descriptor of it, the one kept
    /// first, as with the state directory. RED BEFORE THE FIX: the later one replaced it.
    #[test]
    fn a_bucket_opened_twice_at_once_is_kept_once() {
        let dir = tempfile::tempdir().unwrap();
        let manager = StateManager::new(dir.path().to_path_buf());
        let first = manager.bucket_to_write(VMS_DIR, "ab").unwrap();
        let late = HeldDir::open(first.path()).unwrap();
        let kept = manager.keep_bucket(&manager.held().unwrap(), VMS_DIR, "ab", late);
        assert!(Arc::ptr_eq(&kept, &first));
        let after = manager.bucket(VMS_DIR, "ab").unwrap().unwrap();
        assert!(Arc::ptr_eq(&after, &first));
    }

    /// A sweep judges a PID entry by the state that is at its path, not by the bucket this
    /// manager holds for its own VM, which may have been moved away. RED BEFORE THE FIX: the
    /// entry of a live VM was removed.
    #[tokio::test]
    async fn a_sweep_keeps_the_pid_entry_of_a_vm_in_a_bucket_put_where_a_held_one_was() {
        let dir = tempfile::tempdir().unwrap();
        let me = std::process::id();
        let vm = |vm_id: &str| {
            let mut state = named_state(vm_id, vm_id);
            state.pid = Some(me);
            state
        };
        let bucket = bucket_of("vm-own");
        let other = (0..)
            .map(|n| format!("vm-{n}"))
            .find(|id| bucket_of(id) == bucket)
            .unwrap();
        let manager = StateManager::new(dir.path().to_path_buf());
        manager.save_state(&vm("vm-own")).await.unwrap();
        let path = dir.path().join(VMS_DIR).join(&bucket);
        std::fs::rename(path, dir.path().join("moved")).unwrap();
        let second = StateManager::new(dir.path().to_path_buf());
        second.save_state(&vm(&other)).await.unwrap();

        manager.sweep_pid_index();
        assert!(manager.pid_entry(me, &other).exists());
        // Its own state is not at the path either, so its own entry is stale there.
        assert!(!manager.pid_entry(me, "vm-own").exists());
    }

    /// The state directory's owner can remove it and put a link to another directory at its
    /// path. A manager that has it open makes nothing behind the link. RED BEFORE THE FIX: it
    /// opened the path again and wrote the claim and the state there.
    #[tokio::test]
    async fn a_removed_state_directory_is_not_looked_for_again() {
        let root = tempfile::tempdir().unwrap();
        let [dir, victim] = ["state", "victim"].map(|n| root.path().join(n));
        std::fs::create_dir(&victim).unwrap();
        let manager = StateManager::new(dir.clone());
        manager.init().await.unwrap();
        let mut vm = named_state("vm-again", "again");
        manager.claim_name(&mut vm).await.unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&victim, &dir).unwrap();
        let claimed = manager.claim_name(&mut vm).await;
        let saved = manager.save_state(&vm).await;
        assert_eq!(top_level(&victim), [""; 0], "{claimed:?} {saved:?}");
        for error in [claimed.unwrap_err(), saved.unwrap_err()] {
            assert!(
                format!("{error:#}").contains("ENOENT") || is_not_found(&error),
                "{error:#}"
            );
        }
    }

    /// The state directory's owner can put a link to another directory at its path during the
    /// conversion of layout 1. What is locked, scanned, marked and removed is in the directory
    /// that was opened. RED BEFORE THE FIX: the files were removed behind the link.
    #[tokio::test]
    async fn a_conversion_removes_nothing_behind_a_link_put_at_its_path() {
        let root = tempfile::tempdir().unwrap();
        let [dir, moved, victim] = ["state", "moved", "victim"].map(|n| root.path().join(n));
        for made in [&dir, &victim] {
            std::fs::create_dir(made).unwrap();
            drop(old_launch_in_progress(made));
        }
        let before = tree(&victim);
        let swapped = std::rc::Rc::new(std::cell::Cell::new(false));
        let hook = {
            let (dir, moved, victim) = (dir.clone(), moved.clone(), victim.clone());
            let swapped = swapped.clone();
            crate::utils::lock_open_hook::set(move |_| {
                if !swapped.replace(true) {
                    std::fs::rename(&dir, &moved).unwrap();
                    std::os::unix::fs::symlink(&victim, &dir).unwrap();
                }
            })
        };
        let converted = StateManager::new(dir).init().await;
        drop(hook);
        assert!(swapped.get(), "the conversion took no lock");
        assert_eq!(tree(&victim), before, "{converted:?}");
        converted.unwrap();
        assert_eq!(top_level(&moved), [LAYOUT_FILE, "names.lock"]);
    }

    /// The state directory is moved away and another put at its path once the conversion has
    /// it open: the running VMs of an older layout are looked for in the one that would be
    /// marked. RED BEFORE THE FIX: they were looked for at the path, and the store with the
    /// running VM was marked.
    #[tokio::test]
    async fn a_conversion_looks_for_running_vms_in_the_directory_it_marks() {
        let me = std::process::id();
        let vm_id = "vm-moved";
        for (marker, bucket) in [
            (LAYOUT_3, bucket_of(vm_id)),
            (LAYOUT_2, bucket_of(vm_id)[..1].to_string()),
        ] {
            let root = tempfile::tempdir().unwrap();
            let [dir, moved] = ["state", "moved"].map(|n| root.path().join(n));
            let vms = dir.join(VMS_DIR).join(bucket);
            std::fs::create_dir_all(&vms).unwrap();
            std::fs::write(dir.join(LAYOUT_FILE), format!("{marker}\n")).unwrap();
            let mut running = named_state(vm_id, "moved-web");
            running.pid = Some(me);
            running.pid_start_time = process_start_time(me);
            let state = serde_json::to_string(&running).unwrap();
            std::fs::write(vms.join(format!("{vm_id}.json")), state).unwrap();

            let manager = StateManager::new(dir.clone());
            manager.held().unwrap();
            std::fs::rename(&dir, &moved).unwrap();
            std::fs::create_dir(&dir).unwrap();
            let refused = manager.init().await;
            assert_eq!(
                std::fs::read_to_string(moved.join(LAYOUT_FILE)).unwrap(),
                format!("{marker}\n"),
                "marked with a VM of layout {marker} running: {refused:?}"
            );
            let refused = format!("{:#}", refused.unwrap_err());
            assert!(refused.contains("'moved-web'"), "{refused}");
        }
    }

    /// The listing of state files is of the directory the store is bound to, also when
    /// another first writer bound it elsewhere after this manager was made. RED BEFORE THE
    /// FIX: it listed the directory this process would have bound, and found nothing.
    ///
    /// The check runs in a child, this test again: the store is the process's, and a
    /// FCVM_RUNTIME_DIR of the lane would settle where it is bound.
    #[test]
    fn listing_state_files_of_a_store_bound_elsewhere_lists_that_directory() {
        use crate::runtime_dir::{bind, Access, Host, Place, RuntimeDir};
        use std::os::unix::fs::PermissionsExt;
        const CHILD: &str = "FCVM_TEST_STATE_FILES_ROOT";
        const RAN: &str = "listed the bound directory";
        let Some(root) = std::env::var_os(CHILD).map(PathBuf::from) else {
            let root = tempfile::tempdir().unwrap();
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "state::manager::tests::listing_state_files_of_a_store_bound_elsewhere_lists_that_directory",
                    "--nocapture",
                ])
                .env(CHILD, root.path())
                .env_remove("FCVM_RUNTIME_DIR")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            // A name that matches no test exits 0 with nothing run.
            assert!(
                out.status.success() && stdout.contains(RAN),
                "{}:\n{stdout}\n{stderr}",
                out.status
            );
            return;
        };
        // The bind refuses a base that others can write, which a umask of 002 makes.
        std::fs::set_permissions(&root, PermissionsExt::from_mode(0o755)).unwrap();
        let data = root.join("data");
        std::fs::create_dir(&data).unwrap();
        crate::paths::init_with_paths(&data, root.join("assets"));
        let manager = StateManager::new(crate::paths::state_dir());
        assert!(manager.of_store && manager.state_files().unwrap().is_empty());

        let elsewhere = RuntimeDir {
            dir: root.join("elsewhere"),
            place: Place::Named,
            followed: false,
        };
        let bound = bind(&data, &elsewhere, Access::Write, &Host::current().unwrap())
            .unwrap()
            .unwrap();
        assert_ne!(bound.dir.join("state"), manager.dir());
        write_state_file(&bound.dir.join("state"), &named_state("vm-there", "there"));
        let listed = manager.state_files().unwrap();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].starts_with(&bound.dir), "{listed:?}");
        println!("{RAN}");
    }

    /// A state directory removed under a manager that has it open has no state to delete.
    #[tokio::test]
    async fn a_delete_after_the_state_directory_is_gone_succeeds() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("state");
        let manager = StateManager::new(dir.clone());
        let mut vm = named_state("vm-gone", "gone");
        manager.init().await.unwrap();
        manager.claim_name(&mut vm).await.unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        manager.delete_state("vm-gone").await.unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn a_zombie_is_not_a_live_owner() {
        let child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        let start = crate::utils::process_start_time(pid);
        let mut state = named_state("vm-zombie", "slot-3");
        state.pid = Some(pid);
        state.pid_start_time = start;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
            let state_field = stat.rsplit_once(')').unwrap().1.split_whitespace().next();
            if state_field == Some("Z") {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "`true` did not exit");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            !owner_is_live(&state),
            "an exited, unreaped process is not live"
        );
        let mut child = child;
        child.wait().unwrap();

        state.pid = Some(std::process::id());
        state.pid_start_time = crate::utils::process_start_time(std::process::id());
        assert!(owner_is_live(&state), "this test process is live");
    }

    #[repr(C)]
    struct SockFilter {
        code: u16,
        jt: u8,
        jf: u8,
        k: u32,
    }

    #[repr(C)]
    struct SockFprog {
        len: u16,
        filter: *const SockFilter,
    }

    /// Fail each of `syscalls` with EPERM on this thread, and on what it starts, from here on.
    pub(super) fn forbid_with_eperm(syscalls: &[libc::c_long]) {
        const BPF_LD: u16 = 0x00;
        const BPF_W: u16 = 0x00;
        const BPF_ABS: u16 = 0x20;
        const BPF_JMP: u16 = 0x05;
        const BPF_JEQ: u16 = 0x10;
        const BPF_K: u16 = 0x00;
        const BPF_RET: u16 = 0x06;
        const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
        const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
        const SECCOMP_MODE_FILTER: libc::c_ulong = 2;

        let op = |code, jf, k| SockFilter { code, jt: 0, jf, k };
        let mut filter = vec![op(BPF_LD | BPF_W | BPF_ABS, 0, 0)];
        for syscall in syscalls {
            // Another syscall skips the refusal that follows.
            filter.push(op(BPF_JMP | BPF_JEQ | BPF_K, 1, *syscall as u32));
            filter.push(op(
                BPF_RET | BPF_K,
                0,
                SECCOMP_RET_ERRNO | (libc::EPERM as u32),
            ));
        }
        filter.push(op(BPF_RET | BPF_K, 0, SECCOMP_RET_ALLOW));
        let prog = SockFprog {
            len: filter.len() as u16,
            filter: filter.as_ptr(),
        };
        // SAFETY: installing a valid read-only BPF seccomp filter on this test child thread.
        unsafe {
            assert_eq!(
                libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0),
                0,
                "PR_SET_NO_NEW_PRIVS: {}",
                std::io::Error::last_os_error()
            );
            assert_eq!(
                libc::prctl(
                    libc::PR_SET_SECCOMP,
                    SECCOMP_MODE_FILTER,
                    &prog as *const SockFprog,
                    0,
                    0
                ),
                0,
                "PR_SET_SECCOMP: {}",
                std::io::Error::last_os_error()
            );
        }
    }

    /// Hot single-VM state operations (`save_state`, `load_state`, `update_state`,
    /// `delete_state`) and runtime-dir removal must not spawn Tokio blocking-pool OS threads
    /// (`clone`/`clone3`), which contend on kernel `tasklist_lock` at high start rates. That
    /// holds for states on tmpfs, where a host that starts many VMs has them; on a disk
    /// `update_state` uses one, since a write there can wait.
    #[test]
    fn state_lifecycle_and_runtime_dir_spawn_no_os_threads() {
        const CHILD_ENV: &str = "FCVM_TEST_NO_CLONE_STATE_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            use clap::Parser;
            let dir = tempfile::tempdir().expect("tempdir");
            let runtime_dir = dir.path().join("vm-runtime");
            std::fs::create_dir_all(&runtime_dir).expect("mkdir runtime_dir");
            std::fs::write(runtime_dir.join("marker"), b"ok").expect("write marker");
            let cli = crate::cli::Cli::try_parse_from([
                "fcvm", "snapshot", "run", "--pid", "1", "--name", "c",
            ])
            .expect("parse snapshot run CLI");

            forbid_with_eperm(&[libc::SYS_clone3, libc::SYS_clone]);

            let rt = crate::cli::build_runtime(&cli.cmd)
                .expect("build_runtime for snapshot run must not spawn OS worker threads");

            rt.block_on(async {
                let manager = StateManager::new(dir.path().to_path_buf());
                // As on tmpfs, wherever the test's directory is.
                manager.rename_replaces.set(true).unwrap();
                manager.init().await.expect("init");
                let state = named_state("vm-noclone", "noclone-slot");
                manager.save_state(&state).await.expect("save_state");
                let loaded = manager.load_state("vm-noclone").await.expect("load_state");
                assert_eq!(loaded.vm_id, "vm-noclone");
                let updated = manager
                    .update_state("vm-noclone", |s| {
                        s.health_status = crate::state::HealthStatus::Healthy;
                    })
                    .await
                    .expect("update_state")
                    .expect("state existed");
                assert_eq!(updated.health_status, crate::state::HealthStatus::Healthy);
                manager
                    .delete_state("vm-noclone")
                    .await
                    .expect("delete_state");
                crate::commands::common::remove_runtime_dir(&runtime_dir)
                    .await
                    .expect("remove_runtime_dir");
                assert!(!runtime_dir.exists());

                let ensured = dir.path().join("ensured/nested");
                crate::paths::ensure_dir_async(&ensured)
                    .await
                    .expect("ensure_dir_async");
                assert!(ensured.is_dir());

                let vm_id = "vm-0123456789abcdef0123456789abcdef";
                let data_dir = dir.path().join("data");
                let vm_disks_dir = crate::paths::vm_disk_dir_under(&data_dir, vm_id).join("disks");
                std::fs::create_dir_all(&vm_disks_dir).expect("mkdir vm_disks");
                let rootfs = vm_disks_dir.join("rootfs.raw");
                std::fs::write(&rootfs, b"disk").expect("write rootfs");
                let store = crate::storage::vm_disks::VmDiskStore::open(
                    &data_dir,
                    crate::utils::effective_uid(),
                );
                let taken = store
                    .take_inline(vm_id, &rootfs)
                    .await
                    .expect("take_inline");
                assert_eq!(taken.rootfs, rootfs);
                store.retire(vm_id).await.expect("retire");
                assert!(!vm_disks_dir.exists());

                crate::storage::cleaner::drop_deleted_subvolumes_async(dir.path()).await;

                let snaps = dir.path().join("snapshots");
                let snap_dir = snaps.join("snap1");
                std::fs::create_dir_all(&snap_dir).expect("mkdir snap1");
                let snap_json = r#"{
                    "name": "snap1",
                    "vm_id": "vm-src",
                    "generation_id": "5d2cb020-b470-498d-a252-f6b6ca75b712",
                    "network_boundary_version": 1,
                    "container_start_version": 1,
                    "source_vsock_socket_path": "/source/vsock.sock",
                    "memory_path": "/m",
                    "vmstate_path": "/v",
                    "disk_path": "/d",
                    "created_at": "2024-01-15T10:30:00Z",
                    "snapshot_type": "User",
                    "kind": "Full",
                    "metadata": {
                        "image": "alpine:latest",
                        "vcpu": 1,
                        "memory_mib": 128,
                        "network_config": { "tap_device": "tap0", "guest_mac": "AA:BB:CC:DD:EE:FF" }
                    }
                }"#;
                std::fs::write(snap_dir.join("config.json"), snap_json).expect("write config.json");
                let snap_mgr = crate::storage::snapshot::SnapshotManager::new(snaps);
                let (loaded_cfg, _gen) = snap_mgr
                    .load_snapshot_with_generation("snap1")
                    .await
                    .expect("load_snapshot_with_generation");
                assert_eq!(loaded_cfg.name, "snap1");
            });
            return;
        }

        let exe = std::env::current_exe().expect("current_exe");
        let output = std::process::Command::new(exe)
            .args([
                "--exact",
                "state::manager::tests::state_lifecycle_and_runtime_dir_spawn_no_os_threads",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .env_remove("FCVM_RUNTIME_WORKERS")
            .output()
            .expect("spawn seccomp child");
        assert!(
            output.status.success(),
            "child test failed ({}):\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }
}

/// Root in a state directory that another user owns.
#[cfg(all(test, feature = "privileged-tests"))]
mod planted_link_tests {
    use super::tests::forbid_with_eperm;
    use super::*;
    use crate::storage::handover::made_dir_hook;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{chown, symlink, MetadataExt, PermissionsExt};

    const OWNER: u32 = 54321;

    /// A state directory of [`OWNER`]'s in a directory of root's, and its manager.
    fn owners_state() -> (tempfile::TempDir, PathBuf, StateManager) {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        std::fs::create_dir(&state).unwrap();
        chown(&state, Some(OWNER), Some(OWNER)).unwrap();
        let manager = StateManager::new(state.clone());
        (root, state, manager)
    }

    /// `dir`, held open as the manager holds a bucket.
    fn held(dir: &Path) -> HeldDir {
        HeldDir::open(dir).unwrap()
    }

    const CLAIM: &str = ".claim.1.1.vm-1";

    fn token() -> NameToken {
        NameToken {
            pid: 1,
            start: 1,
            vm_id: "vm-1".to_string(),
        }
    }

    /// The state directory's owner can put a link to a directory of root's where root is about
    /// to look for a bucket or for the directory above it. Root refuses it and writes nothing
    /// behind it. RED BEFORE THE FIX: with the link above the bucket, root found the bucket
    /// through it, took it for its own and made the claim there.
    #[tokio::test]
    async fn root_writes_nothing_behind_a_link_in_the_state_directory() {
        let uid = |path: &Path| std::fs::symlink_metadata(path).unwrap().uid();
        let bucket = bucket_of("shared");
        let mut vm = VmState::new("vm-linked".into(), "image".into(), 1, 128);
        vm.name = Some("shared".to_string());
        // Control: what root makes in directories of the owner's is the owner's.
        let (_root, state, manager) = owners_state();
        manager.claim_name(&mut vm.clone()).await.unwrap();
        for made in [state.join(NAMES_DIR), manager.name_slot("shared")] {
            assert_eq!(uid(&made), OWNER, "{}", made.display());
        }

        for planted in [NAMES_DIR.to_string(), format!("{NAMES_DIR}/{bucket}")] {
            let (root, state, manager) = owners_state();
            let victim = root.path().join("victim");
            std::fs::create_dir(&victim).unwrap();
            std::fs::create_dir(victim.join(&bucket)).unwrap();
            if planted != NAMES_DIR {
                manager.bucket_dir(NAMES_DIR, "other").unwrap();
            }
            symlink(&victim, state.join(&planted)).unwrap();
            let claimed = manager.claim_name(&mut vm.clone()).await;
            for dir in [victim.clone(), victim.join(&bucket)] {
                let names = std::fs::read_dir(dir)
                    .unwrap()
                    .map(|e| e.unwrap().file_name());
                let names: Vec<_> = names.filter(|name| *name != *bucket).collect();
                assert!(names.is_empty(), "{planted}: {names:?}");
            }
            let refused = format!("{:#}", claimed.unwrap_err());
            assert!(refused.contains("run this command again"), "{refused}");
        }
    }

    /// A filesystem that refuses to give a directory away is asked once: the directories after
    /// the first are made root's at once, not made, refused, removed and made again.
    #[test]
    fn a_refused_owner_is_remembered() {
        let (_root, state, manager) = owners_state();
        let names = state.join(NAMES_DIR);
        std::fs::create_dir(&names).unwrap();
        chown(&names, Some(OWNER), Some(OWNER)).unwrap();
        let tried = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    forbid_with_eperm(&[libc::SYS_fchown, libc::SYS_fchownat]);
                    let mut tried = Vec::new();
                    for bucket in ["aa", "ab", "ac"] {
                        let ran = std::rc::Rc::new(std::cell::Cell::new(false));
                        let run = ran.clone();
                        made_dir_hook::set(move |_| run.set(true));
                        manager.bucket_dir(NAMES_DIR, bucket).unwrap();
                        tried.push(ran.get());
                    }
                    tried
                })
                .join()
                .unwrap()
        });
        assert_eq!(tried, [true, false, false]);
        for bucket in ["aa", "ab", "ac"] {
            let meta = std::fs::metadata(names.join(bucket)).unwrap();
            assert_eq!((meta.uid(), meta.mode() & 0o7777), (0, 0o755), "{bucket}");
        }
    }

    /// Only a refused chown is remembered. RED BEFORE THE FIX: a rename refused with the same
    /// errno was, and every directory after it stayed root's.
    #[test]
    fn a_refused_rename_is_not_a_refused_owner() {
        let (_root, state, manager) = owners_state();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                forbid_with_eperm(&[libc::SYS_renameat2]);
                manager.bucket_dir(NAMES_DIR, "aa").unwrap_err();
            });
        });
        manager.bucket_dir(NAMES_DIR, "aa").unwrap();
        for made in [state.join(NAMES_DIR), state.join(NAMES_DIR).join("aa")] {
            assert_eq!(std::fs::metadata(&made).unwrap().uid(), OWNER, "{made:?}");
        }
    }

    /// The state directory's owner can remove the empty directory root has just made for them
    /// and put a directory of root's in its place. It stays root's. RED BEFORE THE FIX: it was
    /// given to them.
    #[test]
    fn a_directory_put_where_root_made_one_stays_roots() {
        let (root, state, manager) = owners_state();
        let from = root.path().join("one");
        std::fs::create_dir(&from).unwrap();
        std::fs::write(from.join("kept"), "").unwrap();
        // A descriptor finds it wherever it is moved.
        let victim = std::fs::File::open(&from).unwrap();
        made_dir_hook::set(move |staged| {
            std::fs::remove_dir(staged).unwrap();
            std::fs::rename(&from, staged).unwrap();
        });
        manager.shared_dir(&held(&state), NAMES_DIR).unwrap();
        assert!(!root.path().join("one").exists(), "the step did not run");
        assert_eq!(victim.metadata().unwrap().uid(), 0);
    }

    /// Something can be at a claim's name before root makes the claim. Root writes nothing
    /// through it and gives none of it away: a claim takes the place of a link, or of an
    /// earlier claim, and fails on a directory it cannot remove. RED BEFORE THE FIX: the token
    /// was written in the directory of root's behind the link, and in place of the file of
    /// root's a link at the token's name led to, which was then readable by everyone.
    #[test]
    fn nothing_at_a_claims_name_is_written_through() {
        let mut wrong = Vec::new();
        for plant in [
            "a link",
            "a directory of root's",
            "a link at the token's name",
        ] {
            let (root, state, manager) = owners_state();
            let victim = root.path().join("victim");
            let kept = victim.join("kept");
            std::fs::create_dir(&victim).unwrap();
            std::fs::write(&kept, "root's").unwrap();
            std::fs::set_permissions(&kept, PermissionsExt::from_mode(0o600)).unwrap();
            let kept_open = std::fs::File::open(&victim).unwrap();
            let claim = state.join(CLAIM);
            match plant {
                "a link" => symlink(&victim, &claim).unwrap(),
                "a directory of root's" => std::fs::rename(&victim, &claim).unwrap(),
                _ => {
                    std::fs::create_dir(&claim).unwrap();
                    chown(&claim, Some(OWNER), Some(OWNER)).unwrap();
                    symlink(&kept, claim.join("1.1.vm-1")).unwrap();
                }
            }
            let slot = state.join("slot");
            let claimed = manager
                .rename_claim_onto_slot("name", &token(), &held(&state), CLAIM, "slot", || {})
                .is_ok();
            // Wherever it is now.
            let victim = PathBuf::from(format!("/proc/self/fd/{}", kept_open.as_raw_fd()));
            let kept = victim.join("kept");
            let meta = std::fs::metadata(&kept).unwrap();
            let found = (
                claimed,
                std::fs::read_dir(&victim).unwrap().count(),
                std::fs::read_to_string(&kept).unwrap(),
                (meta.uid(), meta.mode() & 0o7777),
                kept_open.metadata().unwrap().uid(),
            );
            let expected = (
                plant != "a directory of root's",
                1,
                "root's".to_string(),
                (0, 0o600),
                0,
            );
            if found != expected {
                wrong.push(format!("{plant}: {found:?}, expected {expected:?}"));
            }
            if claimed {
                let made = std::fs::symlink_metadata(slot.join("1.1.vm-1"));
                if !made.is_ok_and(|made| made.is_file()) {
                    wrong.push(format!("{plant}: the token is not a file"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A claim root makes is the state directory's owner's with its token in it, both with
    /// their modes, and one that is no longer the directory root made gets no token. RED
    /// BEFORE THE FIX: the token stayed root's, and a swapped claim was not an error.
    #[test]
    fn a_claim_root_makes_changes_hands_with_its_token() {
        let (root, state, manager) = owners_state();
        let (claim, slot) = (state.join(CLAIM), state.join("slot"));
        let mut seen = Vec::new();
        manager
            .rename_claim_onto_slot("name", &token(), &held(&state), CLAIM, "slot", || {
                for path in [claim.clone(), claim.join("1.1.vm-1")] {
                    let meta = std::fs::symlink_metadata(path).unwrap();
                    seen.push((meta.uid(), meta.gid(), meta.mode() & 0o7777));
                }
            })
            .unwrap();
        assert_eq!(seen, [(OWNER, OWNER, 0o755), (OWNER, OWNER, 0o644)]);
        std::fs::remove_dir_all(&slot).unwrap();

        for plant in ["link", "directory"] {
            let victim = root.path().join(plant);
            std::fs::create_dir(&victim).unwrap();
            std::fs::write(victim.join("kept"), "").unwrap();
            let kept_open = std::fs::File::open(&victim).unwrap();
            made_dir_hook::set(move |made| {
                std::fs::remove_dir(made).unwrap();
                match plant {
                    "link" => symlink(&victim, made).unwrap(),
                    _ => std::fs::rename(&victim, made).unwrap(),
                }
            });
            manager
                .rename_claim_onto_slot("name", &token(), &held(&state), CLAIM, "slot", || {})
                .expect_err(plant);
            assert_eq!(kept_open.metadata().unwrap().uid(), 0, "{plant}");
            let inside = PathBuf::from(format!("/proc/self/fd/{}", kept_open.as_raw_fd()));
            assert_eq!(std::fs::read_dir(inside).unwrap().count(), 1, "{plant}");
            if claim.is_symlink() {
                std::fs::remove_file(&claim).unwrap();
            }
        }
    }

    /// What a root killed in the middle of a claim leaves does not stop the state directory's
    /// owner: their sweep removes the claim that was already theirs, and one that was still
    /// root's holds no name and waits for a sweep of root's. A name a killed root holds is
    /// the owner's to take over.
    #[test]
    fn the_owner_sweeps_and_claims_after_a_killed_root() {
        let (root, state, manager) = owners_state();
        std::fs::set_permissions(root.path(), PermissionsExt::from_mode(0o755)).unwrap();
        let slot = manager.name_slot("shared");
        let held = manager
            .bucket_to_write(NAMES_DIR, &bucket_of("shared"))
            .unwrap();
        // No process has these PIDs.
        let dead = |pid: u32| NameToken {
            pid,
            start: 1,
            vm_id: format!("vm-{pid}"),
        };
        let claim_name = |pid| format!("{CLAIM_PREFIX}{}", dead(pid).file_name());
        let claim = |pid| held.path().join(claim_name(pid));
        let (holder, handed, unhanded) = (4_000_000_000, 4_000_000_001, 4_000_000_002);
        let (name, claimed) = (slot_name("shared"), claim_name(holder));
        manager
            .rename_claim_onto_slot("shared", &dead(holder), &held, &claimed, &name, || {})
            .unwrap();
        make_claim_dir(&held, &claim_name(handed), &dead(handed), b"").unwrap();
        // Killed before the claim changed hands.
        std::fs::create_dir(claim(unhanded)).unwrap();
        std::fs::write(claim(unhanded).join(dead(unhanded).file_name()), "").unwrap();

        std::thread::scope(|scope| {
            scope.spawn(|| {
                // The system call changes this thread alone, which the libc function does not.
                // SAFETY: it takes three integers.
                let changed = unsafe { libc::syscall(libc::SYS_setresuid, -1, OWNER, -1) };
                assert_eq!(changed, 0);
                let owners = StateManager::new(state.clone());
                owners.sweep_name_index();
                assert!(!slot.exists(), "the name of the killed holder");
                assert!(!claim(handed).exists(), "the claim that was the owner's");
                assert!(claim(unhanded).exists(), "the claim that was still root's");
                let mut vm = VmState::new("vm-owners".into(), "image".into(), 1, 128);
                vm.name = Some("shared".to_string());
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(owners.claim_name(&mut vm))
                    .unwrap();
            });
        });
        assert_eq!(std::fs::metadata(&slot).unwrap().uid(), OWNER);
        manager.sweep_name_index();
        assert!(!claim(unhanded).exists(), "root's sweep left root's claim");
        assert!(slot.exists(), "root's sweep took a live VM's name");
    }

    /// A directory of the state directory that another process made first is used only when it
    /// is a directory, of the state directory's owner or root. RED BEFORE THE FIX: whatever was
    /// at the name was returned.
    #[test]
    fn a_directory_made_first_is_looked_at() {
        let mut taken = Vec::new();
        for first in ["the owner's", "root's", "another user's", "a link"] {
            let (root, state, manager) = owners_state();
            let (elsewhere, names) = (root.path().join("elsewhere"), state.join(NAMES_DIR));
            std::fs::create_dir(&elsewhere).unwrap();
            made_dir_hook::set(move |_| {
                if first == "a link" {
                    return symlink(&elsewhere, &names).unwrap();
                }
                std::fs::create_dir(&names).unwrap();
                let uid = match first {
                    "the owner's" => OWNER,
                    "root's" => 0,
                    _ => OWNER + 1,
                };
                chown(&names, Some(uid), Some(uid)).unwrap();
            });
            match manager.shared_dir(&held(&state), NAMES_DIR) {
                Ok(_) => taken.push(first),
                Err(error) => {
                    let error = format!("{error:#}");
                    assert!(error.contains("run this command again"), "{first}: {error}");
                }
            }
        }
        assert_eq!(taken, ["the owner's", "root's"]);
    }
}
