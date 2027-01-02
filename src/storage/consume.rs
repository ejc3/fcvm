//! Give a parent snapshot's memory file back to the store while the file that replaces it is
//! written (`snapshot create --consume-parent`).
//!
//! A whole snapshot of a restored VM writes a new memory file and reads the pages the VM does not
//! have from the parent's. The store then holds both files at once, which for a 96 GiB VM is
//! 150 GB, although no byte of the parent is needed again once the new file has it.
//!
//! **What makes a window safe.** Firecracker writes the new file in pieces of 4 MiB, each put
//! together whole (the VM's pages from its memory, the others from the parent's file) before the
//! first byte of it is written (`vmm::vstate::save_from_base`). So data in a piece of the new file
//! says that the save no longer reads that piece of the parent's. Pieces are taken in file order
//! and finished in any order, so nothing is concluded from data further on. The check is made for
//! each [`CHUNK`], which divides a piece, so it holds for any piece size that is a multiple of it.
//! A chunk the save leaves without data (all zeros) is given back only after the save.
//!
//! **Who else could read the parent's file:**
//! - the memory server of the VM, for a page the VM or its Firecracker touches, and its replay
//!   threads. The VM is paused and never runs again. A page they install in a chunk after the
//!   save is done with it is never read, and before that the parent still has its bytes. The hole
//!   map only says which pages need no read;
//! - another clone, memory server or export. Each holds the in-use mark on the file, a shared
//!   `flock` (`uffd::release`), and [`SoleReader`] refuses when anything but this VM does;
//! - a later one. It waits for the parent's generation lock, which the create holds exclusively,
//!   and then finds no memory file: the parent's is renamed to [`CONSUMED_FILE`] before the first
//!   byte is given back. A create that dies at any point after that leaves a parent that says
//!   what it is, and never one that restores with zeros in it.

use std::fs::File;
use std::io::{Error, ErrorKind};
use std::ops::ControlFlow;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tracing::{debug, info, warn};

use crate::storage::extents::for_each_extent;
use crate::storage::snapshot::SNAPSHOT_MEMORY_FILE;

/// What a consumed parent's memory file is called from before its first byte is given back.
pub const CONSUMED_FILE: &str = "memory.consumed";

/// The unit in which the new file is asked for data. It divides the pieces Firecracker writes.
/// Firecracker writes at most this much at once, so the extents of a parent it wrote whole lie in
/// one chunk each.
const CHUNK: u64 = 2 << 20;

/// A run of finished chunks is given back when it is this long, or when it has not grown between
/// two looks. A short run costs a punch like a long one, but it can stay short for the whole save,
/// between chunks that the save leaves without data.
const WINDOW: u64 = 32 << 20;

/// btrfs has the space of punched extents only after a transaction commit. One is started for
/// this many bytes.
const COMMIT_EVERY: u64 = 4 << 30;

/// How much more than the new file has beyond the parent's the store may hold for a moment: what is
/// written and not looked at yet, and what is given back and not committed. In six saves of a
/// VM with 76 GB it was at most 6.7 GB, on a disk with 60 GB free, and else at most 2.9 GB.
const LAG: u64 = 2 * COMMIT_EVERY;

/// How long the give-back waits before it looks at the new file again.
const POLL: Duration = Duration::from_millis(200);

/// `BTRFS_IOC_START_SYNC`: start a commit of the running transaction and do not wait for it.
const BTRFS_IOC_START_SYNC: libc::c_ulong = 0x8008_9418;

/// Fail when the snapshot in `dir` is a consumed parent.
pub fn ensure_not_consumed(name: &str, dir: &Path) -> Result<()> {
    anyhow::ensure!(
        std::fs::symlink_metadata(dir.join(CONSUMED_FILE)).is_err(),
        "snapshot '{name}' has no memory any more: `snapshot create --consume-parent` gave it back \
         to the store while it wrote the snapshot that replaces this one. It cannot be restored; \
         delete it"
    );
    Ok(())
}

