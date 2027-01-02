//! The memory of a VM, read from the process of its Firecracker.
//!
//! Firecracker writes where that memory is when it saves the VM's state alone (`mem_map_path` of
//! `PUT /snapshot/create`), and `snapshot run --memory-base` when the VM connects
//! ([`super::prefault_list::map_file`]). Nobody writes a memory file then, and the reader takes only
//! the pages that it wants.

use std::fs::File;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;
use std::sync::Mutex;

use anyhow::{ensure, Context, Result};

use super::memory_runs::PAGE;
use super::overlay::{on_threads, Bytes};
use super::write_set::{private_mappings, private_memory, Mapping};
use crate::uffd::GuestRegionUffdMapping;

/// The bits of an entry of /proc/PID/pagemap for a page in memory, for one swapped out, and for one
/// that is a page of the mapped file and not a private copy.
const PRESENT: u64 = 1 << 63;
const SWAPPED: u64 = 1 << 62;
const OF_FILE: u64 = 1 << 61;
/// How much of the memory one thread looks up at a time.
const BLOCK: u64 = 64 << 20;

/// The memory of a Firecracker process, open before its VM is paused: a caller that may not read
/// it learns so while the VM still runs.
#[derive(Debug)]
pub struct VmmMemory {
    memory: File,
    pagemap: File,
}

/// Whether the page with this entry of /proc/PID/pagemap is the VM's own, or none when the VM does not
/// have it.
fn is_own(entry: u64) -> Option<bool> {
    (entry & (PRESENT | SWAPPED) != 0).then_some(entry & OF_FILE == 0)
}

fn open_of(pid: u32, file: &str) -> Result<File> {
    let path = format!("/proc/{pid}/{file}");
    File::open(&path).with_context(|| format!("opening {path}"))
}

impl VmmMemory {
    pub fn open(pid: u32) -> Result<Self> {
        Ok(Self {
            memory: open_of(pid, "mem")?,
            pagemap: open_of(pid, "pagemap")?,
        })
    }
}

/// Pages next to each other that a VM has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pages {
    /// Where they are in the image, and how many bytes.
    pub at: u64,
    pub len: u64,
    /// Whether they are the VM's own. The others are pages of the file that its memory maps
    /// privately, which the kernel copies when the VM writes to one.
    pub own: bool,
}

/// Which pages of its memory a VM has. This reads no byte of them, so it takes the rights to look at
/// the VMM's process (`/proc/PID/pagemap`) and not those to attach to it, which `/proc/PID/mem` takes.
#[derive(Debug)]
pub struct PageTable {
    pagemap: File,
    /// In the order of the image, without a gap.
    regions: Vec<GuestRegionUffdMapping>,
    len: u64,
}

/// The memory of a VM. Whoever wants the bytes of one moment keeps the VM paused while it reads.
#[derive(Debug)]
pub struct GuestMemory {
    memory: File,
    table: PageTable,
}

impl GuestMemory {
    /// The memory of the VM that the Firecracker `vmm` runs, which wrote the file `map`.
    pub fn open(vmm: VmmMemory, map: &Path) -> Result<Self> {
        Ok(Self {
            memory: vmm.memory,
            table: PageTable::new(vmm.pagemap, map)?,
        })
    }

    /// The memory of the VM that the Firecracker `pid` runs after a restore from the file at `image`,
    /// which has `len` bytes. The kernel says where, so the VM may run.
    pub fn of_file(vmm: VmmMemory, pid: u32, image: &Path, len: u64) -> Result<Self> {
        let path = image
            .canonicalize()
            .with_context(|| format!("finding {}", image.display()))?;
        let inode = std::fs::metadata(&path)?.ino();
        let maps = std::fs::read_to_string(format!("/proc/{pid}/maps"))
            .with_context(|| format!("reading what {pid} maps"))?;
        // Firecracker leaves a guest's fourth GiB to its devices on x86_64, and maps what is before it
        // and what is after it each on its own.
        let split = if cfg!(target_arch = "x86_64") {
            3 << 30
        } else {
            len
        };
        let regions = regions_of_file(&maps, &path, inode, len, split)?;
        Ok(Self {
            memory: vmm.memory,
            table: PageTable::of(vmm.pagemap, regions)?,
        })
    }

    pub fn len(&self) -> u64 {
        self.table.len()
    }

    pub fn is_empty(&self) -> bool {
        self.table.is_empty()
    }

