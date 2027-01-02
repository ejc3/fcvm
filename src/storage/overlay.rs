//! What a snapshot changed in the files of the snapshot it was made from, its base: its overlay.
//!
//! `snapshot create --overlay` writes one, and `snapshot run --memory-base` starts a VM from it
//! and its base. For each file that it covers, a snapshot's directory has three files, named after
//! that file. `NAME.runs` says where the changed pages are, `NAME.pack` has their bytes in the
//! same order, and `NAME.zero` says which pages became zeros. A page that neither list names is as
//! it is in the base. The memory is `memory` ([`crate::uffd::MemoryBase`] puts it into a VM), and
//! a disk has its file's name without the ending (`disk`, `disk-dir-0`).
//!
//! An overlay names every disk of its snapshot, with empty lists for one that did not change. So
//! a disk whose lists were lost is an error, and not a disk like the base's.
//!
//! A pack begins with `FCVMOVP2`, the [`BaseId`], and four little-endian 64-bit numbers: the
//! file's length, the bytes that the pack unpacks to, the length of a chunk, and how many chunks
//! there are. A table follows with 40 bytes for each chunk: its packed length and a zero, 32 bits
//! each, and the SHA-256 of its unpacked bytes. Then the chunks follow, each a zstd frame. The
//! prefix of a frame is what the base has at the places of the same bytes, so a chunk unpacks on
//! its own, and only against its base.
//!
//! The memory can be in two overlays on the one base instead. `memory-ahead` was written while the VM
//! ran (`snapshot overlay-ahead`), and `memory-since` has each page that is not as the first says, also
//! one that is the base's again. They have names of their own, so that a reader that knows of one
//! overlay finds none, and not half of the memory.

use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::ops::ControlFlow;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::sync_channel;
use std::sync::Mutex;
use std::time::Instant;

use anyhow::{bail, ensure, Context, Result};
use nix::errno::Errno;
use sha2::{Digest, Sha256};
use tracing::info;
use zstd_safe::{CCtx, CParameter, DCtx, DParameter, ResetDirective};

use super::arrival::{ensure_whole, Pieces};
use super::extents::{for_each_extent, Extent};
use super::guest_memory::GuestMemory;
use super::memory_runs::{overlay_list_of, MemoryRuns, PAGE};
use crate::commands::common::{punch_hole, MERGE_MIN_PUNCH};

/// The name of the memory in an overlay.
pub const MEMORY_NAME: &str = "memory";
/// The names of the memory's two overlays, where the first was written while the VM ran.
pub const AHEAD_NAME: &str = "memory-ahead";
pub const SINCE_NAME: &str = "memory-since";
/// The endings of an overlay's files.
pub const PARTS: [&str; 3] = ["runs", "zero", "pack"];

const PACK_MAGIC: &[u8; 8] = b"FCVMOVP2";
/// The header of a pack, and what its table has for each chunk.
const HEADER: usize = PACK_MAGIC.len() + size_of::<BaseId>() + 4 * size_of::<u64>();
const ENTRY: usize = 2 * size_of::<u32>() + size_of::<[u8; 32]>();
/// How many bytes one frame unpacks to.
const CHUNK: u64 = 2 << 20;
/// A frame reaches back over its own chunk to the same place in the base's bytes.
const WINDOW_LOG: u32 = 22;
const WINDOW_LOG_MAX: u32 = 23;
const LEVEL: i32 = 3;
/// How much of a file is read or written at a time.
const PIECE: u64 = 1 << 20;
/// How much one thread compares at a time, and in how many runs at most.
const COMPARED: u64 = 16 << 20;
const RUNS_AT_ONCE: usize = 256;
const THREADS: usize = 32;
/// How much of a file one thread digests at a time.
const DIGESTED: usize = 4 << 20;

/// Which snapshot an overlay was made on: the SHA-256 of that snapshot's `vmstate.bin`. No two
/// saves have the same one, and an import keeps the file as it is, while it gives the snapshot a
/// new generation.
pub type BaseId = [u8; 32];

/// What a file or a VM's memory holds now, by the place in the image.
pub trait Bytes: Sync {
    fn read_at(&self, into: &mut [u8], at: u64) -> std::io::Result<()>;
}

impl Bytes for File {
    fn read_at(&self, into: &mut [u8], at: u64) -> std::io::Result<()> {
        self.read_exact_at(into, at)
    }
}

/// The [`BaseId`] of the snapshot whose VM state file is at `vmstate`.
pub fn base_id(vmstate: &Path) -> Result<BaseId> {
    let bytes = std::fs::read(vmstate).with_context(|| format!("reading {}", vmstate.display()))?;
    Ok(Sha256::digest(bytes).into())
}

/// The pages in which one file differs from the base's.
#[derive(Debug)]
pub struct Overlay {
    pub runs: MemoryRuns,
    pub zeros: MemoryRuns,
    pub base: BaseId,
    pack: memmap2::Mmap,
    chunks: Vec<Chunk>,
    places: Places,
}

/// How many bytes an overlay has for one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Changed {
    pub data: u64,
    pub zeros: u64,
}

/// One frame of a pack: where it is there, and the digest of what it unpacks to.
#[derive(Debug)]
struct Chunk {
    at: usize,
    len: usize,
    sha256: [u8; 32],
}

pub fn part(dir: &Path, name: &str, part: &str) -> PathBuf {
    dir.join(format!("{name}.{part}"))
}

/// The runs of a file one after the other, cut into chunks.
#[derive(Debug)]
struct Places {
    runs: Vec<(u64, u64)>,
    /// How many bytes the runs before each one have.
    before: Vec<u64>,
    len: u64,
}

impl Places {
    fn new(runs: &[(u64, u64)]) -> Self {
        let mut len = 0;
        let before = runs
            .iter()
            .map(|(_, run)| {
                len += run;
                len - run
            })
            .collect();
        Self {
            runs: runs.to_vec(),
            before,
            len,
        }
    }

    /// How many bytes lie before the one at `at` of the file, if a run has it.
    fn before(&self, at: u64) -> Option<u64> {
        let run = self.runs.partition_point(|(start, _)| *start <= at);
        let run = run.checked_sub(1)?;
        let into = at - self.runs[run].0;
        (into < self.runs[run].1).then(|| self.before[run] + into)
    }

    fn chunks(&self) -> usize {
        self.len.div_ceil(CHUNK) as usize
    }

    fn len_of(&self, chunk: usize) -> usize {
        (self.len - chunk as u64 * CHUNK).min(CHUNK) as usize
    }

    /// Where in the file the bytes of a chunk are, in order: an offset and a length each.
    fn of(&self, chunk: usize) -> impl Iterator<Item = (u64, usize)> + '_ {
        let start = chunk as u64 * CHUNK;
        let end = start + self.len_of(chunk) as u64;
        let first = self.before.partition_point(|before| *before <= start) - 1;
        let runs = self.runs[first..].iter().zip(&self.before[first..]);
        runs.take_while(move |(_, before)| **before < end)
            .map(move |((at, len), before)| {
                let from = start.max(*before);
                let to = end.min(before + len);
                (at + (from - before), (to - from) as usize)
            })
    }

    /// Read into `into` what `from` has at the places of a chunk.
    fn read(&self, chunk: usize, from: &dyn Bytes, into: &mut [u8]) -> Result<()> {
        let mut rest = into;
        for (at, len) in self.of(chunk) {
            let (piece, behind) = rest.split_at_mut(len);
            from.read_at(piece, at)
                .with_context(|| format!("reading {len} bytes at {at}"))?;
            rest = behind;
        }
        Ok(())
    }
}