/// The free space a save needs that gives back `parent`, the memory file of its parent snapshot, as
/// it goes: at most the whole memory is written, and the parent's data comes back but for what
/// another file shares or btrfs compressed. (An extent longer than a [`CHUNK`], which another writer
/// than Firecracker made, comes back once the save has data in each chunk it reaches into.) A parent
/// whose extents cannot be read gives nothing.
pub fn space_required(parent: &Path, memory_bytes: u64) -> u64 {
    let mut comes_back = 0;
    let read = File::open(parent).and_then(|file| {
        for_each_extent(&file, |extent| {
            if !extent.shared && !extent.encoded {
                comes_back += extent.len;
            }
            ControlFlow::Continue(())
        })
    });
    if let Err(error) = read {
        warn!(parent = %parent.display(), %error, "cannot read what the parent's memory file gives back");
        comes_back = 0;
    }
    needed(memory_bytes, comes_back)
}

fn needed(memory_bytes: u64, comes_back: u64) -> u64 {
    memory_bytes
        .saturating_sub(comes_back)
        .saturating_add(LAG)
        .min(memory_bytes)
}

/// Proof that nothing but one process reads a memory file. The process's in-use mark is held
/// exclusively through this value, so no other reader gets one.
#[derive(Debug)]
pub struct SoleReader {
    mark: File,
}

impl SoleReader {
    /// Take over the in-use mark that process `pid`, the fcvm of the VM, holds on `memory`.
    ///
    /// The mark is a shared `flock`, which belongs to an open file and not to a process. A
    /// duplicate of the process's own descriptor converts that very lock to an exclusive one,
    /// and the kernel refuses while any other open file holds one.
    ///
    /// A conversion gives the shared lock up before it asks for the other one, and a refused one
    /// takes it again (flock(2)). In between, a second conversion would find the file free while
    /// the VM of the first still reads it. So the caller holds the parent's generation lock
    /// exclusively, here and until the value is dropped.
    pub fn of(pid: u32, memory: &Path) -> Result<Self> {
        let wanted =
            std::fs::metadata(memory).with_context(|| format!("reading {}", memory.display()))?;
        // SAFETY: pidfd_open(2) with no flags; the result is checked and owned below.
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
        if raw < 0 {
            return Err(Error::last_os_error()).with_context(|| format!("opening process {pid}"));
        }
        // SAFETY: a fresh descriptor nothing else owns.
        let process = unsafe { OwnedFd::from_raw_fd(raw as libc::c_int) };
        for entry in std::fs::read_dir(format!("/proc/{pid}/fd"))
            .with_context(|| format!("listing the open files of process {pid}"))?
        {
            let entry = entry?;
            let Some(fd) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<i32>().ok())
            else {
                continue;
            };
            let same = std::fs::metadata(entry.path())
                .is_ok_and(|m| (m.dev(), m.ino()) == (wanted.dev(), wanted.ino()));
            if !same || !holds_shared_flock(pid, fd) {
                continue;
            }
            // SAFETY: pidfd_getfd(2) with no flags; the result is checked and owned below.
            let raw = unsafe { libc::syscall(libc::SYS_pidfd_getfd, process.as_raw_fd(), fd, 0) };
            if raw < 0 {
                return Err(Error::last_os_error()).with_context(|| {
                    format!(
                        "sharing the memory file of process {pid} (pidfd_getfd needs \
                             CAP_SYS_PTRACE where kernel.yama.ptrace_scope is not 0)"
                    )
                });
            }
            // SAFETY: as above.
            let mark = unsafe { File::from_raw_fd(raw as libc::c_int) };
            // The number may name another file by now.
            let meta = mark.metadata()?;
            if (meta.dev(), meta.ino()) != (wanted.dev(), wanted.ino()) {
                continue;
            }
            return match mark.try_lock().map_err(Error::from) {
                Ok(()) => Ok(Self { mark }),
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    // failpoint: the VM's fcvm is without its lock.
                    failpoint::hit("snapshot.parent_reader_refused");
                    // This waits only for a holder that asks for the lock without waiting, to
                    // drop the file from the page cache (`uffd::release`).
                    mark.lock_shared()
                        .context("giving the VM's fcvm its lock on the parent's memory back")?;
                    anyhow::bail!(
                        "another VM, memory server or export reads {}",
                        memory.display()
                    )
                }
                Err(error) => Err(error).context("locking the parent's memory file"),
            };
        }
        anyhow::bail!(
            "process {pid} does not read {}: the VM is not served by its own fcvm",
            memory.display()
        )
    }
}

impl Drop for SoleReader {
    fn drop(&mut self) {
        // The descriptor is shared with the VM's fcvm, which outlives this value: give it back
        // the lock it had.
        let _ = self.mark.lock_shared();
    }
}