    /// The pages that the VM has, in memory or swapped out, as runs in the order of the image.
    /// The others are as they are in what the VM was restored from: nobody asked for them yet. To
    /// read one would ask the VM's memory server for it.
    pub fn present(&self) -> Result<Vec<(u64, u64)>> {
        let mut runs: Vec<(u64, u64)> = Vec::new();
        for pages in self.table.pages()? {
            match runs.last_mut() {
                Some((from, len)) if *from + *len == pages.at => *len += pages.len,
                _ => runs.push((pages.at, pages.len)),
            }
        }
        Ok(runs)
    }

    /// The pages that are the VM's own, in memory or swapped out, as runs in the order of the
    /// image. Every other page is as it is in the file that `mappings` say the memory maps, at the
    /// same place there: an error when they do not say so for all of it but the parts in `free`,
    /// which are holes in the file.
    pub(crate) fn own_pages(
        &self,
        mappings: &[Mapping],
        free: &[(u64, u64)],
    ) -> Result<Vec<(u64, u64)>> {
        for region in &self.table.regions {
            let (mut at, mut left) = (region.base_host_virt_addr, region.size as u64);
            while left > 0 {
                let offset = region.offset + region.size as u64 - left;
                let mapped = mappings
                    .iter()
                    .find(|it| (it.address..it.address + it.len).contains(&at));
                let len = match mapped {
                    Some(it) if it.offset + (at - it.address) == offset => {
                        Some(it.address + it.len - at)
                    }
                    Some(_) => None,
                    None => free
                        .iter()
                        .find(|(from, len)| (*from..from + len).contains(&offset))
                        .map(|(from, len)| from + len - offset),
                }
                .with_context(|| format!("the VM's memory at {offset} is not the file's"))?
                .min(left);
                (at, left) = (at + len, left - len);
            }
        }
        let own = self.table.pages()?.into_iter().filter(|pages| pages.own);
        let mut runs: Vec<(u64, u64)> = Vec::new();
        for pages in own {
            match runs.last_mut() {
                Some((from, len)) if *from + *len == pages.at => *len += pages.len,
                _ => runs.push((pages.at, pages.len)),
            }
        }
        Ok(runs)
    }
}

/// Where a process with these `maps` has the two parts of a VM's memory, before and after `split`, that
/// it restored from the file `path` (inode `inode`) of `len` bytes. Firecracker maps the file, and then
/// other memory in the place of its holes, so the file's mappings say only where a part begins.
fn regions_of_file(
    maps: &str,
    path: &Path,
    inode: u64,
    len: u64,
    split: u64,
) -> Result<Vec<GuestRegionUffdMapping>> {
    let file = private_mappings(maps, path, inode);
    let private = private_memory(maps);
    let split = split.min(len);
    let parts = [(0, split), (split, len)];
    let parts = parts.into_iter().filter(|(from, to)| from < to);
    parts
        .map(|(from, to)| {
            let of_part = file
                .iter()
                .filter(|it| it.offset < to && it.offset + it.len > from);
            let mut begins = of_part.map(|it| (it.address + from).checked_sub(it.offset));
            let begin = begins.next().flatten();
            let begin = begin.with_context(|| {
                format!(
                    "the VMM maps nothing of {} from byte {from} on",
                    path.display()
                )
            })?;
            ensure!(
                begins.all(|it| it == Some(begin)),
                "the VMM does not map {} in one piece from byte {from} on",
                path.display()
            );
            let end = begin + (to - from);
            let reached = private.iter().fold(
                begin,
                |at, (start, end)| {
                    if *start <= at {
                        at.max(*end)
                    } else {
                        at
                    }
                },
            );
            ensure!(
                reached >= end,
                "the VMM has no memory for byte {} of {}",
                from + (reached - begin),
                path.display()
            );
            Ok(GuestRegionUffdMapping {
                base_host_virt_addr: begin,
                size: (to - from) as usize,
                offset: from,
                page_size: PAGE as usize,
            })
        })
        .collect()
}

impl PageTable {
    /// Of the VM that the Firecracker `vmm` runs, whose memory is where the file `map` says.
    pub fn open(vmm: u32, map: &Path) -> Result<Self> {
        Self::new(open_of(vmm, "pagemap")?, map)
    }

