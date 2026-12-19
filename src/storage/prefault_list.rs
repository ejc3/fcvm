//! Which pages of a snapshot's memory a VM of it used, for the next VM to have them before it runs.
//!
//! A VM on held memory (`snapshot run --memory-base`) takes each of the base's pages on its own, at
//! its first touch: a fault to map it, and a copy when the guest writes it. The list says which
//! pages those were in one VM that did the work. Firecracker puts them in before the next VM runs
//! (`prefault_list_path` of `PUT /snapshot/load`): it asks the kernel for a private copy of each page
//! that was written, so no page's bytes ever come from the list. A wrong list costs time and memory.
//!
//! The list is [`FILE`] in the snapshot's directory: [`MAGIC`], the SHA-256 of the snapshot's
//! `vmstate.bin` ([`BaseId`]), the number of entries, and for each entry its offset in the memory
//! image and its length. All numbers are 64 bits, little-endian. The lowest bit of an offset says
//! that the pages were only read. The entries are in order, and none overlaps the next.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};

use super::guest_memory::GuestMemory;
use super::memory_runs::PAGE;
use super::overlay::{base_id, differences, BaseId};
use super::snapshot::SNAPSHOT_VMSTATE_FILE;

pub const FILE: &str = "memory.bin.prefault";
const MAGIC: [u8; 8] = *b"FCVMPFL1";
const HEADER: usize = 48;
const ENTRY: usize = 16;
/// The mark of pages that were only read.
const READ: u64 = 1;
/// The part of a VM's memory that Firecracker copies at most: one in this many.
pub const MOST_WRITTEN: u64 = 4;

/// The file in a VM's runtime directory in which the VM's memory server says where the memory is in the
/// Firecracker process `vmm`. A guest that reboots gets a new process, with other memory.
pub fn map_file(vmm: u32) -> String {
    format!("memory.{vmm}.map")
}

/// Pages of the memory image: where they are, how many bytes, and whether the VM wrote them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    at: u64,
    len: u64,
    written: bool,
}

/// What a VM used of the memory it was made from, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Used {
    pub read: u64,
    pub written: u64,
    pub entries: usize,
}

/// Write to the snapshot's directory `dir` which pages of its memory image `base` the VM with this
/// `memory` used so far. The caller holds the snapshot's lock.
///
/// The VM may run meanwhile. A page that it has and that is as in the image was read. One that
/// differs was written. A page that was written with the same bytes counts as read.
pub fn record(dir: &Path, base: &File, memory: &GuestMemory) -> Result<Used> {
    let used = memory.present()?;
    let (data, zeros) = differences(base, memory, &used)?;
    let entries = entries(&used, data, zeros);
    let bytes = |written| {
        let these = entries.iter().filter(|entry| entry.written == written);
        these.map(|entry| entry.len).sum()
    };
    let (read, written) = (bytes(false), bytes(true));
    ensure!(
        written <= memory.len() / MOST_WRITTEN,
        "the VM wrote {written} of its {} bytes of memory, more than 1/{MOST_WRITTEN}, and a list of \
         them would make each VM that much bigger",
        memory.len()
    );
    let id = base_id(&dir.join(SNAPSHOT_VMSTATE_FILE))?;
    let new = dir.join(format!("{FILE}.{}.tmp", uuid::Uuid::new_v4()));
    let install = || -> Result<()> {
        let mut file = File::create_new(&new)?;
        file.write_all(&bytes_of(&id, &entries))?;
        file.sync_all()?;
        Ok(std::fs::rename(&new, dir.join(FILE))?)
    };
    install()
        .inspect_err(|_| drop(std::fs::remove_file(&new)))
        .with_context(|| format!("writing {}", dir.join(FILE).display()))?;
    Ok(Used {
        read,
        written,
        entries: entries.len(),
    })
}