/// Whether descriptor `fd` of process `pid` holds a shared flock, as its fdinfo says.
fn holds_shared_flock(pid: u32, fd: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/fdinfo/{fd}")).is_ok_and(|info| {
        info.lines().any(|line| {
            line.starts_with("lock:") && line.contains("FLOCK") && line.contains("READ")
        })
    })
}

/// What a give-back did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Consumed {
    /// Bytes of data given back while the save ran.
    pub during: u64,
    /// Bytes of data given back after it.
    pub after: u64,
    pub punches: u64,
    pub commits: u64,
}

const RUNNING: u8 = 0;
const SAVED: u8 = 1;
const FAILED: u8 = 2;

/// The give-back beside one save.
pub struct ConsumeParent {
    state: Arc<AtomicU8>,
    thread: Option<std::thread::JoinHandle<Result<Consumed>>>,
}

impl ConsumeParent {
    /// Begin to give back `parent`, the memory file of a parent snapshot, behind the save that
    /// writes `fresh`. `fresh` exists and is empty.
    pub fn start(
        parent: PathBuf,
        fresh: &Path,
        _vm: crate::commands::interrupt::Ended,
    ) -> Result<Self> {
        let open = |path: &Path, write: bool| {
            std::fs::OpenOptions::new()
                .read(true)
                .write(write)
                .open(path)
                .with_context(|| format!("opening {}", path.display()))
        };
        let (old, new) = (open(&parent, true)?, open(fresh, false)?);
        let len = old.metadata()?.len();
        let state = Arc::new(AtomicU8::new(RUNNING));
        let watched = state.clone();
        let thread = std::thread::Builder::new()
            .name("fcvm-consume".into())
            .spawn(move || give_back(&parent, &old, &new, len, &watched))
            .context("starting the thread that gives the parent's memory file back")?;
        Ok(Self {
            state,
            thread: Some(thread),
        })
    }

    /// The save has ended: give back the rest when it `saved` the new file, and nothing more when
    /// it did not. Returns what was done.
    pub fn finish(mut self, saved: bool) -> Result<Consumed> {
        self.state
            .store(if saved { SAVED } else { FAILED }, Ordering::Release);
        match self.thread.take().map(std::thread::JoinHandle::join) {
            Some(Ok(result)) => result,
            _ => anyhow::bail!("the thread that gives the parent's memory file back panicked"),
        }
    }
}

impl Drop for ConsumeParent {
    /// A create that returns early or is dropped has not saved.
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.state.store(FAILED, Ordering::Release);
            let _ = thread.join();
        }
    }
}

fn give_back(
    parent: &Path,
    old: &File,
    new: &File,
    len: u64,
    state: &AtomicU8,
) -> Result<Consumed> {
    let mut done = Consumed::default();
    let mut consumed = false;
    let mut given = vec![false; len.div_ceil(CHUNK) as usize];
    let mut uncommitted = 0;
    // On a thread of its own, because starting a commit can wait for the one before it. When this
    // thread did it, a busy disk held the give-back 36 GB behind the save.
    let mut committer: Option<std::thread::JoinHandle<bool>> = None;
    let started = Instant::now();
    let mut short = Vec::new();
    loop {
        // Read before the file is looked at, so that a save which ended is seen whole.
        let now = state.load(Ordering::Acquire);
        if now == FAILED {
            break;
        }
        let ready = if now == SAVED {
            std::iter::once(0..len).collect()
        } else {
            let (ready, growing) = finished_runs(old, new, &given, len)?
                .into_iter()
                .partition(|run| run.end - run.start >= WINDOW || short.contains(run));
            short = growing;
            ready
        };
        for run in ready {
            if !consumed {
                mark_consumed(parent)?;
                consumed = true;
            }
            let bytes = data_bytes(old, run.clone())?;
            punch(old, run.clone())?;
            done.punches += 1;
            for chunk in run.start / CHUNK..run.end.div_ceil(CHUNK) {
                given[chunk as usize] = true;
            }
            if now == SAVED {
                done.after += bytes;
            } else {
                done.during += bytes;
            }
            uncommitted += bytes;
            debug!(
                start = run.start,
                end = run.end,
                bytes,
                "gave back a window of the parent"
            );
            // failpoint: part of the parent's memory is gone and the save goes on. A test kills
            // the create here.
            failpoint::hit("snapshot.parent_window_given_back");
        }
        if uncommitted >= COMMIT_EVERY || now == SAVED {
            // The last one may wait for the one before; the save has ended.
            if let Some(ended) = committer.take_if(|c| now == SAVED || c.is_finished()) {
                done.commits += u64::from(ended.join().unwrap_or(false));
            }
            if committer.is_none() {
                uncommitted = 0;
                let file = old.try_clone()?;
                committer = Some(std::thread::spawn(move || start_commit(&file)));
            }
        }
        if now == SAVED {
            break;
        }
        std::thread::sleep(POLL);
    }
    if let Some(running) = committer {
        done.commits += u64::from(running.join().unwrap_or(false));
    }
    info!(
        parent = %parent.display(),
        consumed,
        during_mib = done.during >> 20,
        after_mib = done.after >> 20,
        punches = done.punches,
        commits = done.commits,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "gave the parent's memory file back to the store"
    );
    Ok(done)
}

