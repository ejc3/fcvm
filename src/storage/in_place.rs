//! Save what a VM changed in its memory over its parent snapshot's memory file
//! (`snapshot create --stop --memory-dir DIR --consume-parent`).
//!
//! A VM restored from a snapshot whose memory file is in `--memory-dir` maps that file privately
//! (Firecracker's `File` backend). The kernel copies a page of it when the VM writes one, so the
//! VMM's page table (`/proc/PID/pagemap`) says which pages are the VM's own, and the file has all
//! others already. A VM that sleeps and wakes over and over has a parent that only it reads, and
//! the snapshot that replaces that parent can be the same file with the VM's own pages written
//! into it: nothing else is copied, and no second file is held.
//!
//! **The price** is that of `--consume-parent` ([`super::consume`]): a create that dies after the
//! first page is written leaves a file that is neither snapshot. So the parent is marked
//! ([`CONSUMED_FILE`]) before anything of it changes, and is refused from then on. The steps, with
//! what a create that is killed after each leaves:
//! 1. the VM's state is saved. The parent is as it was;
//! 2. the parent is marked. Its memory file is as it was, and goes with its directory;
//! 3. the file's next name is recorded for a reclaim, the staging directory's `memory.bin` is
//!    linked to it and the file is renamed. The parent's link names nothing now, and is removed;
//! 4. the VM's own pages are written. The file goes with the staging directory or by the reclaim.
//!
//! A file under a new name has a reclaim record of its own, so none that an earlier create left
//! under the old one can remove it.
//!
//! **What makes the pages right:**
//! - the VM is paused and never resumed, and Firecracker's event loop serves nothing but its API
//!   while a VM is paused, so nothing writes the memory after the state was saved. Saving a device
//!   can write to it, which is why the pages are looked up after that;
//! - a page the VM never wrote, or that was given back with `MADV_DONTNEED`, is read from the file
//!   again by a private mapping. The file's bytes are its content, and it is not written;
//! - a page that is swapped out is the VM's own like one in memory;
//! - a page the VM filled with zeros is written as zeros. The file may have other bytes there;
//! - memory that the VM's snapshot had no bytes for is a hole in the file, and Firecracker maps
//!   whole 2 MiB blocks of it as fresh memory. What the VM has there is its own. A page of it that
//!   is all zeros is not written, so the file keeps its hole.
//!
//! [`InPlace::prepare`] says no while the VM still runs, and the caller then writes a whole new
//! file: a VM with a balloon or on huge pages, one whose memory comes from a memory server, one
//! whose Firecracker does not say where the memory is, and one whose parent's file is not in the
//! directory (the first sleep of a VM made from a shared snapshot).

use std::fs::File;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{ensure, Context, Result};

use super::consume::CONSUMED_FILE;
use super::disk::LINKED_MEMORY_PREFIX;
use super::guest_memory::{GuestMemory, VmmMemory};
use super::memory_runs::PAGE;
use super::overlay::{on_threads, Bytes};
use super::snapshot::SNAPSHOT_MEMORY_FILE;
use super::write_set::{private_mappings, Mapping};

/// The most that one thread copies before it looks for more work.
const PIECE: u64 = 1 << 20;

/// A parent's memory file that can take the VM's pages.
#[derive(Debug)]
pub struct InPlace {
    /// The parent snapshot's directory.
    parent: PathBuf,
    /// The memory file, and its path in `--memory-dir`.
    file: File,
    path: PathBuf,
    /// Where Firecracker has the file mapped.
    mappings: Vec<Mapping>,
    /// The parts of the file that it does not map, which are holes.
    free: Vec<(u64, u64)>,
    vmm: VmmMemory,
}

/// What a save wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Written {
    pub bytes: u64,
    pub runs: usize,
    pub lookup_us: u64,
    pub write_us: u64,
}

