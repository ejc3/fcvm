//! The pool: VM disk directories made ahead of time by one owner per store and user, and lent
//! to starting VMs by one rename.
//!
//! An entry is `vm-disks/<b>/.pool-<uid>-<src>-<slot>`, a disk directory whose `disks/` is a
//! subvolume snapshot of a snapshot's `disk/` with `disk.raw` already named `rootfs.raw`.
//! `<src>` is the UUID of that `disk/` subvolume, so a new generation of the snapshot (a new
//! subvolume, a new UUID) matches none of the old entries.
//!
//! - Lend: a start reads its source's share (entries per bucket) from the demand file with
//!   one pread, then renames slot names of its bucket onto its empty `<vm_id>` directory (same
//!   parent), starting at a slot derived from the vm_id, until one rename succeeds. ENOENT is
//!   an empty slot. It lists no directory: a bucket also holds the disk directories of every
//!   VM alive in it, so a listing grows with them. It then checks that the entry's `disks/`
//!   was snapshotted from the source it asked for (`parent_uuid`). The rename is the claim: a
//!   racing taker gets ENOENT and tries the next slot. The start then sends one datagram to
//!   `.pool/owner-<uid>.wake` naming its bucket, so the owner counts that bucket again.
//! - Miss: with no entry, the start asks the owner over `.pool/owner-<uid>.sock`. The owner
//!   makes an entry in the lowest free slot of that bucket first in its next batch and
//!   answers its name; the start
//!   renames it and checks it as a lend. No owner, an answer of no, a connection broken
//!   twice, or [`QUEUE_GUARD`] with no answer: the start makes its disks itself.
//! - Owner: the process holding `.pool/owner-<uid>.lock`. Every eligible `snapshot serve`
//!   waits for it on a thread of its own; a dead owner's lock goes with its process. A serve's
//!   demand is `.pool/want-<uid>-<src>`, held with a shared flock while the serve runs; the
//!   owner counts a demand live while it cannot take that file's lock exclusively. Each pass
//!   the owner trashes the entries of every source without a live demand (or whose demand's
//!   `disk/` no longer has that UUID), then makes up to [`BATCH`] entries under this user's
//!   drain lock, waiting for it, so no snapshot is made while this user's drain destroys,
//!   then drains.
//!   `.pool/pooled-<uid>` says an owner has made entries; a reclaim that finds it with no
//!   owner trashes this user's entries (`reclaim_orphans`).

use super::ops::{SubvolumeOps, DISKS};
use super::trash::{self, Trash};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, info, warn};

/// The name of a snapshot's root disk in its `disk/` subvolume.
pub(super) const ROOT_NAME: &str = "disk.raw";
/// The name of a VM's root disk in its `disks/`.
const ROOTFS: &str = "rootfs.raw";
const BUCKETS: usize = 256;
/// The most entries one refill batch makes.
pub(super) const BATCH: usize = 256;
/// The most snapshots a batch has in flight, which share transaction commits.
const IN_FLIGHT: usize = 64;
/// How long a start waits for the owner to answer a queued miss.
pub(super) const QUEUE_GUARD: Duration = Duration::from_secs(120);
/// How long an idle owner waits before it looks at the demands again.
const IDLE_WAIT_MS: i32 = 1000;
/// Every this many passes the owner counts every bucket again, in case a wake was lost.
const RECOUNT_EVERY: u64 = 30;

/// The most entries of one source an owner keeps in one bucket (a depth over
/// `MAX_SHARE * BUCKETS` keeps this many). A queued miss may take a slot up to [`SLOTS`].
const MAX_SHARE: usize = 64;

/// Slots per bucket and source, so the slots present fit one `u128`.
const SLOTS: usize = 128;

/// Entries per bucket of a demand of `depth`.
fn share_of(depth: usize) -> usize {
    depth.div_ceil(BUCKETS).min(MAX_SHARE)
}

/// A pool source: the UUID of a snapshot's `disk/` subvolume.
pub(super) type Src = [u8; 16];

