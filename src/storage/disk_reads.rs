//! Which parts of its disks a clone uses, and in what order (`snapshot run
//! --record-disk-reads`).
//!
//! Every disk of the clone gets the table of a disk that is still arriving
//! ([`super::arrival`]), with every piece missing although the disk is whole. Firecracker then
//! asks for each piece at the first request that touches it, whether it reads or writes. A
//! thread here writes the piece down and says that it is present, so each piece costs the
//! guest one short wait, once. The page cache of the guest and of the host does not matter:
//! what is written down is what reached the block device.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use tracing::{info, warn};

use super::arrival::{table_of, PRESENT};

/// What Firecracker makes of a missing piece (0) when a request waits for it.
const WANTED: u32 = 3;
/// The piece size, that of the parts in which an archive is stored.
const PIECE: u32 = 4 << 20;
/// How often the tables are looked at: a table of 60 GiB is 60 KiB, read in a few microseconds.
const EVERY: Duration = Duration::from_micros(500);
/// At most this many pieces of one disk are written down, 32 GiB. A list is for what comes
/// first, and a guest that reads its whole disk has no order worth keeping.
const MOST: usize = 8192;

/// The link in a recorded clone's disk directory through which it has its image disk.
pub const IMAGE_LINK: &str = "image.raw";

/// Refuse the snapshot of a VM with its disks in `disks` when their reads are recorded.
/// Firecracker writes the path of [`IMAGE_LINK`] into the snapshot, and a restore finds nothing
/// there: the link is this VM's own.
pub fn ensure_not_recorded(disks: &Path) -> Result<()> {
    anyhow::ensure!(
        !disks.join(IMAGE_LINK).is_symlink(),
        "the disk reads of this VM are recorded (--record-disk-reads), so a restore of its \
         snapshot would not find its image disk; snapshot a VM that is not recorded"
    );
    Ok(())
}

/// A disk whose reads are recorded: the name an archive has for it, and where it is.
pub struct RecordedDisk {
    pub name: String,
    pub path: PathBuf,
}

struct Table {
    name: String,
    /// The disk's length, where its last piece ends.
    len: u64,
    words: memmap2::MmapRaw,
    listed: usize,
}

impl Table {
    fn create(disk: &RecordedDisk) -> Result<Self> {
        let path = table_of(&disk.path);
        let context = || format!("making the table {}", path.display());
        let len = std::fs::metadata(&disk.path)
            .with_context(|| format!("looking for the disk {}", disk.path.display()))?
            .len();
        let pieces = len.div_ceil(u64::from(PIECE));
        // A table that is there already belongs to whoever fills the disk.
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .with_context(context)?;
        file.write_all(&PIECE.to_ne_bytes()).with_context(context)?;
        file.set_len(4 * (pieces + 1)).with_context(context)?;
        // The mark says whose table this is, so that a refusal names the recording and not an
        // archive. The table, made first, says that the disk is this clone's to record.
        let mark = super::arrival::recording_mark_of(&disk.path);
        if let Err(error) = File::create(&mark) {
            let _ = std::fs::remove_file(&path);
            return Err(error).with_context(|| format!("making the mark {}", mark.display()));
        }
        let words = memmap2::MmapRaw::map_raw(&file).with_context(context)?;
        Ok(Self {
            name: disk.name.clone(),
            len,
            words,
            listed: 0,
        })
    }

    fn word(&self, index: usize) -> &AtomicU32 {
        assert!(4 * (index + 1) <= self.words.len());
        // SAFETY: the word is in the mapping (above), which starts at a page, so it is aligned.
        // Firecracker and this process access it as an atomic word alone.
        unsafe { AtomicU32::from_ptr(self.words.as_mut_ptr().cast::<u32>().add(index)) }
    }

