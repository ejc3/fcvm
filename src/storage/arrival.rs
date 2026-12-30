//! A disk file that another process is still filling.
//!
//! Beside such a file, at its path with `.arriving` added, lies a table of 32-bit words in the
//! host's byte order: the piece size in bytes, then one state per piece. Firecracker's block
//! device waits for the pieces a request touches, so a VM can start on such a disk. The process
//! that fills it checks each piece before it stores [`PRESENT`]. It never removes the table: by
//! then the path can be another file's. A table in which every piece is present says that the
//! file is whole, and since when ([`digest_of_arrived`]).
//! The table may also be a link to one that lies in memory, where no store waits for the disk.
//! What fcvm does with the file until then:
//!
//! - a clone takes the file and its table (a copy would lack what arrives later);
//! - an overlay is written only into pieces that are present ([`Pieces::wait_for`]);
//! - nothing reads it whole, to hash or to sync it;
//! - a VM on it is not snapshotted, its snapshot is not exported, and no VM boots on it without
//!   a memory image ([`ensure_whole`]);
//! - it is one of a snapshot's disks or a storage image, no other file;
//! - an image disk in this state counts as one that this host does not have: whoever filled it
//!   may be gone. It is replaced under the lock of its image, and a restore holds that lock from
//!   its check of the disk until the VMM has it open. A guest that has the store through a FUSE map
//!   does not replace it ([`discard_incomplete`]).
//!
//! That lock is a flock, and it does not reach between a host and a guest that has the host's
//! image cache through a FUSE map, so both can give one image disk its name at once (#2820). Two
//! rules keep a table from passing for another disk's:
//!
//! - only a store's own machine names an image disk before it is whole. A guest waits until its
//!   disk is whole and gives it the name without a table ([`prepare_staged`], [`publish_staged`]).
//! - the table of an image disk is bound to it. It lies in a directory of its own beside the disk,
//!   `<disk>.arrival-<id>`, with a link of the disk, and `<disk>.arriving` is a relative link to
//!   it. A reader takes it for the disk's own only while that link of the disk is the file under
//!   the disk's name ([`table_state`]), and a disk with another's table counts as incomplete.

use std::fs::File;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{
    AtomicU32,
    Ordering::{AcqRel, Acquire},
};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use nix::fcntl::{posix_fadvise, PosixFadviseAdvice};
use tracing::{info, warn};

use crate::setup::storage::{store_fs, StoreFs};

/// The state of a piece that has arrived.
pub const PRESENT: u32 = 1;
/// The state of a piece that will not arrive.
const FAILED: u32 = 2;
/// The state of a piece that is missing and that somebody waits for.
pub const WANTED: u32 = 3;
/// How long a reader waits for the next piece, as Firecracker does, and how often it looks.
const PIECE_TIMEOUT: Duration = Duration::from_secs(60);
const PIECE_LOOK_EVERY: Duration = Duration::from_millis(5);

/// The table of the file at `path`, whether it has one or not.
pub fn table_of(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".arriving");
    PathBuf::from(name)
}

/// The mark beside a disk whose reads are recorded ([`super::disk_reads`]). Its table says
/// that every piece is missing although the disk has them all, until the guest uses each one,
/// so what [`ensure_whole`] refuses is a recording, not an arrival.
pub fn recording_mark_of(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".recorded");
    PathBuf::from(name)
}

/// Whether `path` is where the table of a file belongs.
pub fn is_table(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == "arriving")
}

/// The directory of a bound table ends its disk's name with this and an id.
const BOUND: &str = ".arrival-";
/// The table, and the link of its disk, in that directory.
const BOUND_TABLE: &str = "table";
const BOUND_DISK: &str = "disk";

/// What lies where the table of a file belongs.
#[derive(Debug, PartialEq, Eq)]
enum TableState {
    None,
    /// The file's own table, at this path.
    Own(PathBuf),
    /// A bound table whose disk is not the file there, or a bound table with no file.
    Foreign,
}

/// The name of the directory that the bound table at `target`, a link's target, lies in.
fn bound_dir(target: &Path) -> Option<&std::ffi::OsStr> {
    use std::path::Component::Normal;
    let mut parts = target.components();
    match (parts.next(), parts.next(), parts.next()) {
        (Some(Normal(dir)), Some(Normal(table)), None)
            if table == BOUND_TABLE && dir.to_str().is_some_and(|dir| dir.contains(BOUND)) =>
        {
            Some(dir)
        }
        _ => None,
    }
}

/// The bound directory that the table of the file at `path` names, if it is a bound one.
fn bound_dir_of(path: &Path) -> Option<PathBuf> {
    let target = std::fs::read_link(table_of(path)).ok()?;
    Some(path.with_file_name(bound_dir(&target)?))
}

/// Whose table lies beside the file at `path`. A table that is a file, or a link into memory, is
/// the file's own: only a store's own machine names one, under the lock of the image, or it lies
/// where no other machine writes (a snapshot's disks, an unpacked archive).
fn table_state(path: &Path) -> Result<TableState> {
    let table = table_of(path);
    let target = match std::fs::read_link(&table) {
        Ok(target) => target,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(TableState::None),
        Err(error) if error.raw_os_error() == Some(libc::EINVAL) => {
            return Ok(TableState::Own(table))
        }
        Err(error) => return Err(error).with_context(|| format!("reading {}", table.display())),
    };
    let Some(dir) = bound_dir(&target) else {
        return Ok(TableState::Own(table));
    };
    let pinned = path.with_file_name(dir).join(BOUND_DISK);
    let is_its = match (std::fs::metadata(path), std::fs::metadata(&pinned)) {
        (Ok(disk), Ok(pinned)) => disk.dev() == pinned.dev() && disk.ino() == pinned.ino(),
        _ => false,
    };
    Ok(if is_its {
        TableState::Own(table)
    } else {
        TableState::Foreign
    })
}

/// Why a disk with another disk's table is refused.
fn foreign_table(path: &Path, act: &str) -> String {
    format!(
        "the table beside the disk {} is another disk's: an import on another machine that shares \
         this store gave the image its disk at the same time. The machine that owns the store \
         replaces it when it launches or imports the image; {act} after that",
        path.display()
    )
}

/// Whether the file at `path` lacks pieces. One with another disk's table counts as one that does.
pub fn is_incomplete(path: &Path) -> Result<bool> {
    let table = match table_state(path)? {
        TableState::None => return Ok(false),
        TableState::Foreign => return Ok(true),
        TableState::Own(table) => table,
    };
    let words = match std::fs::read(&table) {
        Ok(words) => words,
        // A link whose table is gone, as one in memory is after a restart, says that the file was
        // arriving, and not that it is whole.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(std::fs::symlink_metadata(&table).is_ok())
        }
        Err(error) => return Err(error).with_context(|| format!("reading {}", table.display())),
    };
    Ok(words
        .chunks(4)
        .skip(1)
        .any(|word| word != PRESENT.to_ne_bytes()))
}