/// Do `work` for each of `jobs`, on as many threads as there are processors, each with a `state`
/// of its own. Returns the first error, after which no thread begins another job.
pub(crate) fn on_threads<S>(
    jobs: usize,
    state: impl Fn() -> Result<S> + Sync,
    work: impl Fn(&mut S, usize) -> Result<()> + Sync,
) -> Result<()> {
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let threads: Vec<_> = (0..threads_for(jobs))
            .map(|_| {
                scope.spawn(|| {
                    let mut state = state()?;
                    loop {
                        let job = next.fetch_add(1, Relaxed);
                        if job >= jobs {
                            return Ok(());
                        }
                        work(&mut state, job).inspect_err(|_| next.store(jobs, Relaxed))?;
                    }
                })
            })
            .collect();
        threads.into_iter().try_for_each(|thread| {
            thread
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("a thread panicked")))
        })
    })
}

/// The digest by which an overlay's `config.json` names one of its files: the SHA-256 of the
/// SHA-256s of every 4 MiB of it. A gigabyte of pages is digested on all processors.
pub fn digest(bytes: &[u8]) -> Result<String> {
    let pieces: Vec<_> = bytes.chunks(DIGESTED).collect();
    let digests = Mutex::new(vec![[0; 32]; pieces.len()]);
    on_threads(
        pieces.len(),
        || Ok(()),
        |(), number| {
            let digest = Sha256::digest(pieces[number]).into();
            digests.lock().expect("no thread panicked with the list")[number] = digest;
            Ok(())
        },
    )?;
    let digests = digests
        .into_inner()
        .expect("no thread panicked with the list");
    Ok(hex::encode(Sha256::digest(digests.concat())))
}

/// [`digest`] of the file at `path`.
pub fn digest_of(path: &Path) -> Result<String> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    // SAFETY: the file is the caller's to keep as it is, like every file of a snapshot.
    let bytes = unsafe { memmap2::Mmap::map(&file) }
        .with_context(|| format!("mapping {}", path.display()))?;
    digest(&bytes)
}

fn threads_for(jobs: usize) -> usize {
    let processors = std::thread::available_parallelism().map_or(1, usize::from);
    processors.min(THREADS).min(jobs)
}

fn zstd_error(code: zstd_safe::ErrorCode) -> anyhow::Error {
    anyhow::anyhow!("zstd: {}", zstd_safe::get_error_name(code))
}

/// What a thread needs to unpack chunks.
struct Unpacker {
    zstd: DCtx<'static>,
    was: Vec<u8>,
    is: Vec<u8>,
}

impl Unpacker {
    fn new() -> Result<Self> {
        let mut zstd = DCtx::try_create().context("no memory for zstd")?;
        zstd.set_parameter(DParameter::WindowLogMax(WINDOW_LOG_MAX))
            .map_err(zstd_error)?;
        Ok(Self {
            zstd,
            was: vec![0; CHUNK as usize],
            is: vec![0; CHUNK as usize],
        })
    }
}

impl Overlay {
    /// The overlay in `dir` of the file `name`.
    pub fn open(dir: &Path, name: &str) -> Result<Self> {
        let runs = MemoryRuns::read_overlay(&part(dir, name, "runs"))?;
        let zeros = MemoryRuns::read_overlay(&part(dir, name, "zero"))?;
        ensure!(
            runs.image_len() == zeros.image_len(),
            "the overlay's lists of {name} are of images of {} and {} bytes",
            runs.image_len(),
            zeros.image_len()
        );
        // Both lists are in order, so one walk over the two finds a page that is in both.
        let mut all: Vec<_> = runs.runs().iter().chain(zeros.runs()).copied().collect();
        all.sort_unstable();
        if let Some(two) = all.windows(2).find(|two| two[0].0 + two[0].1 > two[1].0) {
            bail!("the overlay has the page at {} of {name} twice", two[1].0);
        }
        let path = part(dir, name, "pack");
        let file = File::open(&path).with_context(|| format!("opening {}", path.display()))?;
        // SAFETY: the file is the caller's to keep as it is, like every file of a snapshot.
        let pack = unsafe { memmap2::Mmap::map(&file) }
            .with_context(|| format!("mapping {}", path.display()))?;
        let places = Places::new(runs.runs());
        let (base, chunks) = read_table(&pack, runs.image_len(), &places)
            .with_context(|| format!("{} does not fit its list of runs", path.display()))?;
        Ok(Self {
            runs,
            zeros,
            base,
            pack,
            chunks,
            places,
        })
    }

    pub fn image_len(&self) -> u64 {
        self.runs.image_len()
    }

    pub fn changed(&self) -> Changed {
        Changed {
            data: self.runs.data_len(),
            zeros: self.zeros.data_len(),
        }
    }

    /// Unpack every changed page against `base`, the base's file or a copy of it that has no
    /// changed page yet. `put` gets the bytes with their place in the file, a chunk's only after
    /// all of them have the right digest. It is called on several threads, in no order.
    pub fn unpack(&self, base: &File, put: impl Fn(u64, &[u8]) -> Result<()> + Sync) -> Result<()> {
        on_threads(self.chunks.len(), Unpacker::new, |unpacker, number| {
            let chunk = &self.chunks[number];
            let len = self.places.len_of(number);
            let was = &mut unpacker.was[..len];
            self.places
                .read(number, base, was)
                .context("reading the base")?;
            // A frame drops the prefix, and a failed one leaves the context in the middle.
            unpacker
                .zstd
                .reset(ResetDirective::SessionOnly)
                .map_err(zstd_error)?;
            // SAFETY: zstd reads the prefix in the call after the next one only, and `was` is
            // neither changed nor dropped before that returns.
            let prefix: &'static [u8] =
                unsafe { std::slice::from_raw_parts(was.as_ptr(), was.len()) };
            unpacker.zstd.ref_prefix(prefix).map_err(zstd_error)?;
            let is = &mut unpacker.is[..len];
            let frame = &self.pack[chunk.at..chunk.at + chunk.len];
            let unpacked = unpacker.zstd.decompress(is, frame).map_err(zstd_error);
            ensure!(
                unpacked.is_ok_and(|unpacked| unpacked == len)
                    && Sha256::digest(&*is).as_slice() == chunk.sha256,
                "chunk {number} of the overlay does not unpack to the bytes that were packed: it is \
                 damaged, or this is not the snapshot that it was made on"
            );
            let mut rest = &*is;
            for (at, len) in self.places.of(number) {
                let (piece, behind) = rest.split_at(len);
                put(at, piece)?;
                rest = behind;
            }
            Ok(())
        })
    }
}

/// An overlay of a VM's memory that was written while the VM ran, with what it has in each page: a
/// later save leaves out the pages that are still so.
///
/// Nothing else is asked of it. It may have a page as it was for no moment, half of it from before a
/// write and half from after, and it may be of another VM of the same base: a page that is not as it
/// says is saved again.
#[derive(Debug)]
pub struct Ahead {
    overlay: Overlay,
    /// The SHA-256 of each page of its runs, in order.
    pages: Vec<[u8; 32]>,
}