impl InPlace {
    /// Whether the VM of the Firecracker process `vmm`, with `memory_bytes` of memory, can be saved
    /// over the memory file of the snapshot in `parent`, which has to be in `memory_dir`, a path
    /// that [`super::disk::prepare_memory_dir`] resolved. Changes nothing. The caller holds the
    /// parent's generation lock exclusively and a [`super::consume::SoleReader`] of the file, here
    /// and until the pages are written.
    pub fn prepare(vmm: u32, parent: &Path, memory_dir: &Path, memory_bytes: u64) -> Result<Self> {
        let path = file_in(parent, memory_dir)?;
        let file = File::options()
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        let meta = file.metadata()?;
        ensure!(
            meta.len() == memory_bytes,
            "{} has {} bytes and the VM {memory_bytes}",
            path.display(),
            meta.len()
        );
        let maps = std::fs::read_to_string(format!("/proc/{vmm}/maps"))
            .context("reading what the VM's Firecracker maps")?;
        let mappings = private_mappings(&maps, &path, meta.ino());
        let free = unmapped(&mappings, memory_bytes);
        ensure!(
            !mappings.is_empty() && free.iter().all(|part| is_hole(&file, *part)),
            "the VM's Firecracker does not map all of {}",
            path.display()
        );
        Ok(Self {
            parent: parent.to_path_buf(),
            file,
            path,
            mappings,
            free,
            vmm: VmmMemory::open(vmm)?,
        })
    }

    /// The space that the save can take: a page that the file has no block for gets one.
    pub fn space_required(&self) -> u64 {
        self.file.metadata().map_or(u64::MAX, |meta| {
            meta.len().saturating_sub(meta.blocks() * 512)
        })
    }

    /// Take the parent's file over and write the VM's own pages into it. The VM is paused, its
    /// state is saved, and Firecracker wrote where its memory is to `map`. `next` is the file's
    /// new path and `link` the new snapshot's `memory.bin`; `record` records `next` for a reclaim.
    ///
    /// After an error before the file has its new path the parent is whole and not marked.
    pub fn write<T>(
        self,
        map: &Path,
        next: &Path,
        link: &Path,
        record: impl FnOnce() -> Result<T>,
        _vm: crate::commands::interrupt::Ended,
    ) -> Result<(Written, T)> {
        let started = Instant::now();
        let memory = GuestMemory::open(self.vmm, map)?;
        let own: Vec<(u64, u64)> = memory
            .own_pages(&self.mappings, &self.free)
            .context("reading which pages the VM wrote")?;
        let lookup_us = started.elapsed().as_micros() as u64;
        std::fs::remove_file(map).context("removing the map of the VM's memory")?;

        // Neither of these is the parent's, so a failure here costs it nothing.
        let recorded = record()?;
        std::os::unix::fs::symlink(next, link)
            .with_context(|| format!("linking {} to {}", link.display(), next.display()))?;

        let mark = self.parent.join(CONSUMED_FILE);
        File::create_new(&mark)
            .context("marking the parent snapshot as one without a memory of its own")?;
        if let Err(error) = take_the_file(&self.parent, &self.path, next) {
            // The file still has its name and every byte, so the parent keeps its memory.
            std::fs::remove_file(&mark)
                .with_context(|| format!("unmarking the parent snapshot after: {error:#}"))?;
            return Err(error);
        }
        std::fs::remove_file(self.parent.join(SNAPSHOT_MEMORY_FILE))
            .context("removing the parent's link to the memory file")?;

        let started = Instant::now();
        let pieces: Vec<(u64, u64)> = own
            .iter()
            .flat_map(|(at, len)| {
                let end = at + len;
                (*at..end)
                    .step_by(PIECE as usize)
                    .map(move |at| (at, PIECE.min(end - at)))
            })
            .collect();
        let jobs = in_jobs(&pieces);
        let half = jobs.len() / 2;
        on_threads(
            jobs.len(),
            || Ok(vec![0; PIECE as usize]),
            |buffer: &mut Vec<u8>, job| {
                if job == half {
                    // failpoint: some of the VM's pages are in the file, and some are not.
                    failpoint::hit("snapshot.in_place.half_written");
                }
                for (at, len) in &pieces[jobs[job].clone()] {
                    let bytes = &mut buffer[..*len as usize];
                    memory
                        .read_at(bytes, *at)
                        .with_context(|| format!("reading the VM's memory at {at}"))?;
                    let write = |bytes: &[u8], at: u64| {
                        self.file
                            .write_all_at(bytes, at)
                            .with_context(|| format!("writing the VM's memory at {at}"))
                    };
                    let is_free = |at: u64, len: u64| {
                        let meets =
                            |(from, free): &(u64, u64)| at < from + free && *from < at + len;
                        self.free.iter().any(meets)
                    };
                    if !is_free(*at, *len) {
                        write(bytes, *at)?;
                        continue;
                    }
                    // A run can go on past a hole, to where the file has bytes: zeros are left
                    // out only in the hole.
                    for (page, bytes) in bytes.chunks(PAGE as usize).enumerate() {
                        let at = at + page as u64 * PAGE;
                        if bytes.iter().any(|byte| *byte != 0) || !is_free(at, PAGE) {
                            write(bytes, at)?;
                        }
                    }
                }
                Ok(())
            },
        )?;
        // Nothing to do on a tmpfs. Elsewhere the snapshot's name must not outlive its bytes.
        self.file.sync_data().context("flushing the memory file")?;
        // The file's new name too: the snapshot is published by it, and the parent is lost.
        if let Some(dir) = next.parent().filter(|dir| !is_lost_at_a_reboot(dir)) {
            File::open(dir)
                .and_then(|dir| dir.sync_all())
                .context("flushing the memory file's new name")?;
        }
        Ok((
            Written {
                bytes: own.iter().map(|(_, len)| len).sum(),
                runs: own.len(),
                lookup_us,
                write_us: started.elapsed().as_micros() as u64,
            },
            recorded,
        ))
    }
}