    /// Give every piece that is asked for, and write down those that `list` has room for.
    fn answer(&mut self, now: u128, list: &mut impl Write) -> std::io::Result<()> {
        let mut written = Ok(());
        for piece in 0..self.words.len() / 4 - 1 {
            let word = self.word(piece + 1);
            if word.load(Ordering::Acquire) != WANTED {
                continue;
            }
            word.store(PRESENT, Ordering::Release);
            if self.listed == MOST {
                continue;
            }
            self.listed += 1;
            let offset = piece as u64 * u64::from(PIECE);
            let line = serde_json::json!({
                "disk": self.name,
                "offset": offset,
                "length": (self.len - offset).min(u64::from(PIECE)),
                "at_ms": now as u64,
            });
            // A list that cannot be written does not hold up the guest.
            written = written.and(writeln!(list, "{line}"));
        }
        written
    }
}

/// Writes down the pieces while it lives.
pub struct DiskReads {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl DiskReads {
    /// Give each disk its table, and write to the new file at `list` one line of JSON for each
    /// piece at its first use. No VMM has a disk open yet.
    pub fn start(list: &Path, disks: &[RecordedDisk]) -> Result<Self> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(list)
            .with_context(|| format!("making the list of disk reads {}", list.display()))?;
        let mut tables = disks
            .iter()
            .map(Table::create)
            .collect::<Result<Vec<_>>>()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("fcvm-disk-reads".to_string())
            .spawn(move || record(&mut file, &mut tables, &stopped))
            .context("starting the thread that records disk reads")?;
        info!(list = %list.display(), disks = disks.len(), "recording what the VM uses of its disks");
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for DiskReads {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() {
                warn!("the thread that records disk reads panicked");
            }
        }
    }
}