impl Ahead {
    /// The one in `dir`, all of which is unpacked against `base` to see that it is whole. `id` is of
    /// the base's snapshot.
    pub fn open(dir: &Path, base: &File, id: &BaseId) -> Result<Self> {
        let overlay = Overlay::open(dir, AHEAD_NAME)?;
        ensure!(
            overlay.base == *id,
            "{} was made on another snapshot",
            part(dir, AHEAD_NAME, "pack").display()
        );
        let len = base.metadata().context("reading the base's size")?.len();
        ensure!(
            overlay.image_len() == len && len.is_multiple_of(PAGE),
            "{} is of a memory of {} bytes, and the snapshot has {len}",
            part(dir, AHEAD_NAME, "runs").display(),
            overlay.image_len()
        );
        let pages = Mutex::new(vec![[0; 32]; (overlay.places.len / PAGE) as usize]);
        overlay.unpack(base, |at, bytes| {
            let digests = bytes.chunks(PAGE as usize).map(Sha256::digest);
            let digests: Vec<[u8; 32]> = digests.map(Into::into).collect();
            let before = overlay.places.before(at).context("a place in no run")?;
            let first = (before / PAGE) as usize;
            let mut pages = pages.lock().expect("no thread panicked with the list");
            pages[first..first + digests.len()].copy_from_slice(&digests);
            Ok(())
        })?;
        let pages = pages
            .into_inner()
            .expect("no thread panicked with the list");
        Ok(Self { overlay, pages })
    }

    pub fn changed(&self) -> Changed {
        self.overlay.changed()
    }

    /// Whether it has the page at `at` as `is`, or nothing when it does not have that page.
    fn has(&self, at: u64, is: &[u8]) -> Option<bool> {
        if let Some(before) = self.overlay.places.before(at) {
            let digest = Sha256::digest(is);
            return Some(self.pages[(before / PAGE) as usize] == digest.as_slice());
        }
        let zeros = self.overlay.zeros.covers(at, PAGE);
        zeros.then(|| is.iter().all(|byte| *byte == 0))
    }

    /// The pages that it has or that are in `ranges`, in order.
    fn and(&self, ranges: &[(u64, u64)]) -> Runs {
        let (runs, zeros) = (self.overlay.runs.runs(), self.overlay.zeros.runs());
        union([ranges, runs, zeros])
    }
}

/// All that is in one of `lists`, each in order, as runs in order that do not touch.
fn union<const N: usize>(lists: [&[(u64, u64)]; N]) -> Runs {
    let mut all = lists.concat();
    all.sort_unstable();
    let mut runs = Runs::with_capacity(all.len());
    for (at, len) in all {
        match runs.last_mut() {
            Some((start, had)) if *start + *had >= at => *had = (*had).max(at + len - *start),
            _ => runs.push((at, len)),
        }
    }
    runs
}

/// The parts of the `len` bytes at `at` that `taken`, which is in order, does not have.
fn outside(taken: &[(u64, u64)], at: u64, len: u64) -> Runs {
    let (mut from, end) = (at, at + len);
    let mut rest = Runs::new();
    let first = taken.partition_point(|(start, len)| start + len <= at);
    for (start, len) in &taken[first..] {
        if *start >= end {
            break;
        }
        if *start > from {
            rest.push((from, start - from));
        }
        from = end.min(start + len);
    }
    if from < end {
        rest.push((from, end - from));
    }
    rest
}

/// What a snapshot changed in the memory of its base, in one overlay or in two.
#[derive(Debug)]
pub struct MemoryOverlay {
    /// The one that was written while the VM ran.
    ahead: Option<Overlay>,
    /// The one of the paused VM. Where both have a page, this one has it as it was last.
    last: Overlay,
    /// The pages of `last`.
    taken: Runs,
}

impl MemoryOverlay {
    /// That of the snapshot in `dir`.
    pub fn open(dir: &Path) -> Result<Self> {
        let in_two = [AHEAD_NAME, SINCE_NAME]
            .iter()
            .any(|name| part(dir, name, "runs").exists());
        let (ahead, last) = match in_two {
            false => (None, Overlay::open(dir, MEMORY_NAME)?),
            true => (
                Some(Overlay::open(dir, AHEAD_NAME)?),
                Overlay::open(dir, SINCE_NAME)?,
            ),
        };
        if let Some(ahead) = &ahead {
            ensure!(
                ahead.base == last.base && ahead.image_len() == last.image_len(),
                "the two overlays of the memory in {} are not on one snapshot",
                dir.display()
            );
        }
        let taken = union([last.runs.runs(), last.zeros.runs()]);
        Ok(Self { ahead, last, taken })
    }

    pub fn image_len(&self) -> u64 {
        self.last.image_len()
    }

    /// How many bytes its packs unpack to, and how many it has in lists of zeros.
    pub fn changed(&self) -> Changed {
        let Changed { data, zeros } = self.last.changed();
        let ahead = self.ahead.as_ref().map(Overlay::changed);
        Changed {
            data: data + ahead.map_or(0, |it| it.data),
            zeros: zeros + ahead.map_or(0, |it| it.zeros),
        }
    }

    /// Unpack every changed page against `base`, as [`Overlay::unpack`] does. `put` gets each page once.
    pub fn unpack(&self, base: &File, put: impl Fn(u64, &[u8]) -> Result<()> + Sync) -> Result<()> {
        if let Some(ahead) = &self.ahead {
            ahead.unpack(base, |at, bytes| {
                for (from, len) in outside(&self.taken, at, bytes.len() as u64) {
                    put(from, &bytes[(from - at) as usize..][..len as usize])?;
                }
                Ok(())
            })?;
        }
        self.last.unpack(base, put)
    }

    /// The pages that became zeros, as runs. They are in order within each overlay.
    pub fn zeros(&self) -> Runs {
        let ahead = self.ahead.iter().flat_map(|it| it.zeros.runs());
        ahead
            .flat_map(|(at, len)| outside(&self.taken, *at, *len))
            .chain(self.last.zeros.runs().iter().copied())
            .collect()
    }
}

/// The base and the chunks of a pack of a file of `image_len` bytes, whose changed bytes are at
/// `places`.
fn read_table(pack: &[u8], image_len: u64, places: &Places) -> Result<(BaseId, Vec<Chunk>)> {
    let rest = pack
        .strip_prefix(PACK_MAGIC)
        .context("it has another header")?;
    let (base, rest) = rest
        .split_first_chunk::<{ size_of::<BaseId>() }>()
        .context("it ends in its header")?;
    let (numbers, mut table) = rest
        .split_at_checked(4 * size_of::<u64>())
        .context("it ends in its header")?;
    let (numbers, _) = numbers.as_chunks();
    let numbers: Vec<_> = numbers
        .iter()
        .map(|bytes| u64::from_le_bytes(*bytes))
        .collect();
    let expected = [image_len, places.len, CHUNK, places.chunks() as u64];
    ensure!(
        numbers == expected,
        "its numbers are {numbers:?} and not {expected:?}"
    );
    let mut at = HEADER + places.chunks() * ENTRY;
    let mut chunks = Vec::with_capacity(places.chunks());
    for _ in 0..places.chunks() {
        let (entry, behind) = table
            .split_first_chunk::<ENTRY>()
            .context("it ends in its table")?;
        table = behind;
        let len = u32::from_le_bytes(entry[..4].try_into().expect("4 bytes")) as usize;
        let sha256 = entry[8..].try_into().expect("32 bytes");
        chunks.push(Chunk { at, len, sha256 });
        at += len;
    }
    ensure!(
        at == pack.len(),
        "it has {} bytes, and its table says {at}",
        pack.len()
    );
    Ok((*base, chunks))
}