fn hex(src: &Src) -> String {
    src.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn parse_hex(text: &str) -> Option<Src> {
    let mut out = [0u8; 16];
    if text.len() != 32 {
        return None;
    }
    for (at, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(at * 2..at * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

/// The `disk/` directory and source UUID of `source` when it can be pooled: `disk/disk.raw`
/// in a subvolume this process may snapshot into disks it owns.
pub(super) fn source_of(ops: &dyn SubvolumeOps, source: &Path) -> Option<(PathBuf, Src)> {
    let disk = source.parent()?;
    (source.file_name()? == ROOT_NAME
        && disk.file_name()? == crate::storage::snapshot::SNAPSHOT_DISK_SUBDIR)
        .then_some(())?;
    Some((disk.to_path_buf(), ops.source_uuid(disk)?))
}

fn bucket_dir(vm_disks: &Path, bucket: usize) -> PathBuf {
    vm_disks.join(format!("{bucket:02x}"))
}

/// The name prefix of every pool entry, ready (`.pool-<uid>-<src>-<slot>`) or in the
/// making (`.pool-tmp-<uid>-<key>`).
pub(super) const ENTRY_PREFIX: &str = ".pool-";

/// The prefix of this user's ready entries of `src`.
fn entry_prefix(uid: u32, src: &Src) -> String {
    format!("{ENTRY_PREFIX}{uid}-{}-", hex(src))
}

/// The name of this user's entry of `src` in `slot`.
fn slot_name(uid: u32, src: &Src, slot: usize) -> String {
    format!("{}{slot}", entry_prefix(uid, src))
}

/// The source of `name` when it is one of this user's ready entries.
fn entry_src(uid: u32, name: &OsStr) -> Option<Src> {
    let rest = name.to_str()?.strip_prefix(&format!(".pool-{uid}-"))?;
    parse_hex(rest.get(..32)?).filter(|_| rest.get(32..33) == Some("-"))
}

/// The slot of `name` when it is one of this user's ready entries with a slot name.
fn entry_slot(uid: u32, name: &OsStr) -> Option<(Src, usize)> {
    let src = entry_src(uid, name)?;
    let slot = name.to_str()?.get(entry_prefix(uid, &src).len()..)?;
    // Only the name `slot_name` gives: decimal, no sign, no leading zero.
    let canonical = slot == "0"
        || (!slot.starts_with('0') && !slot.is_empty() && slot.bytes().all(|b| b.is_ascii_digit()));
    let slot: usize = slot.parse().ok().filter(|_| canonical)?;
    (slot < SLOTS).then_some((src, slot))
}

/// The share of `src`'s demand, from its demand file: one open and one pread, no listing.
fn demand_share(pool: &Path, uid: u32, src: &Src) -> Option<usize> {
    let file = trash::open_in(pool, &format!("want-{uid}-{}", hex(src)), false, 0o600).ok()?;
    let mut bytes = [0u8; 21];
    let read = file.read_at(&mut bytes, 0).ok()?;
    let line = bytes[..read].split(|byte| *byte == b'\n').next()?;
    let depth: usize = std::str::from_utf8(line).ok()?.parse().ok()?;
    Some(share_of(depth)).filter(|share| *share > 0)
}

/// The slot a start in `vm_dir` tries first, so starts in one bucket spread over the slots.
fn first_slot(vm_dir: &Path, share: usize) -> usize {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    vm_dir.file_name().hash(&mut hasher);
    (hasher.finish() % share as u64) as usize
}

/// Whether `text` is a number as `format!` writes one: decimal, no sign, no leading zero.
fn is_canonical_decimal(text: &str) -> bool {
    text == "0"
        || (!text.is_empty() && !text.starts_with('0') && text.bytes().all(|b| b.is_ascii_digit()))
}

fn is_lower_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether `name` is a pool entry's name, of any user, exactly: ready
/// (`.pool-<uid>-<32 hex>-<slot>`, a slot below [`SLOTS`]) or in the making
/// (`.pool-tmp-<uid>-<16 hex>`).
pub(super) fn is_entry_name(name: &OsStr) -> bool {
    let Some(rest) = name
        .to_str()
        .and_then(|name| name.strip_prefix(ENTRY_PREFIX))
    else {
        return false;
    };
    let uid_ok = |uid: &str| is_canonical_decimal(uid) && uid.parse::<u32>().is_ok();
    if let Some(tmp) = rest.strip_prefix("tmp-") {
        return tmp
            .split_once('-')
            .is_some_and(|(uid, key)| uid_ok(uid) && is_lower_hex(key, 16));
    }
    let mut fields = rest.splitn(3, '-');
    let (Some(uid), Some(src), Some(slot)) = (fields.next(), fields.next(), fields.next()) else {
        return false;
    };
    uid_ok(uid)
        && is_lower_hex(src, 32)
        && is_canonical_decimal(slot)
        && slot.parse::<usize>().is_ok_and(|slot| slot < SLOTS)
}

fn is_tmp_name(uid: u32, name: &OsStr) -> bool {
    name.to_str()
        .is_some_and(|name| name.starts_with(&format!(".pool-tmp-{uid}-")))
}

fn key() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..16].to_string()
}

fn socket_path(pool: &Path, uid: u32) -> PathBuf {
    pool.join(format!("owner-{uid}.sock"))
}

fn wake_path(pool: &Path, uid: u32) -> PathBuf {
    pool.join(format!("owner-{uid}.wake"))
}

fn marker_name(uid: u32) -> String {
    format!("pooled-{uid}")
}

/// Move the store's own entry `entry` to its bucket's trash, marked from before it exists
/// ([`Trash::put`]). With no trash, or when the move fails, it is removed in place: an entry
/// renamed into an unmarked bucket would be read by no drain.
fn to_trash(trash: Option<&Trash>, bucket: usize, entry: &Path) {
    let Some(name) = entry.file_name() else {
        return;
    };
    let moved = match trash {
        Some(trash) => trash.put(bucket, entry, &trash::trash_name_of(name)),
        None => Err(std::io::Error::other("the store's trash cannot be opened")),
    };
    match moved {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            debug!(entry = %entry.display(), %error,
                "cannot move a pool entry to the trash; removing it in place");
            if let Err(error) = trash::remove_in_place(entry) {
                debug!(entry = %entry.display(), %error, "cannot remove a pool entry");
            }
        }
    }
}

/// How a start got its disks from the pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Lent {
    /// A ready entry of its bucket.
    Pooled,
    /// An entry the owner made for its queued miss.
    Queued,
    /// None: the start makes its disks itself. `Some` says why, for a pooled source.
    Inline(Option<&'static str>),
}

enum Took {
    Yes,
    None,
    /// The VM's directory is not empty, so nothing can be renamed onto it.
    Occupied,
}

/// Give `vm_dir`, VM `vm_dir`'s empty disk directory in bucket `bucket`, a pooled disk
/// directory made from `source`, or say why not.
pub(super) fn lend(
    ops: &dyn SubvolumeOps,
    vm_disks: &Path,
    uid: u32,
    bucket: usize,
    vm_dir: &Path,
    source: &Path,
) -> Lent {
    if crate::utils::effective_uid() != uid {
        return Lent::Inline(None);
    }
    let Some((disk, src)) = source_of(ops, source) else {
        return Lent::Inline(None);
    };
    let pool = vm_disks.join(super::POOL_DIR);
    let Some(share) = demand_share(&pool, uid, &src) else {
        return Lent::Inline(Some("no serve holds a pool demand for this source"));
    };
    match take_entry(ops, vm_disks, uid, bucket, vm_dir, &src, Some(share), None) {
        Took::Yes => {
            wake(&pool, uid, bucket);
            return Lent::Pooled;
        }
        Took::Occupied => return Lent::Inline(Some("the VM's disk directory is not empty")),
        Took::None => {}
    }
    let mut broken = false;
    for _ in 0..2 {
        match ask_owner(&pool, uid, bucket, &disk, &src) {
            Asked::NoOwner => return Lent::Inline(Some("no pool owner runs")),
            Asked::No => return Lent::Inline(Some("the pool owner made no entry")),
            Asked::TimedOut => {
                return Lent::Inline(Some(
                    "the pool owner did not answer a queued miss within 120 s",
                ))
            }
            Asked::Broken => broken = true,
            Asked::Entry(name) => {
                match take_entry(ops, vm_disks, uid, bucket, vm_dir, &src, None, Some(&name)) {
                    Took::Yes => {
                        wake(&pool, uid, bucket);
                        return Lent::Queued;
                    }
                    Took::Occupied => {
                        return Lent::Inline(Some("the VM's disk directory is not empty"))
                    }
                    // Another start took it first; ask once more.
                    Took::None => {}
                }
            }
        }
    }
    Lent::Inline(Some(if broken {
        "the pool owner's connection broke"
    } else {
        "the owner's entry was taken by another start"
    }))
}

/// Rename an entry of `src` onto `vm_dir` (`only`, or one of the bucket's `share` slots,
/// starting at [`first_slot`]), and check it. Lists no directory.
#[allow(clippy::too_many_arguments)]
fn take_entry(
    ops: &dyn SubvolumeOps,
    vm_disks: &Path,
    uid: u32,
    bucket: usize,
    vm_dir: &Path,
    src: &Src,
    share: Option<usize>,
    only: Option<&str>,
) -> Took {
    let dir = bucket_dir(vm_disks, bucket);
    let prefix = entry_prefix(uid, src);
    let names: Vec<OsString> = match (only, share) {
        (Some(name), _) => vec![OsString::from(name)],
        (None, Some(share)) => {
            let first = first_slot(vm_dir, share);
            (0..share)
                .map(|at| OsString::from(slot_name(uid, src, (first + at) % share)))
                .collect()
        }
        (None, None) => Vec::new(),
    };
    for name in names {
        if !name.to_str().is_some_and(|n| n.starts_with(&prefix)) {
            continue;
        }
        match ops.rename_over_empty(&dir.join(&name), vm_dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) if matches!(error.raw_os_error(), Some(libc::ENOTEMPTY | libc::EEXIST)) => {
                return Took::Occupied
            }
            Err(error) => {
                debug!(vm_dir = %vm_dir.display(), %error, "cannot rename a pool entry onto the VM's disk directory");
                return Took::None;
            }
        }
        let disks = vm_dir.join(DISKS);
        let from_src = ops.parent_uuid(&disks).is_ok_and(|parent| parent == *src);
        if from_src && disks.join(ROOTFS).is_file() {
            return Took::Yes;
        }
        // Not made from this source (a refill that raced a new generation) or not whole:
        // trash it under its own name and give the VM its empty directory back.
        warn!(vm_dir = %vm_dir.display(), entry = ?name,
            "a pool entry was not snapshotted from the source its name gives; trashing it");
        let pooled = dir.join(&name);
        if ops.rename_noreplace(vm_dir, &pooled).is_ok() {
            let trash = Trash::open(ops, vm_disks, uid).ok();
            to_trash(trash.as_ref(), bucket, &pooled);
            // A start is not the owner's pass: it tries the drain itself, as `Trash::put` asks.
            if let Some(trash) = &trash {
                let _ = trash.drain(&|| ());
            }
        }
        if let Err(error) = std::fs::create_dir(vm_dir) {
            debug!(vm_dir = %vm_dir.display(), %error, "cannot make the VM's disk directory again");
            return Took::Occupied;
        }
    }
    Took::None
}