/// Whether the file at `path` is there and has all its pieces. It stays so: only a file that
/// lacks pieces is replaced.
pub fn is_whole(path: &Path) -> Result<bool> {
    is_whole_with(path, is_incomplete)
}

/// [`is_whole`] with the look at the table passed in, for the test.
fn is_whole_with(path: &Path, is_incomplete: impl Fn(&Path) -> Result<bool>) -> Result<bool> {
    // A replacement removes the file, then its table, and then links another file. So where the
    // same file is there before and after the look, the table was its own.
    let inode = || std::fs::metadata(path).ok().map(|found| found.ino());
    let before = inode();
    Ok(before.is_some() && !is_incomplete(path)? && inode() == before)
}

/// The table of a disk that may still be arriving, for a process that changes the disk itself.
pub struct Pieces {
    words: memmap2::MmapRaw,
    timeout: Duration,
}

impl Pieces {
    /// `None` for a file without a table, which is whole.
    pub fn of(path: &Path) -> Result<Option<Self>> {
        let table = match table_state(path)? {
            TableState::None => return Ok(None),
            TableState::Foreign => bail!(foreign_table(path, "write to it")),
            TableState::Own(table) => table,
        };
        let context = || format!("opening the table {}", table.display());
        let file = File::options()
            .read(true)
            .write(true)
            .open(&table)
            .with_context(context)?;
        let words = memmap2::MmapRaw::map_raw(&file).with_context(context)?;
        ensure!(words.len() >= 8, "the table {} is short", table.display());
        let pieces = Self {
            words,
            timeout: PIECE_TIMEOUT,
        };
        ensure!(
            pieces.word(0).load(Acquire) > 0,
            "the table {} has no piece size",
            table.display()
        );
        Ok(Some(pieces))
    }

    fn word(&self, index: usize) -> &AtomicU32 {
        assert!(4 * (index + 1) <= self.words.len());
        // SAFETY: the word is in the mapping (above), which starts at a page, so it is aligned.
        // The process that fills the disk and this one access it as an atomic word alone.
        unsafe { AtomicU32::from_ptr(self.words.as_mut_ptr().cast::<u32>().add(index)) }
    }

    /// Ask for the pieces that hold the bytes of `runs`, an offset and a length each, and wait
    /// until all of them are present. Nobody writes a present piece again, so the caller may.
    pub fn wait_for(&self, runs: impl Iterator<Item = (u64, u64)>) -> Result<()> {
        self.wait_for_unless(runs, || false)
    }

    /// [`Pieces::wait_for`], given up with an error once `stopped` says so.
    pub fn wait_for_unless(
        &self,
        runs: impl Iterator<Item = (u64, u64)>,
        stopped: impl Fn() -> bool,
    ) -> Result<()> {
        let size = u64::from(self.word(0).load(Acquire));
        let mut pieces: Vec<u64> = runs
            .flat_map(|(at, len)| at / size..(at + len).div_ceil(size))
            .collect();
        pieces.sort_unstable();
        pieces.dedup();
        if let Some(last) = pieces.last() {
            ensure!(
                last + 1 < self.words.len() as u64 / 4,
                "the table has no piece {last}"
            );
        }
        let state = |piece: u64| self.word(piece as usize + 1);
        for piece in &pieces {
            // Another state than 0 stays: the piece may have come meanwhile.
            let _ = state(*piece).compare_exchange(0, WANTED, AcqRel, Acquire);
        }
        let mut last = Instant::now();
        loop {
            ensure!(
                !stopped(),
                "interrupted while waiting for {} pieces of the disk",
                pieces.len()
            );
            let before = pieces.len();
            if let Some(piece) = pieces.iter().find(|it| state(**it).load(Acquire) == FAILED) {
                bail!("piece {piece} of the disk did not arrive");
            }
            pieces.retain(|piece| state(*piece).load(Acquire) != PRESENT);
            let Some(piece) = pieces.first() else {
                return Ok(());
            };
            if pieces.len() < before {
                last = Instant::now();
            }
            ensure!(
                last.elapsed() < self.timeout,
                "{} pieces of the disk are missing, piece {piece} among them, and none of them \
                 came in {} s",
                pieces.len(),
                self.timeout.as_secs()
            );
            std::thread::sleep(PIECE_LOOK_EVERY);
        }
    }
}

/// Refuse to `act` on the disk at `path` while it lacks pieces: whoever copies it, reads it as a
/// whole or gives it to a VMM that was not asked whether it waits gets zeros for them.
pub fn ensure_whole(path: &Path, act: &str) -> Result<()> {
    if is_whole(path)? {
        return Ok(());
    }
    if let Err(error) = std::fs::metadata(path) {
        // A clone took the disk while it was still arriving, and left its marker (#2775).
        let marker = super::disk::taken_marker_of(path);
        if error.kind() == std::io::ErrorKind::NotFound
            && std::fs::symlink_metadata(&marker).is_ok()
        {
            anyhow::bail!(super::disk::taken_disk_refusal(path, &marker, act));
        }
        return Err(error).with_context(|| format!("looking for the disk {}", path.display()));
    }
    if table_state(path)? == TableState::Foreign {
        anyhow::bail!(foreign_table(path, act));
    }
    if std::fs::symlink_metadata(recording_mark_of(path)).is_ok() {
        anyhow::bail!(
            "the reads of the disk {} are being recorded (--record-disk-reads), so it counts as \
             incomplete until the guest has used every piece of it; {act} once the guest has \
             used every piece of its disks, or use a clone started without --record-disk-reads",
            path.display()
        )
    }
    anyhow::bail!(
        "the disk {} is still arriving from the archive its snapshot came in; {act} once it is \
         whole",
        path.display()
    )
}

/// Refuse to `act` on the disk at `path` when the table beside it is another disk's.
pub fn ensure_own_table(path: &Path, act: &str) -> Result<()> {
    ensure!(
        table_state(path)? != TableState::Foreign,
        foreign_table(path, act)
    );
    Ok(())
}

/// The files in `dir` that lack pieces: a snapshot's disks, or a VM's.
pub fn incomplete_in(dir: &Path) -> Result<Vec<PathBuf>> {
    let context = || format!("reading {}", dir.display());
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(context)? {
        let table = entry.with_context(context)?.path();
        if is_table(&table) {
            let file = table.with_extension("");
            if is_incomplete(&file)? {
                found.push(file);
            }
        }
    }
    found.sort();
    Ok(found)
}

