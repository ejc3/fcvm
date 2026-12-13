//! Reading a File-backend restore's memory file into the page cache once per snapshot.
//!
//! A File restore maps the snapshot's memory file into Firecracker, and with the file not in
//! the page cache every restore of a burst faults its pages from disk: Firecracker populates
//! the recorded write set before the VM runs, and the guest faults the rest as it runs. A
//! read of the whole file into the page cache, made once, lets every later restore find it
//! there. Measured on one box (c9gd.metal-48xl, 2000 File restores of a 256 MiB guest at 512
//! at once, the memory file dropped before each burst), with a helper that issued the read
//! as soon as the first Firecracker of the burst started:
//!
//! | read before the burst | clones/s | spawn to healthy p99 | load p99 | last healthy |
//! |---|---|---|---|---|
//! | none (two bursts) | 561.0, 553.4 | 2043, 2033 ms | 1805, 1831 ms | 3566, 3615 ms |
//! | the whole file (two bursts) | 768.2, 824.4 | 1059, 904 ms | 806, 624 ms | 2604, 2427 ms |
//! | the write set only (two bursts) | 723.6, 749.9 | 1190, 1094 ms | 86, 107 ms | 2765, 2668 ms |
//!
//! Each restore issuing the read itself costs more than it saves: the read is asked for again
//! in every Firecracker of a burst, and 2000 restores at 512 lost a third of their rate with
//! the file already cached (965 to 989 against 648 clones/s). So one restore reads, and the
//! others do not wait for it:
//!
//! - **One reader per memory file.** The restore that reads holds an exclusive `flock` on a
//!   lock file in the runtime directory, named after the memory file's device, inode, length
//!   and modification time (so a new generation of the snapshot has a lock of its own). A
//!   restore that cannot take it without waiting does nothing. The reader keeps the lock for
//!   as long as its VMM runs, not only while it reads: a running restore holds the memory
//!   file in use (`uffd::release`), so its pages stay cached unless memory runs short, and
//!   the restores that start meanwhile skip at the cost of one refused `flock`. When the
//!   reader's VMM ends, the next restore takes the lock and reads what is no longer cached.
//! - **Owned by the VMM.** The VM manager holds the [`Reader`] beside its in-use mark, and
//!   ends both when the VMM process ends: exits, is killed and reaped, or is replaced. A load
//!   Firecracker rejects ends in a kill, after which the cache path deletes the snapshot and
//!   cold-boots in the same process; the kill stops the read and releases the lock first,
//!   so nothing reads the deleted file through the cold boot.
//! - **The store owner's directory.** The lock directory is made in the runtime directory
//!   by `runtime_dir::make_store_dir`, which gives it to the store's owner when root makes
//!   it, and the locks are opened like every lock root and the owner share (mode 0666 by
//!   fchmod, whatever the umask), so a lock root made first does not refuse the owner's
//!   restores.
//! - **Nothing waits for it.** The read runs on a thread of its own, started after the
//!   memory file is marked in use and before the snapshot load, and the restore goes on at
//!   once. Its pages arrive while Firecracker loads and the guest runs.
//! - **Only what is not cached.** Each 128 KiB request is skipped when its pages are already
//!   in the page cache, so a file that is already cached costs one pass of residency checks
//!   and no read. The checks are `mincore` on a mapping of the file, one call per 64 MiB
//!   ([`CachedPages`]), when the process owns the file, may write it or is root
//!   (`storage::inherit::may_ask_residency`), which a restore of a snapshot fcvm wrote is.
//!   Otherwise `mincore` reports every page resident, and each request is asked of
//!   `warmup::Probe`, which reads it into a buffer with `RWF_NOWAIT`. Every potato wake
//!   restores a generation no restore has read, so it runs the pass: with the probe the pass
//!   over a cached 256 MiB file read all 256 MiB and took 36 ms at the median, with
//!   `mincore` it reads nothing and takes 7 to 8 ms (#2546).
//! - **Paced, and only into free memory.** At most 8 MiB of requests are outstanding
//!   (`warmup::IN_FLIGHT_BYTES`, the pacing the memory server's warm-up measured), so a page
//!   the guest faults meanwhile does not queue behind the whole file. A memory file larger
//!   than the host's free memory less a reserve (`warmup::unpaced_budget`) is not read at
//!   all: reading it would evict other cached data, which a large guest that touches part of
//!   its memory does not repay.
//!
//! The pass logs one line: `read the memory file ahead` with `requests`, `cached`, `bytes`,
//! `failures` and `elapsed_ms`, or why it did not run.