/// Tell the owner a bucket changed. Best effort: a lost wake costs one recount later.
pub(super) fn wake(pool: &Path, uid: u32, bucket: usize) {
    send_wake(pool, uid, &[b't', bucket as u8]);
}

fn send_wake(pool: &Path, uid: u32, message: &[u8]) {
    if let Ok(socket) = UnixDatagram::unbound() {
        let _ = socket.set_nonblocking(true);
        let _ = socket.send_to(message, wake_path(pool, uid));
    }
}

enum Asked {
    NoOwner,
    No,
    Broken,
    TimedOut,
    Entry(String),
}

/// Ask the owner for an entry of `src` in `bucket`, made from `disk`.
fn ask_owner(pool: &Path, uid: u32, bucket: usize, disk: &Path, src: &Src) -> Asked {
    let Ok(mut stream) = UnixStream::connect(socket_path(pool, uid)) else {
        return Asked::NoOwner;
    };
    let _ = stream.set_read_timeout(Some(QUEUE_GUARD));
    let _ = stream.set_write_timeout(Some(QUEUE_GUARD));
    let mut request = format!("{} {bucket} ", hex(src)).into_bytes();
    request.extend_from_slice(disk.as_os_str().as_encoded_bytes());
    request.push(b'\n');
    if stream.write_all(&request).is_err() {
        return Asked::Broken;
    }
    let mut answer = String::new();
    match BufReader::new(&stream).read_line(&mut answer) {
        Ok(0) => Asked::Broken,
        Ok(_) => match answer.trim_end().split_once(' ') {
            Some(("ok", name)) if name.starts_with(&entry_prefix(uid, src)) => {
                Asked::Entry(name.to_string())
            }
            _ => Asked::No,
        },
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            Asked::TimedOut
        }
        Err(_) => Asked::Broken,
    }
}

