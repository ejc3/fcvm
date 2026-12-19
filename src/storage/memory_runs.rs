//! The list of a memory image's data, for a snapshot whose memory is not on this host
//! (`snapshot import --memory-arrives`).
//!
//! It lies where the image would, as `memory.runs`: the bytes `FCVMRUN1`, the image's length,
//! then the offset and the length of each run of data, all as little-endian 64-bit numbers.
//! Runs are whole pages, in order, and do not touch. Every other page of the image is zeros.
//! A restore with `--memory-from` answers a page of a run only with bytes that arrived for it
//! (`crate::uffd::arriving`), so a list that lost a run would give the guest zeros for data:
//! whatever breaks a rule here is refused.
//!
//! A snapshot that brings an overlay (`super::overlay`) has the overlay's own `memory.runs` there.
//! It does not run without that overlay. An overlay also has such a list for each disk. A disk's
//! last page can be short, and the last run then ends where the disk does.

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};

/// The list's name in a snapshot's directory.
pub const MEMORY_RUNS_FILE: &str = "memory.runs";
/// A page of guest memory. Such a snapshot is not restored on huge pages.
pub const PAGE: u64 = 4096;
const MAGIC: &[u8; 8] = b"FCVMRUN1";
/// The header of a list in an overlay (`super::overlay`). A page that such a list does not
/// name is the held memory's, where in the list of an image it is zeros. So neither reader takes
/// the other's list.
const OVERLAY_MAGIC: &[u8; 8] = b"FCVMOVR1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryRuns {
    image_len: u64,
    /// Offset and length of each run, in order.
    runs: Vec<(u64, u64)>,
}

impl MemoryRuns {
    pub fn read(path: &Path) -> Result<Self> {
        Self::read_as(MAGIC, path)
    }

    /// Read the list that a snapshot has in place of its memory image, and whether it is one of an
    /// overlay. Then the snapshot is what changed in another one, and its disks are that one's.
    pub fn read_of_snapshot(path: &Path) -> Result<(Self, bool)> {
        let mut magic = [0; OVERLAY_MAGIC.len()];
        std::fs::File::open(path)
            .and_then(|mut file| file.read_exact(&mut magic))
            .with_context(|| format!("reading the header of {}", path.display()))?;
        let overlay = magic == *OVERLAY_MAGIC;
        let list = if overlay {
            Self::read_overlay(path)
        } else {
            Self::read(path)
        };
        Ok((list?, overlay))
    }

    /// Read one of an overlay's lists.
    pub fn read_overlay(path: &Path) -> Result<Self> {
        Self::read_as(OVERLAY_MAGIC, path)
    }

    fn read_as(magic: &[u8; 8], path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(magic, &bytes)
            .with_context(|| format!("{} is not a list of runs", path.display()))
    }

    fn parse(magic: &[u8; 8], bytes: &[u8]) -> Result<Self> {
        let rest = bytes.strip_prefix(magic).context("it has another header")?;
        let (words, []) = rest.as_chunks::<8>() else {
            bail!("it ends inside a number");
        };
        let mut words = words.iter().map(|word| u64::from_le_bytes(*word));
        let image_len = words.next().context("it has no image length")?;
        ensure!(
            image_len > 0 && (image_len.is_multiple_of(PAGE) || magic == OVERLAY_MAGIC),
            "an image of {image_len} bytes is not whole pages"
        );
        let mut runs = Vec::with_capacity(words.len() / 2);
        let mut end = None;
        while let Some(offset) = words.next() {
            let len = words.next().context("it ends inside a run")?;
            let whole = len.is_multiple_of(PAGE) || image_len.checked_sub(offset) == Some(len);
            ensure!(
                len > 0 && offset.is_multiple_of(PAGE) && whole,
                "the run of {len} bytes at {offset} is not whole pages"
            );
            ensure!(
                end.is_none_or(|end| offset > end),
                "the run at {offset} does not lie behind the one before it"
            );
            let last = offset.checked_add(len).filter(|last| *last <= image_len);
            end = Some(last.with_context(|| {
                format!("the run of {len} bytes at {offset} leaves the image of {image_len} bytes")
            })?);
            runs.push((offset, len));
        }
        Ok(Self { image_len, runs })
    }

    pub fn image_len(&self) -> u64 {
        self.image_len
    }

    pub fn runs(&self) -> &[(u64, u64)] {
        &self.runs
    }

    /// How many bytes of the image are data.
    pub fn data_len(&self) -> u64 {
        self.runs.iter().map(|(_, len)| len).sum()
    }

    /// Whether the `len` bytes at `offset` all lie in one run.
    pub fn covers(&self, offset: u64, len: u64) -> bool {
        let next = self.runs.partition_point(|(start, _)| *start <= offset);
        let Some((start, run)) = next.checked_sub(1).map(|index| self.runs[index]) else {
            return false;
        };
        // The run ends inside the image, so this difference does not wrap.
        (start + run)
            .checked_sub(offset)
            .is_some_and(|left| len <= left)
    }
}

/// The list of the snapshot whose memory image would be at `memory_path`, when its memory is
/// not on this host.
pub fn beside(memory_path: &Path) -> Option<PathBuf> {
    let list = memory_path.with_file_name(MEMORY_RUNS_FILE);
    (list.exists() && std::fs::symlink_metadata(memory_path).is_err()).then_some(list)
}

/// The bytes of a list, for tests and for whoever makes one.
#[cfg(test)]
pub(crate) fn list_of(image_len: u64, runs: &[(u64, u64)]) -> Vec<u8> {
    list_with(MAGIC, image_len, runs)
}