/// Write into the VM's own disk at `disk`, a copy of the base's, what the overlay in `dir` has
/// for the disk `name`. No VMM may have the disk open yet. Of a disk that is still arriving, the
/// pieces that the overlay writes into are waited for: one that came later would put the base's
/// pages back.
pub fn put_disk(disk: &Path, dir: &Path, name: &str) -> Result<Changed> {
    let overlay = Overlay::open(dir, name)?;
    let file = File::options()
        .read(true)
        .write(true)
        .open(disk)
        .with_context(|| format!("opening {}", disk.display()))?;
    let len = file.metadata().context("reading its size")?.len();
    ensure!(
        len == overlay.image_len(),
        "the overlay is of a disk of {} bytes, and {} has {len}",
        overlay.image_len(),
        disk.display()
    );
    if let Some(pieces) = Pieces::of(disk)? {
        let runs = overlay.runs.runs().iter().chain(overlay.zeros.runs());
        pieces
            .wait_for(runs.copied())
            .with_context(|| format!("waiting for pieces of {}", disk.display()))?;
    }
    let write = |at, bytes: &[u8]| {
        file.write_all_at(bytes, at).with_context(|| {
            format!(
                "writing {} bytes at {at} of {}",
                bytes.len(),
                disk.display()
            )
        })
    };
    overlay.unpack(&file, write)?;
    for (at, len) in overlay.zeros.runs() {
        make_zeros(&file, *at, *len)
            .with_context(|| format!("making {len} zeros at {at} of {}", disk.display()))?;
    }
    Ok(overlay.changed())
}

/// Make the `len` bytes at `at` of `file` zeros. A long run becomes a hole, as in a merge: what a VM
/// deleted can be gigabytes, and a page that is written costs memory and a write to the disk.
fn make_zeros(file: &File, at: u64, len: u64) -> Result<()> {
    if len >= MERGE_MIN_PUNCH {
        match punch_hole(file, at, len) {
            Err(Errno::EOPNOTSUPP) => {}
            punched => return Ok(punched?),
        }
    }
    let nothing = vec![0; len.min(PIECE) as usize];
    for done in (0..len).step_by(PIECE as usize) {
        file.write_all_at(&nothing[..(len - done).min(PIECE) as usize], at + done)?;
    }
    Ok(())
}

/// Write to `dir` how the disk at `disk` differs from the disk `base` that it was made from as a
/// copy that shares its blocks. `id` is of the base's snapshot.
///
/// Only the pages whose blocks the two no longer share are read. Those that hold the same bytes
/// again are left out.
pub fn write_disk(
    base: &Path,
    disk: &Path,
    id: &BaseId,
    dir: &Path,
    name: &str,
) -> Result<Changed> {
    let open = |path: &Path| -> Result<(File, u64)> {
        ensure_whole(path, "compare it")?;
        let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let len = file.metadata().context("reading its size")?.len();
        Ok((file, len))
    };
    let ((base_file, base_len), (disk_file, len)) = (open(base)?, open(disk)?);
    ensure!(
        base_len == len,
        "{} has {base_len} bytes and {} has {len}",
        base.display(),
        disk.display()
    );
    let extents = |file: &File, path: &Path| {
        let mut extents = Vec::new();
        for_each_extent(file, |extent| {
            extents.push(extent);
            ControlFlow::Continue(())
        })
        .with_context(|| format!("asking for the extents of {}", path.display()))?;
        anyhow::Ok(extents)
    };
    let (of_base, of_disk) = (extents(&base_file, base)?, extents(&disk_file, disk)?);
    let apart = not_shared(&of_base, &of_disk, len);
    let ranges: Vec<_> = apart.iter().map(|(a, b)| (*a, b - a)).collect();
    write(&base_file, &disk_file, len, &ranges, id, dir, name)
}

/// Write to `dir` how the memory of a VM differs from `base`, the memory image that the VM was
/// restored from, as the overlay `name`. `id` is of the base's snapshot. The VM is paused, unless
/// that is [`AHEAD_NAME`]. With `ahead` only what is not as that one says is written.
pub fn write_memory(
    base: &File,
    memory: &GuestMemory,
    id: &BaseId,
    dir: &Path,
    name: &str,
    ahead: Option<&Ahead>,
) -> Result<Changed> {
    let base_len = base.metadata().context("reading the base's size")?.len();
    ensure!(
        memory.len() == base_len,
        "the VM has {} bytes of memory and the snapshot it was made from {base_len}",
        memory.len()
    );
    let started = Instant::now();
    let present = memory.present()?;
    info!(
        scan_ms = started.elapsed().as_millis() as u64,
        "found the VM's pages"
    );
    write_since(base, ahead, memory, base_len, &present, id, dir, name)
}

/// Write the overlay `name` of a file of `len` bytes: the pages of `ranges`, which are whole pages
/// in order, in which `changed` differs from `base`.
pub(crate) fn write(
    base: &File,
    changed: &dyn Bytes,
    len: u64,
    ranges: &[(u64, u64)],
    id: &BaseId,
    dir: &Path,
    name: &str,
) -> Result<Changed> {
    write_since(base, None, changed, len, ranges, id, dir, name)
}

/// [`write`], of the pages that are not as `ahead` says, and where that says nothing as `base` has
/// them.
#[allow(clippy::too_many_arguments)]
fn write_since(
    base: &File,
    ahead: Option<&Ahead>,
    changed: &dyn Bytes,
    len: u64,
    ranges: &[(u64, u64)],
    id: &BaseId,
    dir: &Path,
    name: &str,
) -> Result<Changed> {
    let started = Instant::now();
    // A page that the VM has not is as in the base, and that may not be what `ahead` says.
    let more = ahead.map(|ahead| ahead.and(ranges));
    let ranges = more.as_deref().unwrap_or(ranges);
    let (runs, zeros) = differences(base, ahead, changed, ranges)?;
    let compared = started.elapsed();
    let new = |of: &str| {
        let path = part(dir, name, of);
        File::create_new(&path).with_context(|| format!("making {}", path.display()))
    };
    for (of, list) in [("runs", &runs), ("zero", &zeros)] {
        new(of)?
            .write_all(&overlay_list_of(len, list))
            .with_context(|| format!("writing the overlay's {name}.{of}"))?;
    }
    write_pack(new("pack")?, base, changed, &Places::new(&runs), len, id)
        .with_context(|| format!("writing the overlay's {name}.pack"))?;
    info!(
        name,
        ranges = ranges.len(),
        runs = runs.len(),
        compare_ms = compared.as_millis() as u64,
        pack_ms = (started.elapsed() - compared).as_millis() as u64,
        "compared and packed what changed"
    );
    let bytes = |list: &[(u64, u64)]| list.iter().map(|(_, len)| len).sum();
    Ok(Changed {
        data: bytes(&runs),
        zeros: bytes(&zeros),
    })
}

type Runs = Vec<(u64, u64)>;

/// `ranges` in parts for the threads to compare. A long range is in several: in one, the
/// other threads would be done long before it, and the VM is paused for that time.
fn compare_jobs(ranges: &[(u64, u64)]) -> Vec<Runs> {
    let pieces = ranges.iter().flat_map(|(start, len)| {
        let end = start + len;
        let pieces = (*start..end).step_by(COMPARED as usize);
        pieces.map(move |at| (at, COMPARED.min(end - at)))
    });
    let mut jobs: Vec<Runs> = Vec::new();
    let mut bytes = 0;
    for (at, len) in pieces {
        bytes += len;
        match jobs.last_mut() {
            Some(job) if bytes <= COMPARED && job.len() < RUNS_AT_ONCE => job.push((at, len)),
            _ => {
                jobs.push(vec![(at, len)]);
                bytes = len;
            }
        }
    }
    jobs
}