/// The parts of a file of `len` bytes that `mappings` leave out, as offsets and lengths.
fn unmapped(mappings: &[Mapping], len: u64) -> Vec<(u64, u64)> {
    let mut mapped: Vec<(u64, u64)> = mappings.iter().map(|it| (it.offset, it.len)).collect();
    mapped.sort_unstable();
    mapped.push((len, 0));
    let mut free = Vec::new();
    let mut end = 0;
    for (offset, len) in mapped {
        if offset > end {
            free.push((end, offset - end));
        }
        end = end.max(offset + len);
    }
    free
}

/// Whether `file` has no data in the `len` bytes at `from`.
fn is_hole(file: &File, (from, len): (u64, u64)) -> bool {
    use nix::unistd::{lseek, Whence};
    match lseek(file, from as i64, Whence::SeekData) {
        Ok(data) => data as u64 >= from + len,
        // No data from there to the end.
        Err(nix::errno::Errno::ENXIO) => true,
        Err(_) => false,
    }
}

/// Give `file`, the memory of the marked snapshot in `parent`, the path `next`.
fn take_the_file(parent: &Path, file: &Path, next: &Path) -> Result<()> {
    // The mark is on disk before a byte of the file changes. A file that a reboot takes away
    // leaves the parent without a memory, which is refused too, and needs no flush.
    if !file.parent().is_some_and(is_lost_at_a_reboot) {
        File::open(parent)
            .and_then(|dir| dir.sync_all())
            .context("flushing the mark of the parent snapshot")?;
    }
    failpoint::hit("snapshot.in_place.marked");
    std::fs::rename(file, next).with_context(|| format!("renaming {}", file.display()))
}

/// `pieces` in order, as ranges of about [`PIECE`] bytes: a VM's own pages lie in many short runs,
/// and a thread should not come back for each.
fn in_jobs(pieces: &[(u64, u64)]) -> Vec<std::ops::Range<usize>> {
    let mut jobs = Vec::new();
    let (mut from, mut bytes) = (0, 0);
    for (number, (_, len)) in pieces.iter().enumerate() {
        bytes += len;
        if bytes >= PIECE {
            jobs.push(from..number + 1);
            (from, bytes) = (number + 1, 0);
        }
    }
    if from < pieces.len() {
        jobs.push(from..pieces.len());
    }
    jobs
}

/// The memory file of the snapshot in `parent`, when `snapshot create --memory-dir` put it in
/// `memory_dir` and it is this user's.
fn file_in(parent: &Path, memory_dir: &Path) -> Result<PathBuf> {
    let link = parent.join(SNAPSHOT_MEMORY_FILE);
    let path = std::fs::read_link(&link)
        .with_context(|| format!("{} is not in --memory-dir", link.display()))?;
    let named = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(LINKED_MEMORY_PREFIX) && name.ends_with(".bin"));
    ensure!(
        named && path.parent() == Some(memory_dir),
        "the parent's memory file {} is not one of {}",
        path.display(),
        memory_dir.display()
    );
    let meta =
        std::fs::symlink_metadata(&path).with_context(|| format!("reading {}", path.display()))?;
    ensure!(
        meta.file_type().is_file()
            && meta.nlink() == 1
            && meta.uid() == nix::unistd::geteuid().as_raw(),
        "{} is not a file of this user with one name",
        path.display()
    );
    Ok(path)
}