/// The disks of a snapshot or a VM that lack pieces: its root disk `root` and those beside it, and
/// `image`, its image disk, which lies in the image cache because other VMs can use it too.
pub fn incomplete_disks(root: &Path, image: Option<&Path>) -> Result<Vec<PathBuf>> {
    let mut found = incomplete_in(root.parent().context("a disk path has a directory")?)?;
    if let Some(image) = image {
        if is_incomplete(image)? {
            found.push(image.to_path_buf());
        }
    }
    Ok(found)
}

/// [`ensure_whole`] for every file in `dir`.
pub fn ensure_all_whole(dir: &Path, act: &str) -> Result<()> {
    incomplete_in(dir)?
        .iter()
        .try_for_each(|file| ensure_whole(file, act))
}

/// Take the arriving file at `from` to `to`, a path of the caller's own, and its table after
/// it. Of two that take it at the same time one gets the file and the other an error: while
/// the file is at `from`, so is its table, so nobody finds it there without one.
pub fn take(
    from: &Path,
    to: &Path,
    rename: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    rename(from, to)?;
    move_table(from, to, rename).map(drop)
}

/// Where [`declare`] keeps the digest of the file at `path`.
fn declared_at(path: &Path) -> PathBuf {
    let mut name = table_of(path).into_os_string();
    name.push(".sha256");
    PathBuf::from(name)
}

/// Record the digest that `file` will have when it is whole. The caller is about to give it the
/// name `path`, and moves its table there after this. Nobody can compute the digest before then.
/// The file's inode is recorded too, since the record stays when another file takes the path, and
/// so is the boot of the host ([`digest_of_arrived`]).
///
/// The record of an earlier import can be root's, which a rootless fcvm may replace but not write.
pub fn declare(path: &Path, digest: &str, file: &File) -> Result<()> {
    let at = declared_at(path);
    let inode = file.metadata()?.ino();
    let boot = crate::runtime_dir::Host::current()?.boot_id;
    let context = || format!("writing {}", at.display());
    let temp = crate::setup::StoreTemp::new(&at)?;
    std::fs::write(temp.path(), format!("{digest}\n{inode}\n{boot}\n")).with_context(context)?;
    temp.rename_into(&at).with_context(context)?;
    crate::setup::give_store_entry_to_invoker(&at);
    Ok(())
}

/// The digest that the file at `path`, which is still arriving, will have.
pub fn declared(path: &Path) -> Result<String> {
    let at = declared_at(path);
    let text = std::fs::read_to_string(&at).with_context(|| format!("reading {}", at.display()))?;
    Ok(text.lines().next().unwrap_or_default().to_string())
}

/// The digest of `file`, open from `path`, when it arrived here piece by piece and nothing has
/// written to it since: the digest that its archive gave it. Reading a disk of tens of GiB to
/// learn that again takes half a minute. `None` for every other file, whose bytes have to be
/// read.
///
/// The process that fills a file stores the last piece's state in the table after the file's
/// last byte, so only a file whose ctime is earlier than its table's mtime is surely unchanged
/// since. With the same time on both, a write may have come after that store within one tick of
/// the filesystem's clock. The file's own mtime would not do, because a copy can set that to any
/// time. The two times do not show a write that comes after the host's clock was set back; nothing
/// writes to an image disk once it is whole.
///
/// It holds until the host starts again. Nothing syncs the file, so after a crash of the host the
/// table can say that it is whole while the file lacks bytes.
pub fn digest_of_arrived(path: &Path, file: &File) -> Result<Option<String>> {
    // The table before the record: an import that replaces the file writes its record first.
    let Ok(table) = std::fs::metadata(table_of(path)) else {
        return Ok(None);
    };
    if is_incomplete(path)? {
        return Ok(None);
    }
    let Ok(text) = std::fs::read_to_string(declared_at(path)) else {
        return Ok(None);
    };
    let found = file
        .metadata()
        .with_context(|| format!("stat {}", path.display()))?;
    let mut lines = text.lines();
    let (digest, inode, boot) = (lines.next(), lines.next(), lines.next());
    let is_the_one = inode == Some(found.ino().to_string().as_str());
    let is_this_boot =
        crate::runtime_dir::Host::current().is_ok_and(|host| boot == Some(host.boot_id.as_str()));
    let is_unchanged = (found.ctime(), found.ctime_nsec()) < (table.mtime(), table.mtime_nsec());
    Ok(digest
        .filter(|_| is_the_one && is_this_boot && is_unchanged)
        .map(str::to_string))
}

/// Remove the file at `path` if it lacks pieces, and its table. Whether it did. For an image
/// disk the caller holds the lock of its image.
///
/// That lock does not reach from a guest to the host whose store it has through a FUSE map, and an
/// import on the host may be filling the file. The import gives the table its name before the file.
/// If a guest removes the table in between, the host's file passes for whole while it lacks
/// pieces. So on FUSE this fails, and the file waits for the host.
pub fn discard_incomplete(path: &Path) -> Result<bool> {
    let dir = path.parent().context("a disk path has a directory")?;
    discard_incomplete_on(store_fs(dir), path)
}

/// [`discard_incomplete`] with the filesystem of the file's directory.
fn discard_incomplete_on(fs: StoreFs, path: &Path) -> Result<bool> {
    if !is_incomplete(path)? {
        return Ok(false);
    }
    ensure!(
        fs != StoreFs::Fuse,
        "the disk {} is still arriving, or an import that was killed left it unfinished. Its store \
         is mounted from another machine, and only that machine can replace it: launch or import \
         the image there first",
        path.display()
    );
    // A table without its file is the state that a kill leaves here, and it is removed the
    // next time, with the directory of a bound one.
    let bound = bound_dir_of(path);
    for file in [path.to_path_buf(), table_of(path)] {
        match std::fs::remove_file(&file) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            removed => removed.with_context(|| format!("removing {}", file.display()))?,
        }
    }
    if let Some(dir) = bound {
        match std::fs::remove_dir_all(&dir) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            removed => removed.with_context(|| format!("removing {}", dir.display()))?,
        }
    }
    Ok(true)
}

/// How often [`drop_from_cache`] looks whether the disks have all their pieces.
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// After how long each it asks the kernel. A page that is not on the disk yet stays in the page
/// cache, and the kernel writes it within 30 s by itself.
const DROPS: [Duration; 4] = [
    Duration::ZERO,
    Duration::from_secs(10),
    Duration::from_secs(20),
    Duration::from_secs(40),
];

/// A disk that lacked pieces when it was found. It is open with its table, because a clone moves
/// both, and another import can put another disk and its table where an image disk was.
#[derive(Debug)]
pub struct ArrivingDisk {
    found_at: PathBuf,
    disk: File,
    table: File,
}