use std::fs::File;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tracing::{debug, info, warn};

use crate::storage::inherit::{may_ask_residency, mincore, RESIDENCY_WINDOW};
use crate::uffd::warmup::{
    host_page_size, request_read, unpaced_budget, Pacer, Probe, Request, IN_FLIGHT_BYTES,
    REQUEST_BYTES,
};

/// What one pass over a memory file did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Pass {
    /// Requests the kernel was asked to read.
    pub(crate) requests: u64,
    /// Requests skipped because their pages were already cached.
    pub(crate) cached: u64,
    /// Bytes the issued requests cover.
    pub(crate) bytes: u64,
    /// Requests the kernel refused.
    pub(crate) failures: u64,
}

/// Walk `[0, len)` in [`REQUEST_BYTES`] requests in ascending offset: skip each one
/// `resident` reports cached, and `advise` the others. Ends early once `stop` is set.
pub(crate) fn pass(
    len: u64,
    stop: &AtomicBool,
    mut resident: impl FnMut(Request) -> bool,
    mut advise: impl FnMut(Request) -> std::io::Result<()>,
) -> Pass {
    let mut out = Pass::default();
    let mut offset = 0;
    while offset < len && !stop.load(Ordering::Relaxed) {
        let request = Request {
            offset,
            len: REQUEST_BYTES.min(len - offset),
        };
        offset += request.len;
        if resident(request) {
            out.cached += 1;
            continue;
        }
        match advise(request) {
            Ok(()) => {
                out.requests += 1;
                out.bytes += request.len;
            }
            Err(_) => out.failures += 1,
        }
    }
    out
}

/// Which pages of a memory file the page cache holds, from `mincore` on a mapping of the
/// file, asked one [`RESIDENCY_WINDOW`] at a time. Reads no byte of the file.
struct CachedPages {
    map: memmap2::Mmap,
    page: u64,
    window: Option<u64>,
    vec: Vec<u8>,
}

impl CachedPages {
    /// `None` when `mincore` does not answer for this process: for a file it neither owns
    /// nor may write, the kernel reports every page resident (`may_ask_residency`). Also
    /// `None` when the file cannot be mapped.
    fn new(memory: &Path, file: &File) -> Option<Self> {
        if !may_ask_residency(memory) {
            return None;
        }
        // SAFETY: the mapping is only passed to mincore, which never reads the pages, so a
        // file another process truncates cannot fault through it.
        let map = unsafe { memmap2::Mmap::map(file) }.ok()?;
        Some(Self {
            map,
            page: host_page_size(),
            window: None,
            vec: Vec::new(),
        })
    }

    /// Whether every page of `request` is cached, as of the `mincore` call over the window
    /// that holds it. `None` when that call failed or the request leaves its window.
    fn resident(&mut self, request: Request) -> Option<bool> {
        let start = request.offset - request.offset % RESIDENCY_WINDOW;
        if request.offset + request.len > start + RESIDENCY_WINDOW {
            return None;
        }
        if self.window != Some(start) {
            self.window = None;
            let len = (self.map.len() as u64)
                .saturating_sub(start)
                .min(RESIDENCY_WINDOW);
            self.vec.clear();
            self.vec.resize(len.div_ceil(self.page) as usize, 0);
            mincore(&self.map, start, &mut self.vec).ok()?;
            self.window = Some(start);
        }
        let first = ((request.offset - start) / self.page) as usize;
        let last = (request.offset + request.len - start).div_ceil(self.page) as usize;
        Some(self.vec.get(first..last)?.iter().all(|byte| byte & 1 == 1))
    }