/// The runs `used`, cut where a page was written: one of `data` or of `zeros`, which lie in them.
fn entries(used: &[(u64, u64)], data: Vec<(u64, u64)>, zeros: Vec<(u64, u64)>) -> Vec<Entry> {
    let mut written = [data, zeros].concat();
    written.sort_unstable();
    let mut written = written.into_iter().peekable();
    let mut entries: Vec<Entry> = Vec::new();
    let mut add = |at, len, written| match entries.last_mut() {
        _ if len == 0 => {}
        Some(last) if last.at + last.len == at && last.written == written => last.len += len,
        _ => entries.push(Entry { at, len, written }),
    };
    // `used` is cut at the ends of memory regions and of the blocks that threads looked at. A
    // written run is not, so it can go over such a cut.
    let mut whole: Vec<(u64, u64)> = Vec::new();
    for (start, len) in used {
        match whole.last_mut() {
            Some((from, before)) if *from + *before == *start => *before += len,
            _ => whole.push((*start, *len)),
        }
    }
    for (start, len) in whole {
        let (mut at, end) = (start, start + len);
        while let Some((from, len)) = written.next_if(|(from, _)| *from < end) {
            add(at, from - at, false);
            add(from, len, true);
            at = from + len;
        }
        add(at, end - at, false);
    }
    entries
}

fn bytes_of(id: &BaseId, entries: &[Entry]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(HEADER + ENTRY * entries.len());
    bytes.extend(MAGIC);
    bytes.extend(id);
    bytes.extend((entries.len() as u64).to_le_bytes());
    for entry in entries {
        let mark = if entry.written { 0 } else { READ };
        bytes.extend((entry.at | mark).to_le_bytes());
        bytes.extend(entry.len.to_le_bytes());
    }
    bytes
}

