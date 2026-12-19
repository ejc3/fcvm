//! What a snapshot changed in the files of the snapshot it was made from: its overlay.
//!
//! An overlay is a directory with three files for each file it changes, named after that file.
//! `NAME.runs` says where the changed pages are and `NAME.data` has their bytes, in the same
//! order. `NAME.zero` says which pages became zeros. A page that neither list names is as it is
//! in the base. The memory is `memory` ([`crate::uffd::MemoryBase`] puts it into a VM), and a
//! disk has its file's name without the ending (`disk`, `disk-dir-0`).
//!
//! An overlay names every disk of its snapshot, with empty lists for one that did not change. So
//! a disk whose lists were lost is an error, and not a disk like the base's.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::ops::ControlFlow;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};

use super::arrival::ensure_whole;
use super::extents::{for_each_extent, Extent};
use super::memory_runs::{overlay_list_of, MemoryRuns, PAGE};

/// How much of a disk is read or written at a time.
const PIECE: u64 = 1 << 20;

/// The pages in which one file differs from the base's.
#[derive(Debug)]
pub struct Overlay {
    pub runs: MemoryRuns,
    /// The bytes of `runs`. None where that has no run, since nothing maps no bytes.
    pub data: Option<memmap2::Mmap>,
    pub zeros: MemoryRuns,
}

/// How many bytes an overlay has for one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Changed {
    pub data: u64,
    pub zeros: u64,
}

fn part(dir: &Path, name: &str, part: &str) -> PathBuf {
    dir.join(format!("{name}.{part}"))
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
        let path = part(dir, name, "data");
        let file = File::open(&path).with_context(|| format!("opening {}", path.display()))?;
        let len = file.metadata().context("reading its size")?.len();
        ensure!(
            len == runs.data_len(),
            "{} has {len} bytes, and its list of runs has {}",
            path.display(),
            runs.data_len()
        );
        let data = (len > 0)
            // SAFETY: the file is the caller's to keep as it is, like every file of a snapshot.
            .then(|| unsafe { memmap2::Mmap::map(&file) })
            .transpose()
            .with_context(|| format!("mapping {}", path.display()))?;
        Ok(Self { runs, data, zeros })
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
}

/// Write into the VM's own disk at `disk`, a copy of the base's, what the overlay in `dir` has
/// for the disk `name`. No VMM may have the disk open yet. It is refused while the disk lacks
/// pieces: a piece that arrives after the overlay's pages would put the base's back.
pub fn put_disk(disk: &Path, dir: &Path, name: &str) -> Result<Changed> {
    let overlay = Overlay::open(dir, name)?;
    ensure_whole(disk, "put the overlay on it")?;
    let file = File::options()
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
    let write = |bytes: &[u8], at| {
        file.write_all_at(bytes, at).with_context(|| {
            format!(
                "writing {} bytes at {at} of {}",
                bytes.len(),
                disk.display()
            )
        })
    };
    let mut data = overlay.data.as_deref().unwrap_or_default();
    for (at, len) in overlay.runs.runs() {
        let (run, rest) = data
            .split_at_checked(*len as usize)
            .context("the overlay's data ends early")?;
        write(run, *at)?;
        data = rest;
    }
    let nothing = vec![0; PIECE as usize];
    for (at, len) in overlay.zeros.runs() {
        for done in (0..*len).step_by(PIECE as usize) {
            write(&nothing[..(len - done).min(PIECE) as usize], at + done)?;
        }
    }
    Ok(overlay.changed())
}

