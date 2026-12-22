//! Guest memory that arrives while the VM runs (`snapshot run --memory-from`).
//!
//! The snapshot was imported without its memory image: `memory.runs` lists which parts of the
//! image are data (`crate::storage::memory_runs`), and the process that has them, the sender,
//! connects to this server's socket and sends them. Each page goes straight into the guest,
//! and no file of the image is ever made. DESIGN.md, "Memory that arrives", has the protocol.
//!
//! A page of a run is answered only with the bytes that arrived for it. A vCPU that touches it
//! before then sleeps, and the sender is asked for the page. A page outside the runs is zeros,
//! and so is one that the guest's balloon gave back. The kernel answers those by itself where
//! they are many in a row (`super::handover`), and it answers every page once all have arrived. If the memory cannot arrive whole, the VM
//! is killed, because a VM that sleeps on a page for good is no better than a dead one: the
//! reason goes where `snapshot run` finds it (`super::failure`).

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use userfaultfd::{Error, Event, EventBuffer, Uffd};

use super::handover::{self, HandOver, Holes};
use super::holes::HoleMap;
use super::prefetch::{errno_of, Region};
use super::server::{
    handshake, kill_unpinned_peer, register_peer_pidfd, GuestRegionUffdMapping, PeerVmm,
    HANDSHAKE_TIMEOUT, MAX_UNIX_SOCKET_PATH_LEN, PRIVATE_SOCKET_NAME,
};
use crate::reclaim::{Owner, Resource};
use crate::storage::memory_runs::{MemoryRuns, PAGE};

/// A sender has one control connection and at most this many for data.
const MAX_DATA_CONNECTIONS: usize = 64;
const MAX_FRAME_RUNS: usize = 1 << 16;
const MAX_FRAME_BYTES: usize = 64 << 20;
const MAX_CONTROL_LINE: u64 = 64 << 10;
/// Offsets in one `want` line: at most 20 digits and a comma each.
const WANTS_PER_LINE: usize = 3000;
/// The most one copy takes, so that a REMOVE does not wait long to be read.
const COPY: u64 = 256 << 10;
/// How long a copy waits before it is tried again while a REMOVE is unread.
const AGAIN: Duration = Duration::from_micros(200);

/// How long the server waits for the sender before it gives the VM up.
#[derive(Debug, Clone, Copy)]
pub(super) struct Limits {
    /// Without one byte, while pages are missing.
    silence: Duration,
    /// For one page that the VM waits for.
    page: Duration,
    /// For the sender to take a line off the control connection.
    control: Duration,
    tick: Duration,
}

pub(super) const LIMITS: Limits = Limits {
    silence: Duration::from_secs(60),
    page: Duration::from_secs(60),
    control: Duration::from_secs(10),
    tick: Duration::from_secs(1),
};

impl Limits {
    /// How long after the VMM handed over its memory, or after the first fault on a page that
    /// is still missing, the server has given the VM up when the sender is not there, is
    /// silent, or does not send that page: the longer of the two waits, and the tick that looks
    /// at them.
    const fn give_up(&self) -> Duration {
        let longest = if self.silence.as_nanos() > self.page.as_nanos() {
            self.silence
        } else {
            self.page
        };
        longest.saturating_add(self.tick)
    }
}

/// Where the time limits read the time: the real clock, except in a test, which moves its own.
struct Clock {
    origin: Instant,
    /// Milliseconds a test has set. Without it the clock is the real one.
    #[cfg(test)]
    set: Option<Arc<AtomicU64>>,
}

impl Clock {
    fn real() -> Self {
        Self {
            origin: Instant::now(),
            #[cfg(test)]
            set: None,
        }
    }

    /// The time since the memory was made.
    fn now(&self) -> Duration {
        #[cfg(test)]
        if let Some(set) = &self.set {
            return Duration::from_millis(set.load(SeqCst));
        }
        self.origin.elapsed()
    }
}

/// Take a lock whose holder may have panicked: that thread's end is reported by itself.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One bit per page of the image.
struct Bits(Vec<AtomicU64>);

impl Bits {
    fn new(pages: u64) -> Self {
        Self((0..pages.div_ceil(64)).map(|_| AtomicU64::new(0)).collect())
    }

    fn get(&self, page: u64) -> bool {
        self.0[(page / 64) as usize].load(SeqCst) & (1 << (page % 64)) != 0
    }

    /// Whether the bit was not set before.
    fn set(&self, page: u64) -> bool {
        self.0[(page / 64) as usize].fetch_or(1 << (page % 64), SeqCst) & (1 << (page % 64)) == 0
    }
}

/// A page of which frames brought parts so far.
struct Parts {
    bytes: Box<[u8; PAGE as usize]>,
    /// Start and end of each part.
    have: BTreeMap<usize, usize>,
}

impl Parts {
    /// Add `part` at `from`. Whether the page is whole now.
    fn add(&mut self, from: usize, part: &[u8]) -> Result<bool> {
        let to = from + part.len();
        ensure!(
            self.have
                .iter()
                .all(|(start, end)| to <= *start || *end <= from),
            "bytes that came before"
        );
        self.bytes[from..to].copy_from_slice(part);
        self.have.insert(from, to);
        let have: usize = self.have.iter().map(|(start, end)| end - start).sum();
        Ok(have == PAGE as usize)
    }
}

/// The connection that asks for pages, and the offsets asked for before it was there.
#[derive(Default)]
struct Control {
    stream: Option<UnixStream>,
    queued: Vec<u64>,
}

pub(super) struct Memory {
    uffd: Uffd,
    regions: Vec<GuestRegionUffdMapping>,
    runs: MemoryRuns,
    /// The long stretches outside the runs, which the kernel answers.
    holes: Arc<Holes>,
    limits: Limits,
    /// Pages that a frame brought: a second one that names the page is refused.
    claimed: Bits,
    /// Pages of a run that are in the guest, or that need not be any more. Set after the copy.
    done: Bits,
    /// Pages that the balloon gave back.
    removed: Bits,
    /// Held shared around a copy and alone around a read of events, so that no copy that was
    /// planned before a REMOVE lands after it.
    events: RwLock<()>,
    parts: Mutex<HashMap<u64, Parts>>,
    /// Pages a vCPU waits for, since when.
    waiting: Mutex<HashMap<u64, Duration>>,
    control: Mutex<Control>,
    /// Pages still to come.
    left: AtomicU64,
    complete: AtomicBool,
    /// The sender was told so. Until then its control connection is accepted.
    said_done: AtomicBool,
    stopped: AtomicBool,
    clock: Clock,
    /// When the last byte came, in milliseconds on `clock`.
    heard: AtomicU64,
    /// Bytes of frames that came on the data connections.
    received: AtomicU64,
    /// A connection of the sender was accepted.
    connected: AtomicBool,
    waits: AtomicU64,
    zeros: AtomicU64,
}

/// The VMM is gone, so its memory needs nothing any more. What it means is up to whoever sees
/// the process end.
fn vmm_is_gone(error: &Error) -> bool {
    errno_of(error) == Some(libc::ESRCH)
}

impl Memory {
    pub(super) fn new(
        uffd: Uffd,
        regions: Vec<GuestRegionUffdMapping>,
        runs: MemoryRuns,
        limits: Limits,
    ) -> Self {
        let pages = runs.image_len() / PAGE;
        let holes = Arc::new(holes_between(&runs, &regions));
        let left = runs.data_len() / PAGE;
        Self {
            uffd,
            regions,
            runs,
            holes,
            limits,
            claimed: Bits::new(pages),
            done: Bits::new(pages),
            removed: Bits::new(pages),
            events: RwLock::new(()),
            parts: Mutex::default(),
            waiting: Mutex::default(),
            control: Mutex::default(),
            left: AtomicU64::new(left),
            complete: AtomicBool::new(left == 0),
            said_done: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            clock: Clock::real(),
            heard: AtomicU64::new(0),
            received: AtomicU64::new(0),
            connected: AtomicBool::new(false),
            waits: AtomicU64::new(0),
            zeros: AtomicU64::new(0),
        }
    }

    /// Where the byte at `offset` of the image is in the VMM, and how many follow it there.
    fn address(&self, offset: u64) -> Option<(u64, u64)> {
        self.regions.iter().find_map(|region| {
            let at = offset.checked_sub(region.offset)?;
            let room = (region.size as u64)
                .checked_sub(at)
                .filter(|room| *room > 0)?;
            Some((region.base_host_virt_addr + at, room))
        })
    }

    fn offset(&self, address: u64) -> Option<u64> {
        let region = self
            .regions
            .iter()
            .find(|region| region.contains(address))?;
        Some(address - region.base_host_virt_addr + region.offset)
    }

    fn missing_mib(&self) -> u64 {
        (self.left.load(SeqCst) * PAGE).div_ceil(1 << 20)
    }