/// The pages of `ranges` in which `changed` differs from `base`, or from `ahead` where that has the
/// page: those with data, and those that are zeros now.
pub(super) fn differences(
    base: &File,
    ahead: Option<&Ahead>,
    changed: &dyn Bytes,
    ranges: &[(u64, u64)],
) -> Result<(Runs, Runs)> {
    let jobs = compare_jobs(ranges);
    let found = Mutex::new(Vec::with_capacity(jobs.len()));
    let buffers = || Ok((vec![0; PIECE as usize], vec![0; PIECE as usize]));
    on_threads(jobs.len(), buffers, |(before, now), job| {
        let (mut runs, mut zeros) = (Runs::new(), Runs::new());
        for (start, len) in &jobs[job] {
            for at in (*start..start + len).step_by(PIECE as usize) {
                let have = (start + len - at).min(PIECE) as usize;
                base.read_exact_at(&mut before[..have], at)
                    .context("reading the base")?;
                changed
                    .read_at(&mut now[..have], at)
                    .context("reading what changed")?;
                // The last page of a disk can be short.
                let pages = before[..have].chunks(PAGE as usize);
                let pages = pages.zip(now[..have].chunks(PAGE as usize));
                for (number, (was, is)) in pages.enumerate() {
                    let page = at + number as u64 * PAGE;
                    let known = ahead.and_then(|ahead| ahead.has(page, is));
                    if known.unwrap_or_else(|| was == is) {
                        continue;
                    }
                    let zero = is.iter().all(|byte| *byte == 0);
                    let list = if zero { &mut zeros } else { &mut runs };
                    add(list, page, is.len() as u64);
                }
            }
        }
        let mut found = found.lock().expect("no thread panicked with the list");
        found.push((job, runs, zeros));
        Ok(())
    })?;
    let mut found = found
        .into_inner()
        .expect("no thread panicked with the list");
    found.sort_unstable_by_key(|(job, ..)| *job);
    let (mut runs, mut zeros) = (Runs::new(), Runs::new());
    for (_, some_runs, some_zeros) in found {
        for (all, some) in [(&mut runs, some_runs), (&mut zeros, some_zeros)] {
            some.into_iter().for_each(|(at, len)| add(all, at, len));
        }
    }
    Ok((runs, zeros))
}

/// Pack what `changed` has at `places` into `out`. Threads pack the chunks by turns, and this one
/// writes them in order.
fn write_pack(
    mut out: File,
    base: &File,
    changed: &dyn Bytes,
    places: &Places,
    image_len: u64,
    id: &BaseId,
) -> Result<()> {
    let count = places.chunks();
    let mut head = Vec::with_capacity(HEADER + count * ENTRY);
    head.extend(PACK_MAGIC);
    head.extend(id);
    for number in [image_len, places.len, CHUNK, count as u64] {
        head.extend(number.to_le_bytes());
    }
    out.seek(SeekFrom::Start((HEADER + count * ENTRY) as u64))?;
    std::thread::scope(|scope| {
        let threads = threads_for(count);
        let packed: Vec<_> = (0..threads)
            .map(|first| {
                let (done, ready) = sync_channel(2);
                scope.spawn(move || {
                    let mut packer = Packer::new(base, changed, places);
                    for chunk in (first..count).step_by(threads) {
                        let frame = match &mut packer {
                            Ok(packer) => packer.pack(chunk),
                            Err(error) => Err(anyhow::anyhow!("{error:#}")),
                        };
                        // Nobody waits for more after an error.
                        let failed = frame.is_err();
                        if done.send(frame).is_err() || failed {
                            return;
                        }
                    }
                });
                ready
            })
            .collect();
        for chunk in 0..count {
            let frame = packed[chunk % threads].recv();
            let (frame, sha256) = frame.context("a thread ended early")??;
            let len = u32::try_from(frame.len()).context("a chunk that did not get smaller")?;
            out.write_all(&frame)?;
            head.extend(u64::from(len).to_le_bytes());
            head.extend(sha256);
        }
        anyhow::Ok(())
    })?;
    out.write_all_at(&head, 0)?;
    Ok(())
}

/// What a thread needs to pack chunks.
struct Packer<'a> {
    base: &'a File,
    changed: &'a dyn Bytes,
    places: &'a Places,
    zstd: CCtx<'static>,
    was: Vec<u8>,
    is: Vec<u8>,
}

impl<'a> Packer<'a> {
    fn new(base: &'a File, changed: &'a dyn Bytes, places: &'a Places) -> Result<Self> {
        let mut zstd = CCtx::try_create().context("no memory for zstd")?;
        for parameter in [
            CParameter::CompressionLevel(LEVEL),
            CParameter::WindowLog(WINDOW_LOG),
            // Finds the page's old bytes a whole chunk back, where the level's own search does not.
            CParameter::EnableLongDistanceMatching(true),
        ] {
            zstd.set_parameter(parameter).map_err(zstd_error)?;
        }
        Ok(Self {
            base,
            changed,
            places,
            zstd,
            was: vec![0; CHUNK as usize],
            is: vec![0; CHUNK as usize],
        })
    }

    /// The frame of a chunk, and the digest of what it unpacks to.
    fn pack(&mut self, chunk: usize) -> Result<(Vec<u8>, [u8; 32])> {
        let len = self.places.len_of(chunk);
        let (was, is) = (&mut self.was[..len], &mut self.is[..len]);
        self.places
            .read(chunk, self.base, was)
            .context("reading the base")?;
        self.places
            .read(chunk, self.changed, is)
            .context("reading what changed")?;
        // SAFETY: zstd reads the prefix in the next call only, and `was` is neither changed nor
        // dropped before that returns.
        let prefix: &'static [u8] = unsafe { std::slice::from_raw_parts(was.as_ptr(), was.len()) };
        self.zstd.ref_prefix(prefix).map_err(zstd_error)?;
        let mut frame = Vec::with_capacity(zstd_safe::compress_bound(len));
        self.zstd.compress2(&mut frame, is).map_err(zstd_error)?;
        Ok((frame, Sha256::digest(&*is).into()))
    }
}

/// Add the page of `more` bytes at `at` to a list of runs, which are in order and do not touch.
fn add(runs: &mut Runs, at: u64, more: u64) {
    match runs.last_mut() {
        Some((start, len)) if *start + *len == at => *len += more,
        _ => runs.push((at, more)),
    }
}

/// The place of the byte at `at` of the file, which `extent` has: the same in two files that share
/// it. None where that is not known.
///
/// Of a compressed extent only the start of the whole is known, and not which part of it a file
/// has at `at`. A disk and its base have the same part, since a guest's write makes a new extent
/// ([`with_known_places`] has the exception).
fn place(extent: &Extent, at: u64) -> Option<(bool, u64)> {
    let into = if extent.encoded { 0 } else { at - extent.start };
    (extent.physical != 0).then(|| (extent.encoded, extent.physical + into))
}

/// The extents with the place taken from each that may be another part of a compressed extent
/// than its start says. A deduplicator on the host can map a page to another part of the extent
/// that the page is in already. The file then has two parts of it that touch, which no write of
/// a guest leaves behind. Pages without a known place are read and compared.
fn with_known_places(extents: &[Extent]) -> Vec<Extent> {
    let mut known = extents.to_vec();
    for (at, two) in extents.windows(2).enumerate() {
        let touch = two[0].start + two[0].len == two[1].start;
        if touch && two.iter().all(|one| one.encoded) && two[0].physical == two[1].physical {
            known[at].physical = 0;
            known[at + 1].physical = 0;
        }
    }
    known
}