/// Write to `dir` how the disk at `disk` differs from the disk `base` that it was made from as a
/// copy that shares its blocks.
///
/// Only the pages whose blocks the two no longer share are read. Those that hold the same bytes
/// again are left out. Two disks that share nothing are an error: `disk` was not made from
/// `base`, and reading both whole is not what the caller meant to ask for.
pub fn write_disk(base: &Path, disk: &Path, dir: &Path, name: &str) -> Result<Changed> {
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
    ensure!(
        of_base.is_empty() || apart.shared,
        "{} shares no block with {}, so it was not made from it",
        disk.display(),
        base.display()
    );

    let new = |of: &str| {
        let path = part(dir, name, of);
        File::create_new(&path).with_context(|| format!("making {}", path.display()))
    };
    let mut data = BufWriter::with_capacity(PIECE as usize, new("data")?);
    let (mut runs, mut zeros) = (Vec::new(), Vec::new());
    let (mut before, mut now) = (vec![0; PIECE as usize], vec![0; PIECE as usize]);
    for (start, end) in apart.ranges {
        for at in (start..end).step_by(PIECE as usize) {
            let len = (end - at).min(PIECE) as usize;
            base_file.read_exact_at(&mut before[..len], at)?;
            disk_file.read_exact_at(&mut now[..len], at)?;
            // The last page of a disk can be short.
            let pages = before[..len].chunks(PAGE as usize);
            let pages = pages.zip(now[..len].chunks(PAGE as usize));
            for (number, (was, is)) in pages.enumerate() {
                let at = at + number as u64 * PAGE;
                if was == is {
                    continue;
                }
                if is.iter().all(|byte| *byte == 0) {
                    add(&mut zeros, at, is.len() as u64);
                } else {
                    add(&mut runs, at, is.len() as u64);
                    data.write_all(is).context("writing the overlay's data")?;
                }
            }
        }
    }
    data.flush().context("writing the overlay's data")?;
    for (of, list) in [("runs", &runs), ("zero", &zeros)] {
        new(of)?
            .write_all(&overlay_list_of(len, list))
            .with_context(|| format!("writing the overlay's {name}.{of}"))?;
    }
    let bytes = |list: &[(u64, u64)]| list.iter().map(|(_, len)| len).sum();
    Ok(Changed {
        data: bytes(&runs),
        zeros: bytes(&zeros),
    })
}