    /// Put `bytes`, whole pages that nobody else puts, into the guest at `offset`.
    fn put(&self, mut offset: u64, mut bytes: &[u8]) -> Result<()> {
        while !bytes.is_empty() && !self.stopped.load(Relaxed) {
            let (address, room) = self
                .address(offset)
                .context("a page outside guest memory")?;
            let page = offset / PAGE;
            let may_copy = self.events.read().unwrap_or_else(PoisonError::into_inner);
            let most = (bytes.len() as u64).min(room).min(COPY) / PAGE;
            let given_back = self.removed.get(page);
            let same = (1..most).take_while(|more| self.removed.get(page + more) == given_back);
            let len = (1 + same.count() as u64) * PAGE;
            let copied = if given_back {
                // The guest gave these pages up, so what they held is nobody's any more.
                len
            } else {
                // SAFETY: `bytes` holds `len` readable bytes, and the range is guest memory,
                // which only the kernel writes, and only where no page is.
                let copied = unsafe {
                    self.uffd
                        .copy(bytes.as_ptr().cast(), address as *mut _, len as usize, true)
                };
                match copied {
                    Ok(copied) => copied as u64,
                    Err(Error::PartiallyCopied(copied)) if copied as isize > 0 => copied as u64,
                    Err(error) if vmm_is_gone(&error) => return Ok(()),
                    // A REMOVE is unread.
                    Err(error) if errno_of(&error) == Some(libc::EAGAIN) => {
                        drop(may_copy);
                        std::thread::sleep(AGAIN);
                        continue;
                    }
                    Err(error) => {
                        return Err(error).with_context(|| format!("the page at {offset}"))
                    }
                }
            };
            drop(may_copy);
            self.arrived(page, copied / PAGE)?;
            offset += copied;
            bytes = &bytes[copied as usize..];
        }
        Ok(())
    }

    fn arrived(&self, page: u64, count: u64) -> Result<()> {
        for page in page..page + count {
            self.done.set(page);
        }
        if self.left.fetch_sub(count, SeqCst) != count {
            return Ok(());
        }
        info!(
            target: "uffd",
            elapsed_ms = self.clock.now().as_millis() as u64,
            data_mib = self.runs.data_len() >> 20,
            waits = self.waits.load(Relaxed),
            zeros = self.zeros.load(Relaxed),
            "every page of the VM's memory has arrived"
        );
        self.complete.store(true, SeqCst);
        self.hand_over_all();
        self.say_done()
    }

    /// Every page is in the guest, or is zeros: the kernel needs this server no more.
    fn hand_over_all(&self) {
        for region in &self.regions {
            let handed =
                handover::unregister(&self.uffd, region.base_host_virt_addr as usize, region.size);
            if let Err(errno) = handed {
                // The region's faults are answered here as before.
                warn!(target: "uffd", ?errno, "a region of the VM's memory stays with this server");
            }
        }
    }

    /// Say `done`, once. Before the control connection is there, its thread says it.
    fn say_done(&self) -> Result<()> {
        let mut control = lock(&self.control);
        if self.said_done.load(SeqCst) {
            return Ok(());
        }
        let Some(stream) = &mut control.stream else {
            return Ok(());
        };
        say(stream, "{\"done\":true}\n")?;
        self.said_done.store(true, SeqCst);
        Ok(())
    }

    /// Ask for the pages at `offsets`, now or when the control connection comes.
    fn want(&self, offsets: &[u64]) -> Result<()> {
        if offsets.is_empty() {
            return Ok(());
        }
        let mut control = lock(&self.control);
        // Looked at under the lock, because the sender may be gone after `done`.
        if self.complete.load(SeqCst) {
            return Ok(());
        }
        let Some(stream) = &mut control.stream else {
            control.queued.extend(offsets);
            return Ok(());
        };
        for some in offsets.chunks(WANTS_PER_LINE) {
            say(
                stream,
                &format!("{}\n", serde_json::json!({ "want": some })),
            )?;
        }
        Ok(())
    }

    /// Whether `page` was not named by a frame before.
    fn claim(&self, page: u64) -> Result<()> {
        ensure!(
            self.claimed.set(page),
            "a frame brings the page at {} again",
            page * PAGE
        );
        Ok(())
    }

    /// One run of a frame. It can start and end inside a page.
    fn run(&self, offset: u64, bytes: &[u8]) -> Result<()> {
        ensure!(
            self.runs.covers(offset, bytes.len() as u64),
            "a frame has {} bytes at {offset}, which are not in one run of the image's data",
            bytes.len()
        );
        let head = ((offset.next_multiple_of(PAGE) - offset) as usize).min(bytes.len());
        let (first, rest) = bytes.split_at(head);
        let (whole, last) = rest.split_at(rest.len() - rest.len() % PAGE as usize);
        let start = offset + head as u64;
        let pages = start / PAGE..(start + whole.len() as u64) / PAGE;
        for page in pages.clone() {
            self.claim(page)?;
        }
        // After the claim: a part that comes from now on finds the page claimed.
        let twice = {
            let parts = lock(&self.parts);
            pages.into_iter().find(|page| parts.contains_key(page))
        };
        if let Some(page) = twice {
            bail!("a frame brings bytes of the page at {} again", page * PAGE);
        }
        self.put(start, whole)?;
        for (at, part) in [(offset, first), (start + whole.len() as u64, last)] {
            if part.is_empty() {
                continue;
            }
            let page = at / PAGE;
            let mut parts = lock(&self.parts);
            ensure!(
                !self.claimed.get(page),
                "a frame brings bytes of the page at {} again",
                page * PAGE
            );
            let entry = parts.entry(page).or_insert_with(|| Parts {
                bytes: Box::new([0; PAGE as usize]),
                have: BTreeMap::new(),
            });
            let whole = entry
                .add((at % PAGE) as usize, part)
                .with_context(|| format!("a frame brings bytes of the page at {}", page * PAGE))?;
            if whole {
                self.claim(page)?;
                let page_of_parts = parts.remove(&page).context("the page's parts")?;
                drop(parts);
                self.put(page * PAGE, &page_of_parts.bytes[..])?;
            }
        }
        Ok(())
    }