impl ArrivingDisk {
    fn open(path: PathBuf) -> Result<Self> {
        let open =
            |path: &Path| File::open(path).with_context(|| format!("opening {}", path.display()));
        let disk = open(&path)?;
        let TableState::Own(table) = table_state(&path)? else {
            bail!(foreign_table(&path, "use it"));
        };
        Ok(Self {
            disk,
            table: open(&table)?,
            found_at: path,
        })
    }

    /// How many pieces are there.
    fn present(&self) -> Result<usize> {
        let context = || format!("reading the table of {}", self.found_at.display());
        let len = self.table.metadata().with_context(context)?.len();
        let mut words = vec![0; usize::try_from(len)?];
        self.table
            .read_exact_at(&mut words, 0)
            .with_context(context)?;
        Ok(words
            .chunks(4)
            .skip(1)
            .filter(|word| *word == PRESENT.to_ne_bytes())
            .count())
    }

    /// Whether every piece is there. An error when one will not come.
    fn is_whole(&self) -> Result<bool> {
        let context = || format!("reading the table of {}", self.found_at.display());
        let len = self.table.metadata().with_context(context)?.len();
        let mut words = vec![0; usize::try_from(len)?];
        self.table
            .read_exact_at(&mut words, 0)
            .with_context(context)?;
        let has = |state: u32| {
            let state = state.to_ne_bytes();
            move |word: &[u8]| word == state
        };
        let mut states = words.chunks(4).skip(1);
        anyhow::ensure!(
            !states.clone().any(has(FAILED)),
            "a piece of the disk {} did not arrive",
            self.found_at.display()
        );
        Ok(states.all(has(PRESENT)))
    }
}

/// [`incomplete_disks`], open. The caller holds the locks of the snapshot and of the image, so
/// that nobody replaces a disk between its opening and that of its table.
pub fn open_incomplete_disks(root: &Path, image: Option<&Path>) -> Result<Vec<ArrivingDisk>> {
    incomplete_disks(root, image)?
        .into_iter()
        .map(ArrivingDisk::open)
        .collect()
}

/// Have the kernel drop `disks`, which are arriving for a VM, from its page cache once they have
/// all their pieces. Whoever filled them wrote all of each through the page cache, and the VM
/// reads a small part of it, which its guest then has in a page cache of its own.
///
/// It runs on a thread that ends with this process. A failure only leaves the pages where they
/// are, so it is logged.
pub fn drop_from_cache(disks: Vec<ArrivingDisk>) {
    if disks.is_empty() {
        return;
    }
    let started = std::thread::Builder::new()
        .name("fcvm-disk-cache".into())
        .spawn(move || {
            if let Err(error) = drop_once_whole(&disks, LOOK_EVERY, &DROPS) {
                warn!(error = %format!("{error:#}"), "arrived disks stay in the page cache");
            }
        });
    if let Err(error) = started {
        warn!(%error, "arrived disks stay in the page cache");
    }
}

fn drop_once_whole(disks: &[ArrivingDisk], every: Duration, drops: &[Duration]) -> Result<()> {
    for disk in disks {
        while !disk.is_whole()? {
            std::thread::sleep(every);
        }
    }
    for pause in drops {
        std::thread::sleep(*pause);
        for disk in disks {
            posix_fadvise(&disk.disk, 0, 0, PosixFadviseAdvice::POSIX_FADV_DONTNEED)
                .context("asking the kernel to drop a disk")?;
        }
    }
    info!(
        disks = disks.len(),
        "dropped the arrived disks from the page cache"
    );
    Ok(())
}

/// Make the image disk staged at `temp`, open as `file`, ready to be given its name in a store
/// on `fs`. A whole one is synced. Runs before the lock of its image is taken, so that a launch of
/// the image does not wait behind the flush of a disk.
pub(crate) fn prepare_staged(temp: &Path, file: &File, fs: StoreFs) -> Result<()> {
    prepare_staged_by(temp, file, fs, &|| std::thread::sleep(PIECE_LOOK_EVERY))
}

/// [`prepare_staged`] with what it does between two looks at the table, for the test.
///
/// A store mounted from another machine is not kept from the name by the lock, so there the disk
/// is given its name only once it is whole: this waits for its pieces, and fails when none has
/// come for as long as a VM would wait for one.
pub(crate) fn prepare_staged_by(
    temp: &Path,
    file: &File,
    fs: StoreFs,
    pause: &dyn Fn(),
) -> Result<()> {
    if fs == StoreFs::Fuse && is_incomplete(temp)? {
        let disk = ArrivingDisk::open(temp.to_path_buf())?;
        let started = Instant::now();
        let (mut present, mut last) = (disk.present()?, Instant::now());
        while !disk.is_whole()? {
            ensure!(
                last.elapsed() < PIECE_TIMEOUT,
                "no piece of the image disk {} came in {} s. On a store mounted from another \
                 machine an image disk is given its name only once it is whole",
                temp.display(),
                PIECE_TIMEOUT.as_secs()
            );
            pause();
            let now = disk.present()?;
            if now > present {
                (present, last) = (now, Instant::now());
            }
        }
        info!(
            disk = %temp.display(),
            waited_ms = started.elapsed().as_millis() as u64,
            "the image disk is whole; on a store mounted from another machine it is named only then"
        );
    }
    // A disk that is still arriving cannot survive a crash whole, synced or not.
    if !is_incomplete(temp)? {
        file.sync_all()
            .with_context(|| format!("syncing {}", temp.display()))?;
    }
    Ok(())
}

/// What [`publish_staged`] did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Publication {
    /// The staged disk has the name, and a table beside it when it is still `arriving`.
    Linked { arriving: bool },
    /// Another file had the name, and keeps it.
    NameTaken,
}

/// Give the image disk staged at `temp` (open as `file`, its table beside it while it is still
/// arriving) the name `dest` in a store on `fs`, unless a whole file has that name. `digest` is
/// the digest it will have once whole. The caller holds the lock of its image.
pub(crate) fn publish_staged(
    temp: &Path,
    file: &File,
    dest: &Path,
    digest: Option<&str>,
    fs: StoreFs,
    owners: &Path,
) -> Result<Publication> {
    publish_staged_by(temp, file, dest, digest, fs, owners, &|_| {})
}

/// What [`publish_staged_by`] is about to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Next {
    /// Give the table its name, if the disk is still arriving. Nothing has been named yet.
    Table,
    /// Link the disk.
    Disk,
}