fn record(list: &mut File, tables: &mut [Table], stop: &AtomicBool) {
    let mut failed = false;
    while !stop.load(Ordering::Acquire) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis());
        for table in &mut *tables {
            if let Err(error) = table.answer(now, list) {
                if !std::mem::replace(&mut failed, true) {
                    warn!(%error, "the list of disk reads is incomplete");
                }
            }
        }
        std::thread::sleep(EVERY);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileExt;

    fn word(table: &File, piece: u64) -> u32 {
        let mut word = [0; 4];
        table.read_exact_at(&mut word, 4 * (piece + 1)).unwrap();
        u32::from_ne_bytes(word)
    }

    fn ask(table: &File, piece: u64) {
        table
            .write_all_at(&WANTED.to_ne_bytes(), 4 * (piece + 1))
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while word(table, piece) != PRESENT {
            assert!(std::time::Instant::now() < deadline, "piece {piece}");
            std::thread::sleep(EVERY);
        }
    }

    /// `snapshot create` of a recorded clone names the recording, not an archive (#2717), and
    /// a disk arriving from an archive is still named as one.
    #[test]
    fn the_refusal_says_which_kind_of_table_the_disk_has() {
        let dir = tempfile::tempdir().unwrap();
        let (recorded, arriving) = (dir.path().join("recorded"), dir.path().join("arriving"));
        for disk in [&recorded, &arriving] {
            File::create(disk)
                .unwrap()
                .set_len(2 * u64::from(PIECE))
                .unwrap();
        }
        let table = [PIECE, PRESENT, 0].map(u32::to_ne_bytes).concat();
        std::fs::write(table_of(&arriving), table).unwrap();
        let reads = DiskReads::start(
            &dir.path().join("list"),
            &[RecordedDisk {
                name: "snapshot/disk/disk.raw".to_string(),
                path: recorded.clone(),
            }],
        )
        .unwrap();
        let refusal = |disk: &Path| {
            crate::storage::arrival::ensure_whole(disk, "snapshot its VM")
                .unwrap_err()
                .to_string()
        };
        let said = refusal(&recorded);
        assert!(
            said.contains("--record-disk-reads")
                && said.contains("every piece")
                && !said.contains("archive"),
            "{said}"
        );
        let said = refusal(&arriving);
        assert!(
            said.contains("arriving from the archive") && !said.contains("--record-disk-reads"),
            "{said}"
        );
        drop(reads);
    }

    /// As Firecracker does it: open the table beside the disk, ask, and wait.
    #[test]
    fn each_piece_is_listed_once_in_the_order_of_its_first_use() {
        let dir = tempfile::tempdir().unwrap();
        let disk = |name: &str, len: u64| {
            let path = dir.path().join(name);
            File::create(&path).unwrap().set_len(len).unwrap();
            RecordedDisk {
                name: format!("snapshot/disk/{name}"),
                path,
            }
        };
        let piece = u64::from(PIECE);
        let disks = [disk("one", 3 * piece), disk("two", 2 * piece + 512)];
        let list = dir.path().join("list");
        let reads = DiskReads::start(&list, &disks).unwrap();
        let tables = [0, 1].map(|at: usize| {
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(table_of(&disks[at].path))
                .unwrap()
        });
        assert_eq!(tables[1].metadata().unwrap().len(), 4 * 4);
        assert!(crate::storage::arrival::is_incomplete(&disks[0].path).unwrap());
        ask(&tables[1], 2);
        ask(&tables[0], 1);
        ask(&tables[1], 0);
        assert_eq!(word(&tables[0], 0), 0, "nobody asked for it");
        drop(reads);

        let lines: Vec<serde_json::Value> = std::fs::read_to_string(&list)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let pieces: Vec<_> = lines
            .iter()
            .map(|line| {
                (
                    line["disk"].as_str().unwrap(),
                    line["offset"].as_u64().unwrap(),
                    line["length"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            pieces,
            [
                ("snapshot/disk/two", 2 * piece, 512),
                ("snapshot/disk/one", piece, piece),
                ("snapshot/disk/two", 0, piece),
            ]
        );
        let at = |line: usize| lines[line]["at_ms"].as_u64().unwrap();
        assert!(at(0) > 1_700_000_000_000 && at(0) <= at(1) && at(1) <= at(2));
    }

    /// Past the limit a piece is still given, and so is one that cannot be written down.
    #[test]
    fn the_guest_gets_its_pieces_when_the_list_is_full_or_broken() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("disk");
        let pieces = MOST as u64 + 2;
        File::create(&path)
            .unwrap()
            .set_len(pieces * u64::from(PIECE))
            .unwrap();
        let mut table = Table::create(&RecordedDisk {
            name: "disk".to_string(),
            path: path.clone(),
        })
        .unwrap();
        for piece in 0..MOST + 1 {
            table.word(piece + 1).store(WANTED, Ordering::Release);
        }
        let mut list = Vec::new();
        table.answer(1, &mut list).unwrap();
        assert_eq!(list.iter().filter(|byte| **byte == b'\n').count(), MOST);
        assert!((0..MOST + 1).all(|piece| table.word(piece + 1).load(Ordering::Acquire) == PRESENT));

        table.listed = 0;
        table.word(MOST + 2).store(WANTED, Ordering::Release);
        let mut full = File::create("/dev/full").unwrap();
        table.answer(1, &mut full).unwrap_err();
        assert!(!crate::storage::arrival::is_incomplete(&path).unwrap());
    }

    /// A disk that another process still fills has its table, and a list that is there is
    /// somebody's.
    #[test]
    fn a_table_or_a_list_that_exists_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let disk = RecordedDisk {
            name: "disk".to_string(),
            path: dir.path().join("disk"),
        };
        std::fs::write(&disk.path, "disk").unwrap();
        std::fs::write(table_of(&disk.path), "table").unwrap();
        let disks = [disk];
        let list = dir.path().join("list");
        assert!(DiskReads::start(&list, &disks).is_err());
        assert_eq!(std::fs::read(table_of(&disks[0].path)).unwrap(), b"table");
        std::fs::remove_file(table_of(&disks[0].path)).unwrap();
        std::fs::write(&list, "a list").unwrap();
        assert!(DiskReads::start(&list, &disks).is_err());
        assert_eq!(std::fs::read(&list).unwrap(), b"a list");
        assert!(!table_of(&disks[0].path).exists());
    }
}
