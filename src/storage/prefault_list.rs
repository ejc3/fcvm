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

use super::guest_memory::{PageTable, Pages};
use super::memory_runs::PAGE;
use super::overlay::{base_id, BaseId};
use super::snapshot::SNAPSHOT_VMSTATE_FILE;

pub const FILE: &str = "memory.bin.prefault";
/// The bytes of the list that a hold made of a write set that no VM of the snapshot recorded, kept
/// beside it: while [`FILE`] still holds them, [`replace_provisional`] may put a better list there.
const PROVISIONAL: &str = "memory.bin.prefault.provisional";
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

/// Write to the snapshot's directory `dir` which pages of its memory image the VM with this page
/// table `memory` used so far. The caller holds the snapshot's lock.
///
/// The memory maps the image privately, and the VM may run meanwhile. A page that is still the
/// image's was only read. The VM wrote each page that it has a copy of, also one that it wrote with
/// the bytes that were there. A page of zeros that the held memory does not have counts as written
/// from its first read: the VM gets one of its own (`crate::uffd::base`).
pub fn record(dir: &Path, memory: &PageTable) -> Result<Used> {
    let mut entries: Vec<Entry> = Vec::new();
    for Pages { at, len, own } in memory.pages()? {
        match entries.last_mut() {
            Some(last) if last.at + last.len == at && last.written == own => last.len += len,
            _ => entries.push(Entry {
                at,
                len,
                written: own,
            }),
        }
    }
    let bytes = |written| {
        let these = entries.iter().filter(|entry| entry.written == written);
        these.map(|entry| entry.len).sum()
    };
    let (read, written): (u64, u64) = (bytes(false), bytes(true));
    let _lock = lock(dir)?;
    install(dir, memory.len(), written, &entries, |new, list| {
        std::fs::rename(new, list)
    })?;
    Ok(Used {
        read,
        written,
        entries: entries.len(),
    })
}

/// Write to the snapshot's directory `dir` a list of `pages`, (offset, length) in the order of its
/// `memory` bytes of memory, that a VM wrote. For a snapshot without a list: one that is there, as
/// [`record`] makes, stays.
pub fn install_written(dir: &Path, memory: u64, pages: &[(u64, u64)]) -> Result<()> {
    let _lock = lock(dir)?;
    install(
        dir,
        memory,
        written_bytes(pages),
        &written_entries(pages),
        |new, list| {
            link_unless_there(new, list)?;
            std::fs::remove_file(new)
        },
    )
}

/// [`install_written`] of a set that came with the snapshot or that its create gave it. Such a set
/// lists more pages than a VM of the snapshot writes, so [`replace_provisional`] can replace it.
pub fn install_provisional(dir: &Path, memory: u64, pages: &[(u64, u64)]) -> Result<()> {
    let _lock = lock(dir)?;
    install(
        dir,
        memory,
        written_bytes(pages),
        &written_entries(pages),
        |new, list| {
            let kept = list.with_file_name(PROVISIONAL);
            std::fs::rename(new, &kept)?;
            link_unless_there(&kept, list)
        },
    )
}

/// Put a list of `pages`, which a VM of the snapshot wrote, in place of the one that
/// [`install_provisional`] made. Any other list stays. The new list is renamed over the old one,
/// so a VM that starts meanwhile finds one of the two.
pub fn replace_provisional(dir: &Path, memory: u64, pages: &[(u64, u64)]) -> Result<()> {
    let _lock = lock(dir)?;
    let kept = dir.join(PROVISIONAL);
    let Ok(provisional) = std::fs::read(&kept) else {
        return Ok(());
    };
    if !std::fs::read(dir.join(FILE)).is_ok_and(|bytes| bytes == provisional) {
        return Ok(());
    }
    install(
        dir,
        memory,
        written_bytes(pages),
        &written_entries(pages),
        |new, list| std::fs::rename(new, list),
    )?;
    std::fs::remove_file(&kept).with_context(|| format!("removing {}", kept.display()))
}

/// Held by whoever writes the list. Holds and `prefault-list` share the snapshot's lock, so
/// without this one a list could be installed between a look at the old one and its replacement.
fn lock(dir: &Path) -> Result<File> {
    let path = dir.join(format!("{FILE}.lock"));
    let file = crate::utils::open_shared_lock_file(&path)
        .with_context(|| format!("creating {}", path.display()))?;
    file.lock()
        .with_context(|| format!("locking {}", path.display()))?;
    Ok(file)
}

fn link_unless_there(from: &Path, to: &Path) -> std::io::Result<()> {
    match std::fs::hard_link(from, to) {
        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => Err(error),
        _ => Ok(()),
    }
}