/// Rename the parent's memory file, on disk before this returns.
fn mark_consumed(parent: &Path) -> Result<()> {
    let dir = parent.parent().context("a memory file has a directory")?;
    debug_assert_eq!(parent.file_name(), Some(SNAPSHOT_MEMORY_FILE.as_ref()));
    std::fs::rename(parent, dir.join(CONSUMED_FILE))
        .and_then(|()| File::open(dir)?.sync_all())
        .with_context(|| format!("marking {} as consumed", parent.display()))
}

/// The runs of chunks, not `given` yet, in each of which the new file has data or the parent's
/// has none. Only chunks up to the last data of the new file are looked at.
fn finished_runs(
    old: &File,
    new: &File,
    given: &[bool],
    len: u64,
) -> std::io::Result<Vec<std::ops::Range<u64>>> {
    let mut runs: Vec<std::ops::Range<u64>> = Vec::new();
    let mut chunk = given.iter().position(|given| !given).unwrap_or(given.len()) as u64;
    while (chunk as usize) < given.len() {
        if given[chunk as usize] {
            chunk += 1;
            continue;
        }
        let (start, end) = (chunk * CHUNK, ((chunk + 1) * CHUNK).min(len));
        let Some(data) = next_data(new, start)? else {
            break;
        };
        if data < end || next_data(old, start)?.is_none_or(|data| data >= end) {
            match runs.last_mut() {
                Some(run) if run.end == start => run.end = end,
                _ => runs.push(start..end),
            }
        }
        chunk += 1;
    }
    Ok(runs)
}

/// The offset of the first data at or after `from`, or `None` when there is none.
fn next_data(file: &File, from: u64) -> std::io::Result<Option<u64>> {
    seek(file, from, libc::SEEK_DATA)
}

fn seek(file: &File, from: u64, whence: libc::c_int) -> std::io::Result<Option<u64>> {
    // SAFETY: lseek on a descriptor this process owns; nothing uses its position.
    let at = unsafe { libc::lseek(file.as_raw_fd(), from as libc::off_t, whence) };
    if at >= 0 {
        return Ok(Some(at as u64));
    }
    match Error::last_os_error() {
        error if error.raw_os_error() == Some(libc::ENXIO) => Ok(None),
        error => Err(error),
    }
}

/// The bytes of data `file` has in `range`.
fn data_bytes(file: &File, range: std::ops::Range<u64>) -> std::io::Result<u64> {
    let (mut at, mut bytes) = (range.start, 0);
    while at < range.end {
        let Some(data) = next_data(file, at)?.filter(|data| *data < range.end) else {
            break;
        };
        let hole = seek(file, data, libc::SEEK_HOLE)?.unwrap_or(range.end);
        at = hole.min(range.end);
        bytes += at - data;
    }
    Ok(bytes)
}