/// The bytes of one of an overlay's lists, whose runs are in order and do not touch.
pub(crate) fn overlay_list_of(image_len: u64, runs: &[(u64, u64)]) -> Vec<u8> {
    list_with(OVERLAY_MAGIC, image_len, runs)
}

fn list_with(magic: &[u8; 8], image_len: u64, runs: &[(u64, u64)]) -> Vec<u8> {
    let words = std::iter::once(image_len).chain(runs.iter().flat_map(|(at, len)| [*at, *len]));
    let mut bytes = magic.to_vec();
    bytes.extend(words.flat_map(u64::to_le_bytes));
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: u64 = PAGE;

    #[test]
    fn a_list_reads_back_and_says_what_it_covers() {
        let list = MemoryRuns::parse(MAGIC, &list_of(16 * P, &[(P, 2 * P), (4 * P, P)])).unwrap();
        assert_eq!((list.image_len(), list.data_len()), (16 * P, 3 * P));
        for (offset, len, covered) in [
            (P, 2 * P, true),
            (P + 100, 50, true),
            (3 * P - 1, 1, true),
            (3 * P - 1, 2, false),
            (0, 1, false),
            (3 * P, 1, false),
            (P, 4 * P, false),
            (4 * P, P, true),
            (5 * P, 1, false),
            (4 * P, u64::MAX, false),
        ] {
            assert_eq!(list.covers(offset, len), covered, "{len} at {offset}");
        }
        assert!(!MemoryRuns::parse(MAGIC, &list_of(P, &[]))
            .unwrap()
            .covers(0, 1));
    }

    /// A list that was cut short, or that lost or doubled a run, would answer data with zeros.
    #[test]
    fn a_list_that_breaks_a_rule_is_refused() {
        let whole = list_of(8 * P, &[(0, P), (2 * P, P)]);
        MemoryRuns::parse(MAGIC, &whole).unwrap();
        for cut in 1..=16 {
            assert!(
                MemoryRuns::parse(MAGIC, &whole[..whole.len() - cut]).is_err() == (cut != 16),
                "{cut} bytes cut"
            );
        }
        for (why, bytes) in [
            ("another header", b"FCVMRUN2\0\0\0\0\0\0\0\0".to_vec()),
            ("no length", MAGIC.to_vec()),
            ("no pages", list_of(0, &[])),
            ("half a page", list_of(P + 1, &[])),
            ("an empty run", list_of(8 * P, &[(0, 0)])),
            ("a run of half a page", list_of(8 * P, &[(0, P / 2)])),
            ("a run inside a page", list_of(8 * P, &[(1, P)])),
            ("two that touch", list_of(8 * P, &[(0, P), (P, P)])),
            ("two that overlap", list_of(8 * P, &[(0, 3 * P), (P, P)])),
            ("out of order", list_of(8 * P, &[(4 * P, P), (0, P)])),
            ("behind the end", list_of(8 * P, &[(7 * P, 2 * P)])),
            (
                "an end that wraps",
                list_of(8 * P, &[(P, 0u64.wrapping_sub(P))]),
            ),
        ] {
            assert!(MemoryRuns::parse(MAGIC, &bytes).is_err(), "{why}");
        }
    }

    /// A disk's last page may be short, and memory's is not.
    #[test]
    fn an_overlays_list_may_end_inside_the_last_page_and_nowhere_else() {
        let len = 4 * P + 100;
        for (runs, fits) in [
            (vec![], true),
            (vec![(P, P), (4 * P, 100)], true),
            (vec![(3 * P, P + 100)], true),
            (vec![(4 * P, 50)], false),
            (vec![(4 * P, P)], false),
            (vec![(P, 100)], false),
        ] {
            let read = MemoryRuns::parse(OVERLAY_MAGIC, &overlay_list_of(len, &runs));
            assert_eq!(read.is_ok(), fits, "{runs:?}: {read:?}");
        }
        assert!(MemoryRuns::parse(MAGIC, &list_of(len, &[])).is_err());
    }

    /// The header says whether a snapshot has its whole memory or only what changed.
    #[test]
    fn a_snapshots_list_says_whether_it_is_an_overlays() {
        let file = tempfile::NamedTempFile::new().unwrap();
        for (list, overlay) in [(list_of(P, &[]), false), (overlay_list_of(P, &[]), true)] {
            std::fs::write(file.path(), list).unwrap();
            let (runs, is) = MemoryRuns::read_of_snapshot(file.path()).unwrap();
            assert_eq!((runs.image_len(), is), (P, overlay));
        }
        std::fs::write(file.path(), "FCVMRUN2").unwrap();
        MemoryRuns::read_of_snapshot(file.path()).unwrap_err();
    }

    /// Every command that opens a snapshot's memory asks `ensure_memory_file_present` first.
    #[test]
    fn a_snapshot_without_its_memory_is_named_and_refused() {
        use crate::storage::disk::ensure_memory_file_present;
        let dir = tempfile::tempdir().unwrap();
        let memory = dir.path().join("memory.bin");
        ensure_memory_file_present(&memory, "s").unwrap();
        std::fs::write(dir.path().join(MEMORY_RUNS_FILE), list_of(P, &[])).unwrap();
        let error = ensure_memory_file_present(&memory, "s").unwrap_err();
        assert!(error.to_string().contains("--memory-from"), "{error}");
        std::fs::write(&memory, "an image").unwrap();
        ensure_memory_file_present(&memory, "s").unwrap();
        assert_eq!(beside(&memory), None);
    }
}