/// The list in the directory `dir` of a snapshot with `memory` bytes of memory, if it has one. An error
/// when it is of another snapshot, was cut short, or has more entries than the memory has pages. The
/// caller holds the snapshot's lock.
pub fn find(dir: &Path, memory: u64) -> Result<Option<PathBuf>> {
    let path = dir.join(FILE);
    let mut file = match File::open(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        file => file.with_context(|| format!("opening {}", path.display()))?,
    };
    let mut header = [0; HEADER];
    file.read_exact(&mut header)
        .context("reading the list's header")?;
    ensure!(header[..8] == MAGIC, "it is no list of a VM's pages");
    ensure!(
        header[8..40] == base_id(&dir.join(SNAPSHOT_VMSTATE_FILE))?,
        "it is of another snapshot"
    );
    let count = u64::from_le_bytes(header[40..].try_into().expect("8 bytes"));
    let len = file.metadata().context("reading its size")?.len();
    ensure!(
        count.checked_mul(ENTRY as u64) == Some(len - HEADER as u64),
        "it has {len} bytes and says {count} entries"
    );
    ensure!(
        count <= memory / PAGE,
        "it has {count} entries for {memory} bytes of memory"
    );
    Ok(Some(path))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::FileExt;

    use super::*;
    use crate::storage::guest_memory::VmmMemory;

    const P: u64 = 4096;

    /// A snapshot of 64 pages, page 5 of them zeros, and the memory of a VM of it: memory of this
    /// process, which has a page once [`touch`] brought it, as a memory server does.
    fn a_vm() -> (tempfile::TempDir, File, memmap2::MmapMut) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(SNAPSHOT_VMSTATE_FILE), "a state").unwrap();
        let mut image = vec![7; 64 * P as usize];
        image[5 * P as usize..6 * P as usize].fill(0);
        let path = dir.path().join("memory.bin");
        std::fs::write(&path, image).unwrap();
        let base = File::open(path).unwrap();
        let memory = memmap2::MmapOptions::new().len(64 * P as usize).map_anon();
        (dir, base, memory.unwrap())
    }

    fn touch(memory: &mut memmap2::MmapMut, base: &File, page: u64) {
        let page_of_vm = &mut memory[(page * P) as usize..][..P as usize];
        base.read_exact_at(page_of_vm, page * P).unwrap();
    }

    /// The memory is in two regions, as that of a VM with more than 3 GiB is.
    fn memory_of(dir: &Path, map: &memmap2::MmapMut) -> GuestMemory {
        let at = dir.join(map_file(std::process::id()));
        let half = map.len() / 2;
        let region = |offset: usize| {
            serde_json::json!({
                "base_host_virt_addr": (map.as_ptr() as usize + offset) as u64,
                "size": half,
                "offset": offset,
                "page_size": P,
            })
        };
        let regions = serde_json::json!([region(0), region(half)]);
        std::fs::write(&at, regions.to_string()).unwrap();
        GuestMemory::open(VmmMemory::open(std::process::id()).unwrap(), &at).unwrap()
    }

    fn find(dir: &Path) -> Result<Option<PathBuf>> {
        super::find(dir, 64 * P)
    }

    /// The entries of the list in `dir`, as Firecracker reads them.
    fn listed(dir: &Path) -> Vec<Entry> {
        let bytes = std::fs::read(find(dir).unwrap().expect("a list")).unwrap();
        let (words, rest) = bytes[HEADER..].as_chunks::<8>();
        assert!(rest.is_empty());
        let words: Vec<_> = words.iter().map(|word| u64::from_le_bytes(*word)).collect();
        words
            .chunks(2)
            .map(|entry| Entry {
                at: entry[0] & !READ,
                len: entry[1],
                written: entry[0] & READ == 0,
            })
            .collect()
    }

    #[test]
    fn a_list_says_which_pages_a_vm_read_and_which_it_wrote() {
        let (dir, base, mut memory) = a_vm();
        let dir = dir.path();
        assert_eq!(find(dir).unwrap(), None);
        let page = |number: u64| (number * P) as usize;
        for page in [2, 3, 4, 5, 9, 10, 30, 31, 32, 63] {
            touch(&mut memory, &base, page);
        }
        // Page 4 becomes zeros.
        memory[page(3)] = 1;
        memory[page(4)..page(5)].fill(0);
        memory[page(10)] = 1;
        // The second region begins at page 32, and nothing after that page is the VM's.
        memory[page(31)] = 1;
        memory[page(32)] = 1;
        memory[page(63)] = 1;

        let used = record(dir, &base, &memory_of(dir, &memory)).unwrap();

        let entry = |page: u64, pages: u64, written| Entry {
            at: page * P,
            len: pages * P,
            written,
        };
        let expected = [
            entry(2, 1, false),
            entry(3, 2, true),
            entry(5, 1, false),
            entry(9, 1, false),
            entry(10, 1, true),
            entry(30, 1, false),
            entry(31, 2, true),
            entry(63, 1, true),
        ];
        assert_eq!(listed(dir), expected);
        let (read, written) = (4 * P, 6 * P);
        assert_eq!((used.read, used.written, used.entries), (read, written, 8));
        let left: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().contains(".tmp"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    /// An export carries the list, and an import gives the snapshot another generation, so the list
    /// goes by the VM state, which stays the same.
    #[test]
    fn a_list_of_another_snapshot_or_a_damaged_one_is_refused() {
        let (dir, base, mut memory) = a_vm();
        let dir = dir.path();
        touch(&mut memory, &base, 0);
        record(dir, &base, &memory_of(dir, &memory)).unwrap();
        let refused = || find(dir).unwrap_err().to_string();

        let state = dir.join(SNAPSHOT_VMSTATE_FILE);
        std::fs::write(&state, "another state").unwrap();
        assert!(refused().contains("of another snapshot"), "{}", refused());
        std::fs::write(&state, "a state").unwrap();
        assert!(find(dir).unwrap().is_some());

        let list = dir.join(FILE);
        let whole = std::fs::read(&list).unwrap();
        for cut in [0, 7, HEADER - 1, HEADER, whole.len() - 1] {
            std::fs::write(&list, &whole[..cut]).unwrap();
            find(dir).unwrap_err();
        }
        let mut other = whole.clone();
        other[7] = b'2';
        std::fs::write(&list, other).unwrap();
        assert!(refused().contains("no list"), "{}", refused());
        let mut more = whole.clone();
        more[40..48].fill(0xff);
        std::fs::write(&list, more).unwrap();
        assert!(refused().contains("entries"), "{}", refused());
        let mut many = whole.clone();
        many[40..48].copy_from_slice(&65u64.to_le_bytes());
        many.resize(HEADER + 65 * ENTRY, 0);
        std::fs::write(&list, many).unwrap();
        assert!(refused().contains("65 entries for"), "{}", refused());
    }

    #[test]
    fn a_vm_that_wrote_too_much_gets_no_list() {
        let (dir, base, mut memory) = a_vm();
        let dir = dir.path();
        memory[..17 * P as usize].fill(1);
        let refused = record(dir, &base, &memory_of(dir, &memory)).unwrap_err();
        assert!(refused.to_string().contains("more than 1/4"), "{refused}");
        assert_eq!(find(dir).unwrap(), None);
    }
}