fn punch(file: &File, range: std::ops::Range<u64>) -> std::io::Result<()> {
    // SAFETY: fallocate on a descriptor this process owns.
    let rc = unsafe {
        libc::fallocate(
            file.as_raw_fd(),
            libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
            range.start as libc::off_t,
            (range.end - range.start) as libc::off_t,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(Error::last_os_error())
    }
}

/// Ask btrfs to commit, so that it has the punched space again. Another filesystem has it already.
fn start_commit(file: &File) -> bool {
    let started = Instant::now();
    let mut transaction = 0u64;
    // SAFETY: BTRFS_IOC_START_SYNC writes one u64, which outlives the call.
    let rc = unsafe {
        libc::ioctl(
            file.as_raw_fd(),
            BTRFS_IOC_START_SYNC as _,
            &mut transaction,
        )
    };
    if rc != 0 {
        let error = Error::last_os_error();
        if error.raw_os_error() != Some(libc::ENOTTY) {
            warn!(%error, "could not start a btrfs commit for the space the parent gives back");
        }
    }
    debug!(
        elapsed_ms = started.elapsed().as_millis() as u64,
        "started a commit"
    );
    rc == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileExt;

    const LEN: u64 = 1 << 30;

    /// A parent of 1 GiB with data everywhere and an empty new file, in one directory.
    fn files() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let (parent, fresh) = (dir.path().join("memory.bin"), dir.path().join("fresh"));
        let old = File::create(&parent).unwrap();
        old.set_len(LEN).unwrap();
        for chunk in 0..LEN / CHUNK {
            old.write_all_at(&[7; 4096], chunk * CHUNK).unwrap();
        }
        File::create(&fresh).unwrap().set_len(LEN).unwrap();
        (dir, parent, fresh)
    }

    fn write(fresh: &Path, chunks: std::ops::Range<u64>) {
        let new = std::fs::OpenOptions::new().write(true).open(fresh).unwrap();
        for chunk in chunks {
            new.write_all_at(&[9; 4096], chunk * CHUNK + 8192).unwrap();
        }
    }

    fn until(what: &str, check: impl Fn() -> bool) {
        let start = Instant::now();
        while !check() {
            assert!(start.elapsed() < Duration::from_secs(30), "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A chunk without data in the new file keeps its bytes in the parent's although there is data
    /// on both sides of it, and a save that fails gives back nothing more.
    #[test]
    fn a_chunk_the_save_has_not_written_is_never_given_back() {
        let (dir, parent, fresh) = files();
        let old = File::open(&parent).unwrap();
        let chunks = WINDOW / CHUNK;
        let consume = ConsumeParent::start(
            parent.clone(),
            &fresh,
            crate::commands::interrupt::Ended::of_no_vm(),
        )
        .unwrap();
        std::thread::sleep(POLL * 3);
        assert!(parent.exists(), "consumed before anything was written");
        // Data that begins further on says nothing about the start of the file.
        write(&fresh, chunks + 1..2 * chunks + 2);
        let gone = dir.path().join(CONSUMED_FILE);
        until("the finished window was not given back", || {
            data_bytes(&old, (chunks + 1) * CHUNK..(2 * chunks + 1) * CHUNK).unwrap() == 0
        });
        assert!(gone.exists() && !parent.exists());
        let done = consume.finish(false).unwrap();
        assert!(done.during > 0 && done.after == 0, "{done:?}");
        for kept in [0, 1, chunks, 2 * chunks + 2, 3 * chunks] {
            let mut byte = [0];
            old.read_exact_at(&mut byte, kept * CHUNK).unwrap();
            assert_eq!(byte, [7], "chunk {kept} was given back");
        }
    }

    /// A save that leaves a chunk without data in every window gets the others back all the same:
    /// the free space that fcvm asks for before it counts on them.
    #[test]
    fn finished_chunks_between_empty_ones_are_given_back_while_the_save_runs() {
        let (_dir, parent, fresh) = files();
        let old = File::open(&parent).unwrap();
        let consume = ConsumeParent::start(
            parent.clone(),
            &fresh,
            crate::commands::interrupt::Ended::of_no_vm(),
        )
        .unwrap();
        let every = WINDOW / CHUNK;
        let empty = |chunk: &u64| chunk.is_multiple_of(every);
        for chunk in (0..LEN / CHUNK).filter(|chunk| !empty(chunk)) {
            write(&fresh, chunk..chunk + 1);
        }
        let kept =
            (0..LEN / CHUNK).filter(empty).count() as u64 * data_bytes(&old, 0..CHUNK).unwrap();
        until("chunks between empty ones were kept", || {
            data_bytes(&old, 0..LEN).unwrap() == kept
        });
        consume.finish(false).unwrap();
    }

    /// A save that ends before a window is finished and fails leaves the parent as it was; one
    /// that is saved leaves no data in it.
    #[test]
    fn a_failed_save_keeps_the_parent_and_a_saved_one_takes_all_of_it() {
        let (_dir, parent, fresh) = files();
        let before = data_bytes(&File::open(&parent).unwrap(), 0..LEN).unwrap();
        let consume = ConsumeParent::start(
            parent.clone(),
            &fresh,
            crate::commands::interrupt::Ended::of_no_vm(),
        )
        .unwrap();
        assert_eq!(consume.finish(false).unwrap(), Consumed::default());
        assert!(parent.exists());
        ensure_not_consumed("p", parent.parent().unwrap()).unwrap();

        let old = File::open(&parent).unwrap();
        let consume = ConsumeParent::start(
            parent.clone(),
            &fresh,
            crate::commands::interrupt::Ended::of_no_vm(),
        )
        .unwrap();
        let done = consume.finish(true).unwrap();
        assert_eq!((done.during, done.after), (0, before));
        assert_eq!(data_bytes(&old, 0..LEN).unwrap(), 0);
        let error = ensure_not_consumed("p", parent.parent().unwrap()).unwrap_err();
        assert!(error.to_string().contains("cannot be restored"), "{error}");
    }

    /// A parent with 76 GB of its own in a 96 GiB VM leaves the save 27 GB and the lag to ask for;
    /// one that gives nothing back leaves the whole memory, and never more than that.
    #[test]
    fn a_save_that_consumes_its_parent_asks_only_for_what_does_not_come_back() {
        const MEMORY: u64 = 96 << 30;
        assert_eq!(needed(MEMORY, 71 << 30), (25 << 30) + LAG);
        assert_eq!(needed(MEMORY, 0), MEMORY);
        assert_eq!(needed(1 << 30, 1 << 29), 1 << 30);
        assert_eq!(space_required(Path::new("/nonexistent"), MEMORY), MEMORY);
    }

    /// The mark of the VM's own fcvm is taken over; a second reader's refuses it, and the first
    /// one's mark is there again afterwards.
    #[test]
    fn a_second_reader_of_the_parent_refuses_the_give_back() {
        let (_dir, parent, _) = files();
        let pid = std::process::id();
        assert!(
            SoleReader::of(pid, &parent).is_err(),
            "nobody reads the file"
        );
        let own = File::open(&parent).unwrap();
        own.try_lock_shared().unwrap();
        // Another process's reader, as far as flock is concerned: an open file of its own.
        let other = File::open(&parent).unwrap();
        drop(SoleReader::of(pid, &parent).unwrap());
        other.try_lock_shared().unwrap();
        let error = SoleReader::of(pid, &parent).unwrap_err();
        assert!(error.to_string().contains("another VM"), "{error}");
        other.unlock().unwrap();
        let sole = SoleReader::of(pid, &parent).unwrap();
        assert!(
            other.try_lock_shared().is_err(),
            "a reader got in beside the sole one"
        );
        drop(sole);
        other.try_lock_shared().unwrap();
        assert!(
            own.try_lock().is_err(),
            "the first reader is alone without having asked"
        );
    }

    /// A refused reader has its lock again before anybody hears of the refusal, also when another
    /// open file took the lock in the moment without one. Its VM goes on reading the file.
    #[test]
    fn a_refused_reader_has_its_lock_again() {
        let (dir, parent, _) = files();
        let (pid, go) = (std::process::id(), dir.path().join("go"));
        failpoint::arm_from_str(&format!(
            "snapshot.parent_reader_refused:block_until_file:{}",
            go.display()
        ));
        let own = File::open(&parent).unwrap();
        own.try_lock_shared().unwrap();
        let other = File::open(&parent).unwrap();
        other.try_lock_shared().unwrap();
        let refused = {
            let parent = parent.clone();
            std::thread::spawn(move || SoleReader::of(pid, &parent).map(drop))
        };
        until("the conversion gave no lock up", || {
            !holds_shared_flock(pid, own.as_raw_fd())
        });
        other.try_lock().unwrap();
        std::fs::write(&go, "").unwrap();
        std::thread::sleep(POLL);
        other.unlock().unwrap();
        refused.join().unwrap().unwrap_err();
        assert!(
            holds_shared_flock(pid, own.as_raw_fd()),
            "the VM reads the parent without a lock on it"
        );
    }
}