/// What ends a serve's demand and stops its owner thread.
pub(super) struct Guard {
    demand: Option<std::fs::File>,
    shared: Arc<Shared>,
    pool: PathBuf,
    uid: u32,
}

struct Shared {
    stop: AtomicBool,
    #[cfg(test)]
    passes: std::sync::Mutex<(u64, bool)>,
    #[cfg(test)]
    passed: std::sync::Condvar,
}

impl Drop for Guard {
    /// Bounded: close the demand's lock and tell the owner. The owner trashes what lost its
    /// demand on its own thread, or the next reclaim does if this process exits first.
    fn drop(&mut self) {
        drop(self.demand.take());
        self.shared.stop.store(true, Ordering::SeqCst);
        send_wake(&self.pool, self.uid, b"s");
    }
}

#[cfg(test)]
impl Guard {
    /// Wait until this guard's thread has finished `count` passes as owner, or has ended.
    pub fn wait_passes(&self, count: u64) {
        let mut state = self.shared.passes.lock().unwrap();
        let deadline = std::time::Instant::now() + QUEUE_GUARD;
        while state.0 < count && !state.1 {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                drop(state);
                panic!("the pool owner did not finish {count} passes");
            }
            state = self.shared.passed.wait_timeout(state, left).unwrap().0;
        }
    }

    /// The passes this guard's thread has finished as owner.
    pub fn passes(&self) -> u64 {
        self.shared.passes.lock().unwrap().0
    }

    /// A handle that outlives the guard, to wait for its thread to end.
    pub fn ended(&self) -> Ended {
        Ended(self.shared.clone())
    }
}

#[cfg(test)]
pub(super) struct Ended(Arc<Shared>);

#[cfg(test)]
impl Ended {
    pub fn wait(&self) {
        let deadline = std::time::Instant::now() + QUEUE_GUARD;
        let mut state = self.0.passes.lock().unwrap();
        while !state.1 {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                drop(state);
                panic!("the pool owner thread did not end");
            }
            state = self.0.passed.wait_timeout(state, left).unwrap().0;
        }
    }
}

