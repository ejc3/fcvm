//! Gives a VM its snapshot while it is being fetched.
//!
//! Fetchers each have a connection to the store. They take the chunk that the VM waits for, or
//! else the next in the manifest's order, which has the pages a starting VM uses in front. They
//! check it, and write it into its disk or hand it to the senders, which have the connections to
//! fcvm's memory server (DESIGN.md, "Memory that arrives"). They begin before there is a VM.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, BufReader, IoSlice, Write};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use tracing::{info, warn};

use super::buffer::Buffer;
use super::http::{Connection, Object};
use super::manifest::{packed_file, sha256, Chunk, Manifest, Run, MAX_MANIFEST, PIECE};
use crate::storage::arrival::{table_of, PRESENT, WANTED};
use crate::storage::memory_runs::MEMORY_RUNS_FILE;
use crate::utils::argument_without_query;

const FAILED: u32 = 2;
/// Memory chunks that wait for a sender, in bytes: what arrives before the VM is there.
const AHEAD: usize = 4 << 30;
/// fcvm takes at most 64 data connections.
const MAX_SENDERS: usize = 64;
/// A chunk that the VM waits for, or one of the last, is asked for a second time after this.
/// A store's slowest answers take many times its usual one.
const TWICE: Duration = Duration::from_millis(150);
const TRIES: usize = 6;

/// Where the objects are.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    manifest: String,
    data: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum State {
    New,
    Asked,
    Here,
}

/// A chunk on its way.
struct Progress {
    state: AtomicU8,
    /// When it was asked for, in microseconds.
    asked: AtomicU64,
    twice: AtomicBool,
    /// The VM waits for it.
    wanted: AtomicBool,
}

struct ArrivingDisk {
    file: File,
    table: memmap2::MmapRaw,
    table_file: File,
}

impl ArrivingDisk {
    fn piece(&self, piece: u64) -> &AtomicU32 {
        let at = 4 * (piece as usize + 1);
        assert!(at + 4 <= self.table.len());
        // SAFETY: inside the mapping, aligned, and every process uses the word atomically.
        unsafe { AtomicU32::from_ptr(self.table.as_mut_ptr().add(at).cast()) }
    }
}

struct Plan {
    manifest: Manifest,
    progress: Vec<Progress>,
    /// So many chunks come before any other is asked for: the front, when a VM starts that uses it.
    first: usize,
    /// The bytes of the largest chunk.
    largest: usize,
    disks: Vec<ArrivingDisk>,
    /// The memory's runs with their chunk, in order.
    memory: Vec<(u64, u64, usize)>,
    /// Which chunk has each piece of each disk.
    pieces: Vec<Vec<Option<usize>>>,
}

#[derive(Default)]
struct Queue {
    urgent: VecDeque<usize>,
    next: usize,
}

#[derive(Default)]
struct Ready {
    front: VecDeque<(usize, Buffer)>,
    rest: VecDeque<(usize, Buffer)>,
    bytes: usize,
}

/// Milliseconds from the start, 0 until it happened.
#[derive(Default)]
struct Times {
    manifest: AtomicU64,
    socket: AtomicU64,
    front: AtomicU64,
    memory: AtomicU64,
    done: AtomicU64,
    disks: AtomicU64,
}

struct Shared {
    start: Instant,
    plan: OnceLock<Plan>,
    queue: Mutex<Queue>,
    ready: Mutex<Ready>,
    /// Something changed that a thread may wait for.
    changed: Condvar,
    /// Buffers to use again, until there is nothing left to ask for. A hold lives on long after.
    spare: Mutex<Option<Vec<Buffer>>>,
    failure: Mutex<Option<String>>,
    stop: AtomicBool,
    front_left: AtomicU64,
    /// Of the plan's `first` chunks, those that have not come over the network yet.
    front_coming: AtomicU64,
    memory_left: AtomicU64,
    disks_left: AtomicU64,
    bytes: AtomicU64,
    requests: AtomicU64,
    asked_twice: AtomicU64,
    wants: AtomicU64,
    /// Waited for, and not in the front.
    misses: AtomicU64,
    slowest_us: AtomicU64,
    times: Times,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    fn now_us(&self) -> u64 {
        self.start.elapsed().as_micros() as u64
    }

    fn mark(&self, time: &AtomicU64) {
        time.store(self.start.elapsed().as_millis().max(1) as u64, SeqCst);
    }

    fn fail(&self, error: &anyhow::Error) {
        lock(&self.failure).get_or_insert_with(|| format!("{error:#}"));
        self.wake();
    }

    fn failed(&self) -> bool {
        self.stop.load(SeqCst) || lock(&self.failure).is_some()
    }

    fn wake(&self) {
        let _ready = lock(&self.ready);
        self.changed.notify_all();
    }

    fn plan(&self) -> Option<&Plan> {
        while self.plan.get().is_none() {
            if self.failed() {
                return None;
            }
            let ready = lock(&self.ready);
            drop(self.changed.wait_timeout(ready, Duration::from_millis(5)));
        }
        self.plan.get()
    }