/// Whether what is written in `dir` is gone after a reboot anyway, so that flushing it, or what
/// goes with it, protects nothing.
pub fn is_lost_at_a_reboot(dir: &Path) -> bool {
    nix::sys::statfs::statfs(dir)
        .is_ok_and(|fs| fs.filesystem_type() == nix::sys::statfs::TMPFS_MAGIC)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::interrupt::Ended;
    use crate::storage::consume::ensure_not_consumed;
    use memmap2::{MmapMut, MmapOptions, UncheckedAdvice};

    const P: usize = PAGE as usize;
    const PAGES: usize = 1024;

    /// A parent snapshot whose memory file is in a memory directory, and this process as the VMM
    /// that maps it.
    struct Fixture {
        _root: tempfile::TempDir,
        parent: PathBuf,
        memory_dir: PathBuf,
        target: PathBuf,
        staging: PathBuf,
        memory: MmapMut,
    }

    fn byte(page: usize) -> u8 {
        (page % 250) as u8 + 1
    }

    fn map_of(memory: &MmapMut, offset: usize) -> String {
        serde_json::json!([{
            "base_host_virt_addr": memory.as_ptr() as u64,
            "size": memory.len(),
            "offset": offset,
            "page_size": P,
        }])
        .to_string()
    }

    fn fixture() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let resolved = std::fs::canonicalize(root.path()).unwrap();
        let [parent, memory_dir, staging] =
            ["parent", "memory", "staging"].map(|name| resolved.join(name));
        for dir in [&parent, &memory_dir, &staging] {
            std::fs::create_dir(dir).unwrap();
        }
        let target = memory_dir.join("fcvm-memory-old.bin");
        let image: Vec<u8> = (0..PAGES).flat_map(|page| [byte(page); P]).collect();
        std::fs::write(&target, image).unwrap();
        std::os::unix::fs::symlink(&target, parent.join("memory.bin")).unwrap();
        // SAFETY: only the test changes the file, and it reads the mapping before that.
        let memory = unsafe {
            MmapOptions::new()
                .map_copy(&File::open(&target).unwrap())
                .unwrap()
        };
        std::fs::write(staging.join("memory.map"), map_of(&memory, 0)).unwrap();
        Fixture {
            _root: root,
            parent,
            memory_dir,
            target,
            staging,
            memory,
        }
    }

    impl Fixture {
        fn prepare(&self) -> Result<InPlace> {
            let bytes = (PAGES * P) as u64;
            InPlace::prepare(std::process::id(), &self.parent, &self.memory_dir, bytes)
        }

        fn write(&self, prepared: InPlace) -> Result<Written> {
            let map = self.staging.join("memory.map");
            let next = self.memory_dir.join("fcvm-memory-new.bin");
            let link = self.staging.join("memory.bin");
            let written = prepared
                .write(&map, &next, &link, || Ok(()), Ended::of_no_vm())?
                .0;
            Ok(written)
        }
    }

    /// The parent is marked, and the mark flushed, before its file has another name or bytes.
    #[test]
    fn the_mark_is_on_disk_before_the_file_changes() {
        let source = include_str!("in_place.rs");
        for (function, steps) in [
            (
                "pub fn write<T>(",
                &[
                    "File::create_new(&mark)",
                    "take_the_file(&self.parent",
                    ".write_all_at(bytes, at)",
                    "self.file.sync_data()",
                    "flushing the memory file's new name",
                ][..],
            ),
            (
                "fn take_the_file(",
                &[
                    "dir.sync_all()",
                    "failpoint::hit(\"snapshot.in_place.marked\")",
                    "std::fs::rename(file, next)",
                ],
            ),
        ] {
            let body = &source[source.find(function).unwrap()..];
            let body = &body[..body.find("\n}\n").unwrap()];
            let order: Vec<_> = steps
                .iter()
                .map(|step| body.find(step).unwrap_or_else(|| panic!("no {step}")))
                .collect();
            assert!(order.is_sorted(), "{function}: {order:?}");
        }
    }

    /// The file has what the VM's memory had, and only the pages that the VM wrote were written.
    #[test]
    fn the_file_becomes_the_vms_memory() {
        let mut vm = fixture();
        // Written, written over a boundary of the pieces, and filled with zeros.
        vm.memory[3 * P + 5] = 77;
        vm.memory[250 * P..260 * P].fill(99);
        vm.memory[600 * P..601 * P].fill(0);
        // Read only: it is mapped, and is the file's.
        assert_eq!(vm.memory[40 * P], byte(40));
        // Written, and given back: a private mapping has the file's bytes there again.
        vm.memory[700 * P..702 * P].fill(55);
        // SAFETY: the pages are plain bytes, and nothing holds a reference to them.
        unsafe {
            vm.memory
                .unchecked_advise_range(UncheckedAdvice::DontNeed, 700 * P, 2 * P)
                .unwrap();
        }
        let had = vm.memory.to_vec();
        let written = vm.write(vm.prepare().unwrap()).unwrap();
        assert_eq!((written.bytes, written.runs), (12 * PAGE, 3));
        let link = vm.staging.join("memory.bin");
        assert!(std::fs::read(&link).unwrap() == had, "the memory changed");
        assert_eq!(had[700 * P], byte(700));

        // The parent says what it is, and removing it leaves the file.
        ensure_not_consumed("parent", &vm.parent).unwrap_err();
        assert!(!vm.target.exists());
        crate::storage::disk::remove_linked_memory_file(&vm.parent).unwrap();
        assert!(link.exists());
        assert!(!vm.staging.join("memory.map").exists());
    }

    /// Firecracker maps 2 MiB blocks that are holes in the file as fresh memory. What the VM wrote
    /// there is saved, and the rest stays a hole.
    #[test]
    fn fresh_memory_over_a_hole_is_saved_too() {
        let mut vm = fixture();
        // The first 2 MiB are free.
        let file = File::options().write(true).open(&vm.target).unwrap();
        let block = 512 * P;
        let punch = |at: usize, len: usize| {
            use nix::fcntl::{fallocate, FallocateFlags as F};
            let how = F::FALLOC_FL_PUNCH_HOLE | F::FALLOC_FL_KEEP_SIZE;
            fallocate(&file, how, at as i64, len as i64).unwrap();
        };
        punch(0, block);
        // SAFETY: the range is the first half of the test's own mapping, which nothing borrows.
        let fresh = unsafe {
            libc::mmap(
                vm.memory.as_mut_ptr().cast(),
                block,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_FIXED | libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(fresh, libc::MAP_FAILED);
        // A huge page would be the VM's own from its start: the runs are to start where the test
        // writes, so that one crosses the end of the hole within a piece.
        // SAFETY: the range is the mapping that was just made.
        assert_eq!(
            unsafe { libc::madvise(fresh, block, libc::MADV_NOHUGEPAGE) },
            0
        );
        vm.memory[9 * P + 1] = 44;
        // Written with zeros: the VM's own, and nothing that the file needs.
        vm.memory[20 * P..30 * P].fill(0);
        // The same in one run with pages after the hole, where the file has bytes.
        vm.memory[500 * P..520 * P].fill(0);
        vm.memory[700 * P] = 45;
        // Not read from the VM's memory: a page that is only read there is its own from then on.
        let mut had: Vec<u8> = (0..PAGES).flat_map(|page| [byte(page); P]).collect();
        had[..520 * P].fill(0);
        had[9 * P + 1] = 44;
        had[700 * P] = 45;
        vm.write(vm.prepare().unwrap()).unwrap();
        let link = vm.staging.join("memory.bin");
        assert!(std::fs::read(&link).unwrap() == had, "the memory changed");
        let saved = File::open(&link).unwrap();
        assert!(is_hole(&saved, (0, 9 * PAGE)) && is_hole(&saved, (10 * PAGE, 500 * PAGE)));
        assert!(!is_hole(&saved, (9 * PAGE, PAGE)));
    }

    /// Memory that is not the file's is refused where the file has bytes for it.
    #[test]
    fn fresh_memory_over_data_is_refused() {
        let mut vm = fixture();
        // SAFETY: as above.
        let fresh = unsafe {
            libc::mmap(
                vm.memory.as_mut_ptr().cast(),
                512 * P,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_FIXED | libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(fresh, libc::MAP_FAILED);
        let error = format!("{:#}", vm.prepare().unwrap_err());
        assert!(error.contains("does not map all of"), "{error}");
    }

    /// A save that fails before the file has its new path leaves a parent that can be restored:
    /// one that cannot record the file, and one that cannot rename it.
    #[test]
    fn a_save_that_fails_before_the_file_moves_leaves_the_parent_whole() {
        let map = |vm: &Fixture| vm.staging.join("memory.map");
        let link = |vm: &Fixture| vm.staging.join("memory.bin");
        let whole = |vm: &Fixture| {
            ensure_not_consumed("parent", &vm.parent).unwrap();
            let memory = std::fs::read(vm.parent.join("memory.bin")).unwrap();
            assert!((0..PAGES).all(|page| memory[page * P] == byte(page)));
        };
        let mut vm = fixture();
        vm.memory[3 * P] = 77;
        let next = vm.memory_dir.join("fcvm-memory-new.bin");
        let no_record = || -> Result<()> { anyhow::bail!("no space for the record") };
        let save = vm.prepare().unwrap();
        let error = save.write(&map(&vm), &next, &link(&vm), no_record, Ended::of_no_vm());
        assert!(format!("{:#}", error.unwrap_err()).contains("no space"));
        whole(&vm);

        let mut vm = fixture();
        vm.memory[3 * P] = 77;
        let next = vm.memory_dir.join("fcvm-memory-new.bin");
        std::fs::create_dir(&next).unwrap();
        let save = vm.prepare().unwrap();
        let error = save.write(&map(&vm), &next, &link(&vm), || Ok(()), Ended::of_no_vm());
        assert!(format!("{:#}", error.unwrap_err()).contains("renaming"));
        whole(&vm);
    }

    /// Everything that is said no to leaves the parent as it was.
    #[test]
    fn a_file_that_is_not_the_vms_alone_is_not_taken() {
        let whole = |vm: &Fixture| {
            ensure_not_consumed("parent", &vm.parent).unwrap();
            let memory = std::fs::read(vm.parent.join("memory.bin")).unwrap();
            assert!((0..PAGES).all(|page| memory[page * P] == byte(page)));
        };
        let refused = |vm: &Fixture, why: &str| {
            let error = format!("{:#}", vm.prepare().unwrap_err());
            assert!(error.contains(why), "{error}");
            whole(vm);
        };
        let link = |vm: &Fixture, to: &Path| {
            std::fs::remove_file(vm.parent.join("memory.bin")).unwrap();
            std::os::unix::fs::symlink(to, vm.parent.join("memory.bin")).unwrap();
        };

        // The parent's own file, as the snapshot has that many VMs are made from.
        let vm = fixture();
        std::fs::remove_file(vm.parent.join("memory.bin")).unwrap();
        std::fs::copy(&vm.target, vm.parent.join("memory.bin")).unwrap();
        refused(&vm, "not in --memory-dir");
        // A file of another directory.
        let vm = fixture();
        let elsewhere = vm.staging.join("fcvm-memory-old.bin");
        std::fs::copy(&vm.target, &elsewhere).unwrap();
        link(&vm, &elsewhere);
        refused(&vm, "is not one of");
        // A file that has another name too.
        let vm = fixture();
        std::fs::hard_link(&vm.target, vm.staging.join("other")).unwrap();
        refused(&vm, "with one name");
        // A file that the VM's memory does not map, as that of a VM of a memory server.
        let vm = fixture();
        let copy = vm.memory_dir.join("fcvm-memory-copy.bin");
        std::fs::copy(&vm.target, &copy).unwrap();
        link(&vm, &copy);
        refused(&vm, "does not map all of");
        // Memory that Firecracker says is somewhere else in the file than it maps it.
        let vm = fixture();
        let map = vm.staging.join("memory.map");
        let half = PAGES * P / 2;
        let [low, high] = [half, 0].map(|at| vm.memory.as_ptr() as u64 + at as u64);
        let regions = [(low, 0), (high, half)].map(|(address, offset)| {
            serde_json::json!({
                "base_host_virt_addr": address, "size": half, "offset": offset, "page_size": P,
            })
        });
        std::fs::write(&map, serde_json::to_vec(&regions).unwrap()).unwrap();
        let error = format!("{:#}", vm.write(vm.prepare().unwrap()).unwrap_err());
        assert!(error.contains("is not the file's"), "{error}");
        whole(&vm);
    }
}