/// Start and end of each range of two files of `len` bytes that does not lie in the same blocks, in
/// order.
fn not_shared(base: &[Extent], disk: &[Extent], len: u64) -> Vec<(u64, u64)> {
    /// The first of `extents` that ends behind `at`, if `at` is in it, and up to where that holds.
    fn here<'a>(extents: &mut &'a [Extent], at: u64) -> (Option<&'a Extent>, u64) {
        while let [first, rest @ ..] = *extents {
            let end = first.start + first.len;
            if first.start > at {
                return (None, first.start);
            }
            if end > at {
                return (Some(first), end);
            }
            *extents = rest;
        }
        (None, u64::MAX)
    }
    let (base, disk) = (with_known_places(base), with_known_places(disk));
    let (mut base, mut disk) = (&base[..], &disk[..]);
    let mut apart = Vec::new();
    let mut at = 0;
    while at < len {
        let (was, was_to) = here(&mut base, at);
        let (is, is_to) = here(&mut disk, at);
        let end = was_to.min(is_to).min(len);
        let same = match (was, is) {
            (None, None) => true,
            (Some(was), Some(is)) => place(was, at).is_some_and(|was| Some(was) == place(is, at)),
            _ => false,
        };
        if !same {
            match apart.last_mut() {
                Some((_, last)) if *last == at => *last = end,
                _ => apart.push((at, end)),
            }
        }
        at = end;
    }
    apart
}

#[cfg(test)]
mod tests {
    use super::super::arrival::{table_of, PRESENT, WANTED};
    use super::super::disk::btrfs_tempdir;
    use super::*;
    use std::process::Command;

    const P: u64 = PAGE;
    const ID: BaseId = [7; 32];

    fn extent(start: u64, physical: u64, len: u64, encoded: bool) -> Extent {
        Extent {
            start: start * P,
            physical: physical * P,
            len: len * P,
            shared: true,
            encoded,
        }
    }

    /// A long range is compared by several threads, and what differs over the place where it was
    /// cut is one run.
    ///
    /// RED BEFORE THE FIX: a range was one job, however long it was.
    #[test]
    fn a_long_range_is_compared_in_parts() {
        let len = 4 * COMPARED + PAGE;
        let base = tempfile::tempfile().unwrap();
        base.set_len(len).unwrap();
        let changed = tempfile::tempfile().unwrap();
        changed.set_len(len).unwrap();
        let over_the_cut = (COMPARED - PAGE, 2 * PAGE);
        changed
            .write_all_at(&[7; 2 * PAGE as usize], over_the_cut.0)
            .unwrap();
        changed.write_all_at(&[7], len - 1).unwrap();

        let jobs = compare_jobs(&[(0, len)]);
        assert_eq!(jobs.len(), 5, "{jobs:?}");
        let (runs, zeros) = differences(&base, None, &changed, &[(0, len)]).unwrap();
        assert_eq!(runs, [over_the_cut, (len - PAGE, PAGE)]);
        assert!(zeros.is_empty(), "{zeros:?}");

        // Short ones share a job, as many as it may have.
        let short: Runs = (0..600).map(|number| (number * 2 * PAGE, PAGE)).collect();
        let jobs = compare_jobs(&short);
        assert_eq!(
            jobs.iter().map(Vec::len).collect::<Vec<_>>(),
            [256, 256, 88]
        );
        assert_eq!(jobs.concat(), short);
        assert!(compare_jobs(&[]).is_empty());
    }

    #[test]
    fn what_two_files_do_not_share_is_found_in_their_extents() {
        let pages = |base: &[Extent], disk: &[Extent]| -> Vec<_> {
            let apart = not_shared(base, disk, 16 * P);
            apart.iter().map(|(a, b)| (a / P, b / P)).collect()
        };
        let base = [extent(0, 100, 8, false), extent(10, 200, 4, false)];
        assert_eq!(pages(&base, &base), []);
        // Cut in two at another place, it is still the same data.
        let cut = [extent(0, 100, 3, false), extent(3, 103, 5, false), base[1]];
        assert_eq!(pages(&base, &cut), []);
        // Pages 2 and 3 are new, page 9 has data now, and pages 12 and 13 have none any more.
        let new = [
            extent(0, 100, 2, false),
            extent(2, 500, 2, false),
            extent(4, 104, 4, false),
            extent(9, 300, 1, false),
            extent(10, 200, 2, false),
        ];
        assert_eq!(pages(&base, &new), [(2, 4), (9, 10), (12, 14)]);
        // Of a compressed extent every part has the start of the whole.
        let packed = [extent(0, 100, 8, true)];
        let around = [
            extent(0, 100, 2, true),
            extent(2, 500, 1, true),
            extent(3, 100, 5, true),
        ];
        assert_eq!(pages(&packed, &around), [(2, 3)]);
        assert_eq!(pages(&packed, &[extent(0, 100, 8, false)]), [(0, 8)]);
        // A deduplicator gave page 2 the place of page 6 in the same extent, whose start is all
        // that is known of either. Neither it nor its neighbours are taken for the base's.
        let deduplicated = [
            extent(0, 100, 2, true),
            extent(2, 100, 1, true),
            extent(3, 100, 5, true),
        ];
        assert_eq!(pages(&packed, &deduplicated), [(0, 8)]);
        // A place that the filesystem does not know is no place two files share.
        let unknown = [extent(0, 0, 8, false)];
        assert_eq!(pages(&unknown, &unknown), [(0, 8)]);
    }

    /// A page of each kind, of what a VM had when the first part of its memory's overlay was written,
    /// and of what it has when it is paused. The second part has those that changed between the two and
    /// no other, and the two parts make the memory of the paused VM out of the base's.
    #[test]
    fn two_parts_of_the_memory_make_what_the_vm_had_last() {
        let dir = tempfile::tempdir().unwrap();
        // In the base, then, last. 0 is a page of zeros.
        let kinds: [[u8; 3]; 12] = [
            [1, 1, 1], // never changed
            [1, 2, 2], // still as in the first part
            [1, 2, 3],
            [1, 2, 1], // the base's again
            [1, 2, 0],
            [1, 0, 0],
            [1, 0, 3],
            [1, 0, 1],
            [1, 1, 2], // new since the first part
            [1, 1, 0],
            [0, 2, 0], // the base's again, which is zeros
            [0, 0, 2],
        ];
        let changed: Vec<u64> = vec![2, 3, 4, 6, 7, 8, 9, 10, 11];
        // Each kind three times, for runs that are longer than a page and for two that touch.
        let image = |when: usize| {
            let file = tempfile::tempfile().unwrap();
            let kinds = kinds.iter().flat_map(|kind| [kind[when]; 3]);
            let bytes: Vec<u8> = kinds.flat_map(|byte| [byte; P as usize]).collect();
            file.write_all_at(&bytes, 0).unwrap();
            (file, bytes)
        };
        let ((base, was), (then, _), (last, is)) = (image(0), image(1), image(2));
        let len = was.len() as u64;
        // The VM does not say that it has the pages which are as in the base now.
        let all = [(0, len)];
        let has: Runs = (0..36)
            .filter(|page| !matches!(page / 3, 3 | 7 | 10))
            .map(|page| (page * P, P))
            .collect();

        write(&base, &then, len, &all, &ID, dir.path(), AHEAD_NAME).unwrap();
        let ahead = Ahead::open(dir.path(), &base, &ID).unwrap();
        let (to, known) = (dir.path(), Some(&ahead));
        write_since(&base, known, &last, len, &has, &ID, to, SINCE_NAME).unwrap();

        let since = Overlay::open(dir.path(), SINCE_NAME).unwrap();
        let pages = union([since.runs.runs(), since.zeros.runs()]);
        let expected: Vec<_> = changed.iter().map(|kind| (kind * 3 * P, 3 * P)).collect();
        assert_eq!(pages, union([&expected]));

        let mine = Mutex::new((was, vec![0; 36]));
        let put = |at: u64, bytes: &[u8]| {
            let mut mine = mine.lock().unwrap();
            mine.0[at as usize..][..bytes.len()].copy_from_slice(bytes);
            for page in at / P..(at + bytes.len() as u64) / P {
                mine.1[page as usize] += 1;
            }
            Ok(())
        };
        let memory = MemoryOverlay::open(dir.path()).unwrap();
        memory.unpack(&base, put).unwrap();
        for (at, len) in memory.zeros() {
            put(at, &vec![0; len as usize]).unwrap();
        }
        let (mine, puts) = mine.into_inner().unwrap();
        assert!(mine == is, "the memory is not the paused VM's");
        // The kernel refuses to put a page in where there is one.
        assert!(puts.iter().all(|puts| *puts <= 1), "{puts:?}");

        // One part is not the memory, and a first part of another snapshot is not one.
        let refused = Ahead::open(dir.path(), &base, &[8; 32]).unwrap_err();
        assert!(refused.to_string().contains("on another snapshot"));
        for name in [AHEAD_NAME, SINCE_NAME] {
            let (list, aside) = (part(dir.path(), name, "runs"), dir.path().join("aside"));
            std::fs::rename(&list, &aside).unwrap();
            MemoryOverlay::open(dir.path()).unwrap_err();
            std::fs::rename(&aside, &list).unwrap();
        }
    }