    /// Whether every page of `request` is cached now: one `mincore` over the request alone,
    /// for the pacer, which asks again about a request it issued until it is read. `None`
    /// when `mincore` failed, so the pacer asks the probe and does not take the request
    /// for read.
    fn resident_now(&self, request: Request) -> Option<bool> {
        let mut vec = vec![0u8; request.len.div_ceil(self.page) as usize];
        mincore(&self.map, request.offset, &mut vec).ok()?;
        Some(vec.iter().all(|byte| byte & 1 == 1))
    }
}

/// One pass over the memory file `file`, open at `memory`, of `len` bytes: skip what the
/// page cache holds and ask the kernel to read the rest, at most [`IN_FLIGHT_BYTES`] at a
/// time.
fn read_ahead(memory: &Path, file: File, len: u64, stop: &AtomicBool) -> Pass {
    let file = Arc::new(file);
    let mut cached = CachedPages::new(memory, &file);
    let mut probe = Probe::new(Arc::clone(&file));
    let paced_pages = CachedPages::new(memory, &file);
    let mut paced = Probe::new(Arc::clone(&file));
    let mut pacer = Pacer::new(IN_FLIGHT_BYTES, move |request| {
        paced_pages
            .as_ref()
            .and_then(|pages| pages.resident_now(request))
            .unwrap_or_else(|| paced.resident(request))
    });
    pass(
        len,
        stop,
        |request| {
            cached
                .as_mut()
                .and_then(|pages| pages.resident(request))
                .unwrap_or_else(|| probe.resident(request))
        },
        |request| {
            pacer.wait_for_room(request, stop);
            request_read(&file, request)?;
            pacer.issued(request);
            Ok(())
        },
    )
}

/// The lock file that names one generation of the memory file `meta` describes.
pub(crate) fn lock_path(dir: &Path, meta: &std::fs::Metadata) -> PathBuf {
    dir.join(format!(
        "{}-{}-{}-{}.{}.lock",
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec()
    ))
}

/// Take the reader's lock for the memory file `meta` describes, in the existing directory
/// `dir`, without waiting. `None` when another process holds it. The lock file is opened
/// like every lock root and the store's owner share
/// ([`crate::utils::open_lock_file_for_all_users`]), so whichever of them makes it first,
/// under any umask, the other can open it.
pub(crate) fn claim(dir: &Path, meta: &std::fs::Metadata) -> std::io::Result<Option<File>> {
    let lock = crate::utils::open_lock_file_for_all_users(&lock_path(dir, meta))?;
    match lock.try_lock().map_err(std::io::Error::from) {
        Ok(()) => Ok(Some(lock)),
        Err(error) if error.kind() == ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(error),
    }
}

/// One restore's read-ahead of its memory file. Dropping it stops the read, waits for its
/// thread, and releases the reader's lock, so the VM manager that holds it ends all three
/// with the VMM.
pub struct Reader {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    lock: Arc<Mutex<Option<File>>>,
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
    }
}

/// Start reading `memory` ahead on a thread of its own, holding the reader's lock in the
/// existing directory `lock_dir`. Returns at once; `None` when the thread could not start.
pub fn start(memory: &Path, lock_dir: &Path) -> Option<Reader> {
    let (memory, lock_dir) = (memory.to_path_buf(), lock_dir.to_path_buf());
    let stop = Arc::new(AtomicBool::new(false));
    let lock = Arc::new(Mutex::new(None));
    let (thread_stop, thread_lock) = (Arc::clone(&stop), Arc::clone(&lock));
    let spawned = std::thread::Builder::new()
        .name("fcvm-file-warm".to_string())
        .spawn(move || run(&memory, &lock_dir, &thread_stop, &thread_lock));
    match spawned {
        Ok(thread) => Some(Reader {
            stop,
            thread: Some(thread),
            lock,
        }),
        Err(error) => {
            warn!(%error, "could not start reading the memory file ahead");
            None
        }
    }
}