/// Hold a demand for `depth` entries of `source` in the store, and take part in electing its
/// owner. `None` when `source` cannot be pooled, `depth` is 0, or the store is another user's.
pub(super) fn serve(
    ops: Arc<dyn SubvolumeOps>,
    vm_disks: &Path,
    uid: u32,
    source: &Path,
    depth: usize,
) -> std::io::Result<Option<Guard>> {
    if depth == 0 || crate::utils::effective_uid() != uid {
        return Ok(None);
    }
    let Some((disk, src)) = source_of(ops.as_ref(), source) else {
        return Ok(None);
    };
    crate::paths::ensure_dir(vm_disks)?;
    let pool = trash::pool_dir(ops.as_ref(), vm_disks)?;
    let name = format!("want-{uid}-{}", hex(&src));
    let demand = loop {
        let file = trash::open_in(&pool, &name, true, 0o600)?;
        flock(&file, libc::LOCK_SH)?;
        // The owner unlinks a dead demand while it holds the lock exclusively; a lock taken
        // on the unlinked file would be a demand nobody sees.
        let (held, named) = (
            file.metadata()?,
            std::fs::symlink_metadata(pool.join(&name)),
        );
        if named.is_ok_and(|named| named.ino() == held.ino() && named.dev() == held.dev()) {
            break file;
        }
    };
    let mut content = format!("{depth:020}\n").into_bytes();
    content.extend_from_slice(disk.as_os_str().as_encoded_bytes());
    content.push(b'\n');
    demand.write_all_at(&content, 0)?;
    let shared = Arc::new(Shared {
        stop: AtomicBool::new(false),
        #[cfg(test)]
        passes: std::sync::Mutex::new((0, false)),
        #[cfg(test)]
        passed: std::sync::Condvar::new(),
    });
    let (thread_shared, thread_vm_disks) = (shared.clone(), vm_disks.to_path_buf());
    std::thread::Builder::new()
        .name("fcvm-diskpool".into())
        .spawn(move || {
            if let Err(error) = run(ops.as_ref(), &thread_vm_disks, uid, &thread_shared) {
                warn!(vm_disks = %thread_vm_disks.display(), %error, "the disk pool owner stopped");
            }
            #[cfg(test)]
            {
                thread_shared.passes.lock().unwrap().1 = true;
                thread_shared.passed.notify_all();
            }
        })?;
    // A running owner learns of the new demand now rather than at its next idle look.
    send_wake(&pool, uid, b"s");
    Ok(Some(Guard {
        demand: Some(demand),
        shared,
        pool,
        uid,
    }))
}