    /// Take the chunk `at` if nobody has.
    fn take(&self, plan: &Plan, at: usize) -> bool {
        let progress = &plan.progress[at];
        let new =
            progress
                .state
                .compare_exchange(State::New as u8, State::Asked as u8, SeqCst, SeqCst);
        if new.is_ok() {
            progress.asked.store(self.now_us(), SeqCst);
        }
        new.is_ok()
    }

    /// Whether to ask for a chunk again that somebody asked for.
    fn take_twice(&self, plan: &Plan, at: usize) -> bool {
        let progress = &plan.progress[at];
        let late = progress.state.load(SeqCst) == State::Asked as u8
            && self.now_us().saturating_sub(progress.asked.load(SeqCst)) > TWICE.as_micros() as u64
            && !progress.twice.swap(true, SeqCst);
        if late {
            self.asked_twice.fetch_add(1, SeqCst);
        }
        late
    }

    /// The next chunk to fetch, or None when all are here.
    fn next(&self, plan: &Plan) -> Option<usize> {
        loop {
            if self.failed() {
                return None;
            }
            let mut queue = lock(&self.queue);
            if let Some(at) = queue.urgent.pop_front() {
                return Some(at);
            }
            while queue.next < plan.progress.len() {
                let at = queue.next;
                // The rest would take most of the network and of the processors from the front.
                if at >= plan.first && self.front_coming.load(SeqCst) > 0 {
                    break;
                }
                queue.next += 1;
                if self.take(plan, at) {
                    return Some(at);
                }
            }
            drop(queue);
            if self.memory_left.load(SeqCst) == 0 && self.disks_left.load(SeqCst) == 0 {
                return None;
            }
            let late = (0..plan.progress.len()).find(|at| self.take_twice(plan, *at));
            if late.is_some() {
                return late;
            }
            let ready = lock(&self.ready);
            drop(self.changed.wait_timeout(ready, Duration::from_millis(5)));
        }
    }

    /// The VM waits for a page or a piece of this chunk.
    fn want(&self, plan: &Plan, at: usize) {
        let before = plan.progress[at].wanted.swap(true, SeqCst);
        if !before && !plan.manifest.header.chunks[at].front {
            self.misses.fetch_add(1, SeqCst);
        }
        if self.take(plan, at) {
            lock(&self.queue).urgent.push_back(at);
        }
    }