    /// Fill `buffer` from `stream`. False if the stream ended before its first byte. `frame`:
    /// the bytes are part of a frame, and count in `received`.
    fn read(&self, stream: &mut UnixStream, buffer: &mut [u8], frame: bool) -> Result<bool> {
        let mut have = 0;
        while have < buffer.len() {
            let mut counted = 0;
            match stream.read(&mut buffer[have..]) {
                Ok(0) if have == 0 => return Ok(false),
                Ok(0) => return Err(self.closed_inside_a_frame()),
                Ok(count) => {
                    have += count;
                    if frame {
                        counted = count as u64;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error).context("a data connection broke"),
            }
            // Before `received`, so that a reader of `received` finds the time already set.
            self.heard
                .store(self.clock.now().as_millis() as u64, Relaxed);
            self.received.fetch_add(counted, Relaxed);
        }
        Ok(true)
    }

    fn closed_inside_a_frame(&self) -> anyhow::Error {
        anyhow::anyhow!(
            "a data connection closed inside a frame, after the sender sent {} bytes",
            self.received.load(Relaxed)
        )
    }

    fn receive_frames(&self, mut stream: UnixStream) -> Result<()> {
        let within = |read: bool| {
            read.then_some(())
                .ok_or_else(|| self.closed_inside_a_frame())
        };
        let (mut places, mut data) = (Vec::new(), Vec::new());
        loop {
            let mut head = [[0u8; 4]; 2];
            if !self.read(&mut stream, head.as_flattened_mut(), true)? {
                return Ok(());
            }
            let [count, len] = head.map(|word| u32::from_le_bytes(word) as usize);
            ensure!(
                (1..=MAX_FRAME_RUNS).contains(&count) && (1..=MAX_FRAME_BYTES).contains(&len),
                "a frame of {count} runs and {len} bytes"
            );
            places.resize(count * 2, [0u8; 8]);
            within(self.read(&mut stream, places.as_flattened_mut(), true)?)?;
            let place = |at: usize| u64::from_le_bytes(places[at]);
            let total = (0..count).try_fold(0u64, |sum, run| sum.checked_add(place(run * 2 + 1)));
            ensure!(
                total == Some(len as u64),
                "a frame whose runs are not as long as its {len} bytes"
            );
            data.resize(len, 0);
            within(self.read(&mut stream, &mut data, true)?)?;
            let mut rest = &data[..];
            for run in 0..count {
                let (bytes, after) = rest.split_at(place(run * 2 + 1) as usize);
                ensure!(!bytes.is_empty(), "a frame with an empty run");
                self.run(place(run * 2), bytes)?;
                rest = after;
            }
        }
    }

    /// The control connection, until it closes.
    fn receive_control(&self, stream: UnixStream) -> Result<()> {
        let mut lines = BufReader::new(stream.try_clone().context("the control connection")?);
        ensure!(
            next_line(&mut lines)?.is_some_and(|line| line == serde_json::json!({ "hello": 1 })),
            "the control connection does not begin with {{\"hello\":1}}"
        );
        stream
            .set_write_timeout(Some(self.limits.control))
            .context("the control connection")?;
        let queued = {
            let mut control = lock(&self.control);
            ensure!(control.stream.is_none(), "a second control connection");
            control.stream = Some(stream);
            std::mem::take(&mut control.queued)
        };
        self.want(&queued)?;
        if self.complete.load(SeqCst) {
            self.say_done()?;
        }
        match next_line(&mut lines)? {
            None => bail!(
                "the sender closed the connection after it sent {} bytes, with {} MiB missing",
                self.received.load(Relaxed),
                self.missing_mib()
            ),
            Some(line) => match line.get("failed").and_then(serde_json::Value::as_str) {
                Some(reason) => bail!("{reason}"),
                None => bail!("the sender said {line}"),
            },
        }
    }

    /// A connection says with its first byte what it is for.
    fn serve_connection(&self, mut stream: UnixStream) -> Result<()> {
        let mut kind = [0u8];
        if !self.read(&mut stream, &mut kind, false)? {
            return Ok(());
        }
        match &kind {
            b"C" => self.receive_control(stream),
            b"D" => self.receive_frames(stream),
            other => bail!("a connection that begins with {other:?}"),
        }
    }

    /// Answer the VM's faults until the VMM is gone or `stop` closes.
    fn answer_faults(&self, stop: &UnixStream) -> Result<()> {
        let mut buffer = EventBuffer::new(256);
        // Faults whose answer the kernel refused while a REMOVE was unread.
        let mut faults: Vec<u64> = Vec::new();
        loop {
            let pollfd = |fd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let mut ready = [pollfd(self.uffd.as_raw_fd()), pollfd(stop.as_raw_fd())];
            let limit = if faults.is_empty() { -1 } else { 1 };
            // SAFETY: two pollfds that outlive the call.
            if unsafe { libc::poll(ready.as_mut_ptr(), 2, limit) } < 0 {
                let error = std::io::Error::last_os_error();
                ensure!(
                    error.kind() == std::io::ErrorKind::Interrupted,
                    "waiting for the VM's faults: {error}"
                );
                continue;
            }
            if ready[1].revents != 0 {
                return Ok(());
            }
            self.read_events(&mut buffer, &mut faults)?;
            let mut wanted = Vec::new();
            let mut again = Vec::new();
            for address in faults.drain(..) {
                match self.answer(address)? {
                    Answer::Given => {}
                    Answer::Wanted(offset) => wanted.push(offset),
                    Answer::Again => again.push(address),
                    Answer::Gone => return Ok(()),
                }
            }
            faults = again;
            self.want(&wanted)?;
        }
    }

    fn read_events(&self, buffer: &mut EventBuffer, faults: &mut Vec<u64>) -> Result<()> {
        let _alone = self.events.write().unwrap_or_else(PoisonError::into_inner);
        for event in self
            .uffd
            .read_events(buffer)
            .context("reading the VM's faults")?
        {
            match event.context("reading a fault of the VM")? {
                Event::Pagefault { addr, .. } => faults.push(addr as u64 & !(PAGE - 1)),
                Event::Remove { start, end } => {
                    let mut waiting = lock(&self.waiting);
                    for address in (start as u64..end as u64).step_by(PAGE as usize) {
                        let Some(offset) = self.offset(address) else {
                            continue;
                        };
                        self.removed.set(offset / PAGE);
                        // No copy will bring the page any more, so a vCPU that waits for it
                        // is answered here.
                        if waiting.remove(&(offset / PAGE)).is_some() {
                            faults.push(address);
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Note that a vCPU waits for `page`. False if one did already: the page limit counts from
    /// the first fault on it, until the page comes or is given back.
    fn wait_for(&self, page: u64) -> bool {
        let mut waiting = lock(&self.waiting);
        let new = !waiting.contains_key(&page);
        waiting.entry(page).or_insert_with(|| self.clock.now());
        new
    }

    fn answer(&self, address: u64) -> Result<Answer> {
        let offset = self
            .offset(address)
            .with_context(|| format!("a fault at {address:#x}, outside guest memory"))?;
        let page = offset / PAGE;
        let given_back = self.removed.get(page);
        if !given_back && self.runs.covers(offset, PAGE) && !self.done.get(page) {
            // The copy that brings the page wakes the vCPU.
            let new = self.wait_for(page);
            self.waits.fetch_add(u64::from(new), Relaxed);
            return Ok(if new {
                Answer::Wanted(offset)
            } else {
                Answer::Given
            });
        }
        // SAFETY: the page is guest memory. The kernel refuses it where a page is.
        match unsafe { self.uffd.zeropage(address as *mut _, PAGE as usize, true) } {
            Ok(_) => {
                self.zeros.fetch_add(1, Relaxed);
                Ok(Answer::Given)
            }
            Err(error) if vmm_is_gone(&error) => Ok(Answer::Gone),
            Err(error) => match errno_of(&error) {
                // The page came between the fault and here.
                Some(libc::EEXIST) => {
                    self.uffd
                        .wake(address as *mut _, PAGE as usize)
                        .context("waking a vCPU")?;
                    Ok(Answer::Given)
                }
                Some(libc::EAGAIN) => Ok(Answer::Again),
                // The kernel has the page. The vCPU can be one that the call which gave it the
                // page left asleep (`handover::unregister`).
                Some(libc::ENOENT)
                    if self.complete.load(SeqCst) || self.holes.run_at(offset as usize, 1).0 =>
                {
                    self.uffd
                        .wake(address as *mut _, PAGE as usize)
                        .context("waking a vCPU")?;
                    Ok(Answer::Given)
                }
                _ => Err(error).with_context(|| format!("zeros for the page at {offset}")),
            },
        }
    }

    /// Whether the sender is still on time.
    fn check_time(&self) -> Result<()> {
        if self.complete.load(SeqCst) {
            return Ok(());
        }
        let mut waiting = lock(&self.waiting);
        waiting.retain(|page, _| !self.done.get(*page));
        if let Some((page, since)) = waiting.iter().min_by_key(|(_, since)| **since) {
            let waited = self.clock.now().saturating_sub(*since);
            ensure!(
                waited < self.limits.page,
                "the VM has waited {} s for the page at {}",
                waited.as_secs(),
                page * PAGE
            );
        }
        let heard = Duration::from_millis(self.heard.load(Relaxed));
        let silent = self.clock.now().saturating_sub(heard);
        if silent < self.limits.silence {
            Ok(())
        } else if self.connected.load(SeqCst) {
            bail!(
                "the sender sent nothing for {} s, after it sent {} bytes, with {} MiB missing",
                silent.as_secs(),
                self.received.load(Relaxed),
                self.missing_mib()
            )
        } else {
            bail!(
                "no sender connected in {} s, with {} MiB missing",
                silent.as_secs(),
                self.missing_mib()
            )
        }
    }
}

/// The long stretches of the image that no run covers, in the VMM's memory.
fn holes_between(runs: &MemoryRuns, regions: &[GuestRegionUffdMapping]) -> Holes {
    let mut map = HoleMap::new(runs.image_len() as usize);
    let mut end = 0;
    for (start, len) in runs.runs().iter().copied().chain([(runs.image_len(), 0)]) {
        map.insert(end as usize, (start - end) as usize);
        end = start + len;
    }
    let regions: Vec<Region> = regions.iter().map(GuestRegionUffdMapping::region).collect();
    let (min, max) = handover::limits();
    Holes::of(&map, &regions, min, max)
}

/// Write a line to the sender. One that is gone is not an error here: the thread that reads
/// the connection says how it ended.
fn say(stream: &mut UnixStream, line: &str) -> Result<()> {
    use std::io::ErrorKind::{BrokenPipe, ConnectionReset};
    match stream.write_all(line.as_bytes()) {
        Err(error) if matches!(error.kind(), BrokenPipe | ConnectionReset) => Ok(()),
        written => written.context("the sender does not read what the VM asks for"),
    }
}

enum Answer {
    Given,
    /// The page has not arrived: its offset in the image.
    Wanted(u64),
    /// A REMOVE has to be read first.
    Again,
    Gone,
}

/// The next line of the control connection, or none at its end.
fn next_line(lines: &mut BufReader<UnixStream>) -> Result<Option<serde_json::Value>> {
    let mut line = Vec::new();
    match lines.take(MAX_CONTROL_LINE).read_until(b'\n', &mut line) {
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => return Ok(None),
        read => read.context("the control connection broke")?,
    };
    if line.last() != Some(&b'\n') {
        ensure!(
            line.len() < MAX_CONTROL_LINE as usize,
            "the sender said a line of over {MAX_CONTROL_LINE} bytes"
        );
        return Ok(None);
    }
    let line = serde_json::from_slice(&line).context("the sender said a line that is not JSON")?;
    Ok(Some(line))
}

/// The socket the sender connects to, removed when this is dropped, or by the next launch when
/// this process is killed.
struct SenderSocket {
    listener: UnixListener,
    path: PathBuf,
    owner: Option<Owner>,
}

impl SenderSocket {
    /// Listen at `path`, which appears once a connection to it is accepted, and only for this
    /// user. What this makes is recorded in `owners` before it has its name.
    fn listen(path: &Path, owners: &Path) -> Result<Self> {
        let path =
            std::path::absolute(path).with_context(|| format!("resolving {}", path.display()))?;
        let id = uuid::Uuid::new_v4().simple().to_string();
        let mut early = path.as_os_str().to_owned();
        early.push(format!(".{}", &id[..8]));
        let early = PathBuf::from(early);
        ensure!(
            early.as_os_str().len() <= MAX_UNIX_SOCKET_PATH_LEN,
            "the path {} is too long for a socket",
            path.display()
        );
        let owner = Owner::begin_in(owners, &format!("sender-{id}"))?;
        owner.record(Resource::Temp {
            path: early.clone(),
        })?;
        let listener = UnixListener::bind(&early)
            .with_context(|| format!("listening on {}", early.display()))?;
        let named = std::fs::set_permissions(&early, std::fs::Permissions::from_mode(0o600))
            .and_then(|()| std::fs::symlink_metadata(&early))
            .map_err(anyhow::Error::from)
            .and_then(|made| {
                owner.record(Resource::Socket {
                    path: path.clone(),
                    inode: made.ino(),
                })?;
                // Unlike a rename, a link replaces nothing.
                std::fs::hard_link(&early, &path).map_err(Into::into)
            })
            .with_context(|| format!("making the socket {}", path.display()));
        let _ = std::fs::remove_file(&early);
        if let Err(error) = named {
            let _ = owner.discard();
            return Err(error);
        }
        Ok(Self {
            listener,
            path,
            owner: Some(owner),
        })
    }
}

impl Drop for SenderSocket {
    fn drop(&mut self) {
        let removed = std::fs::remove_file(&self.path);
        if let Some(owner) = self.owner.take().filter(|_| removed.is_ok()) {
            let _ = owner.discard();
        }
    }
}

/// The threads that serve one VM, and what ends them.
pub(super) struct Serving {
    memory: Arc<Memory>,
    socket: SenderSocket,
    failures: mpsc::UnboundedReceiver<anyhow::Error>,
    failed: mpsc::UnboundedSender<anyhow::Error>,
    faults: JoinHandle<()>,
    /// Gives the kernel what no run covers. None if its thread did not start.
    hand_over: Option<HandOver>,
    /// Closes when it is dropped, which ends the thread that answers faults.
    stop_faults: UnixStream,
    connections: Vec<(UnixStream, JoinHandle<()>)>,
}

impl Serving {
    pub(super) fn start(memory: Memory, from: &Path, owners: &Path) -> Result<Self> {
        let memory = Arc::new(memory);
        let socket = SenderSocket::listen(from, owners)?;
        let (failed, failures) = mpsc::unbounded_channel();
        let (stop_faults, stop) = UnixStream::pair().context("making a socket pair")?;
        let hand_over = HandOver::start(&memory.uffd, Arc::clone(&memory.holes), "arriving")
            .inspect_err(|error| {
                warn!(target: "uffd", error = %format!("{error:#}"), "free memory stays with this server");
            })
            .ok();
        let (serving, report) = (Arc::clone(&memory), failed.clone());
        let faults = std::thread::Builder::new()
            .name("fcvm-mem-fault".into())
            .spawn(move || {
                if let Err(error) = serving.answer_faults(&stop) {
                    let _ = report.send(error);
                }
            })
            .context("starting the thread that answers faults")?;
        Ok(Self {
            memory,
            socket,
            failures,
            failed,
            faults,
            hand_over,
            stop_faults,
            connections: Vec::new(),
        })
    }

    /// Whether the free memory is still on its way to the kernel ([`HandOver::is_finished`]).
    fn handing_over(&self) -> bool {
        self.hand_over.as_ref().is_some_and(|it| !it.is_finished())
    }

    /// Serve until `gone`, which is Ok, or until the memory cannot arrive any more.
    async fn watch(&mut self, gone: impl std::future::Future<Output = ()>) -> Result<()> {
        tokio::pin!(gone);
        let mut tick = tokio::time::interval(self.memory.limits.tick);
        loop {
            tokio::select! {
                biased;
                () = &mut gone => return Ok(()),
                Some(error) = self.failures.recv() => return Err(error),
                () = tokio::time::sleep(Duration::from_millis(1)), if self.handing_over() => {}
                connection = self.socket.listener.accept(),
                    if !self.memory.said_done.load(SeqCst) && !self.handing_over() =>
                {
                    let (stream, _) = connection.context("accepting the sender's connection")?;
                    self.connect(stream)?;
                }
                _ = tick.tick() => {
                    self.memory.check_time()?;
                    // It ends by itself only when the VMM is gone, which `gone` is about to
                    // say, or when it panicked.
                    if self.faults.is_finished() {
                        return tokio::time::timeout(self.memory.limits.control, gone)
                            .await
                            .context("the thread that answers the VM's faults ended");
                    }
                }
            }
        }
    }

    /// Serve until every page has arrived and the sender was told so, or until `stopped`. Says
    /// which it was. For memory that no VMM has yet.
    pub(super) async fn watch_until_done(
        &mut self,
        stopped: impl std::future::Future<Output = ()>,
    ) -> Result<bool> {
        let memory = Arc::clone(&self.memory);
        let done = async move {
            let until = async |flag: &AtomicBool| {
                while !flag.load(SeqCst) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            };
            until(&memory.complete).await;
            // The sender opens its control connection first, so it is there by now, or late.
            tokio::time::timeout(memory.limits.control, until(&memory.said_done))
                .await
                .context("every page is here, and the sender has no control connection")
        };
        tokio::pin!(done, stopped);
        let mut ended = Ok(());
        self.watch(async {
            tokio::select! {
                done = &mut done => ended = done,
                () = &mut stopped => {}
            }
        })
        .await?;
        ended?;
        Ok(self.memory.said_done.load(SeqCst))
    }

    fn connect(&mut self, stream: tokio::net::UnixStream) -> Result<()> {
        self.connections.retain(|(_, thread)| !thread.is_finished());
        ensure!(
            self.connections.len() <= MAX_DATA_CONNECTIONS,
            "the sender has more than {MAX_DATA_CONNECTIONS} data connections"
        );
        self.memory.connected.store(true, SeqCst);
        let stream = stream.into_std().context("taking a connection")?;
        stream
            .set_nonblocking(false)
            .context("taking a connection")?;
        let ours = stream.try_clone().context("taking a connection")?;
        let (memory, failed) = (Arc::clone(&self.memory), self.failed.clone());
        let thread = std::thread::Builder::new()
            .name("fcvm-mem-copy".into())
            .spawn(move || {
                let served = memory.serve_connection(stream);
                // Once all is here, what the sender does means nothing.
                if let (Err(error), false) = (served, memory.complete.load(SeqCst)) {
                    let _ = failed.send(error);
                }
            })
            .context("starting a thread for a connection")?;
        self.connections.push((ours, thread));
        Ok(())
    }

    /// Close every connection and end every thread. The VMM is gone, or its faults wait.
    pub(super) async fn stop(self) {
        self.memory.stopped.store(true, Relaxed);
        drop(self.stop_faults);
        drop(self.socket);
        for (stream, _) in &self.connections {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        let threads = self.connections.into_iter().map(|(_, thread)| thread);
        let threads: Vec<_> = threads.chain([self.faults]).collect();
        let joined = tokio::task::spawn_blocking(move || {
            threads
                .into_iter()
                .filter_map(|thread| thread.join().err())
                .count()
        });
        match joined.await {
            Ok(0) => {}
            ended => warn!(target: "uffd", ?ended, "threads that served memory panicked"),
        }
    }
}

/// The memory server of one restore whose memory arrives over a socket.
pub struct ArrivingMemory {
    vmm: UnixListener,
    /// The clone's runtime directory, with the socket of the VMM and the reason of a failure.
    data_dir: PathBuf,
    from: PathBuf,
    /// Where the sender's socket is recorded (`crate::reclaim`).
    owners: PathBuf,
    runs: MemoryRuns,
}

impl ArrivingMemory {
    /// How long after the VMM hands over its memory, or after a fault it sends, the server kills
    /// it with the reason when the sender is not there, falls silent, or leaves while a page is
    /// missing. A snapshot load touches guest memory, so it waits for pages, and it has to wait
    /// longer than this for the reason to be the server's (`load_timeout` in
    /// `commands/common.rs`).
    pub const GIVES_UP_WITHIN: Duration = LIMITS.give_up();

    /// Bind the VMM's socket in `data_dir`. The sender's, `from`, appears when the VMM is
    /// there, and is recorded in `owners`.
    pub fn bind(data_dir: &Path, from: &Path, owners: &Path, runs: MemoryRuns) -> Result<Self> {
        let path = data_dir.join(PRIVATE_SOCKET_NAME);
        let vmm = UnixListener::bind(&path)
            .with_context(|| format!("listening on {}", path.display()))?;
        Ok(Self {
            vmm,
            data_dir: data_dir.to_path_buf(),
            from: from.to_path_buf(),
            owners: owners.to_path_buf(),
            runs,
        })
    }

    pub fn socket_path(&self) -> PathBuf {
        self.data_dir.join(PRIVATE_SOCKET_NAME)
    }

    /// Serve the VMM that connects until it is gone. A VM whose memory cannot arrive is
    /// killed, and the error says why. `cancel` ends the wait for a VMM; a VMM that is there
    /// is served until it ends, as `UffdServer::run` does.
    pub async fn run(self, cancel: CancellationToken) -> Result<()> {
        let accepted = tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(()),
            accepted = self.vmm.accept() => accepted,
        };
        let (stream, _) = accepted.context("accepting the VMM")?;
        let peer = match PeerVmm::from_stream(&stream) {
            Ok(peer) => peer,
            Err(error) => {
                kill_unpinned_peer(&stream, "arriving");
                return Err(error);
            }
        };
        let started = match register_peer_pidfd(&peer.pidfd).context("watching the VMM") {
            Ok(pidfd) => self.start(stream).await.map(|serving| (pidfd, serving)),
            Err(error) => Err(error),
        };
        let (pidfd, mut serving) = match started {
            Ok(started) => started,
            Err(error) => return Err(self.fail(&peer, error, &cancel)),
        };
        let gone = async {
            let _ = pidfd.readable().await;
        };
        let served = serving.watch(gone).await;
        let served = served.map_err(|error| self.fail(&peer, error, &cancel));
        // After the kill: a sender takes the end of its connection for the end of the VM.
        serving.stop().await;
        served
    }

    async fn start(&self, stream: tokio::net::UnixStream) -> Result<Serving> {
        let image_len = self.runs.image_len();
        let handshake = handshake(stream, None, image_len as usize);
        let (uffd, regions) = tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake)
            .await
            .context("the VMM did not hand over its memory in time")??;
        let size: u64 = regions.iter().map(|region| region.size as u64).sum();
        ensure!(
            size == image_len && regions.iter().all(|region| region.page_size as u64 == PAGE),
            "the VMM has {size} bytes of memory in {} regions, and the image has {image_len} in \
             pages of {PAGE}",
            regions.len()
        );
        info!(
            target: "uffd",
            socket = %self.from.display(),
            runs = self.runs.runs().len(),
            data_mib = self.runs.data_len() >> 20,
            "waiting for the VM's memory"
        );
        let memory = Memory::new(uffd, regions, self.runs.clone(), LIMITS);
        Serving::start(memory, &self.from, &self.owners)
    }

    /// Kill the VMM, and leave the reason where `snapshot run` reads it. Not when that
    /// command is ending the VM itself: then the sender's end is no failure.
    fn fail(
        &self,
        peer: &PeerVmm,
        error: anyhow::Error,
        cancel: &CancellationToken,
    ) -> anyhow::Error {
        let error = error.context("the VM's memory did not arrive");
        let reason = format!("{error:#}");
        if !cancel.is_cancelled() {
            if let Err(error) = super::failure::write_failure(&self.data_dir, &reason) {
                warn!(target: "uffd", error = %format!("{error:#}"), "could not record why the VM is killed");
            }
        }
        peer.kill_now(&reason);
        error
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::memory_runs::list_of;
    use std::sync::atomic::AtomicUsize;

    const P: usize = PAGE as usize;
    const PAGES: usize = 16;
    /// Two runs. Pages 0, 4, 5 and 9 to 15 of the image are zeros.
    const RUNS: &[(u64, u64)] = &[(PAGE, 3 * PAGE), (6 * PAGE, 3 * PAGE)];
    const QUICK: Limits = Limits {
        silence: Duration::from_secs(20),
        page: Duration::from_secs(20),
        control: Duration::from_secs(5),
        tick: Duration::from_millis(20),
    };

    /// What the image holds at `offset`: no page is like another, and no byte is zero.
    fn byte(offset: usize) -> u8 {
        (offset / P * 16 + offset % 15 + 1) as u8
    }

    fn image(offset: usize, len: usize) -> Vec<u8> {
        (offset..offset + len).map(byte).collect()
    }

    /// Memory of this process that stands for the guest's, and its server.
    struct Vm {
        base: usize,
        serving: Serving,
        from: PathBuf,
        _dir: tempfile::TempDir,
        done: Arc<AtomicUsize>,
        /// The milliseconds on the memory's clock. It stands still until a test moves it, so
        /// that no limit runs out because the host was slow.
        time: Arc<AtomicU64>,
    }

    /// Make `dir` a directory the owner-record check takes: under umask 002 a new one is
    /// group-writable, which it refuses.
    fn only_ours(dir: &Path) {
        std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    }

    impl Vm {
        fn start(limits: Limits) -> Self {
            let (base, mut memory, dir) = Self::memory(limits);
            let time = Arc::new(AtomicU64::new(0));
            memory.clock.set = Some(Arc::clone(&time));
            only_ours(dir.path());
            let from = dir.path().join("sender.sock");
            Self {
                base,
                serving: Serving::start(memory, &from, dir.path()).unwrap(),
                from,
                _dir: dir,
                done: Arc::default(),
                time,
            }
        }

        /// The memory alone, with nothing that serves it.
        fn memory(limits: Limits) -> (usize, Memory, tempfile::TempDir) {
            // SAFETY: a fresh anonymous mapping. It stays for the life of the process, because
            // a thread may still wait for a page of it.
            let base = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    PAGES * P,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            assert_ne!(base, libc::MAP_FAILED);
            let uffd = userfaultfd::UffdBuilder::new()
                .close_on_exec(true)
                .non_blocking(true)
                .user_mode_only(true)
                .require_features(userfaultfd::FeatureFlags::EVENT_REMOVE)
                .create()
                .expect("creating a userfaultfd");
            uffd.register(base, PAGES * P).unwrap();
            let base = base as usize;
            // The image's second half lies below its first in the VMM, and a run crosses it.
            let half = PAGES / 2 * P;
            let region = |offset: usize, at: usize| GuestRegionUffdMapping {
                base_host_virt_addr: (base + at) as u64,
                size: half,
                offset: offset as u64,
                page_size: P,
            };
            let dir = tempfile::tempdir().unwrap();
            let list = dir.path().join("memory.runs");
            std::fs::write(&list, list_of((PAGES * P) as u64, RUNS)).unwrap();
            let runs = MemoryRuns::read(&list).unwrap();
            let regions = vec![region(0, half), region(half, 0)];
            (base, Memory::new(uffd, regions, runs, limits), dir)
        }

        fn at(&self, offset: usize) -> usize {
            self.base + (offset + PAGES / 2 * P) % (PAGES * P)
        }

        /// A vCPU that reads the page at `offset`.
        fn touch(&self, offset: usize) -> JoinHandle<Vec<u8>> {
            let (at, done) = (self.at(offset), Arc::clone(&self.done));
            std::thread::spawn(move || {
                // SAFETY: a page of the mapping, which nobody unmaps.
                let page = unsafe { std::slice::from_raw_parts(at as *const u8, P) }.to_vec();
                done.fetch_add(1, SeqCst);
                page
            })
        }

        fn sender(&self) -> Sender {
            Sender::open(
                self.from.clone(),
                Arc::clone(&self.time),
                self.serving.memory.clone(),
            )
        }
    }

    impl Sender {
        fn open(from: PathBuf, time: Arc<AtomicU64>, memory: Arc<Memory>) -> Sender {
            let mut control = UnixStream::connect(&from).unwrap();
            control.write_all(b"C{\"hello\":1}\n").unwrap();
            control
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            Sender {
                lines: BufReader::new(control.try_clone().unwrap()),
                control,
                from,
                time,
                memory,
            }
        }
    }

    struct Sender {
        control: UnixStream,
        lines: BufReader<UnixStream>,
        from: PathBuf,
        time: Arc<AtomicU64>,
        memory: Arc<Memory>,
    }

    impl Sender {
        /// Move the memory's clock on.
        fn pass(&self, by: Duration) {
            self.time.fetch_add(by.as_millis() as u64, SeqCst);
        }

        /// Wait until the server has taken `bytes` of frames off the data connections, and set
        /// the time of the last byte.
        fn wait_for_bytes(&self, bytes: usize) {
            let until = Instant::now() + Duration::from_secs(120);
            while self.memory.received.load(SeqCst) < bytes as u64 {
                assert!(
                    Instant::now() < until,
                    "the server did not take {bytes} bytes off the data connections"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        fn data(&self) -> UnixStream {
            let mut data = UnixStream::connect(&self.from).unwrap();
            data.write_all(b"D").unwrap();
            data
        }

        fn line(&mut self) -> serde_json::Value {
            let mut line = String::new();
            self.lines.read_line(&mut line).unwrap();
            serde_json::from_str(&line).unwrap_or_else(|_| panic!("fcvm said {line:?}"))
        }
    }

    fn header(runs: usize, bytes: usize) -> Vec<u8> {
        [(runs as u32).to_le_bytes(), (bytes as u32).to_le_bytes()].concat()
    }

    /// A frame of these runs with the image's bytes.
    fn frame(runs: &[(usize, usize)]) -> Vec<u8> {
        let mut frame = header(runs.len(), runs.iter().map(|(_, len)| len).sum());
        for (offset, len) in runs {
            frame.extend((*offset as u64).to_le_bytes());
            frame.extend((*len as u64).to_le_bytes());
        }
        frame.extend(runs.iter().flat_map(|(offset, len)| image(*offset, *len)));
        frame
    }

    /// Every page of the image, in frames that begin and end inside pages.
    fn whole() -> Vec<Vec<u8>> {
        vec![
            frame(&[(7 * P - 100, P + 200)]),
            frame(&[(P, P / 2), (2 * P + 7, 2 * P - 7)]),
            frame(&[(8 * P + 100, P - 100)]),
            frame(&[(6 * P, P - 100), (P + P / 2, P / 2 + 7)]),
        ]
    }

    /// Run `watch` beside what the sender does on a thread, until the memory failed or the
    /// sender is through.
    async fn beside<T: Send + 'static>(
        vm: &mut Vm,
        sends: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T> {
        let sent = tokio::task::spawn_blocking(sends);
        let (through, gone) = tokio::sync::oneshot::channel();
        let sent = tokio::spawn(async move {
            let sent = sent.await.unwrap();
            let _ = through.send(());
            sent
        });
        let gone = async {
            let _ = gone.await;
        };
        vm.serving.watch(gone).await?;
        Ok(sent.await.unwrap())
    }

    #[tokio::test]
    async fn the_guest_reads_what_arrived_and_zeros_where_the_image_has_none() {
        let mut vm = Vm::start(QUICK);
        // Before the sender is there: the page is asked for once it is.
        let early = vm.touch(2 * P);
        let mut sender = vm.sender();
        let reads: Vec<_> = (0..PAGES)
            .filter(|page| *page != 2)
            .map(|page| page * P)
            .collect();
        let base = vm.at(0);
        let half = PAGES / 2 * P;
        beside(&mut vm, move || {
            assert_eq!(sender.line(), serde_json::json!({ "want": [2 * P] }));
            let mut data = [sender.data(), sender.data()];
            for (at, frame) in whole().iter().enumerate() {
                data[at % 2].write_all(frame).unwrap();
            }
            assert_eq!(sender.line(), serde_json::json!({ "done": true }));
            // What the sender does now means nothing.
            data[0].write_all(b"no frame").unwrap();
            drop((data, sender));
            assert_eq!(early.join().unwrap(), image(2 * P, P));
            for offset in reads {
                let at = if offset < half {
                    base + offset
                } else {
                    base + offset - 2 * half
                };
                // SAFETY: a page of the mapping.
                let page = unsafe { std::slice::from_raw_parts(at as *const u8, P) };
                let data = RUNS
                    .iter()
                    .any(|(start, len)| (*start..start + len).contains(&(offset as u64)));
                let expected = if data { image(offset, P) } else { vec![0; P] };
                assert!(page == expected, "the page at {offset}");
            }
        })
        .await
        .unwrap();
        vm.serving.stop().await;
        assert!(!vm.from.exists(), "the socket was left behind");
    }

    /// Memory that nobody runs on yet has no VM whose end would show that the sender is wrong.
    #[tokio::test]
    async fn a_sender_that_opens_no_control_connection_is_an_error() {
        let mut vm = Vm::start(Limits {
            control: Duration::from_millis(200),
            ..QUICK
        });
        let from = vm.from.clone();
        let sent = std::thread::spawn(move || {
            let mut data = UnixStream::connect(from).unwrap();
            data.write_all(b"D").unwrap();
            for frame in whole() {
                data.write_all(&frame).unwrap();
            }
            data
        });
        let came = vm.serving.watch_until_done(std::future::pending());
        let came = tokio::time::timeout(Duration::from_secs(10), came).await;
        let said = format!("{:#}", came.expect("it still waits").unwrap_err());
        assert!(said.contains("no control connection"), "{said}");
        vm.serving.stop().await;
        drop(sent.join().unwrap());
    }

    /// Once every page has arrived the kernel answers the VM, a page that was given back
    /// included, and a thread that the change left asleep is woken when its fault is read.
    #[test]
    fn the_kernel_has_the_memory_once_all_of_it_has_arrived() {
        let (base, memory, _dir) = Vm::memory(QUICK);
        // The image's page 8, which is data, and its page 9, which is zeros.
        let (data, zeros) = (base as *mut libc::c_void, (base + P) as *mut libc::c_void);
        // A thread that sleeps on a page which left the userfaultfd without a wake, which is
        // what `handover::unregister` can leave behind.
        let (tell, told) = std::sync::mpsc::channel();
        let address = zeros as usize;
        std::thread::spawn(move || {
            // SAFETY: a page of the mapping, which stays for the life of the process.
            let byte = unsafe { std::ptr::read_volatile(address as *const u8) };
            let _ = tell.send(byte);
        });
        let mut ready = libc::pollfd {
            fd: memory.uffd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one pollfd that outlives the call.
        assert_eq!(unsafe { libc::poll(&mut ready, 1, 5000) }, 1);
        // SAFETY: fresh memory over one page of the mapping.
        let over = unsafe {
            libc::mmap(
                zeros,
                P,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED,
                -1,
                0,
            )
        };
        assert_eq!(over, zeros);
        let early = told.recv_timeout(Duration::from_millis(50));
        assert!(
            early.is_err(),
            "the thread woke by itself: this shows nothing"
        );

        for (start, len) in RUNS {
            let bytes = image(*start as usize, *len as usize);
            memory.put(*start, &bytes).unwrap();
        }
        assert!(memory.complete.load(SeqCst));
        let mut faults = Vec::new();
        memory
            .read_events(&mut EventBuffer::new(8), &mut faults)
            .unwrap();
        for fault in &faults {
            assert!(matches!(memory.answer(*fault).unwrap(), Answer::Given));
        }
        let read = told.recv_timeout(Duration::from_secs(5));
        memory.uffd.wake(zeros, P).unwrap();
        assert_eq!(read, Ok(0), "the thread is still asleep");

        // SAFETY: a page of the mapping. No thread serves it, so the calls end only if the
        // kernel needs nobody for them.
        unsafe {
            assert_eq!(libc::madvise(data, P, libc::MADV_DONTNEED), 0);
            assert_eq!(std::ptr::read_volatile(data.cast::<u8>()), 0);
        }
        assert!(memory.uffd.read_event().unwrap().is_none());
    }

    #[test]
    fn long_stretches_outside_the_runs_go_to_the_kernel() {
        let megabytes = |count: u64| count << 20;
        let list = tempfile::NamedTempFile::new().unwrap();
        // Holes of 3 MiB, 8 pages and, up to the end, 7 MiB.
        let (first, second) = (megabytes(3), megabytes(3) + 9 * PAGE);
        let end = megabytes(5);
        let data = [(first, PAGE), (second, end - second)];
        std::fs::write(list.path(), list_of(megabytes(12), &data)).unwrap();
        let runs = MemoryRuns::read(list.path()).unwrap();
        let region = GuestRegionUffdMapping {
            base_host_virt_addr: 0x4000_0000,
            size: megabytes(12) as usize,
            offset: 0,
            page_size: P,
        };
        let holes = holes_between(&runs, &[region]);
        for (at, want) in [
            (0, (true, first)),
            (first, (false, end - first)),
            (end, (true, megabytes(7))),
        ] {
            let (handed, len) = holes.run_at(at as usize, megabytes(12) as usize);
            assert_eq!((handed, len as u64), want, "{at}");
        }
    }

    /// However a sender ends before the last byte is in the guest, the server says why, and a
    /// vCPU that touched a missing page has read nothing: neither zeros nor a part of a page.
    #[tokio::test]
    async fn a_download_that_ends_early_is_a_failure_and_never_a_page() {
        /// Reasons that name how many bytes came, all of the image but its last byte.
        const ALL_BUT_ONE_CLOSED: &str = "closed with all but one byte";
        const ALL_BUT_ONE_SILENT: &str = "silent after all but one byte";
        type End = fn(&mut Sender) -> Vec<UnixStream>;
        /// The limit of the cases below, and how far they move the clock, after the event that
        /// each of them waits for.
        const SILENCE: Duration = Duration::from_millis(300);
        let quick_silence = Limits {
            silence: SILENCE,
            ..QUICK
        };
        let quick_page = Limits {
            page: SILENCE,
            ..QUICK
        };
        /// Send all of the image but what `cut` leaves of the last frame's bytes.
        fn all_but(sender: &Sender, missing: usize) -> UnixStream {
            let mut data = sender.data();
            let all = whole().concat();
            data.write_all(&all[..all.len() - missing]).unwrap();
            data
        }
        fn send(sender: &Sender, bytes: &[u8]) -> Vec<UnixStream> {
            let mut data = sender.data();
            data.write_all(bytes).unwrap();
            vec![data]
        }
        let ends: &[(&str, Limits, End)] = &[
            ("closed inside a frame", QUICK, |s| {
                send(s, &frame(&[(P, P)])[..5]);
                vec![]
            }),
            ("closed inside a frame", QUICK, |s| {
                send(s, &frame(&[(P, P)])[..8]);
                vec![]
            }),
            ("closed inside a frame", QUICK, |s| {
                send(s, &whole().concat()[..3 * P]);
                vec![]
            }),
            // A sender killed while it sends.
            (ALL_BUT_ONE_CLOSED, QUICK, |s| {
                drop(all_but(s, 1));
                vec![]
            }),
            ("closed the connection after it sent", QUICK, |s| {
                let data = all_but(s, 1);
                s.control.shutdown(std::net::Shutdown::Both).unwrap();
                vec![data]
            }),
            (
                "the sender closed the connection after it sent 0 bytes, with 1 MiB missing",
                QUICK,
                |s| {
                    s.control.shutdown(std::net::Shutdown::Both).unwrap();
                    vec![]
                },
            ),
            ("part 7 has another SHA-256", QUICK, |s| {
                let data = all_but(s, 1);
                s.control
                    .write_all(b"{\"failed\":\"part 7 has another SHA-256\"}\n")
                    .unwrap();
                vec![data]
            }),
            (
                "the sender sent nothing for 0 s, after it sent 0 bytes, with 1 MiB missing",
                quick_silence,
                |s| {
                    s.pass(SILENCE);
                    vec![]
                },
            ),
            (ALL_BUT_ONE_SILENT, quick_silence, |s| {
                let data = all_but(s, 1);
                s.wait_for_bytes(whole().concat().len() - 1);
                s.pass(SILENCE);
                vec![data]
            }),
            ("has waited 0 s for the page at 4096", quick_page, |s| {
                s.pass(SILENCE);
                vec![]
            }),
            ("said {\"what\":1}", QUICK, |s| {
                s.control.write_all(b"{\"what\":1}\n").unwrap();
                vec![]
            }),
            ("not JSON", QUICK, |s| {
                s.control.write_all(b"what\n").unwrap();
                vec![]
            }),
            ("line of over", QUICK, |s| {
                s.control
                    .write_all(&[b' '; MAX_CONTROL_LINE as usize])
                    .unwrap();
                vec![]
            }),
            ("second control connection", QUICK, |s| {
                let mut second = UnixStream::connect(&s.from).unwrap();
                second.write_all(b"C{\"hello\":1}\n").unwrap();
                vec![second]
            }),
            ("begins with", QUICK, |s| {
                let mut other = UnixStream::connect(&s.from).unwrap();
                other.write_all(b"X").unwrap();
                vec![other]
            }),
            ("a frame of 0 runs", QUICK, |s| send(s, &header(0, 1))),
            ("a frame of 65537 runs", QUICK, |s| {
                send(s, &header(65537, 1))
            }),
            ("and 0 bytes", QUICK, |s| send(s, &header(1, 0))),
            ("and 67108865 bytes", QUICK, |s| {
                send(s, &header(1, (64 << 20) + 1))
            }),
            ("not as long as its", QUICK, |s| {
                let mut frame = frame(&[(2 * P, P)]);
                frame[16] += 1;
                send(s, &frame)
            }),
            ("an empty run", QUICK, |s| {
                send(s, &frame(&[(2 * P, 0), (2 * P, P)]))
            }),
            ("not in one run", QUICK, |s| send(s, &frame(&[(0, P)]))),
            ("not in one run", QUICK, |s| {
                send(s, &frame(&[(3 * P, 4 * P)]))
            }),
            ("not in one run", QUICK, |s| {
                send(s, &frame(&[(9 * P - 1, 2)]))
            }),
            ("the page at 8192 again", QUICK, |s| {
                send(s, &frame(&[(2 * P, P), (2 * P, P)]))
            }),
            ("the page at 8192 again", QUICK, |s| {
                send(s, &frame(&[(2 * P, P), (2 * P + 5, 1)]))
            }),
            ("the page at 8192 again", QUICK, |s| {
                send(s, &frame(&[(2 * P + 5, 1), (2 * P, P)]))
            }),
            ("bytes that came before", QUICK, |s| {
                send(s, &frame(&[(2 * P + 5, 10), (2 * P + 14, 1)]))
            }),
        ];
        let all_but_one = whole().concat().len() - 1;
        for (at, (why, limits, end)) in ends.iter().enumerate() {
            let why = match *why {
                ALL_BUT_ONE_CLOSED => format!(
                    "a data connection closed inside a frame, after the sender sent \
                     {all_but_one} bytes"
                ),
                ALL_BUT_ONE_SILENT => format!(
                    "the sender sent nothing for 0 s, after it sent {all_but_one} bytes, with \
                     1 MiB missing"
                ),
                why => why.to_string(),
            };
            let why = why.as_str();
            let mut vm = Vm::start(*limits);
            // The page whose last byte is the last that `whole` sends, and one before it.
            let waiting = [vm.touch(P), vm.touch(P)];
            let from = vm.from.clone();
            let (time, memory) = (Arc::clone(&vm.time), Arc::clone(&vm.serving.memory));
            let end = *end;
            let (over, wait) = std::sync::mpsc::channel::<()>();
            let ended = beside(&mut vm, move || {
                let mut sender = Sender::open(from, time, memory);
                assert_eq!(sender.line(), serde_json::json!({ "want": [P] }));
                let open = end(&mut sender);
                let _ = wait.recv_timeout(Duration::from_secs(20));
                drop(open);
            })
            .await;
            let error = format!(
                "{:#}",
                ended.expect_err(&format!("{at}: the server took {why:?} for whole"))
            );
            assert!(error.contains(why), "{at}: {error:?} and not {why:?}");
            assert_eq!(vm.done.load(SeqCst), 0, "{at}: a page was read, {why}");
            drop(over);
            vm.serving.stop().await;
            // Without a server the kernel gives the threads zeros. `run` kills the VMM first.
            for thread in waiting {
                thread.join().unwrap();
            }
        }
    }

    /// The page limit counts from the first fault on a page, whichever vCPU faults later, and a
    /// page that is waited for again after it came or was given back starts afresh.
    #[test]
    fn the_page_limit_counts_from_the_first_fault_on_the_page() {
        let (_, mut memory, _dir) = Vm::memory(QUICK);
        let time = Arc::new(AtomicU64::new(0));
        memory.clock.set = Some(Arc::clone(&time));
        let since = |page| lock(&memory.waiting)[&page];
        assert!(memory.wait_for(1));
        time.store(100, SeqCst);
        assert!(!memory.wait_for(1), "a second vCPU is not a new wait");
        assert_eq!(since(1), Duration::ZERO, "the second fault moved the time");
        time.store(150, SeqCst);
        assert!(memory.wait_for(2));
        // The page came: the check drops it, and a later wait starts at its own time.
        memory.done.set(1);
        memory.check_time().unwrap();
        time.store(200, SeqCst);
        assert!(memory.wait_for(1));
        assert_eq!(since(1), Duration::from_millis(200));
        assert_eq!(since(2), Duration::from_millis(150));
    }

    /// A VM whose sender never connects is given up with that reason, while a vCPU waits for a
    /// page (#2726).
    #[tokio::test]
    async fn a_sender_that_never_connects_is_the_reason() {
        let mut vm = Vm::start(Limits {
            silence: Duration::from_millis(300),
            ..QUICK
        });
        let waiting = vm.touch(P);
        // Nobody connects, so nothing the test waits for comes: the clock moves past the limit.
        vm.time.fetch_add(300, SeqCst);
        let gone = std::future::pending::<()>();
        let error = format!("{:#}", vm.serving.watch(gone).await.unwrap_err());
        assert_eq!(error, "no sender connected in 0 s, with 1 MiB missing");
        assert_eq!(vm.done.load(SeqCst), 0, "a page was read");
        vm.serving.stop().await;
        waiting.join().unwrap();
    }

    /// The byte that says what a connection is for is never counted as memory that came, not
    /// even for a moment: a control connection that closed then would report it (#2738 review).
    #[test]
    fn a_connections_first_byte_is_never_counted_as_memory() {
        let source = include_str!("arriving.rs");
        let start = source.find("fn serve_connection(").unwrap();
        let end = start + source[start..].find("\n    }\n").unwrap();
        let body = &source[start..end];
        assert!(
            body.contains("self.read(&mut stream, &mut kind, false)"),
            "the first byte is read as part of a frame:\n{body}"
        );
        assert!(!body.contains("received"), "{body}");
    }

    /// A control connection that the server accepts after the last page still hears `done`.
    #[tokio::test]
    async fn a_control_connection_after_the_last_page_is_told_done() {
        let mut vm = Vm::start(QUICK);
        let mut data = UnixStream::connect(&vm.from).unwrap();
        data.write_all(b"D").unwrap();
        data.write_all(&whole().concat()).unwrap();
        let last = vm.touch(P);
        let memory = Arc::clone(&vm.serving.memory);
        beside(&mut vm, move || {
            last.join().unwrap();
            while !memory.complete.load(SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
        })
        .await
        .unwrap();
        let mut sender = vm.sender();
        beside(&mut vm, move || {
            assert_eq!(sender.line(), serde_json::json!({ "done": true }));
        })
        .await
        .unwrap();
        vm.serving.stop().await;
    }

    /// A sender may close once it heard `done`, so a page that is asked for at that moment is
    /// not asked for afterwards.
    #[tokio::test]
    async fn nothing_is_asked_for_after_done() {
        let vm = Vm::start(QUICK);
        let memory = Arc::clone(&vm.serving.memory);
        let (ours, mut sender) = UnixStream::pair().unwrap();
        let asking = {
            let mut control = lock(&memory.control);
            control.stream = Some(ours);
            let (asks, thread) = std::sync::mpsc::channel();
            let asking = {
                let memory = Arc::clone(&memory);
                std::thread::spawn(move || {
                    // SAFETY: a call without arguments.
                    asks.send(unsafe { libc::gettid() }).unwrap();
                    memory.want(&[P as u64])
                })
            };
            // It sleeps only for the lock.
            let stat = format!("/proc/self/task/{}/stat", thread.recv().unwrap());
            while !std::fs::read_to_string(&stat).unwrap().contains(") S ") {
                std::thread::sleep(Duration::from_millis(1));
            }
            memory.complete.store(true, SeqCst);
            asking
        };
        memory.say_done().unwrap();
        asking.join().unwrap().unwrap();
        lock(&memory.control).stream = None;
        let mut said = String::new();
        sender.read_to_string(&mut said).unwrap();
        assert_eq!(said, "{\"done\":true}\n");
        vm.serving.stop().await;
    }

    /// A page that is asked for when the sender has left does not take the place of the reason.
    #[tokio::test]
    async fn a_sender_that_left_is_named_as_the_reason() {
        let mut vm = Vm::start(QUICK);
        let mut sender = vm.sender();
        let memory = Arc::clone(&vm.serving.memory);
        let waiting = vm.touch(P);
        let (over, wait) = std::sync::mpsc::channel::<()>();
        let (asks, asked) = std::sync::mpsc::channel();
        let ended = beside(&mut vm, move || {
            assert_eq!(sender.line(), serde_json::json!({ "want": [P] }));
            // A connection whose other end is closed, before its reader sees that.
            let ours = UnixStream::pair().unwrap().0;
            let theirs = lock(&memory.control).stream.replace(ours);
            asks.send(memory.want(&[2 * P as u64])).unwrap();
            drop((sender, theirs));
            let _ = wait.recv_timeout(Duration::from_secs(20));
        });
        let error = format!("{:#}", ended.await.unwrap_err());
        drop(over);
        asked.recv().unwrap().unwrap();
        assert!(
            error.contains("the sender closed the connection after it sent"),
            "{error}"
        );
        vm.serving.stop().await;
        waiting.join().unwrap();
    }

    /// A page that the balloon gives back while a vCPU waits for it is zeros, and the bytes that
    /// the image had for it do not come back later.
    #[tokio::test]
    async fn a_page_that_was_given_back_is_zeros_and_stays_what_the_guest_made_it() {
        let mut vm = Vm::start(QUICK);
        let mut sender = vm.sender();
        let waiting = vm.touch(2 * P);
        let at = vm.at(2 * P);
        beside(&mut vm, move || {
            assert_eq!(sender.line(), serde_json::json!({ "want": [2 * P] }));
            // SAFETY: a page of the mapping. It returns when the server has read the event.
            let given = unsafe { libc::madvise(at as *mut libc::c_void, P, libc::MADV_DONTNEED) };
            assert_eq!(given, 0);
            assert_eq!(waiting.join().unwrap(), vec![0; P]);
            // SAFETY: as above.
            unsafe { std::ptr::write_volatile(at as *mut u8, 77) };
            let mut data = sender.data();
            data.write_all(&whole().concat()).unwrap();
            assert_eq!(sender.line(), serde_json::json!({ "done": true }));
            // SAFETY: as above.
            let page = unsafe { std::slice::from_raw_parts(at as *const u8, P) };
            assert_eq!((page[0], &page[1..]), (77, &[0; P - 1][..]));
        })
        .await
        .unwrap();
        vm.serving.stop().await;
    }

    /// The VMM is killed with the reason beside it, unless the command ends the VM anyway.
    #[tokio::test]
    async fn a_failure_kills_the_vmm_and_leaves_the_reason() {
        for cancelled in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let list = dir.path().join("memory.runs");
            std::fs::write(&list, list_of((PAGES * P) as u64, RUNS)).unwrap();
            let runs = MemoryRuns::read(&list).unwrap();
            let server = ArrivingMemory::bind(
                dir.path(),
                &dir.path().join("s"),
                &dir.path().join("owners"),
                runs,
            )
            .unwrap();
            let mut vmm = std::process::Command::new("sleep")
                .arg("60")
                .spawn()
                .unwrap();
            let peer = PeerVmm::from_pid(vmm.id()).unwrap();
            let cancel = CancellationToken::new();
            if cancelled {
                cancel.cancel();
            }
            server.fail(&peer, anyhow::anyhow!("part 7 is wrong"), &cancel);
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(vmm.wait().unwrap().signal(), Some(libc::SIGKILL));
            let reason = super::super::failure::read_failure(dir.path());
            let expected = "the VM's memory did not arrive: part 7 is wrong";
            assert_eq!(reason.as_deref(), (!cancelled).then_some(expected));
        }
    }

    /// The socket of a run that was killed goes with its record, one that another run made at the
    /// same path stays, and a second run does not take the first one's path.
    #[tokio::test]
    async fn a_killed_runs_socket_is_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let (path, owners) = (dir.path().join("s"), dir.path().join("owners"));
        std::fs::create_dir(&owners).unwrap();
        only_ours(&owners);
        for replaced in [false, true] {
            let mut killed = SenderSocket::listen(&path, &owners).unwrap();
            assert!(SenderSocket::listen(&path, &owners).is_err());
            let names = std::fs::read_dir(dir.path()).unwrap().count();
            assert_eq!(names, 2, "a temporary name was left behind");
            drop(killed.owner.take());
            std::mem::forget(killed);
            if replaced {
                std::fs::rename(&path, dir.path().join("moved")).unwrap();
                std::fs::write(&path, "another's").unwrap();
            }
            crate::reclaim::reclaim_abandoned_in(&owners).await;
            assert_eq!(path.exists(), replaced);
            let left = std::fs::read_dir(&owners).unwrap();
            let left = left.map(|entry| entry.unwrap().file_name());
            let records = left.filter(|name| name.to_string_lossy().contains("sender-"));
            assert_eq!(
                records.collect::<Vec<_>>(),
                Vec::<std::ffi::OsString>::new()
            );
        }
    }
}