/// [`publish_staged`] with what runs before each of its steps, for the test.
pub(crate) fn publish_staged_by(
    temp: &Path,
    file: &File,
    dest: &Path,
    digest: Option<&str>,
    fs: StoreFs,
    owners: &Path,
    next: &dyn Fn(Next),
) -> Result<Publication> {
    discard_incomplete_on(fs, dest)?;
    if std::fs::symlink_metadata(dest).is_ok() {
        return Ok(Publication::NameTaken);
    }
    next(Next::Table);
    let bound = if is_incomplete(temp)? {
        ensure!(
            fs != StoreFs::Fuse,
            "the image disk {} is still arriving, and on a store mounted from another machine it \
             is given its name only once it is whole",
            temp.display()
        );
        if let Some(digest) = digest {
            declare(dest, digest, file)?;
        }
        Some(Bound::place(temp, dest, owners)?)
    } else {
        // A table that says the staged disk is whole is nobody else's.
        match std::fs::remove_file(table_of(temp)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            removed => {
                removed.with_context(|| format!("removing the table of {}", temp.display()))?
            }
        }
        None
    };
    next(Next::Disk);
    let linked = std::fs::hard_link(temp, dest);
    let arriving = bound.is_some();
    match (linked, bound) {
        (Ok(()), bound) => {
            if let Some(bound) = bound {
                bound.keep();
            }
            Ok(Publication::Linked { arriving })
        }
        (Err(error), bound) => {
            // A guest gave its whole disk the name meanwhile, and it is kept.
            if let Some(bound) = bound {
                bound.withdraw()?;
            }
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                return Ok(Publication::NameTaken);
            }
            Err(error).with_context(|| format!("linking {} to {}", temp.display(), dest.display()))
        }
    }
}

/// The table of an image disk that is still arriving, bound to it ([`table_state`]).
struct Bound {
    dir: crate::setup::StoreTemp,
    link: PathBuf,
    target: PathBuf,
}

impl Bound {
    /// Move the table of `temp` into a directory of its own beside `dest`, with a link of `temp`,
    /// and give it the name of `dest`'s table. The directory is recorded, so a kill before the disk
    /// has its name leaves nothing of it.
    fn place(temp: &Path, dest: &Path, owners: &Path) -> Result<Self> {
        let name = dest
            .file_name()
            .and_then(|name| name.to_str())
            .with_context(|| format!("{} names no disk", dest.display()))?;
        let dir_name = format!("{name}{BOUND}{}", uuid::Uuid::new_v4().simple());
        let path = dest.with_file_name(&dir_name);
        let dir = crate::setup::StoreTemp::new_named_in(owners, &path)?;
        let context = || {
            format!(
                "binding the table of {} to it in {}",
                dest.display(),
                path.display()
            )
        };
        std::fs::create_dir(&path).with_context(context)?;
        crate::setup::give_store_entry_to_invoker(&path);
        std::fs::hard_link(temp, path.join(BOUND_DISK)).with_context(context)?;
        std::fs::rename(table_of(temp), path.join(BOUND_TABLE)).with_context(context)?;
        let (link, target) = (table_of(dest), Path::new(&dir_name).join(BOUND_TABLE));
        std::os::unix::fs::symlink(&target, &link)
            .with_context(|| format!("giving the table of {} its name", dest.display()))?;
        Ok(Self { dir, link, target })
    }

    /// The disk has its name: the directory stays as long as the disk's table does.
    fn keep(self) {
        self.dir.keep();
    }

    /// The disk did not get its name: remove its table's name and its directory. Only a store's
    /// own machine names a table here, under the lock of the image that the caller holds, so the
    /// name that still points here is this one's.
    fn withdraw(self) -> Result<()> {
        if std::fs::read_link(&self.link).is_ok_and(|target| target == self.target) {
            std::fs::remove_file(&self.link)
                .with_context(|| format!("removing {}", self.link.display()))?;
        }
        drop(self.dir);
        Ok(())
    }
}