    fn fetch(&self, index: usize, data: &Object) -> Result<()> {
        // Hundreds of these threads take turns with those that start and run the VM, which go first.
        // SAFETY: a call that only changes this thread's nice value.
        unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 10) };
        // Connected before there is a manifest, so that it costs no time.
        let mut connection = data.connect(index).ok();
        let Some(plan) = self.plan() else {
            return Ok(());
        };
        while let Some(at) = self.next(plan) {
            let chunk = &plan.manifest.header.chunks[at];
            let spare = lock(&self.spare).as_mut().and_then(Vec::pop);
            let mut bytes = match spare {
                Some(spare) => spare,
                None => Buffer::new(plan.largest)?,
            };
            let asked = Instant::now();
            let progress = &plan.progress[at];
            let came = || progress.state.load(SeqCst) == State::Here as u8;
            let wanted = (chunk.at, chunk.len);
            if let Err(error) = self.get(index, data, &mut connection, wanted, &mut bytes, &came) {
                // The other request for it can have brought it since.
                if came() {
                    self.done_with(bytes);
                    continue;
                }
                return Err(error);
            }
            self.slowest_us
                .fetch_max(asked.elapsed().as_micros() as u64, SeqCst);
            ensure!(
                sha256(bytes.bytes()) == chunk.sha256,
                "the bytes at {} of the data have another SHA-256 than the manifest says",
                chunk.at
            );
            if progress.state.swap(State::Here as u8, SeqCst) == State::Here as u8 {
                self.done_with(bytes);
                continue;
            }
            self.bytes.fetch_add(u64::from(chunk.len), SeqCst);
            if at < plan.first && self.front_coming.fetch_sub(1, SeqCst) == 1 {
                self.wake();
            }
            match chunk.disk {
                Some(disk) => {
                    self.write(plan, at, disk, bytes.bytes())?;
                    self.done_with(bytes);
                }
                None => self.hand_over(plan, at, bytes),
            }
        }
        *lock(&self.spare) = None;
        Ok(())
    }

    fn done_with(&self, bytes: Buffer) {
        if let Some(spare) = &mut *lock(&self.spare) {
            spare.push(bytes);
        }
    }

    fn get(
        &self,
        index: usize,
        data: &Object,
        connection: &mut Option<Connection>,
        (at, len): (u64, u32),
        bytes: &mut Buffer,
        came: &dyn Fn() -> bool,
    ) -> Result<()> {
        for try_ in 1.. {
            self.requests.fetch_add(1, SeqCst);
            let got = (|| {
                if connection.is_none() {
                    *connection = Some(data.connect(index + try_)?);
                }
                let connection = connection.as_mut().context("no connection")?;
                data.get_range(connection, at, bytes.of_len(len as usize))
            })();
            let Err(error) = got else { break };
            *connection = None;
            if try_ == TRIES || self.failed() || came() {
                return Err(error.context(format!("fetching the snapshot's data at {at}")));
            }
            std::thread::sleep(Duration::from_millis(10 << try_));
        }
        Ok(())
    }

    fn write(&self, plan: &Plan, at: usize, disk: usize, bytes: &[u8]) -> Result<()> {
        let arriving = &plan.disks[disk];
        let mut rest = bytes;
        let runs = &plan.manifest.runs[at];
        for (offset, len) in runs {
            let (these, after) = rest.split_at(*len as usize);
            arriving.file.write_all_at(these, *offset)?;
            rest = after;
        }
        for (offset, len) in gaps(runs) {
            arriving.file.write_all_at(&ZEROS[..len as usize], offset)?;
        }
        for (offset, _) in &plan.manifest.runs[at] {
            arriving.piece(offset / PIECE).store(PRESENT, SeqCst);
        }
        if self.arrived(plan, at, &self.disks_left) {
            // A store through the mapping leaves the table's mtime alone once the page is dirty.
            // A table newer than its disk is how `arrival::digest_of_arrived` knows that the disk
            // is as it came. Without that the next VM's start reads all of the disk.
            for disk in &plan.disks {
                disk.table_file.set_modified(std::time::SystemTime::now())?;
            }
            self.mark(&self.times.disks);
        }
        Ok(())
    }

    /// Count a chunk that is where the VM reads it. Whether it was the last of its kind.
    fn arrived(&self, plan: &Plan, at: usize, left: &AtomicU64) -> bool {
        if plan.manifest.header.chunks[at].front && self.front_left.fetch_sub(1, SeqCst) == 1 {
            self.mark(&self.times.front);
        }
        left.fetch_sub(1, SeqCst) == 1
    }

    fn hand_over(&self, plan: &Plan, at: usize, bytes: Buffer) {
        let wanted = plan.progress[at].wanted.load(SeqCst);
        let first = plan.manifest.header.chunks[at].front || wanted;
        let mut ready = lock(&self.ready);
        while ready.bytes > AHEAD && !wanted && !self.failed_locked() {
            let waited = self.changed.wait_timeout(ready, Duration::from_millis(100));
            ready = waited.unwrap_or_else(PoisonError::into_inner).0;
        }
        ready.bytes += bytes.bytes().len();
        let queue = if first {
            &mut ready.front
        } else {
            &mut ready.rest
        };
        queue.push_back((at, bytes));
        self.changed.notify_all();
    }

    /// As [`Self::failed`], for a caller that holds `ready`, which `fail` takes only after it.
    fn failed_locked(&self) -> bool {
        self.failed()
    }

    /// Hand memory to fcvm's server until all of it is there.
    fn send(&self, socket: &Path) -> Result<()> {
        let Some(plan) = self.plan() else {
            return Ok(());
        };
        let Some(mut stream) = self.connect(socket, b"D")? else {
            return Ok(());
        };
        loop {
            let mut ready = lock(&self.ready);
            let (at, bytes) = loop {
                let next = ready.front.pop_front();
                if let Some(next) = next.or_else(|| ready.rest.pop_front()) {
                    break next;
                }
                if self.memory_left.load(SeqCst) == 0 || self.failed_locked() {
                    return Ok(());
                }
                let waited = self.changed.wait_timeout(ready, Duration::from_millis(100));
                ready = waited.unwrap_or_else(PoisonError::into_inner).0;
            };
            ready.bytes -= bytes.bytes().len();
            if ready.bytes > AHEAD / 2 {
                self.changed.notify_all();
            }
            drop(ready);
            write_frame(&mut stream, &plan.manifest.runs[at], bytes.bytes())?;
            self.done_with(bytes);
            if self.arrived(plan, at, &self.memory_left) {
                self.mark(&self.times.memory);
            }
            if self.memory_left.load(SeqCst) == 0 {
                self.wake();
            }
        }
    }

    /// A connection to fcvm's server, once it is there.
    fn connect(&self, socket: &Path, kind: &[u8]) -> Result<Option<UnixStream>> {
        loop {
            match UnixStream::connect(socket) {
                Ok(mut stream) => {
                    stream.write_all(kind)?;
                    return Ok(Some(stream));
                }
                // A failure is told to the server, so that the VM ends with the reason.
                Err(_) if self.stop.load(SeqCst) => return Ok(None),
                Err(_) => std::thread::sleep(Duration::from_millis(1)),
            }
        }
    }

    /// The control connection: what the VM waits for, and the end.
    fn control(self: &Arc<Self>, socket: &Path) -> Result<()> {
        let Some(mut control) = self.connect(socket, b"C")? else {
            return Ok(());
        };
        self.mark(&self.times.socket);
        control.write_all(b"{\"hello\":1}\n")?;
        let (shared, mut failing) = (self.clone(), control.try_clone()?);
        let tell = std::thread::spawn(move || loop {
            let memory = shared.times.done.load(SeqCst) != 0;
            if shared.stop.load(SeqCst) || (memory && shared.disks_left.load(SeqCst) == 0) {
                return;
            }
            if let Some(reason) = lock(&shared.failure).clone() {
                if memory {
                    // Only a disk is not whole, and nobody listens to this connection any
                    // more. End the VM or the hold as its user would. The command then
                    // fails with the reason (`Fetch::failure`).
                    let _ = nix::sys::signal::raise(nix::sys::signal::Signal::SIGTERM);
                } else {
                    let line = serde_json::json!({ "failed": reason });
                    let _ = writeln!(failing, "{line}");
                }
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        });
        let Some(plan) = self.plan() else {
            let _ = tell.join();
            return Ok(());
        };
        for line in BufReader::new(control).lines() {
            let Ok(line) = line else { break };
            let line: serde_json::Value = serde_json::from_str(&line)?;
            if line["done"] == true {
                self.mark(&self.times.done);
                break;
            }
            for offset in line["want"].as_array().into_iter().flatten() {
                self.wants.fetch_add(1, SeqCst);
                let page = offset.as_u64().context("not an offset")?;
                let after = plan.memory.partition_point(|run| run.0 <= page);
                let run = after.checked_sub(1).map(|at| plan.memory[at]);
                let (_, _, chunk) = run
                    .filter(|(at, len, _)| page < at + len)
                    .with_context(|| format!("fcvm wants the page at {page}, which has no data"))?;
                self.want(plan, chunk);
            }
        }
        let _ = tell.join();
        Ok(())
    }

    /// What the VM waits for on its disks, and what it waits for too long.
    fn watch(&self) -> Result<()> {
        let Some(plan) = self.plan() else {
            return Ok(());
        };
        while !self.failed()
            && (self.disks_left.load(SeqCst) > 0 || self.memory_left.load(SeqCst) > 0)
        {
            for (disk, pieces) in plan.disks.iter().zip(&plan.pieces) {
                for (piece, chunk) in pieces.iter().enumerate() {
                    if let Some(chunk) = chunk {
                        if disk.piece(piece as u64).load(SeqCst) == WANTED {
                            self.want(plan, *chunk);
                        }
                    }
                }
            }
            for (at, progress) in plan.progress.iter().enumerate() {
                if progress.wanted.load(SeqCst) && self.take_twice(plan, at) {
                    lock(&self.queue).urgent.push_front(at);
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    }
}

fn write_frame(stream: &mut UnixStream, runs: &[Run], bytes: &[u8]) -> Result<()> {
    let mut head = Vec::with_capacity(8 + 16 * runs.len());
    head.extend((runs.len() as u32).to_le_bytes());
    head.extend((bytes.len() as u32).to_le_bytes());
    head.extend(super::manifest::words(runs));
    let mut parts = [IoSlice::new(&head), IoSlice::new(bytes)];
    let mut parts = &mut parts[..];
    while !parts.is_empty() {
        let written = stream.write_vectored(parts)?;
        ensure!(written > 0, "fcvm closed the connection");
        IoSlice::advance_slices(&mut parts, written);
    }
    Ok(())
}

/// A snapshot on its way to this host.
pub struct Fetch {
    pub tag: String,
    /// The unpacked archive, for `snapshot import --input-dir --memory-arrives`.
    dir: PathBuf,
    /// Where the memory goes: `--memory-from`.
    pub socket: PathBuf,
    /// The snapshot's write set.
    pub written: Option<String>,
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl Fetch {
    /// Begin to fetch the snapshot whose URLs are in the file `source`. Its files, without the
    /// data of its memory and its disks, are in `dir` on return.
    pub fn begin(source: &Path, connections: usize, starts_vm: bool, dir: &Path) -> Result<Self> {
        let start = Instant::now();
        ensure!(connections > 0, "a fetch takes a connection");
        // A URL given here by mistake is not repeated whole.
        let text = std::fs::read(source).with_context(|| {
            let given = source.to_string_lossy();
            format!(
                "--from takes a file that holds {{\"manifest\":URL,\"data\":URL}}, and {} cannot be \
                 read as one",
                argument_without_query(&given)
            )
        })?;
        // The parser's error could show a part of a URL.
        let source: Source = serde_json::from_slice(&text).map_err(|error| {
            anyhow::anyhow!(
                "{} is not {{\"manifest\":URL,\"data\":URL}} (line {})",
                source.display(),
                error.line()
            )
        })?;
        let (manifest, data) = (
            Object::parse(&source.manifest)?,
            Object::parse(&source.data)?,
        );
        let dir = dir.to_path_buf();
        let socket = dir.join("memory.sock");
        let shared = Arc::new(Shared {
            start,
            plan: OnceLock::new(),
            queue: Mutex::default(),
            ready: Mutex::default(),
            changed: Condvar::new(),
            spare: Mutex::new(Some(Vec::new())),
            failure: Mutex::default(),
            stop: AtomicBool::new(false),
            front_left: AtomicU64::new(0),
            front_coming: AtomicU64::new(0),
            memory_left: AtomicU64::new(u64::MAX),
            disks_left: AtomicU64::new(u64::MAX),
            bytes: AtomicU64::new(0),
            requests: AtomicU64::new(0),
            asked_twice: AtomicU64::new(0),
            wants: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            slowest_us: AtomicU64::new(0),
            times: Times::default(),
        });
        let mut fetch = Self {
            tag: String::new(),
            dir,
            socket,
            written: None,
            shared: shared.clone(),
            threads: Vec::new(),
        };
        let data = Arc::new(data);
        for index in 0..connections {
            let data = data.clone();
            fetch.spawn("fetch", move |shared| shared.fetch(index, &data))?;
        }
        let bytes = manifest
            .get(MAX_MANIFEST)
            .context("fetching the snapshot's manifest")?;
        let manifest = Manifest::parse(&bytes).context("the snapshot's manifest")?;
        shared.mark(&shared.times.manifest);
        fetch.tag = manifest.header.tag.clone();
        fetch.written = manifest.header.written.clone();
        let mut plan = plan(manifest, &fetch.dir.join("archive"))?;
        let chunks = &plan.manifest.header.chunks;
        let count = |kind: &dyn Fn(&&Chunk) -> bool| chunks.iter().filter(kind).count() as u64;
        shared.front_left.store(count(&|c| c.front), SeqCst);
        plan.first = if starts_vm {
            chunks.iter().take_while(|chunk| chunk.front).count()
        } else {
            0
        };
        shared.front_coming.store(plan.first as u64, SeqCst);
        shared
            .memory_left
            .store(count(&|c| c.disk.is_none()), SeqCst);
        shared
            .disks_left
            .store(count(&|c| c.disk.is_some()), SeqCst);
        ensure!(shared.plan.set(plan).is_ok(), "two plans");
        shared.wake();
        let cores = std::thread::available_parallelism()?.get();
        for _ in 0..cores.clamp(2, MAX_SENDERS) {
            let socket = fetch.socket.clone();
            fetch.spawn("send", move |shared| shared.send(&socket))?;
        }
        let socket = fetch.socket.clone();
        fetch.spawn("control", move |shared| shared.control(&socket))?;
        fetch.spawn("watch", move |shared| shared.watch())?;
        Ok(fetch)
    }

    fn spawn(
        &mut self,
        what: &str,
        work: impl FnOnce(&Arc<Shared>) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        let shared = self.shared.clone();
        let thread = std::thread::Builder::new()
            .name(format!("fcvm-{what}"))
            .spawn(move || {
                if let Err(error) = work(&shared) {
                    warn!(error = %format!("{error:#}"), "the snapshot does not arrive");
                    shared.fail(&error);
                }
            })?;
        self.threads.push(thread);
        Ok(())
    }

    /// The directory to import.
    pub fn archive(&self) -> PathBuf {
        self.dir.join("archive")
    }

    /// Why the snapshot did not arrive, if it did not.
    pub fn failure(&self) -> Option<String> {
        lock(&self.shared.failure).clone()
    }

    /// Say how it went once everything is here. Runs beside the VM.
    pub fn report(&self) {
        let shared = self.shared.clone();
        let tag = self.tag.clone();
        std::thread::spawn(move || {
            while !shared.failed()
                && (shared.times.done.load(SeqCst) == 0 || shared.disks_left.load(SeqCst) > 0)
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            if shared.failed() {
                return;
            }
            let ms = |time: &AtomicU64| time.load(SeqCst);
            let get = |count: &AtomicU64| count.load(SeqCst);
            info!(
                snapshot = %tag,
                manifest_ms = ms(&shared.times.manifest),
                vmm_ms = ms(&shared.times.socket),
                front_ms = ms(&shared.times.front),
                memory_ms = ms(&shared.times.memory),
                memory_in_vm_ms = ms(&shared.times.done),
                disks_ms = ms(&shared.times.disks),
                bytes = get(&shared.bytes),
                requests = get(&shared.requests),
                asked_twice = get(&shared.asked_twice),
                pages_waited_for = get(&shared.wants),
                chunks_not_in_front = get(&shared.misses),
                slowest_request_ms = get(&shared.slowest_us) / 1000,
                "fetched snapshot"
            );
        });
    }
}

impl Drop for Fetch {
    fn drop(&mut self) {
        self.shared.stop.store(true, SeqCst);
        self.shared.wake();
        // Pieces that never come are I/O errors for whoever still has the disk. One that a thread
        // still writes says itself when it is there.
        if let Some(plan) = self.shared.plan.get() {
            for (disk, pieces) in plan.disks.iter().zip(&plan.pieces) {
                for piece in 0..pieces.len() as u64 {
                    for missing in [0, WANTED] {
                        let state = disk.piece(piece);
                        let _ = state.compare_exchange(missing, FAILED, SeqCst, SeqCst);
                    }
                }
            }
        }
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// Write the archive without the data that is still to come.
fn plan(manifest: Manifest, dir: &Path) -> Result<Plan> {
    let place = |name: &str| -> Result<PathBuf> {
        let relative = Path::new(name);
        let plain = relative
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)));
        ensure!(
            plain && !name.is_empty(),
            "{name:?} is no file of an archive"
        );
        let path = dir.join(relative);
        crate::paths::ensure_dir(path.parent().context("no directory")?)?;
        Ok(path)
    };
    for (file, bytes) in manifest.header.files.iter().zip(&manifest.files) {
        if let Some(bytes) = packed_file(&file.name, bytes)? {
            std::fs::write(place(&file.name)?, bytes)?;
        }
    }
    let list = place(&format!("snapshot/{MEMORY_RUNS_FILE}"))?;
    std::fs::write(list, manifest.memory_list())?;

    let mut pieces: Vec<Vec<Option<usize>>> = manifest
        .header
        .disks
        .iter()
        .map(|disk| vec![None; disk.len.div_ceil(PIECE) as usize])
        .collect();
    let mut memory = Vec::new();
    for (at, (chunk, runs)) in manifest
        .header
        .chunks
        .iter()
        .zip(&manifest.runs)
        .enumerate()
    {
        match chunk.disk {
            None => memory.extend(runs.iter().map(|(from, len)| (*from, *len, at))),
            Some(disk) => {
                let pieces = pieces.get_mut(disk).context("no such disk")?;
                for (from, len) in runs {
                    let piece = pieces
                        .get_mut((from / PIECE) as usize)
                        .context("no such piece")?;
                    ensure!(from % PIECE + len <= PIECE, "a run over two pieces");
                    ensure!(piece.is_none_or(|of| of == at), "a piece in two chunks");
                    *piece = Some(at);
                }
            }
        }
    }
    memory.sort_unstable();
    let mut disks = Vec::new();
    for (disk, pieces) in manifest.header.disks.iter().zip(&pieces) {
        let path = place(&disk.name)?;
        let file = File::create_new(&path)?;
        file.set_len(disk.len)?;
        // A piece without data is there already.
        let states = pieces
            .iter()
            .map(|chunk| if chunk.is_some() { 0 } else { PRESENT });
        let table: Vec<u8> = std::iter::once(PIECE as u32)
            .chain(states)
            .flat_map(u32::to_ne_bytes)
            .collect();
        let table_path = table_of(&path);
        std::fs::write(&table_path, table)?;
        let table = File::options().read(true).write(true).open(&table_path)?;
        disks.push(ArrivingDisk {
            file,
            table: memmap2::MmapRaw::map_raw(&table)?,
            table_file: table,
        });
    }
    if disks.is_empty() {
        bail!("a snapshot without a disk");
    }
    let largest = manifest.header.chunks.iter().map(|chunk| chunk.len);
    let largest = largest.max().context("a snapshot without data")?;
    let progress = manifest.header.chunks.iter().map(|_| Progress {
        state: AtomicU8::new(State::New as u8),
        asked: AtomicU64::new(0),
        twice: AtomicBool::new(false),
        wanted: AtomicBool::new(false),
    });
    Ok(Plan {
        first: 0,
        progress: progress.collect(),
        largest: largest as usize,
        disks,
        memory,
        pieces,
        manifest,
    })
}

/// The largest hole in a disk that is filled with zeros.
const GAP: usize = 256 << 10;
static ZEROS: [u8; GAP] = [0; GAP];

/// The small holes between a chunk's `runs` of a disk. Every VM gets its own copy of the disk,
/// which shares the blocks but takes time for each run of them: 10 ms for a disk of 3,036 runs,
/// one VM after the other. Only holes inside a piece count, because a piece is never in two
/// chunks and the bytes between two pieces' runs can be another chunk's.
fn gaps(runs: &[Run]) -> impl Iterator<Item = Run> + '_ {
    runs.windows(2).filter_map(|pair| {
        let (from, to) = (pair[0].0 + pair[0].1, pair[1].0);
        let small = to > from && to - from <= GAP as u64;
        (small && (from - 1) / PIECE == to / PIECE).then(|| (from, to - from))
    })
}

/// What a fetch writes to `dir` of the pack in `pack`. With `kept`, the pack is one from before,
/// whose manifest held these files too.
#[cfg(test)]
pub(crate) fn archive_of_pack(pack: &Path, kept: &[(&str, Vec<u8>)], dir: &Path) -> Result<()> {
    let mut manifest = Manifest::parse(&std::fs::read(pack.join("manifest"))?)?;
    for (name, bytes) in kept {
        let small = super::manifest::SmallFile {
            name: name.to_string(),
            len: bytes.len() as u64,
        };
        match manifest
            .header
            .files
            .iter()
            .position(|file| file.name == *name)
        {
            Some(at) => (manifest.header.files[at], manifest.files[at]) = (small, bytes.clone()),
            None => {
                manifest.header.files.push(small);
                manifest.files.push(bytes.clone());
            }
        }
    }
    plan(manifest, dir).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_holes_inside_a_piece_are_filled() {
        let page = 4096;
        let runs = [
            (0, page),
            (3 * page, page),
            (4 * page, page),
            // Too large a hole.
            (GAP as u64 + 6 * page, page),
            // The next piece, right after a hole at the end of the first.
            (PIECE - 2 * page, page),
            (PIECE, page),
        ];
        assert_eq!(gaps(&runs).collect::<Vec<_>>(), [(page, 2 * page)]);
    }

    /// A store on this host with the two objects of the pack in `dir`, and the file that names them.
    /// It gives the range that begins at `once` only to the second who asks: the first waits for that,
    /// and then gets nothing, like everybody after.
    fn store(dir: &Path, once: Option<usize>) -> PathBuf {
        use std::io::{BufRead, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = listener.local_addr().unwrap();
        let from = dir.to_path_buf();
        let asked_for = Arc::new((Mutex::new(0), Condvar::new()));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (mut stream, from) = (stream.unwrap(), from.clone());
                let asked_for = asked_for.clone();
                std::thread::spawn(move || {
                    let mut asked = std::io::BufReader::new(stream.try_clone().unwrap()).lines();
                    while let Some(Ok(line)) = asked.next() {
                        let name = line.split(' ').nth(1).unwrap().to_string();
                        let bytes = std::fs::read(from.join(&name[1..])).unwrap();
                        let mut answer = ("200 OK", &bytes[..]);
                        let mut nth = None;
                        for line in asked.by_ref().map_while(|line| line.ok()) {
                            if let Some(range) = line.strip_prefix("Range: bytes=") {
                                let (first, last) = range.split_once('-').unwrap();
                                let (first, last): (usize, usize) =
                                    (first.parse().unwrap(), last.parse().unwrap());
                                answer = ("206 Partial Content", &bytes[first..=last]);
                                if once == Some(first) {
                                    let mut count = lock(&asked_for.0);
                                    *count += 1;
                                    nth = Some(*count);
                                    asked_for.1.notify_all();
                                }
                            }
                            if line.is_empty() {
                                break;
                            }
                        }
                        if nth == Some(1) {
                            let count = lock(&asked_for.0);
                            drop(asked_for.1.wait_while(count, |count| *count < 2));
                        }
                        if nth.is_some_and(|nth| nth != 2) {
                            return;
                        }
                        let (status, body) = answer;
                        let len = body.len();
                        let head = format!("HTTP/1.1 {status}\r\nContent-Length: {len}\r\n\r\n");
                        if stream.write_all(&[head.as_bytes(), body].concat()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        let urls = dir.join("urls.json");
        let text = format!(r#"{{"manifest":"http://{at}/manifest","data":"http://{at}/data"}}"#);
        std::fs::write(&urls, text).unwrap();
        urls
    }

    /// Begin to fetch a snapshot with one page of memory and a disk of five chunks, which is
    /// `external/0`, and wait for the disk.
    fn a_fetched_disk(dir: &Path, connections: usize, once: Option<usize>) -> Fetch {
        let root = dir.join("in");
        for made in ["snapshot", "external"] {
            crate::paths::ensure_dir(root.join(made)).unwrap();
        }
        std::fs::write(root.join("snapshot/memory.bin"), [1; 4096]).unwrap();
        std::fs::write(root.join("external/0"), vec![7; 5 * PIECE as usize]).unwrap();
        let out = dir.join("out");
        crate::remote::pack::pack(crate::remote::pack::Pack {
            dir: &root,
            tag: "t",
            first: Vec::new(),
            disk_reads: None,
            written: None,
            out: &out,
            front_chunk: 1 << 20,
            chunk: PIECE,
        })
        .unwrap();
        let work = dir.join("work");
        crate::paths::ensure_dir(&work).unwrap();
        let fetch = Fetch::begin(&store(&out, once), connections, false, &work).unwrap();
        let shared = &fetch.shared;
        let mut ready = lock(&shared.ready);
        while shared.times.disks.load(SeqCst) == 0 {
            assert!(!shared.failed_locked());
            let waited = shared
                .changed
                .wait_timeout(ready, Duration::from_millis(20));
            ready = waited.unwrap().0;
        }
        drop(ready);
        fetch
    }

    /// A URL's query can be a signature that lets anybody read the object, and what fcvm says
    /// ends up in logs. No error of `--from` has it, whichever way the URL came.
    #[test]
    fn no_error_of_a_fetch_shows_a_urls_query() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        let said = |from: &Path| {
            let error = Fetch::begin(from, 1, false, &work).err().expect("fetched");
            let said = format!("{error:#}");
            assert!(!said.contains("TOKEN"), "{said}");
            said
        };
        // Given where the file's path belongs, with a scheme and without one.
        for url in [
            "http://store.example/manifest?sig=TOKEN",
            "store.example/manifest?sig=TOKEN",
            // A query need not be a name and a value.
            "http://store.example/manifest?TOKEN",
            // A query can hold quotes.
            "http://store.example/manifest?name=O'Reilly&sig=TOKEN",
            "http://store.example/manifest?token='TOKEN'",
        ] {
            let said = said(Path::new(url));
            assert!(said.contains(r#"{"manifest":URL,"data":URL}"#), "{said}");
        }
        // In the file: not as JSON, with a scheme that is not fetched, behind a redirect, and on a
        // port where nothing listens.
        let file = dir.path().join("urls.json");
        let urls = |url: &str| format!(r#"{{"manifest":"{url}","data":"{url}"}}"#);
        let moved = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = moved.local_addr().unwrap();
        // The fetch connects for the data while it asks for the manifest, so each connection has
        // its own thread: one that has not asked yet holds up no other.
        std::thread::spawn(move || {
            for stream in moved.incoming() {
                let mut stream = stream.unwrap();
                std::thread::spawn(move || {
                    let answer = "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://e/x?sig=TOKEN\r\nContent-Length: 0\r\n\r\n";
                    let _ = stream.write_all(answer.as_bytes());
                    let _ = std::io::Read::read(&mut stream, &mut [0; 4096]);
                });
            }
        });
        let (_held, nobody) = crate::test_ports::refused_address();
        for (text, says) in [
            ("http://store.example/a?sig=TOKEN".to_string(), "is not"),
            (urls("s3://bucket/a?sig=TOKEN"), "https or http"),
            (urls("/a?sig=TOKEN"), "not a URL"),
            (
                urls(&format!("http://{at}/a?sig=TOKEN")),
                "follows no redirect",
            ),
            (
                urls(&format!("http://{nobody}/a?sig=TOKEN")),
                "connecting to",
            ),
        ] {
            std::fs::write(&file, text).unwrap();
            let said = said(&file);
            assert!(said.contains(says), "{said}");
            let _ = std::fs::remove_dir_all(&work);
        }
    }

    /// The next VM of a snapshot on this host checks the image disk that a fetch left here. It
    /// takes the digest that came with the disk, and does not read all of it again.
    #[test]
    fn the_digest_of_a_fetched_disk_is_known() {
        let dir = tempfile::tempdir().unwrap();
        // The table of its chunks is written more than once.
        let fetch = a_fetched_disk(dir.path(), 1, None);
        let disk = fetch.archive().join("external/0");
        let file = File::open(&disk).unwrap();
        crate::storage::arrival::declare(&disk, "sha256:its", &file).unwrap();
        let known = crate::storage::arrival::digest_of_arrived(&disk, &file).unwrap();
        assert_eq!(known.as_deref(), Some("sha256:its"));
    }

    /// The first request for a chunk gets no answer until the second has brought it, and then
    /// fails, each time it is tried again.
    #[test]
    fn a_request_that_fails_after_its_chunk_came_is_no_failure() {
        let dir = tempfile::tempdir().unwrap();
        // The disk's first chunk is behind the page of memory.
        let mut fetch = a_fetched_disk(dir.path(), 2, Some(4096));
        // No VM takes the page of memory, which the fetching threads would wait for.
        fetch.shared.memory_left.store(0, SeqCst);
        for thread in fetch.threads.drain(..2) {
            thread.join().unwrap();
        }
        assert_eq!(fetch.failure(), None);
        // A hold lives on, and its fetch had gigabytes of these.
        let kept = lock(&fetch.shared.spare).as_ref().map(Vec::len);
        assert_eq!(kept, None, "buffers are kept");
    }

    /// Whoever still has the disk of a fetch that ended gets an error for a piece that was fetched
    /// and not written, and does not wait for it.
    #[test]
    fn a_piece_that_was_not_written_fails_when_the_fetch_ends() {
        let dir = tempfile::tempdir().unwrap();
        let fetch = a_fetched_disk(dir.path(), 1, None);
        let table = table_of(&fetch.archive().join("external/0"));
        let table = File::options().read(true).write(true).open(table).unwrap();
        // The word before the pieces is their size.

        table.write_all_at(&0_u32.to_ne_bytes(), 3 * 4).unwrap();
        table.write_all_at(&WANTED.to_ne_bytes(), 4 * 4).unwrap();
        drop(fetch);
        let mut states = [0; 6 * 4];
        table.read_exact_at(&mut states, 0).unwrap();
        let states = states
            .as_chunks::<4>()
            .0
            .iter()
            .map(|s| u32::from_ne_bytes(*s));
        let expected = [PRESENT, PRESENT, FAILED, FAILED, PRESENT];
        assert_eq!(states.skip(1).collect::<Vec<_>>(), expected);
    }
}