    fn new(pagemap: File, map: &Path) -> Result<Self> {
        let map = std::fs::read(map).with_context(|| format!("reading {}", map.display()))?;
        let regions: Vec<GuestRegionUffdMapping> =
            serde_json::from_slice(&map).context("parsing where the VM's memory is")?;
        Self::of(pagemap, regions)
    }

    fn of(pagemap: File, regions: Vec<GuestRegionUffdMapping>) -> Result<Self> {
        let mut len = 0;
        for region in &regions {
            ensure!(
                region.offset == len && region.page_size as u64 == PAGE,
                "a region at {} of the VM's memory with pages of {} bytes, after {len} bytes",
                region.offset,
                region.page_size
            );
            len += region.size as u64;
        }
        Ok(Self {
            pagemap,
            regions,
            len,
        })
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The region that has the byte at `at` of the image, and its address there.
    fn place(&self, at: u64) -> Option<(&GuestRegionUffdMapping, u64)> {
        let next = self.regions.partition_point(|region| region.offset <= at);
        let region = &self.regions[next.checked_sub(1)?];
        let into = at - region.offset;
        (into < region.size as u64).then(|| (region, region.base_host_virt_addr + into))
    }

    /// The pages that the VM has, in memory or swapped out, in the order of the image, and which of
    /// them are its own.
    pub fn pages(&self) -> Result<Vec<Pages>> {
        let blocks: Vec<(u64, u64)> = self
            .regions
            .iter()
            .flat_map(|region| {
                let end = region.offset + region.size as u64;
                (region.offset..end)
                    .step_by(BLOCK as usize)
                    .map(move |at| (at, BLOCK.min(end - at)))
            })
            .collect();
        let found = Mutex::new(vec![Vec::new(); blocks.len()]);
        on_threads(
            blocks.len(),
            || Ok(vec![0; (BLOCK / PAGE) as usize * size_of::<u64>()]),
            |entries, number| {
                let (start, len) = blocks[number];
                let (_, address) = self.place(start).context("a block outside the memory")?;
                let entries = &mut entries[..(len / PAGE) as usize * size_of::<u64>()];
                self.pagemap
                    .read_exact_at(entries, address / PAGE * size_of::<u64>() as u64)
                    .context("reading which pages the VM has")?;
                let mut runs: Vec<Pages> = Vec::new();
                let (words, _) = entries.as_chunks::<8>();
                for (page, entry) in words.iter().enumerate() {
                    let Some(own) = is_own(u64::from_ne_bytes(*entry)) else {
                        continue;
                    };
                    let at = start + page as u64 * PAGE;
                    match runs.last_mut() {
                        Some(last) if last.at + last.len == at && last.own == own => {
                            last.len += PAGE
                        }
                        _ => runs.push(Pages { at, len: PAGE, own }),
                    }
                }
                found.lock().expect("no thread panicked with the list")[number] = runs;
                Ok(())
            },
        )?;
        let found = found
            .into_inner()
            .expect("no thread panicked with the list");
        Ok(found.into_iter().flatten().collect())
    }
}

impl Bytes for GuestMemory {
    fn read_at(&self, mut into: &mut [u8], mut at: u64) -> std::io::Result<()> {
        while !into.is_empty() {
            let outside = || std::io::Error::from(std::io::ErrorKind::UnexpectedEof);
            let (region, address) = self.table.place(at).ok_or_else(outside)?;
            let room = region.offset + region.size as u64 - at;
            let (piece, rest) = into.split_at_mut((into.len() as u64).min(room) as usize);
            self.memory.read_exact_at(piece, address)?;
            at += piece.len() as u64;
            into = rest;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: usize = PAGE as usize;

    /// A page that was swapped out is the VM's own like one in memory: to miss it would lose it.
    #[test]
    fn a_swapped_page_is_the_vms_own() {
        for (entry, own) in [
            (0, None),
            (PRESENT, Some(true)),
            (SWAPPED | 77, Some(true)),
            (PRESENT | OF_FILE, Some(false)),
            // A page of the file that is on its way to another place in memory.
            (SWAPPED | OF_FILE, Some(false)),
        ] {
            assert_eq!(is_own(entry), own, "{entry:#x}");
        }
    }

    /// Firecracker maps other memory in the place of a file's holes, which splits the file's mapping. The
    /// memory goes on there, and is two parts where a guest's devices lie between them.
    #[test]
    fn a_vms_memory_is_found_where_its_file_has_holes() {
        let path = Path::new("/store/memory.bin");
        // 64 KiB from 0x100000: 8 of the file, a hole of 24, then 32 of the file, which for a VM with
        // two parts begins elsewhere.
        let maps = |second: u64, hole: &str| {
            let file = "00:39 257    /store/memory.bin";
            format!(
                "000f0000-00100000 ---p 00000000 00:00 0 \n\
                 00100000-00102000 rw-p 00000000 {file}\n\
                 00102000-00108000 {hole} 00000000 00:00 0 \n\
                 {second:08x}-{:08x} rw-p 00008000 {file}\n\
                 00900000-00910000 rw-p 00000000 00:39 258    /store/other.bin\n",
                second + 0x8000
            )
        };
        let found = |maps: &str, len: u64, split: u64| {
            let regions = regions_of_file(maps, path, 257, len, split)?;
            let regions = regions
                .iter()
                .map(|it| (it.base_host_virt_addr, it.size, it.offset));
            anyhow::Ok(regions.collect::<Vec<_>>())
        };
        let (one, two) = (maps(0x108000, "rw-p"), maps(0x208000, "rw-p"));
        let whole = vec![(0x100000, 0x10000, 0)];
        assert_eq!(found(&one, 0x10000, 0x10000).unwrap(), whole);
        let parts = vec![(0x100000, 0x8000, 0), (0x208000, 0x8000, 0x8000)];
        assert_eq!(found(&two, 0x10000, 0x8000).unwrap(), parts);
        // Two parts where there should be one, memory that is not there, and a VM of no such file.
        let refused = |maps: &str, len| found(maps, len, len).unwrap_err().to_string();
        assert!(refused(&two, 0x10000).contains("not map /store/memory.bin in one piece"));
        assert!(refused(&one, 0x11000).contains("no memory for byte 65536"));
        let gap = maps(0x108000, "---p");
        assert!(refused(&gap, 0x10000).contains("no memory for byte 8192"));
        assert!(refused("", 0x10000).contains("maps nothing of /store/memory.bin"));
    }

    /// The memory is two regions of this process, wherever the kernel put them.
    #[test]
    fn a_vms_pages_are_found_and_read_where_the_map_says() {
        let maps: Vec<_> = [8 * P, 4 * P]
            .map(|len| memmap2::MmapOptions::new().len(len).map_anon().unwrap())
            .into();
        let [mut low, mut high]: [memmap2::MmapMut; 2] = maps.try_into().unwrap();
        for (page, byte) in [(1, 1u8), (2, 2), (7, 3)] {
            low[page * P..(page + 1) * P].fill(byte);
        }
        high[..P].fill(4);
        let regions = [(&low, 0), (&high, 8 * P)].map(|(map, offset)| {
            serde_json::json!({
                "base_host_virt_addr": map.as_ptr() as u64,
                "size": map.len(),
                "offset": offset,
                "page_size": P,
            })
        });
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), serde_json::to_vec(&regions).unwrap()).unwrap();
        let this = VmmMemory::open(std::process::id()).unwrap();
        let memory = GuestMemory::open(this, file.path()).unwrap();
        assert_eq!(memory.len(), 12 * PAGE);
        // Pages 7 and 8 lie in two regions, and are one run of the image.
        let mut pages = [false; 12];
        for (at, len) in memory.present().unwrap() {
            pages[at as usize / P..(at + len) as usize / P].fill(true);
        }
        let there: Vec<usize> = (0..12).filter(|page| pages[*page]).collect();
        assert_eq!(there, [1, 2, 7, 8]);
        let mut bytes = vec![0; 2 * P];
        memory.read_at(&mut bytes, 7 * PAGE).unwrap();
        assert_eq!(bytes, [[3; P], [4; P]].concat());
        memory.read_at(&mut bytes, 11 * PAGE).unwrap_err();
    }

    #[test]
    fn a_map_with_a_gap_or_with_huge_pages_is_refused() {
        let file = tempfile::NamedTempFile::new().unwrap();
        for (offset, page_size) in [(P, P), (0, 2 << 20)] {
            let regions = serde_json::json!([{
                "base_host_virt_addr": 4096, "size": 4 << 20, "offset": offset, "page_size": page_size,
            }]);
            std::fs::write(file.path(), regions.to_string()).unwrap();
            let this = VmmMemory::open(std::process::id()).unwrap();
            GuestMemory::open(this, file.path()).unwrap_err();
        }
    }
}