fn written_entries(pages: &[(u64, u64)]) -> Vec<Entry> {
    let entry = |&(at, len): &(u64, u64)| Entry {
        at,
        len,
        written: true,
    };
    pages.iter().map(entry).collect()
}

fn written_bytes(pages: &[(u64, u64)]) -> u64 {
    pages.iter().map(|(_, len)| len).sum()
}

/// `publish` gives the written file its name.
fn install(
    dir: &Path,
    memory: u64,
    written: u64,
    entries: &[Entry],
    publish: fn(&Path, &Path) -> std::io::Result<()>,
) -> Result<()> {
    ensure!(
        written <= memory / MOST_WRITTEN,
        "the VM wrote {written} of its {memory} bytes of memory, more than 1/{MOST_WRITTEN}, and a \
         list of them would make each VM that much bigger"
    );
    let id = base_id(&dir.join(SNAPSHOT_VMSTATE_FILE))?;
    let new = dir.join(format!("{FILE}.{}.tmp", uuid::Uuid::new_v4()));
    let install = || -> Result<()> {
        let mut file = File::create_new(&new)?;
        crate::storage::handover::hand_new_file(&file, &new);
        file.write_all(&bytes_of(&id, entries))?;
        file.sync_all()?;
        Ok(publish(&new, &dir.join(FILE))?)
    };
    install()
        .inspect_err(|_| drop(std::fs::remove_file(&new)))
        .with_context(|| format!("writing {}", dir.join(FILE).display()))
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

/// A list that names no page.
pub fn empty() -> Vec<u8> {
    bytes_of(&[0; 32], &[])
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

/// The pages on the list `path`, which [`find`] returned, as (offset, length) in the order of the
/// image: those that were written and those that were only read.
pub fn pages(path: &Path) -> Result<Vec<(u64, u64)>> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let (numbers, _) = bytes
        .get(HEADER..)
        .context("a list without a header")?
        .as_chunks::<8>();
    let mut pages: Vec<(u64, u64)> = Vec::new();
    for entry in numbers.as_chunks::<2>().0 {
        let (at, len) = (
            u64::from_le_bytes(entry[0]) & !READ,
            u64::from_le_bytes(entry[1]),
        );
        let end = pages.last().map_or(0, |(at, len)| at + len);
        ensure!(
            at >= end && at % PAGE == 0 && len % PAGE == 0 && at.checked_add(len).is_some(),
            "{} has {len} bytes at {at} after {end}",
            path.display()
        );
        pages.push((at, len));
    }
    Ok(pages)
}

/// A list of `pages`, (offset, length), that were written.
#[cfg(test)]
pub(crate) fn list_of(pages: &[(u64, u64)]) -> Vec<u8> {
    let entry = |(at, len): &(u64, u64)| Entry {
        at: *at,
        len: *len,
        written: true,
    };
    bytes_of(&[0; 32], &pages.iter().map(entry).collect::<Vec<_>>())
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: u64 = 4096;

    /// A snapshot of 64 pages, and the memory of a VM of it: this process maps the image privately.
    fn a_vm() -> (tempfile::TempDir, memmap2::MmapMut) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(SNAPSHOT_VMSTATE_FILE), "a state").unwrap();
        let path = dir.path().join("memory.bin");
        std::fs::write(&path, vec![7; 64 * P as usize]).unwrap();
        let base = File::open(path).unwrap();
        // SAFETY: nothing else changes the file.
        let memory = unsafe { memmap2::MmapOptions::new().map_copy(&base) };
        (dir, memory.unwrap())
    }

    /// A VM that starts while a hold replaces the list finds one, and no other writer finds the
    /// list gone: it is never moved away or removed.
    #[test]
    fn a_provisional_list_is_replaced_without_being_taken_away() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::ffi::OsStrExt;
        let (dir, _) = a_vm();
        install_provisional(dir.path(), 64 * P, &[(0, P)]).unwrap();
        let path = std::ffi::CString::new(dir.path().as_os_str().as_bytes()).unwrap();
        // SAFETY: takes no pointers, and nothing else owns the descriptor it returns.
        let watch = unsafe {
            OwnedFd::from_raw_fd(libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC))
        };
        let taken = libc::IN_MOVED_FROM | libc::IN_DELETE;
        // SAFETY: `path` is a C string that outlives the call.
        let added = unsafe { libc::inotify_add_watch(watch.as_raw_fd(), path.as_ptr(), taken) };
        assert!(added >= 0, "{}", std::io::Error::last_os_error());

        replace_provisional(dir.path(), 64 * P, &[(P, P)]).unwrap();

        assert_eq!(pages(&dir.path().join(FILE)).unwrap(), [(P, P)]);
        let mut events = [0u8; 4096];
        // SAFETY: reads no more than the buffer takes.
        let got =
            unsafe { libc::read(watch.as_raw_fd(), events.as_mut_ptr().cast(), events.len()) };
        // Each event is 16 bytes, the last 4 of them the length of the name that follows.
        let mut rest = &events[..got.max(0) as usize];
        let mut names = Vec::new();
        while rest.len() >= 16 {
            let len = u32::from_ne_bytes(rest[12..16].try_into().unwrap()) as usize;
            let name = rest[16..16 + len].split(|&b| b == 0).next().unwrap();
            names.push(String::from_utf8_lossy(name).into_owned());
            rest = &rest[16 + len..];
        }
        assert!(!names.is_empty(), "the watch saw nothing");
        assert!(!names.iter().any(|name| name == FILE), "{names:?}");
    }

    /// `snapshot prefault-list` can install a recording after a hold looked for one.
    #[test]
    fn a_write_set_does_not_replace_a_recorded_list() {
        let (dir, _) = a_vm();
        let list = dir.path().join(FILE);
        std::fs::write(&list, "recorded").unwrap();
        install_written(dir.path(), 64 * P, &[(P, P)]).unwrap();
        assert_eq!(std::fs::read(&list).unwrap(), b"recorded");
        let left = std::fs::read_dir(dir.path()).unwrap().flatten();
        let left: Vec<_> = left.map(|entry| entry.file_name()).collect();
        let staged = |name: &&std::ffi::OsString| name.to_string_lossy().ends_with(".tmp");
        assert_eq!(left.iter().find(staged), None);
    }

    /// The write set of a snapshot becomes a list that the next VM finds. One that would make each VM
    /// more than a quarter bigger does not.
    #[test]
    fn a_write_set_becomes_the_list_of_its_snapshot() {
        let (dir, _memory) = a_vm();
        let written = [(3 * P, P), (9 * P, 4 * P)];
        install_written(dir.path(), 64 * P, &written).unwrap();
        let list = find(dir.path()).unwrap().expect("the list");
        assert_eq!(pages(&list).unwrap(), written);
        let bytes = std::fs::read(&list).unwrap();
        assert_eq!(bytes[HEADER] & READ as u8, 0, "the VM gets copies of them");
        std::fs::remove_file(&list).unwrap();
        install_written(dir.path(), 64 * P, &[(0, 17 * P)]).unwrap_err();
        assert!(find(dir.path()).unwrap().is_none());
    }

    /// Reads `pages`. The kernel maps their neighbours as well, and this gives those back.
    fn read(memory: &memmap2::MmapMut, pages: &[u64]) {
        let at = |page: u64| &memory[(page * P) as usize];
        for page in pages {
            // SAFETY: a byte of the mapping.
            unsafe { std::ptr::read_volatile(at(*page)) };
        }
        for page in (0..64).filter(|page| !pages.contains(page)) {
            let start = std::ptr::from_ref(at(page)).cast_mut().cast();
            // SAFETY: a page of the mapping that nobody wrote: the next touch brings it back.
            let ret = unsafe { libc::madvise(start, P as usize, libc::MADV_DONTNEED) };
            assert_eq!(ret, 0);
        }
    }

    /// The memory is in two regions, as that of a VM with more than 3 GiB is.
    fn memory_of(dir: &Path, map: &memmap2::MmapMut) -> PageTable {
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
        PageTable::open(std::process::id(), &at).unwrap()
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
        let (dir, mut memory) = a_vm();
        let dir = dir.path();
        assert_eq!(find(dir).unwrap(), None);
        read(&memory, &[2, 3, 4, 5, 9, 10, 30, 31, 32, 63]);
        // Page 4 gets the bytes that it had. The second region begins at page 32.
        for (page, byte) in [(3, 1), (4, 7), (10, 1), (31, 1), (32, 1), (63, 1)] {
            memory[page * P as usize..][..P as usize].fill(byte);
        }

        let used = record(dir, &memory_of(dir, &memory)).unwrap();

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
        let (dir, memory) = a_vm();
        let dir = dir.path();
        read(&memory, &[0]);
        record(dir, &memory_of(dir, &memory)).unwrap();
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
        let (dir, mut memory) = a_vm();
        let dir = dir.path();
        memory[..17 * P as usize].fill(1);
        let refused = record(dir, &memory_of(dir, &memory)).unwrap_err();
        assert!(refused.to_string().contains("more than 1/4"), "{refused}");
        assert_eq!(find(dir).unwrap(), None);
    }
}