    /// A base disk of 64 pages with a hole in the middle, and a copy of it that shares its blocks.
    fn disks(dir: &Path) -> (PathBuf, PathBuf) {
        let (base, disk) = (dir.join("base.raw"), dir.join("disk.raw"));
        let file = File::create_new(&base).unwrap();
        file.set_len(64 * P).unwrap();
        for page in (0..24).chain(40..64) {
            file.write_all_at(&[page as u8 + 1; P as usize], page * P)
                .unwrap();
        }
        copy(&base, &disk);
        (base, disk)
    }

    /// Bytes that zstd cannot shorten.
    fn noise(seed: u64, pages: u64) -> Vec<u8> {
        let blocks = 0..pages * P / 32;
        let digest = |block| Sha256::digest([seed, block].map(u64::to_le_bytes).concat());
        blocks.flat_map(digest).collect()
    }

    fn copy(from: &Path, to: &Path) {
        crate::storage::disk::reflink_file(from, to).expect("the store's files can share blocks");
    }

    #[test]
    fn a_disk_gets_what_another_changed_and_nothing_else() {
        let dir = btrfs_tempdir();
        let (base, disk) = disks(dir.path());
        let mine = dir.path().join("mine.raw");
        copy(&base, &mine);
        let file = File::options().write(true).open(&disk).unwrap();
        for (page, byte) in [(3, 200), (4, 201), (30, 202), (50, 0), (60, 61)] {
            file.write_all_at(&[byte; P as usize], page * P).unwrap();
        }
        // Page 8 is given back, as a guest's trim does.
        let status = Command::new("fallocate")
            .args(["--punch-hole", "--offset", &(8 * P).to_string()])
            .args(["--length", &P.to_string()])
            .arg(&disk)
            .status()
            .unwrap();
        assert!(status.success());
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let changed = write_disk(&base, &disk, &ID, &out, "disk").unwrap();
        // Page 60 was written again with the same bytes.
        let expected = Changed {
            data: 3 * P,
            zeros: 2 * P,
        };
        assert_eq!(changed, expected);
        assert_eq!(put_disk(&mine, &out, "disk").unwrap(), expected);
        assert_eq!(std::fs::read(&mine).unwrap(), std::fs::read(&disk).unwrap());
        assert_ne!(std::fs::read(&base).unwrap(), std::fs::read(&disk).unwrap());
        // Nothing is written over an overlay that is there.
        write_disk(&base, &disk, &ID, &out, "disk").unwrap_err();
    }

    /// What a VM deleted can be gigabytes, which would all go through the page cache.
    #[test]
    fn a_long_run_that_became_zeros_is_a_hole_in_the_disk() {
        let dir = btrfs_tempdir();
        let (base, disk) = (dir.path().join("base.raw"), dir.path().join("disk.raw"));
        std::fs::write(&base, noise(1, 96)).unwrap();
        copy(&base, &disk);
        let mine = dir.path().join("mine.raw");
        copy(&base, &mine);
        let file = File::options().write(true).open(&disk).unwrap();
        // One run of 31 pages, which is short, and one of 32.
        file.write_all_at(&[0; 31 * P as usize], 2 * P).unwrap();
        file.write_all_at(&[0; 32 * P as usize], 40 * P).unwrap();
        write_disk(&base, &disk, &ID, dir.path(), "disk").unwrap();
        put_disk(&mine, dir.path(), "disk").unwrap();
        assert_eq!(std::fs::read(&mine).unwrap(), std::fs::read(&disk).unwrap());
        let mine = File::open(&mine).unwrap();
        let hole = nix::unistd::lseek(&mine, 0, nix::unistd::Whence::SeekHole);
        assert_eq!(hole, Ok(40 * P as i64), "the first hole");
        let data = nix::unistd::lseek(&mine, 40 * P as i64, nix::unistd::Whence::SeekData);
        assert_eq!(data, Ok(72 * P as i64), "its end");
    }

    /// The image of a directory is as long as its file system, and so its last page can be short.
    #[test]
    fn a_disks_last_page_may_be_short() {
        const LEN: u64 = 2_060_545_246;
        const MIDDLE: u64 = LEN / 2 / P * P;
        const LAST: u64 = LEN / P * P;
        const SHORT: u64 = LEN - LAST;
        for (middle, last, expected) in [
            // As in the base.
            (6, 7, (0, 0)),
            (8, 9, (P + SHORT, 0)),
            (8, 0, (P, SHORT)),
        ] {
            let dir = btrfs_tempdir();
            let [base, disk, mine] = ["base", "disk", "mine"].map(|name| dir.path().join(name));
            let file = File::create_new(&base).unwrap();
            file.set_len(LEN).unwrap();
            for (at, len, byte) in [(0, P, 5), (MIDDLE, P, 6), (LAST, SHORT, 7)] {
                file.write_all_at(&vec![byte; len as usize], at).unwrap();
            }
            copy(&base, &disk);
            copy(&base, &mine);
            let file = File::options().write(true).open(&disk).unwrap();
            for (at, len, was, is) in [(MIDDLE, P, 6, middle), (LAST, SHORT, 7, last)] {
                if was != is {
                    file.write_all_at(&vec![is; len as usize], at).unwrap();
                }
            }
            let changed = write_disk(&base, &disk, &ID, dir.path(), "disk").unwrap();
            assert_eq!((changed.data, changed.zeros), expected);
            assert_eq!(put_disk(&mine, dir.path(), "disk").unwrap(), changed);
            let mine = File::open(&mine).unwrap();
            assert_eq!(mine.metadata().unwrap().len(), LEN);
            for (at, len, byte) in [(0, P, 5), (MIDDLE, P, middle), (LAST, SHORT, last)] {
                let mut bytes = vec![0xFF; len as usize];
                mine.read_exact_at(&mut bytes, at).unwrap();
                assert_eq!(bytes, vec![byte; len as usize], "at {at}");
            }
        }
    }

    #[test]
    fn a_disk_of_another_length_is_refused() {
        let dir = btrfs_tempdir();
        let (base, disk) = disks(dir.path());
        File::options()
            .write(true)
            .open(&disk)
            .unwrap()
            .set_len(65 * P)
            .unwrap();
        let error = write_disk(&base, &disk, &ID, dir.path(), "disk").unwrap_err();
        assert!(error.to_string().contains("bytes and"), "{error}");
    }