fn run(memory: &Path, lock_dir: &Path, stop: &AtomicBool, held: &Mutex<Option<File>>) {
    let started = Instant::now();
    let file = match File::open(memory) {
        Ok(file) => file,
        Err(error) => {
            return warn!(%error, memory = %memory.display(), "could not open the memory file to read it ahead")
        }
    };
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(error) => return warn!(%error, "could not stat the memory file to read it ahead"),
    };
    let lock = match claim(lock_dir, &meta) {
        Ok(Some(lock)) => lock,
        Ok(None) => return debug!("another restore of this memory file reads it ahead"),
        Err(error) => {
            return warn!(%error, dir = %lock_dir.display(), "could not take the memory file's read-ahead lock")
        }
    };
    let budget = std::fs::read_to_string("/proc/meminfo")
        .map(|meminfo| unpaced_budget(&meminfo))
        .unwrap_or(0);
    if meta.len() > budget {
        info!(
            memory_bytes = meta.len(),
            free_bytes = budget,
            "the memory file is larger than free memory; not read ahead"
        );
    } else {
        let done = read_ahead(memory, file, meta.len(), stop);
        info!(
            requests = done.requests,
            cached = done.cached,
            bytes = done.bytes,
            failures = done.failures,
            elapsed_ms = started.elapsed().as_millis() as u64,
            stopped = stop.load(Ordering::Relaxed),
            "read the memory file ahead"
        );
    }
    // Kept while the VMM runs, by the Reader its manager holds: the restores that start
    // meanwhile skip. The Reader's drop sets `stop`, joins this thread, then takes the lock.
    *held.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(lock);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pass asks for every request of the file, in ascending offset, in pieces the
    /// kernel reads whole, and skips the cached ones.
    #[test]
    fn a_pass_asks_for_every_uncached_request_of_the_file() {
        let len = 3 * REQUEST_BYTES + 4096;
        let cached = Request {
            offset: REQUEST_BYTES,
            len: REQUEST_BYTES,
        };
        let mut asked = Vec::new();
        let done = pass(
            len,
            &AtomicBool::new(false),
            |r| r == cached,
            |r| {
                asked.push(r);
                Ok(())
            },
        );
        assert_eq!(
            asked,
            vec![
                Request {
                    offset: 0,
                    len: REQUEST_BYTES
                },
                Request {
                    offset: 2 * REQUEST_BYTES,
                    len: REQUEST_BYTES
                },
                Request {
                    offset: 3 * REQUEST_BYTES,
                    len: 4096
                },
            ]
        );
        assert_eq!(
            done,
            Pass {
                requests: 3,
                cached: 1,
                bytes: 2 * REQUEST_BYTES + 4096,
                failures: 0
            }
        );
    }

    /// A file that is already cached is read no further.
    #[test]
    fn a_cached_file_is_not_asked_for() {
        let done = pass(
            64 * REQUEST_BYTES,
            &AtomicBool::new(false),
            |_| true,
            |_| panic!("asked"),
        );
        assert_eq!(done.cached, 64);
        assert_eq!(done.requests, 0);
    }

    /// Only one process at a time reads a memory file: the lock refuses a second open file
    /// description while the first holds it, and is free again when the first is closed.
    #[test]
    fn one_reader_holds_a_memory_file_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let memory = dir.path().join("memory.bin");
        std::fs::write(&memory, vec![0u8; 8192]).unwrap();
        let meta = std::fs::metadata(&memory).unwrap();
        let locks = dir.path().join("locks");
        std::fs::create_dir(&locks).unwrap();
        let first = claim(&locks, &meta)
            .unwrap()
            .expect("the first reader takes the lock");
        assert!(
            claim(&locks, &meta).unwrap().is_none(),
            "a second reader took the lock"
        );
        drop(first);
        assert!(
            claim(&locks, &meta).unwrap().is_some(),
            "the lock stayed taken after its reader closed it"
        );
    }

    /// A new generation of the snapshot (another length or modification time) has a lock
    /// of its own, so a reader of the old file does not stop the new one being read.
    #[test]
    fn a_new_generation_has_its_own_lock() {
        let dir = tempfile::tempdir().unwrap();
        let memory = dir.path().join("memory.bin");
        std::fs::write(&memory, vec![0u8; 8192]).unwrap();
        let old = std::fs::metadata(&memory).unwrap();
        std::fs::write(&memory, vec![0u8; 16384]).unwrap();
        let new = std::fs::metadata(&memory).unwrap();
        let locks = dir.path().join("locks");
        std::fs::create_dir(&locks).unwrap();
        let _held = claim(&locks, &old).unwrap().unwrap();
        assert!(claim(&locks, &new).unwrap().is_some());
    }

    /// Root, under umask 077, makes a lock the store owner can open: the lock file goes
    /// through the opener every cross-user lock uses (`utils::open_lock_file_for_all_users`,
    /// 0666 by fchmod whatever the umask). RED BEFORE THE FIX (Codex on #2532,
    /// src/uffd/file_warmup.rs:135): the lock was created `.mode(0o644)`, which umask 077
    /// made a root-owned 0600 file the owner could not open.
    #[cfg(feature = "privileged-tests")]
    #[test]
    fn a_lock_root_makes_under_umask_077_is_open_to_every_user() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let memory = dir.path().join("memory.bin");
        std::fs::write(&memory, vec![0u8; 8192]).unwrap();
        let meta = std::fs::metadata(&memory).unwrap();
        let locks = dir.path().join("locks");
        std::fs::create_dir(&locks).unwrap();
        // nextest runs each test in a process of its own, so the umask is this test's
        let old = unsafe { libc::umask(0o077) };
        let held = claim(&locks, &meta);
        unsafe { libc::umask(old) };
        let held = held.expect("claim").expect("the lock is free");
        let mode = std::fs::metadata(lock_path(&locks, &meta))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o666, "lock file mode {mode:o}");
        drop(held);
    }

    /// Dropping the Reader, as the VM manager does when its VMM is killed after a rejected
    /// load, stops the read, closes the memory file and releases the lock before it returns.
    /// RED BEFORE THE FIX (Codex on #2532, src/uffd/file_warmup.rs:182): the reader was
    /// detached, its stop flag was never set, and its lock was kept for the life of the
    /// process, so it read the deleted generation through the cold boot.
    #[test]
    fn dropping_the_reader_stops_it_and_releases_its_lock() {
        let dir = tempfile::tempdir().unwrap();
        let memory = dir.path().join("memory.bin");
        std::fs::write(&memory, vec![1u8; 4 * REQUEST_BYTES as usize]).unwrap();
        let meta = std::fs::metadata(&memory).unwrap();
        let locks = dir.path().join("locks");
        std::fs::create_dir(&locks).unwrap();
        let reader = start(&memory, &locks).expect("the reader thread starts");
        // The read is in the page cache already, so the pass ends at once; the reader then
        // holds the lock for as long as it lives.
        let guard = std::time::Instant::now() + std::time::Duration::from_secs(120);
        while reader.lock.lock().unwrap().is_none() {
            assert!(
                std::time::Instant::now() < guard,
                "the reader never took its lock"
            );
            std::thread::yield_now();
        }
        assert!(
            claim(&locks, &meta).unwrap().is_none(),
            "control: the reader holds the lock"
        );
        drop(reader);
        assert!(
            claim(&locks, &meta).unwrap().is_some(),
            "the lock outlived the reader"
        );
        let open = std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .flatten()
            .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|target| target == memory));
        assert!(
            !open,
            "the memory file is still open after the reader was dropped"
        );
    }

    /// Bytes the calling thread has read through read-like syscalls (`rchar` in
    /// `/proc/thread-self/io`): another test's reads in this process are not counted.
    fn bytes_read_by_this_thread() -> u64 {
        std::fs::read_to_string("/proc/thread-self/io")
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("rchar: "))
            .expect("no rchar in /proc/thread-self/io")
            .trim()
            .parse()
            .unwrap()
    }

    /// The read-ahead of a memory file the page cache already holds, owned by this process,
    /// finds every request cached and reads none of it to find that out. RED BEFORE THE FIX
    /// (#2546): the residency probe read each 128 KiB request into a scratch buffer, so
    /// every restore of a new snapshot generation copied the whole cached memory file
    /// (256 MiB per potato wake).
    #[test]
    fn a_cached_memory_file_is_not_read_to_find_it_cached() {
        let dir = tempfile::tempdir().unwrap();
        let memory = dir.path().join("memory.bin");
        let len = 512 * REQUEST_BYTES;
        // Written back before the pass: a page locked for writeback answers a RWF_NOWAIT
        // read with EAGAIN, and the probe would then read nothing on the unfixed tree.
        let mut file = File::create(&memory).unwrap();
        std::io::Write::write_all(&mut file, &vec![1u8; len as usize]).unwrap();
        file.sync_all().unwrap();
        drop(file);
        let file = File::open(&memory).unwrap();
        let before = bytes_read_by_this_thread();
        let done = read_ahead(&memory, file, len, &AtomicBool::new(false));
        let read = bytes_read_by_this_thread() - before;
        assert_eq!(
            (done.cached, done.requests, done.failures),
            (512, 0, 0),
            "control: every request of a file just written is cached"
        );
        assert!(
            read < len / 16,
            "the pass over a cached {len}-byte memory file read {read} bytes"
        );
    }

    /// `mincore` tells a memory file's cached requests from those it has dropped, so a cold
    /// file is still read ahead with the cached case asked this way.
    #[test]
    fn cached_pages_report_a_dropped_request_as_not_cached() {
        use std::io::Write;
        let dir = tempfile::tempdir_in(crate::uffd::warmup::testing::disk_dir()).unwrap();
        let memory = dir.path().join("memory.bin");
        let mut file = File::create(&memory).unwrap();
        file.write_all(&vec![1u8; 4 * REQUEST_BYTES as usize])
            .unwrap();
        file.sync_all().unwrap();
        drop(file);
        let file = File::open(&memory).unwrap();
        let mut pages = CachedPages::new(&memory, &file).expect("this process owns the file");
        let second = Request {
            offset: REQUEST_BYTES,
            len: REQUEST_BYTES,
        };
        assert_eq!(
            pages.resident(second),
            Some(true),
            "control: written pages are cached"
        );
        assert_eq!(pages.resident_now(second), Some(true));
        nix::fcntl::posix_fadvise(
            &file,
            0,
            0,
            nix::fcntl::PosixFadviseAdvice::POSIX_FADV_DONTNEED,
        )
        .unwrap();
        let mut fresh = CachedPages::new(&memory, &file).unwrap();
        assert_eq!(fresh.resident(second), Some(false));
        assert_eq!(fresh.resident_now(second), Some(false));
    }

    /// A pass that is told to stop asks for nothing more.
    #[test]
    fn a_stopped_pass_asks_for_nothing() {
        let done = pass(
            64 * REQUEST_BYTES,
            &AtomicBool::new(true),
            |_| false,
            |_| panic!("asked"),
        );
        assert_eq!(done, Pass::default());
    }
}