fn flock(file: &std::fs::File, how: libc::c_int) -> std::io::Result<()> {
    loop {
        // SAFETY: flock on a descriptor `file` owns.
        if unsafe { libc::flock(file.as_raw_fd(), how) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// A live demand.
struct Demand {
    disk: PathBuf,
    depth: usize,
}

/// A queued miss.
struct Request {
    stream: UnixStream,
    src: Src,
    bucket: usize,
}

/// The owner, while this thread holds the owner lock.
struct Owner<'a> {
    ops: &'a dyn SubvolumeOps,
    vm_disks: PathBuf,
    pool: PathBuf,
    uid: u32,
    trash: Trash<'a>,
    listener: UnixListener,
    wake: UnixDatagram,
    /// The slots holding a ready entry of each source, per bucket, as last counted, with the
    /// slots of entries this owner made or is making since.
    have: HashMap<Src, [u128; BUCKETS]>,
    dirty: [bool; BUCKETS],
    queue: Vec<Request>,
    passes: u64,
    /// The last batch stopped at [`BATCH`] with work left.
    behind: bool,
    marked: bool,
}

/// Wait to be the owner, then own until the guard is dropped.
fn run(ops: &dyn SubvolumeOps, vm_disks: &Path, uid: u32, shared: &Shared) -> std::io::Result<()> {
    let pool = trash::pool_dir(ops, vm_disks)?;
    let lock = trash::open_in(&pool, &format!("owner-{uid}.lock"), true, 0o600)?;
    flock(&lock, libc::LOCK_EX)?;
    let mut owner = Owner::start(ops, vm_disks, &pool, uid)?;
    info!(vm_disks = %vm_disks.display(), "this process owns the store's disk pool");
    loop {
        let stopping = shared.stop.load(Ordering::SeqCst);
        owner.pass(stopping);
        #[cfg(test)]
        {
            shared.passes.lock().unwrap().0 += 1;
            shared.passed.notify_all();
        }
        if stopping {
            break;
        }
        owner.wait();
    }
    owner.finish();
    drop(lock);
    Ok(())
}

impl<'a> Owner<'a> {
    fn start(
        ops: &'a dyn SubvolumeOps,
        vm_disks: &Path,
        pool: &Path,
        uid: u32,
    ) -> std::io::Result<Self> {
        let trash = Trash::open(ops, vm_disks, uid)?;
        // A file at either path is a dead owner's: this thread holds the owner lock.
        let (socket, wake_at) = (socket_path(pool, uid), wake_path(pool, uid));
        for path in [&socket, &wake_at] {
            match std::fs::remove_file(path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        let listener = UnixListener::bind(&socket)?;
        listener.set_nonblocking(true)?;
        let wake = UnixDatagram::bind(&wake_at)?;
        wake.set_nonblocking(true)?;
        Ok(Self {
            ops,
            vm_disks: vm_disks.to_path_buf(),
            pool: pool.to_path_buf(),
            uid,
            trash,
            listener,
            wake,
            have: HashMap::new(),
            dirty: [true; BUCKETS],
            queue: Vec::new(),
            passes: 0,
            behind: false,
            marked: false,
        })
    }

    /// One pass: count, trash what lost its demand, refill one batch, drain.
    fn pass(&mut self, stopping: bool) {
        self.passes += 1;
        if self.passes.is_multiple_of(RECOUNT_EVERY) {
            self.dirty = [true; BUCKETS];
        }
        let demands = self.live_demands();
        self.recount();
        self.invalidate(&demands);
        if stopping {
            for request in self.queue.drain(..) {
                answer(request.stream, None);
            }
        } else {
            self.refill(&demands);
        }
        let _ = self.trash.drain(&|| ());
    }

    /// The live demands of this user, by source. A dead one's file is removed.
    fn live_demands(&self) -> HashMap<Src, Demand> {
        let mut live = HashMap::new();
        let prefix = format!("want-{}-", self.uid);
        let Ok(listed) = std::fs::read_dir(&self.pool) else {
            return live;
        };
        for entry in listed.flatten() {
            let name = entry.file_name();
            let Some(src) = name
                .to_str()
                .and_then(|n| n.strip_prefix(&prefix))
                .and_then(parse_hex)
            else {
                continue;
            };
            let Ok(file) = trash::open_in(&self.pool, name.to_str().unwrap(), false, 0o600) else {
                continue;
            };
            // SAFETY: flock on a descriptor `file` owns.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                let _ = std::fs::remove_file(entry.path());
                continue;
            }
            let mut bytes = vec![0u8; 4096];
            let read = file.read_at(&mut bytes, 0).unwrap_or(0);
            bytes.truncate(read);
            let mut lines = bytes.split(|byte| *byte == b'\n');
            let depth = lines
                .next()
                .and_then(|line| std::str::from_utf8(line).ok())
                .and_then(|line| line.parse::<usize>().ok());
            let disk = lines
                .next()
                .filter(|line| !line.is_empty())
                .map(|line| PathBuf::from(std::ffi::OsStr::from_bytes(line)));
            if let (Some(depth), Some(disk)) = (depth, disk) {
                // A demand whose `disk/` is no longer this source is a replaced generation.
                if self.ops.source_uuid(&disk) == Some(src) {
                    live.insert(src, Demand { disk, depth });
                }
            }
        }
        live
    }

    /// Count the ready entries of the dirty buckets, and trash this user's half-made ones.
    fn recount(&mut self) {
        for bucket in 0..BUCKETS {
            if !self.dirty[bucket] {
                continue;
            }
            let dir = bucket_dir(&self.vm_disks, bucket);
            let listed = match self.ops.list(&dir) {
                Ok(listed) => listed,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                // Counted again at the next pass; until then the old count stands, so the
                // refill makes nothing it would not have made.
                Err(_) => continue,
            };
            self.dirty[bucket] = false;
            for slots in self.have.values_mut() {
                slots[bucket] = 0;
            }
            for entry in listed {
                if !entry.is_dir || entry.uid != self.uid {
                    continue;
                }
                if let Some((src, slot)) = entry_slot(self.uid, &entry.name) {
                    self.have.entry(src).or_insert([0; BUCKETS])[bucket] |= 1 << slot;
                } else if entry_src(self.uid, &entry.name).is_some()
                    || is_tmp_name(self.uid, &entry.name)
                {
                    // An entry no start would try (not a slot name), or a half-made one: no
                    // batch runs while the owner counts, so the latter is a dead owner's.
                    to_trash(Some(&self.trash), bucket, &dir.join(&entry.name));
                }
            }
        }
    }

    /// Trash the entries of every source without a live demand.
    fn invalidate(&mut self, demands: &HashMap<Src, Demand>) {
        let gone: Vec<Src> = self
            .have
            .keys()
            .filter(|src| !demands.contains_key(*src))
            .copied()
            .collect();
        for src in gone {
            let slots = self.have.remove(&src).unwrap_or([0; BUCKETS]);
            for (bucket, present) in slots.iter().enumerate().filter(|(_, p)| **p != 0) {
                let dir = bucket_dir(&self.vm_disks, bucket);
                for slot in (0..SLOTS).filter(|slot| present & (1 << slot) != 0) {
                    let entry = dir.join(slot_name(self.uid, &src, slot));
                    // A slot a start took since the count is gone: nothing to trash.
                    if std::fs::symlink_metadata(&entry).is_ok() {
                        to_trash(Some(&self.trash), bucket, &entry);
                    }
                }
            }
            debug!(vm_disks = %self.vm_disks.display(), src = %hex(&src),
                "trashed the pool entries of a source with no live demand");
        }
    }

    /// One batch under this user's drain lock: queued misses first, then each bucket up to its
    /// share.
    fn refill(&mut self, demands: &HashMap<Src, Demand>) {
        let mut jobs: Vec<Job> = Vec::new();
        let eligible = |src: &Src| {
            demands.get(src).filter(|demand| {
                demand
                    .disk
                    .parent()
                    .and_then(Path::parent)
                    .is_none_or(|snapshots| {
                        !crate::storage::creates_in_flight::a_create_is_in_flight(snapshots)
                    })
            })
        };
        for request in std::mem::take(&mut self.queue) {
            match eligible(&request.src) {
                Some(demand) if jobs.len() < BATCH => {
                    let present =
                        &mut self.have.entry(request.src).or_insert([0; BUCKETS])[request.bucket];
                    // The lowest free slot; every slot full means the bucket needs no more.
                    let Some(slot) = (0..SLOTS).find(|slot| *present & (1 << slot) == 0) else {
                        answer(request.stream, None);
                        continue;
                    };
                    *present |= 1 << slot;
                    jobs.push(Job {
                        src: request.src,
                        bucket: request.bucket,
                        slot,
                        disk: demand.disk.clone(),
                        reply: Some(request.stream),
                    });
                }
                Some(_) => self.queue.push(request),
                None => answer(request.stream, None),
            }
        }
        self.behind = false;
        for (src, demand) in demands {
            if eligible(src).is_none() {
                continue;
            }
            let share = share_of(demand.depth);
            let slots = self.have.entry(*src).or_insert([0; BUCKETS]);
            for (bucket, present) in slots.iter_mut().enumerate() {
                for slot in 0..share {
                    if *present & (1 << slot) != 0 {
                        continue;
                    }
                    if jobs.len() >= BATCH {
                        self.behind = true;
                        break;
                    }
                    *present |= 1 << slot;
                    jobs.push(Job {
                        src: *src,
                        bucket,
                        slot,
                        disk: demand.disk.clone(),
                        reply: None,
                    });
                }
            }
        }
        if jobs.is_empty() {
            return;
        }
        if !self.marked {
            match trash::open_in(&self.pool, &marker_name(self.uid), true, 0o600) {
                Ok(_) => self.marked = true,
                Err(error) => {
                    warn!(%error, "cannot record that this store has pool entries; making none");
                    self.unmade(jobs);
                    return;
                }
            }
        }
        if let Err(error) = self.trash.lock_wait() {
            warn!(%error, "cannot take this user's drain lock; making no pool entries");
            self.unmade(jobs);
            return;
        }
        let made = self.make_all(&jobs);
        self.trash.unlock();
        for (job, made) in jobs.into_iter().zip(made) {
            // A slot that was already taken by an entry (a count gone stale) stays present.
            if made == Made::Failed {
                self.have.entry(job.src).or_insert([0; BUCKETS])[job.bucket] &= !(1 << job.slot);
            }
            if let Some(stream) = job.reply {
                match made {
                    Made::Entry(name) => answer(stream, Some(&name)),
                    Made::Exists | Made::Failed => answer(stream, None),
                }
            }
        }
    }

    /// Jobs that will not run: free their slots and answer their misses.
    fn unmade(&mut self, jobs: Vec<Job>) {
        for job in jobs {
            self.have.entry(job.src).or_insert([0; BUCKETS])[job.bucket] &= !(1 << job.slot);
            if let Some(stream) = job.reply {
                answer(stream, None);
            }
        }
    }

    /// Make every job's entry, [`IN_FLIGHT`] at a time.
    fn make_all(&self, jobs: &[Job]) -> Vec<Made> {
        let next = std::sync::atomic::AtomicUsize::new(0);
        let out: Vec<std::sync::Mutex<Made>> = jobs
            .iter()
            .map(|_| std::sync::Mutex::new(Made::Failed))
            .collect();
        std::thread::scope(|scope| {
            for _ in 0..jobs.len().min(IN_FLIGHT) {
                scope.spawn(|| loop {
                    let at = next.fetch_add(1, Ordering::Relaxed);
                    let Some(job) = jobs.get(at) else {
                        break;
                    };
                    *out[at].lock().unwrap() = self.make(job);
                });
            }
        });
        out.into_iter()
            .map(|slot| slot.into_inner().unwrap())
            .collect()
    }

    /// Make one entry: snapshot into a temporary name, name the root disk, rename into the
    /// job's slot.
    fn make(&self, job: &Job) -> Made {
        let bucket = format!("{:02x}", job.bucket);
        let dir = bucket_dir(&self.vm_disks, job.bucket);
        if let Err(error) = crate::store_buckets::ensure(&self.vm_disks, &bucket) {
            debug!(%error, bucket, "cannot make the bucket for a pool entry");
            return Made::Failed;
        }
        let tmp = dir.join(format!(".pool-tmp-{}-{}", self.uid, key()));
        let name = slot_name(self.uid, &job.src, job.slot);
        let made = std::fs::create_dir(&tmp).and_then(|()| {
            let disks = tmp.join(DISKS);
            self.ops.snapshot(&job.disk, &disks)?;
            std::fs::rename(disks.join(ROOT_NAME), disks.join(ROOTFS))?;
            self.ops.rename_noreplace(&tmp, &dir.join(&name))
        });
        match made {
            Ok(()) => Made::Entry(name),
            Err(error) => {
                debug!(bucket, %error, "cannot make a pool entry");
                to_trash(Some(&self.trash), job.bucket, &tmp);
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    Made::Exists
                } else {
                    Made::Failed
                }
            }
        }
    }

    /// Wait for a queued miss, a wake, or the idle timeout, and take in what arrived.
    fn wait(&mut self) {
        let mut fds = [
            libc::pollfd {
                fd: self.listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: self.wake.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let timeout = if self.behind || !self.queue.is_empty() {
            0
        } else {
            IDLE_WAIT_MS
        };
        // SAFETY: two pollfds that outlive the call.
        unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        let mut message = [0u8; 16];
        while let Ok(read) = self.wake.recv(&mut message) {
            if read == 2 && message[0] == b't' {
                self.dirty[usize::from(message[1])] = true;
            }
        }
        while let Ok((stream, _)) = self.listener.accept() {
            if let Some(request) = self.read_request(stream) {
                self.queue.push(request);
            }
        }
    }

    /// A queued miss from a process of this user, or `None`.
    fn read_request(&self, stream: UnixStream) -> Option<Request> {
        if peer_uid(&stream) != Some(self.uid) {
            return None;
        }
        stream.set_nonblocking(false).ok()?;
        stream.set_read_timeout(Some(Duration::from_secs(1))).ok()?;
        let mut line = Vec::new();
        BufReader::new(&stream).read_until(b'\n', &mut line).ok()?;
        let line = line.strip_suffix(b"\n")?;
        let mut fields = line.splitn(3, |byte| *byte == b' ');
        let src = parse_hex(std::str::from_utf8(fields.next()?).ok()?)?;
        let bucket: usize = std::str::from_utf8(fields.next()?).ok()?.parse().ok()?;
        (bucket < BUCKETS).then_some(Request {
            stream,
            src,
            bucket,
        })
    }

    /// The last pass is done: answer what is queued, and leave.
    fn finish(&mut self) {
        for request in self.queue.drain(..) {
            answer(request.stream, None);
        }
        let _ = std::fs::remove_file(socket_path(&self.pool, self.uid));
        let _ = std::fs::remove_file(wake_path(&self.pool, self.uid));
        if self
            .have
            .values()
            .all(|slots| slots.iter().all(|present| *present == 0))
        {
            let _ = std::fs::remove_file(self.pool.join(marker_name(self.uid)));
        }
    }
}

struct Job {
    src: Src,
    bucket: usize,
    slot: usize,
    disk: PathBuf,
    reply: Option<UnixStream>,
}

/// What [`Owner::make`] did with a job.
#[derive(Debug, PartialEq, Eq)]
enum Made {
    Entry(String),
    /// The job's slot already holds an entry.
    Exists,
    Failed,
}

fn answer(mut stream: UnixStream, name: Option<&str>) {
    let line = match name {
        Some(name) => format!("ok {name}\n"),
        None => "no\n".to_string(),
    };
    let _ = stream.write_all(line.as_bytes());
}

fn peer_uid(stream: &UnixStream) -> Option<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: a ucred-sized buffer and its length, on a descriptor `stream` owns.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    (rc == 0).then_some(cred.uid)
}

/// With no owner and the marker of one that made entries, trash this user's pool entries
/// (a SIGKILLed last serve's) and clear the marker. Reads no bucket without the marker.
pub(super) fn reclaim_orphans(ops: &dyn SubvolumeOps, vm_disks: &Path, uid: u32) {
    let pool = vm_disks.join(super::POOL_DIR);
    let marker = pool.join(marker_name(uid));
    if std::fs::symlink_metadata(&marker).is_err() || crate::utils::effective_uid() != uid {
        return;
    }
    let Ok(lock) = trash::open_in(&pool, &format!("owner-{uid}.lock"), true, 0o600) else {
        return;
    };
    // SAFETY: flock on a descriptor `lock` owns.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return;
    }
    let trash = Trash::open(ops, vm_disks, uid).ok();
    for bucket in 0..BUCKETS {
        let dir = bucket_dir(vm_disks, bucket);
        for entry in ops.list(&dir).unwrap_or_default() {
            if entry.is_dir
                && entry.uid == uid
                && (entry_src(uid, &entry.name).is_some() || is_tmp_name(uid, &entry.name))
            {
                to_trash(trash.as_ref(), bucket, &dir.join(&entry.name));
            }
        }
    }
    let _ = std::fs::remove_file(&marker);
    debug!(vm_disks = %vm_disks.display(), "trashed the pool entries of an owner that is gone");
}

use std::os::unix::ffi::OsStrExt;