    /// A publication may write a small disk of the base anew, and then it shares nothing with that
    /// of a VM that still runs.
    #[test]
    fn a_disk_that_shares_no_block_with_the_bases_is_compared_whole() {
        let dir = btrfs_tempdir();
        let (base, disk) = disks(dir.path());
        let apart = dir.path().join("apart.raw");
        let mut bytes = std::fs::read(&disk).unwrap();
        bytes[5 * P as usize..6 * P as usize].fill(200);
        std::fs::write(&apart, bytes).unwrap();
        let changed = write_disk(&base, &apart, &ID, dir.path(), "disk").unwrap();
        assert_eq!((changed.data, changed.zeros), (P, 0));
    }

    #[test]
    fn a_digest_covers_every_byte_and_the_length() {
        let mut bytes = vec![0; 2 * DIGESTED + 1];
        let whole = digest(&bytes).unwrap();
        assert_ne!(digest(&bytes[1..]).unwrap(), whole);
        for at in [0, DIGESTED, 2 * DIGESTED] {
            bytes[at] = 1;
            assert_ne!(digest(&bytes).unwrap(), whole, "at {at}");
            bytes[at] = 0;
        }
        assert_eq!(digest(&bytes).unwrap(), whole);
    }

    /// A piece of the base's disk that arrives after the overlay was written would undo it.
    #[test]
    fn an_overlay_waits_for_the_pieces_of_a_disk_that_it_writes_into() {
        let dir = btrfs_tempdir();
        let (base, disk) = disks(dir.path());
        let changed = File::options().write(true).open(&disk).unwrap();
        changed.write_all_at(&[200; P as usize], 5 * P).unwrap();
        write_disk(&base, &disk, &ID, dir.path(), "disk").unwrap();
        // The overlay's page is in the second of four pieces, which is not there yet.
        let mine = dir.path().join("mine.raw");
        copy(&base, &mine);
        let file = File::options().write(true).open(&mine).unwrap();
        file.write_all_at(&vec![0; 4 * P as usize], 4 * P).unwrap();
        let words = [4 * P as u32, PRESENT, 0, 0, 0].map(u32::to_ne_bytes);
        let table = table_of(&mine);
        std::fs::write(&table, words.concat()).unwrap();
        let state = |piece: usize| std::fs::read(&table).unwrap()[4 * (piece + 1)];
        std::thread::scope(|scope| {
            let put = scope.spawn(|| put_disk(&mine, dir.path(), "disk"));
            while u32::from(state(1)) != WANTED {
                assert!(!put.is_finished(), "it did not wait");
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            let mut piece = vec![0; 4 * P as usize];
            File::open(&base)
                .unwrap()
                .read_exact_at(&mut piece, 4 * P)
                .unwrap();
            file.write_all_at(&piece, 4 * P).unwrap();
            let table = File::options().write(true).open(&table).unwrap();
            table.write_all_at(&PRESENT.to_ne_bytes(), 8).unwrap();
            put.join().unwrap().unwrap();
        });
        assert_eq!([state(2), state(3)], [0, 0], "nobody asked for these");
        assert_eq!(std::fs::read(&mine).unwrap(), std::fs::read(&disk).unwrap());
    }

    /// A pack says which snapshot it was made on, and a chunk that does not come out as it went
    /// in is an error before anything of it is put anywhere.
    #[test]
    fn a_damaged_pack_and_another_base_are_refused() {
        let dir = btrfs_tempdir();
        let [base, disk] = ["base", "disk"].map(|name| dir.path().join(name));
        let was = noise(1, 64);
        std::fs::write(&base, &was).unwrap();
        copy(&base, &disk);
        let changed = File::options().write(true).open(&disk).unwrap();
        // It packs well only because the base has a page like it.
        let mut page = was[3 * P as usize..][..P as usize].to_vec();
        page[100] ^= 9;
        changed.write_all_at(&page, 3 * P).unwrap();
        write_disk(&base, &disk, &ID, dir.path(), "disk").unwrap();
        let overlay = Overlay::open(dir.path(), "disk").unwrap();
        assert_eq!(overlay.base, ID);
        let unpack = |overlay: &Overlay, base: &Path| {
            let got = Mutex::new(Vec::new());
            let base = File::open(base).unwrap();
            let done = overlay.unpack(&base, |at, bytes| {
                got.lock().unwrap().push((at, bytes.to_vec()));
                Ok(())
            });
            done.map(|()| got.into_inner().unwrap())
        };
        assert_eq!(unpack(&overlay, &base).unwrap(), [(3 * P, page)]);
        let other = dir.path().join("other.raw");
        std::fs::write(&other, vec![1; 64 * P as usize]).unwrap();
        let refused = unpack(&overlay, &other).unwrap_err().to_string();
        assert!(
            refused.contains("the snapshot that it was made on"),
            "{refused}"
        );
        let path = part(dir.path(), "disk", "pack");
        let pack = std::fs::read(&path).unwrap();
        assert!(pack.len() < 300, "the pack has {} bytes", pack.len());
        // The packed bytes, the digest in the table, and the number of chunks.
        for (at, opens) in [
            (pack.len() - 1, true),
            (HEADER + 20, true),
            (HEADER - 8, false),
        ] {
            let mut bad = pack.clone();
            bad[at] ^= 1;
            std::fs::write(&path, bad).unwrap();
            let opened = Overlay::open(dir.path(), "disk");
            assert_eq!(opened.is_ok(), opens, "byte {at}");
            if let Ok(overlay) = opened {
                unpack(&overlay, &base).unwrap_err();
            }
        }
        std::fs::write(&path, &pack[..pack.len() - 1]).unwrap();
        Overlay::open(dir.path(), "disk").unwrap_err();
    }

    /// Runs that lie across chunks, and more chunks than one thread takes.
    #[test]
    fn many_chunks_unpack_to_what_was_packed() {
        const PAGES: u64 = 8 * CHUNK / P;
        let dir = btrfs_tempdir();
        let [base, disk, mine] = ["base", "disk", "mine"].map(|name| dir.path().join(name));
        std::fs::write(&base, noise(1, PAGES)).unwrap();
        copy(&base, &disk);
        copy(&base, &mine);
        let changed = noise(2, PAGES);
        let file = File::options().write(true).open(&disk).unwrap();
        for page in (0..PAGES).filter(|page| page % 7 != 0) {
            let bytes = &changed[(page * P) as usize..][..P as usize];
            file.write_all_at(bytes, page * P).unwrap();
        }
        let wrote = write_disk(&base, &disk, &ID, dir.path(), "disk").unwrap();
        assert!(wrote.data > 6 * CHUNK, "{wrote:?}");
        put_disk(&mine, dir.path(), "disk").unwrap();
        assert!(std::fs::read(&mine).unwrap() == std::fs::read(&disk).unwrap());
    }

    #[test]
    fn an_overlay_of_another_disk_is_refused() {
        let dir = btrfs_tempdir();
        let (base, disk) = disks(dir.path());
        write_disk(&base, &disk, &ID, dir.path(), "disk").unwrap();
        File::options()
            .write(true)
            .open(&disk)
            .unwrap()
            .set_len(65 * P)
            .unwrap();
        let error = put_disk(&disk, dir.path(), "disk").unwrap_err();
        assert!(error.to_string().contains("is of a disk of"), "{error}");
        // A disk that the overlay has nothing for is not taken for one that did not change.
        put_disk(&base, dir.path(), "disk-dir-0").unwrap_err();
    }
}