/// Move the table of the file at `from` to where the table of `to` belongs, before the file
/// itself moves there: at a path that others look at, a file without its table would pass for a
/// whole one. Whether there was a table.
pub fn move_table(
    from: &Path,
    to: &Path,
    rename: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<bool> {
    match rename(&table_of(from), &table_of(to)) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where one writer of an image disk is: about to wait for its pieces, or about to do what
    /// [`Next`] says.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum At {
        Waiting,
        Next(Next),
    }

    /// The test's end of a writer that stops at each step until the test lets it go on.
    struct Stops {
        steps: std::sync::mpsc::Receiver<At>,
        go: std::sync::mpsc::Sender<()>,
    }

    /// The writer's end.
    struct Stop {
        steps: std::sync::mpsc::Sender<At>,
        go: std::sync::mpsc::Receiver<()>,
    }

    fn stops() -> (Stops, Stop) {
        let (steps, at) = std::sync::mpsc::channel();
        let (go, gone) = std::sync::mpsc::channel();
        (Stops { steps: at, go }, Stop { steps, go: gone })
    }

    impl Stops {
        /// The writer's next step, or `None` once it has finished.
        fn next(&self) -> Option<At> {
            self.steps.recv().ok()
        }

        fn go(&self) {
            let _ = self.go.send(());
        }
    }

    impl Stop {
        fn at(&self, at: At) {
            self.steps.send(at).unwrap();
            self.go.recv().unwrap();
        }
    }

    /// An image disk staged in `dir` for one writer, with its table: two pieces, the second
    /// missing. The table is held open, so its pieces can come wherever it has been moved.
    struct Staged {
        path: PathBuf,
        file: File,
        table: File,
    }

    impl Staged {
        fn new(dir: &Path, name: &str) -> Self {
            let path = dir.join(name);
            std::fs::write(&path, vec![7; 8192]).unwrap();
            write_table(&path, 8192, 0);
            Self {
                file: File::open(&path).unwrap(),
                table: File::options()
                    .read(true)
                    .write(true)
                    .open(table_of(&path))
                    .unwrap(),
                path,
            }
        }

        /// The last piece comes.
        fn fill(&self) {
            self.table.write_all_at(&PRESENT.to_ne_bytes(), 8).unwrap();
        }

        fn inode(&self) -> u64 {
            self.file.metadata().unwrap().ino()
        }

        /// One import of the image: the part before the lock of its image, then the part under it.
        fn import(
            &self,
            dest: &Path,
            fs: StoreFs,
            owners: &Path,
            stop: Stop,
        ) -> Result<Publication> {
            let waited = std::cell::Cell::new(false);
            prepare_staged_by(&self.path, &self.file, fs, &|| {
                if waited.replace(true) {
                    std::thread::sleep(Duration::from_millis(1));
                } else {
                    stop.at(At::Waiting);
                }
            })?;
            publish_staged_by(&self.path, &self.file, dest, None, fs, owners, &|next| {
                stop.at(At::Next(next))
            })
        }
    }

    /// Let a writer go on until it is about to link its disk (`true`) or has finished. A writer
    /// that waits for its pieces gets them.
    fn until_it_links(stops: &Stops, staged: &Staged) -> bool {
        loop {
            match stops.next() {
                None => return false,
                Some(At::Next(Next::Disk)) => return true,
                Some(At::Waiting) => staged.fill(),
                Some(At::Next(Next::Table)) => {}
            }
            stops.go();
        }
    }

    /// Let a writer finish.
    fn finish(stops: &Stops) {
        stops.go();
        while stops.next().is_some() {
            stops.go();
        }
    }

    /// Whether the disk at `dest`, which is one of `staged`, lacks pieces by its own table.
    fn truly_incomplete(dest: &Path, staged: &[&Staged]) -> bool {
        let at = std::fs::metadata(dest).unwrap().ino();
        let staged = staged.iter().find(|it| it.inode() == at).unwrap();
        let mut state = [0; 4];
        staged.table.read_exact_at(&mut state, 8).unwrap();
        state != PRESENT.to_ne_bytes()
    }

    /// #2820, the first case. A guest has the host's store through a FUSE map, and a flock does
    /// not reach between them, so the two imports of one image run at once. The host gives its
    /// table the name, then the guest, then the host links its disk. The guest's table said that
    /// every piece was there once its own disk was whole, beside the host's disk that lacked one,
    /// and a VM read zeros for it.
    #[test]
    fn a_guests_import_leaves_no_table_beside_the_hosts_disk() {
        let dir = tempfile::tempdir().unwrap();
        let owners = crate::reclaim::owner_dir_in(dir.path()).unwrap();
        let dest = dir.path().join("abc.storage-v2.img");
        let host = Staged::new(dir.path(), "host.tmp");
        let guest = Staged::new(dir.path(), "guest.tmp");
        let (hosted, guested) = std::thread::scope(|scope| {
            // Made here, so that a failed assertion drops the test's ends and the writers stop.
            let ((host_stops, host_stop), (guest_stops, guest_stop)) = (stops(), stops());
            let guested = scope.spawn(|| guest.import(&dest, StoreFs::Fuse, &owners, guest_stop));
            // The guest has found no disk under the name, or waits for its pieces.
            let first = guest_stops.next().unwrap();
            let hosted = scope.spawn(|| host.import(&dest, StoreFs::Other, &owners, host_stop));
            assert!(until_it_links(&host_stops, &host));
            if first == At::Waiting {
                guest.fill();
            }
            guest_stops.go();
            let guest_links = until_it_links(&guest_stops, &guest);
            finish(&host_stops);
            let hosted = hosted.join().unwrap();
            guest.fill();
            if guest_links {
                finish(&guest_stops);
            }
            (hosted, guested.join().unwrap())
        });
        assert!(hosted.is_ok(), "{hosted:?}");
        assert_eq!(
            is_incomplete(&dest).unwrap(),
            truly_incomplete(&dest, &[&host, &guest]),
            "the guest's {guested:?}"
        );
    }

    /// #2820, the first case the other way round: the guest gives its table the name, then the
    /// host, then the guest links its disk. The host could not link its own and failed, and the
    /// host's table beside the guest's whole disk said that it lacked a piece, so every launch
    /// refused it.
    #[test]
    fn a_hosts_import_leaves_no_table_beside_the_guests_disk() {
        let dir = tempfile::tempdir().unwrap();
        let owners = crate::reclaim::owner_dir_in(dir.path()).unwrap();
        let dest = dir.path().join("abc.storage-v2.img");
        let host = Staged::new(dir.path(), "host.tmp");
        let guest = Staged::new(dir.path(), "guest.tmp");
        let (hosted, guested) = std::thread::scope(|scope| {
            // Made here, so that a failed assertion drops the test's ends and the writers stop.
            let ((host_stops, host_stop), (guest_stops, guest_stop)) = (stops(), stops());
            let guested = scope.spawn(|| guest.import(&dest, StoreFs::Fuse, &owners, guest_stop));
            // The guest waits for its pieces, if it does, and finds no disk under the name.
            loop {
                match guest_stops.next() {
                    Some(At::Waiting) => guest.fill(),
                    Some(At::Next(Next::Table)) => break,
                    other => panic!("{other:?}"),
                }
                guest_stops.go();
            }
            let hosted = scope.spawn(|| host.import(&dest, StoreFs::Other, &owners, host_stop));
            assert_eq!(host_stops.next(), Some(At::Next(Next::Table)));
            guest_stops.go();
            assert_eq!(guest_stops.next(), Some(At::Next(Next::Disk)));
            host_stops.go();
            assert_eq!(host_stops.next(), Some(At::Next(Next::Disk)));
            finish(&guest_stops);
            let guested = guested.join().unwrap();
            finish(&host_stops);
            guest.fill();
            (hosted.join().unwrap(), guested)
        });
        assert!(guested.is_ok(), "{guested:?}");
        assert!(hosted.is_ok(), "{hosted:?}");
        assert_eq!(std::fs::metadata(&dest).unwrap().ino(), guest.inode());
        assert_eq!(
            is_incomplete(&dest).unwrap(),
            truly_incomplete(&dest, &[&host, &guest])
        );
    }

    /// A table bound to a disk is that disk's alone. Under the name of a disk that is another
    /// file, it says nothing, and the disk counts as one that lacks pieces until the store's own
    /// machine replaces it, with the table and its directory.
    #[test]
    fn a_bound_table_is_its_disks_only_while_the_disk_has_the_name() {
        let dir = tempfile::tempdir().unwrap();
        let owners = crate::reclaim::owner_dir_in(dir.path()).unwrap();
        let dest = dir.path().join("abc.storage-v2.img");
        let host = Staged::new(dir.path(), "host.tmp");
        let published =
            publish_staged(&host.path, &host.file, &dest, None, StoreFs::Other, &owners).unwrap();
        assert_eq!(published, Publication::Linked { arriving: true });
        assert!(std::fs::symlink_metadata(table_of(&dest))
            .unwrap()
            .is_symlink());
        assert_eq!(
            table_state(&dest).unwrap(),
            TableState::Own(table_of(&dest))
        );
        assert!(is_incomplete(&dest).unwrap());
        host.fill();
        assert!(is_whole(&dest).unwrap());

        // Another file takes the name, as a guest's rename once did.
        let other = dir.path().join("other");
        std::fs::write(&other, vec![7; 8192]).unwrap();
        std::fs::rename(&other, &dest).unwrap();
        assert_eq!(table_state(&dest).unwrap(), TableState::Foreign);
        assert!(is_incomplete(&dest).unwrap());
        for refused in [
            ensure_whole(&dest, "boot it").unwrap_err(),
            ensure_own_table(&dest, "restore it").unwrap_err(),
            Pieces::of(&dest).err().unwrap(),
        ] {
            assert!(refused.to_string().contains("another disk's"), "{refused}");
        }
        assert!(discard_incomplete_on(StoreFs::Fuse, &dest).is_err());
        assert!(discard_incomplete_on(StoreFs::Other, &dest).unwrap());
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left.len(), 2, "{left:?}");
    }

    #[test]
    fn a_file_is_incomplete_until_every_piece_is_present() {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join("disk.raw");
        let write = |states: &[u32]| {
            let words: Vec<u8> = std::iter::once(&(4u32 << 20))
                .chain(states)
                .flat_map(|word| word.to_ne_bytes())
                .collect();
            std::fs::write(table_of(&disk), words).unwrap();
        };
        assert!(!is_incomplete(&disk).unwrap());
        assert!(!is_whole(&disk).unwrap(), "no file is there");
        std::fs::write(&disk, "disk").unwrap();
        for (states, incomplete) in [
            (&[PRESENT, 0][..], true),
            (&[PRESENT, 2], true),
            (&[PRESENT, 3], true),
            (&[PRESENT, PRESENT], false),
        ] {
            write(states);
            assert_eq!(is_incomplete(&disk).unwrap(), incomplete, "{states:?}");
            assert_eq!(ensure_whole(&disk, "copy it").is_err(), incomplete);
        }
    }

    /// Whoever writes to a disk that still arrives waits for the pieces it writes into, and asks
    /// for those alone.
    #[test]
    fn a_writer_waits_for_its_own_pieces() {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join("disk.raw");
        std::fs::write(&disk, "disk").unwrap();
        assert!(Pieces::of(&disk).unwrap().is_none(), "it is whole");
        const SIZE: u32 = 4096;
        let states = [PRESENT, 0, 0, 0, 0];
        let words: Vec<u32> = std::iter::once(SIZE).chain(states).collect();
        let words: Vec<u8> = words.into_iter().flat_map(u32::to_ne_bytes).collect();
        std::fs::write(table_of(&disk), words).unwrap();
        let mut pieces = Pieces::of(&disk).unwrap().unwrap();
        let size = u64::from(SIZE);
        let of = |piece: usize| pieces.word(piece + 1);
        let fill = |pieces: &[usize], with: u32| {
            for piece in pieces {
                while of(*piece).load(Acquire) != WANTED {
                    std::thread::sleep(PIECE_LOOK_EVERY);
                }
                of(*piece).store(with, std::sync::atomic::Ordering::Release);
            }
        };
        std::thread::scope(|scope| {
            scope.spawn(|| fill(&[1, 3], PRESENT));
            let runs = [(0, size), (2 * size - 1, 1), (3 * size, 10)];
            pieces.wait_for(runs.into_iter()).unwrap();
        });
        assert_eq!(of(2).load(Acquire), 0, "nobody asked for piece 2");
        std::thread::scope(|scope| {
            scope.spawn(|| fill(&[2], FAILED));
            let refused = pieces.wait_for([(2 * size, size)].into_iter()).unwrap_err();
            assert!(refused.to_string().contains("piece 2"), "{refused}");
        });
        pieces.wait_for([(5 * size, 1)].into_iter()).unwrap_err();
        pieces.timeout = Duration::from_millis(50);
        let refused = pieces.wait_for([(4 * size, 1)].into_iter()).unwrap_err();
        assert!(refused.to_string().contains("piece 4"), "{refused}");
    }

    /// The process that fills a disk may keep the table in memory, with a link to it beside the
    /// disk, since a store to a page that is being written out waits for the disk.
    #[test]
    fn a_file_whose_table_is_behind_a_link_is_whole_only_while_the_table_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let (disk, moved) = (dir.path().join("disk.raw"), dir.path().join("moved.raw"));
        let table = dir.path().join("in-memory");
        let write = |state: u32| {
            std::fs::write(&table, [4u32 << 20, state].map(u32::to_ne_bytes).concat()).unwrap();
        };
        std::fs::write(&disk, "disk").unwrap();
        write(0);
        std::os::unix::fs::symlink(&table, table_of(&disk)).unwrap();
        take(&disk, &moved, |a, b| std::fs::rename(a, b)).unwrap();
        assert!(is_incomplete(&moved).unwrap());
        write(PRESENT);
        assert!(is_whole(&moved).unwrap());
        std::fs::remove_file(&table).unwrap();
        assert!(
            is_incomplete(&moved).unwrap(),
            "nobody can say what arrived"
        );
        assert!(discard_incomplete(&moved).unwrap());
        assert!(!moved.exists() && std::fs::symlink_metadata(table_of(&moved)).is_err());
    }

    /// A guest's lock does not keep the host from its store. A guest that removed the table of a
    /// disk which an import on the host had yet to link let that disk pass for whole.
    #[test]
    fn an_incomplete_file_on_fuse_is_left_to_the_machine_that_owns_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join("abc.storage-v2.img");
        std::fs::write(&disk, "pieces").unwrap();
        std::fs::write(table_of(&disk), [0u8; 8]).unwrap();
        let refused = discard_incomplete_on(StoreFs::Fuse, &disk).unwrap_err();
        let refused = refused.to_string();
        for part in [
            disk.to_str().unwrap(),
            "still arriving",
            "killed",
            "there first",
        ] {
            assert!(refused.contains(part), "{refused}");
        }
        assert!(disk.exists() && table_of(&disk).exists());
        assert!(discard_incomplete_on(StoreFs::Other, &disk).unwrap());
        assert!(!disk.exists() && !table_of(&disk).exists());
        // What is whole, or not there, is no reason to fail.
        assert!(!discard_incomplete_on(StoreFs::Fuse, &disk).unwrap());
    }

    /// An import under sudo leaves its record, which is root's. The invoker may
    /// replace a file in its own directory, but not write into one of root's.
    #[test]
    fn a_digest_is_declared_over_a_record_that_cannot_be_written() {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join("abc.storage-v2.img");
        std::fs::write(&disk, "pieces").unwrap();
        let file = File::open(&disk).unwrap();
        declare(&disk, "sha256:one", &file).unwrap();
        // Root may write into any file, so the test looks at which file it is, too.
        let of = |at: &Path| std::fs::metadata(at).unwrap().ino();
        let (at, kept) = (declared_at(&disk), dir.path().join("kept"));
        std::fs::hard_link(&at, &kept).unwrap();
        let mut mode = std::fs::metadata(&at).unwrap().permissions();
        mode.set_readonly(true);
        std::fs::set_permissions(&at, mode).unwrap();
        declare(&disk, "sha256:two", &file).unwrap();
        assert_eq!(declared(&disk).unwrap(), "sha256:two");
        assert_ne!(of(&at), of(&kept), "the old record was written into");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    /// The table of a disk of `len` bytes in two pieces, the second in `state`.
    fn write_table(disk: &Path, len: u64, state: u32) {
        let words = [(len / 2) as u32, PRESENT, state].map(u32::to_ne_bytes);
        std::fs::write(table_of(disk), words.concat()).unwrap();
    }

    /// The second piece's state, in the table that is there: a reader never finds it cut short.
    fn set_state(disk: &Path, state: u32) {
        let table = File::options().write(true).open(table_of(disk)).unwrap();
        table.write_all_at(&state.to_ne_bytes(), 8).unwrap();
    }

    /// By the time it is whole, a clone has moved the disk, and another one arrives at its path.
    #[test]
    fn a_disk_leaves_the_page_cache_once_it_has_all_its_pieces() {
        const LEN: u64 = 8 << 20;
        let dir = tempfile::tempdir_in(crate::uffd::warmup::testing::disk_dir()).unwrap();
        let (found_at, disk) = (dir.path().join("found"), dir.path().join("taken"));
        write_table(&found_at, LEN, 0);
        std::fs::write(&found_at, vec![7; LEN as usize]).unwrap();
        let disks = open_incomplete_disks(&found_at, None).unwrap();
        assert_eq!(disks.len(), 1);
        take(&found_at, &disk, |from, to| std::fs::rename(from, to)).unwrap();
        write_table(&found_at, LEN, 0);
        std::fs::write(&found_at, "another").unwrap();

        let file = File::open(&disk).unwrap();
        // SAFETY: nothing changes the file any more.
        let map = unsafe { memmap2::Mmap::map(&file) }.unwrap();
        let cached = || crate::uffd::warmup::testing::resident_pages(&map, 0, LEN);
        let tick = Duration::from_millis(5);
        let dropped = std::thread::spawn(move || drop_once_whole(&disks, tick, &[tick]));
        std::thread::sleep(Duration::from_millis(100));
        let pages = LEN / crate::uffd::warmup::host_page_size();
        assert_eq!(cached(), pages, "dropped before its last piece came");
        file.sync_all().unwrap();
        set_state(&disk, PRESENT);
        dropped.join().unwrap().unwrap();
        assert_eq!(cached(), 0);
    }

    #[test]
    fn a_disk_with_a_piece_that_failed_is_not_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join("disk");
        std::fs::write(&disk, "disk").unwrap();
        write_table(&disk, 8 << 20, 0);
        let disks = open_incomplete_disks(&disk, None).unwrap();
        write_table(&disk, 8 << 20, FAILED);
        let error = drop_once_whole(&disks, Duration::from_secs(600), &[]).unwrap_err();
        assert!(error.to_string().contains("did not arrive"), "{error}");
    }

    #[test]
    fn a_snapshots_arriving_disks_are_those_beside_its_root_disk_and_its_image_disk() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("snapshot/disk/disk.raw");
        let small = root.with_file_name("disk-dir-0.raw");
        let image = dir.path().join("cache/image.img");
        for disk in [&small, &image] {
            std::fs::create_dir_all(disk.parent().unwrap()).unwrap();
            std::fs::write(disk, "disk").unwrap();
            write_table(disk, 8 << 20, 0);
        }
        let found = |image| incomplete_disks(&root, image).unwrap();
        assert_eq!(found(None), std::slice::from_ref(&small));
        assert_eq!(found(Some(&image)), [small.clone(), image.clone()]);
        write_table(&image, 8 << 20, PRESENT);
        assert_eq!(found(Some(&image)), [small]);
    }

    /// A look at the table that falls between the two halves of a replacement finds none.
    #[test]
    fn a_file_that_is_replaced_meanwhile_does_not_pass_for_whole() {
        let dir = tempfile::tempdir().unwrap();
        let (disk, next) = (dir.path().join("disk"), dir.path().join("next"));
        std::fs::write(&disk, "abandoned").unwrap();
        std::fs::write(table_of(&disk), "table").unwrap();
        std::fs::write(&next, "arriving").unwrap();
        let whole = is_whole_with(&disk, |disk| {
            assert!(discard_incomplete(disk)?);
            let incomplete = is_incomplete(disk)?;
            assert!(!incomplete);
            std::fs::write(table_of(disk), "table").unwrap();
            std::fs::hard_link(&next, disk).unwrap();
            Ok(incomplete)
        });
        assert!(!whole.unwrap());
    }

    /// A second clone that comes between the two renames of the first gets nothing: a disk
    /// without its table would give its guest zeros for what has not arrived.
    #[test]
    fn of_two_that_take_an_arriving_file_one_gets_it() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("disk"), dir.path().join("first"));
        std::fs::write(&from, "disk").unwrap();
        std::fs::write(table_of(&from), "table").unwrap();
        let second = dir.path().join("second");
        let tried = std::cell::Cell::new(0);
        take(&from, &to, |a, b| {
            std::fs::rename(a, b)?;
            if tried.replace(tried.get() + 1) == 0 {
                take(&from, &second, |a, b| std::fs::rename(a, b)).unwrap_err();
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(tried.get(), 2);
        assert!(to.exists() && table_of(&to).exists());
        assert!(!second.exists() && !table_of(&second).exists());
    }

    #[test]
    fn one_disk_that_lacks_pieces_makes_its_directory_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let (root, small) = (
            dir.path().join("disk.raw"),
            dir.path().join("disk-dir-0.raw"),
        );
        for disk in [&root, &small] {
            std::fs::write(disk, "disk").unwrap();
        }
        let table = |state: u32| [4u32 << 20, state].map(u32::to_ne_bytes).concat();
        std::fs::write(table_of(&root), table(PRESENT)).unwrap();
        ensure_all_whole(dir.path(), "copy them").unwrap();
        std::fs::write(table_of(&small), table(0)).unwrap();
        assert_eq!(
            incomplete_in(dir.path()).unwrap(),
            std::slice::from_ref(&small)
        );
        let refused = ensure_all_whole(dir.path(), "copy them").unwrap_err();
        assert!(refused.to_string().contains("disk-dir-0.raw"), "{refused}");
        incomplete_in(&dir.path().join("none")).unwrap_err();
    }

    #[test]
    fn a_table_moves_to_the_new_path_of_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("a"), dir.path().join("b"));
        assert!(!move_table(&from, &to, |a, b| std::fs::rename(a, b)).unwrap());
        std::fs::write(table_of(&from), "table").unwrap();
        assert!(move_table(&from, &to, |a, b| std::fs::rename(a, b)).unwrap());
        assert_eq!(std::fs::read(table_of(&to)).unwrap(), b"table");
        assert!(!table_of(&from).exists());
    }
}