/// Add the page of `more` bytes at `at` to a list of runs, which are in order and do not touch.
fn add(runs: &mut Vec<(u64, u64)>, at: u64, more: u64) {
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

struct Apart {
    /// Start and end of each range that the two do not share, in order.
    ranges: Vec<(u64, u64)>,
    /// Whether they share anything.
    shared: bool,
}

/// The ranges of two files of `len` bytes that do not lie in the same blocks.
fn not_shared(base: &[Extent], disk: &[Extent], len: u64) -> Apart {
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
    let mut apart = Apart {
        ranges: Vec::new(),
        shared: false,
    };
    let mut at = 0;
    while at < len {
        let (was, was_to) = here(&mut base, at);
        let (is, is_to) = here(&mut disk, at);
        let end = was_to.min(is_to).min(len);
        let same = match (was, is) {
            (None, None) => true,
            (Some(was), Some(is)) => {
                let same = place(was, at).is_some_and(|was| Some(was) == place(is, at));
                apart.shared |= same;
                same
            }
            _ => false,
        };
        if !same {
            match apart.ranges.last_mut() {
                Some((_, last)) if *last == at => *last = end,
                _ => apart.ranges.push((at, end)),
            }
        }
        at = end;
    }
    apart
}

#[cfg(test)]
mod tests {
    use super::super::disk::btrfs_tempdir;
    use super::*;
    use std::process::Command;

    const P: u64 = PAGE;

    fn extent(start: u64, physical: u64, len: u64, encoded: bool) -> Extent {
        Extent {
            start: start * P,
            physical: physical * P,
            len: len * P,
            shared: true,
            encoded,
        }
    }

    #[test]
    fn what_two_files_do_not_share_is_found_in_their_extents() {
        let pages = |base: &[Extent], disk: &[Extent]| {
            let apart = not_shared(base, disk, 16 * P);
            let ranges: Vec<_> = apart.ranges.iter().map(|(a, b)| (a / P, b / P)).collect();
            (ranges, apart.shared)
        };
        let base = [extent(0, 100, 8, false), extent(10, 200, 4, false)];
        assert_eq!(pages(&base, &base), (vec![], true));
        // Cut in two at another place, it is still the same data.
        let cut = [extent(0, 100, 3, false), extent(3, 103, 5, false), base[1]];
        assert_eq!(pages(&base, &cut), (vec![], true));
        // Pages 2 and 3 are new, page 9 has data now, and pages 12 and 13 have none any more.
        let new = [
            extent(0, 100, 2, false),
            extent(2, 500, 2, false),
            extent(4, 104, 4, false),
            extent(9, 300, 1, false),
            extent(10, 200, 2, false),
        ];
        assert_eq!(pages(&base, &new), (vec![(2, 4), (9, 10), (12, 14)], true));
        // Of a compressed extent every part has the start of the whole.
        let packed = [extent(0, 100, 8, true)];
        let around = [
            extent(0, 100, 2, true),
            extent(2, 500, 1, true),
            extent(3, 100, 5, true),
        ];
        assert_eq!(pages(&packed, &around), (vec![(2, 3)], true));
        assert_eq!(
            pages(&packed, &[extent(0, 100, 8, false)]),
            (vec![(0, 8)], false)
        );
        // A deduplicator gave page 2 the place of page 6 in the same extent, whose start is all
        // that is known of either. Neither it nor its neighbours are taken for the base's.
        let deduplicated = [
            extent(0, 100, 2, true),
            extent(2, 100, 1, true),
            extent(3, 100, 5, true),
        ];
        assert_eq!(pages(&packed, &deduplicated).0, [(0, 8)]);
        // A place that the filesystem does not know is no place two files share.
        let unknown = [extent(0, 0, 8, false)];
        assert_eq!(pages(&unknown, &unknown), (vec![(0, 8)], false));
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
        let changed = write_disk(&base, &disk, &out, "disk").unwrap();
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
        write_disk(&base, &disk, &out, "disk").unwrap_err();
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
            let changed = write_disk(&base, &disk, dir.path(), "disk").unwrap();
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
    fn a_disk_that_was_not_made_from_the_base_is_refused() {
        let dir = btrfs_tempdir();
        let (base, disk) = disks(dir.path());
        let other = dir.path().join("other.raw");
        std::fs::write(&other, std::fs::read(&disk).unwrap()).unwrap();
        let error = write_disk(&base, &other, dir.path(), "disk").unwrap_err();
        assert!(error.to_string().contains("shares no block"), "{error}");
        File::options()
            .write(true)
            .open(&disk)
            .unwrap()
            .set_len(65 * P)
            .unwrap();
        let error = write_disk(&base, &disk, dir.path(), "disk").unwrap_err();
        assert!(error.to_string().contains("bytes and"), "{error}");
    }

    /// A piece of the base's disk that arrives after the overlay was written would undo it.
    #[test]
    fn an_overlay_is_not_put_on_a_disk_that_still_arrives() {
        let dir = btrfs_tempdir();
        let (base, disk) = disks(dir.path());
        let changed = File::options().write(true).open(&disk).unwrap();
        changed.write_all_at(&[200; P as usize], 0).unwrap();
        write_disk(&base, &disk, dir.path(), "disk").unwrap();
        let mine = dir.path().join("mine.raw");
        copy(&base, &mine);
        let table = crate::storage::arrival::table_of(&mine);
        // One word of header, a piece that is here, and one that is missing.
        let words = [4u32 << 20, crate::storage::arrival::PRESENT, 0];
        std::fs::write(&table, words.map(u32::to_ne_bytes).concat()).unwrap();
        let error = put_disk(&mine, dir.path(), "disk").unwrap_err();
        assert!(error.to_string().contains("still arriving"), "{error}");
        assert_eq!(std::fs::read(&mine).unwrap(), std::fs::read(&base).unwrap());
        std::fs::remove_file(&table).unwrap();
        put_disk(&mine, dir.path(), "disk").unwrap();
        assert_eq!(std::fs::read(&mine).unwrap(), std::fs::read(&disk).unwrap());
    }

    #[test]
    fn an_overlay_of_another_disk_is_refused() {
        let dir = btrfs_tempdir();
        let (base, disk) = disks(dir.path());
        write_disk(&base, &disk, dir.path(), "disk").unwrap();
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
