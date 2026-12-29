//! Reads into the guest's page cache, before a snapshot's prepare, the files a restored clone
//! may exec after its restore, so that every clone resumes with them cached.
//!
//! A restore keeps the chronyd it inherited. One that does not answer is killed and a new one
//! started (`agent::ChronydLifecycle`), and the warm-up is for that clone.
//!
//! When every restore started a new chronyd and waited on `chronyc -n sources`, the
//! exec mapped chronyd and its TLS stack, and chronyc its line-editing libraries.
//! Those pages were not in the source guest's page cache, and a clone's root disk is a file
//! of its own on the host, so every clone read them from the device: 557 to 569 reads and
//! 3.83 to 3.88 MiB per clone, measured on three File-backend clones of one snapshot, over
//! 98 percent of it chronyd, chronyc and the libraries they map (libgnutls alone 1.1 MiB).
//!
//! The warm-up reads each file through, so the pages are in the page cache when it returns:
//! `POSIX_FADV_WILLNEED` only queues readahead, and a snapshot taken before the reads land
//! would hold a partly warm cache. It runs before the prepare closes the network gate, so it
//! adds to the time before the pause but not to the gated period. It changes no kernel state
//! a resume has to undo. A file that cannot be read is reported and skipped; the warm-up
//! never fails the prepare.
//!
//! Each file is read twice. One read leaves a page on the inactive list, where a source guest
//! short of memory reclaims it before the pause: in one of four creates read once, chronyd
//! (63 of 81 pages), chronyc (19 of 33) and libgnutls (365 of 531) were partly gone when the
//! snapshot was taken. The second read marks each page accessed again, which moves it to the
//! active list; four creates read twice kept every page of all three. The second pass took
//! 2.3 ms.
//!
//! A guest that is itself a restored clone inherited that page cache, and one that sleeps
//! and wakes over and over (a snapshot per sleep) read the same 11 MiB twice in every
//! prepare, after two `ldd` runs. So a warm-up leaves a record of what it read
//! ([`Record`], in the guest's /run, which is guest memory and so goes with the snapshot).
//! A file whose identity the record holds and whose every page is resident now is not read
//! again: its pages went to the active list when the record was made. A file with a page
//! missing, or changed since, is read twice as before.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

pub const CHRONYD: &str = "/usr/sbin/chronyd";
pub const CHRONYC: &str = "/usr/bin/chronyc";

/// What one warm-up read.
#[derive(Debug, Default)]
pub struct Warmed {
    pub files: usize,
    pub bytes: u64,
    /// The files not read, because an earlier warm-up's pages of them are all resident.
    pub resident: usize,
    pub failed: Vec<(PathBuf, String)>,
    pub elapsed_ms: f64,
    pub second_ms: f64,
}

/// Where a warm-up leaves its [`Record`].
const RECORD: &str = "/run/fc-agent-restore-warmup";

/// What an earlier warm-up read: each file's path with the identity it had then.
#[derive(Debug, Default, PartialEq, Eq)]
struct Record(BTreeMap<PathBuf, String>);

impl Record {
    /// The record at `path`, empty when there is none: every file is read then.
    fn load(path: &Path) -> Self {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        Self(
            text.lines()
                .filter_map(|line| line.split_once('\t'))
                .map(|(identity, path)| (PathBuf::from(path), identity.to_string()))
                .collect(),
        )
    }

    fn save(&self, path: &Path) -> std::io::Result<()> {
        let text: String = self
            .0
            .iter()
            .map(|(path, identity)| format!("{identity}\t{}\n", path.display()))
            .collect();
        // A prepare killed half way leaves the old record or the new one, never a part.
        let staged = path.with_extension("tmp");
        std::fs::write(&staged, text)?;
        std::fs::rename(&staged, path)
    }

    /// Whether the file at `path` is the one the record was made from.
    fn holds(&self, path: &Path) -> bool {
        self.0.get(path).is_some_and(|recorded| {
            std::fs::metadata(path).is_ok_and(|found| identity(&found) == *recorded)
        })
    }
}

fn identity(file: &std::fs::Metadata) -> String {
    format!(
        "{}:{}:{}:{}.{}",
        file.dev(),
        file.ino(),
        file.len(),
        file.mtime(),
        file.mtime_nsec()
    )
}

/// The files a restore execs or maps: chronyd and chronyc, the libraries the dynamic loader
/// resolves for each, and every file the running chronyd maps (which also covers a library
/// it opened at run time).
///
/// The loader is asked (`ldd`, a shell script) only when `record` lacks a file it named
/// before or one of them has changed: what it answers depends on those files alone.
fn restore_files(record: &Record) -> BTreeSet<PathBuf> {
    let mut files = BTreeSet::new();
    let known = [CHRONYD, CHRONYC]
        .iter()
        .all(|exe| record.0.contains_key(Path::new(exe)))
        && record.0.keys().all(|path| record.holds(path));
    if known {
        files.extend(record.0.keys().cloned());
    } else {
        for exe in [CHRONYD, CHRONYC] {
            files.insert(PathBuf::from(exe));
            if let Ok(out) = std::process::Command::new("ldd").arg(exe).output() {
                files.extend(ldd_paths(&String::from_utf8_lossy(&out.stdout)));
            }
        }
    }
    if let Some(pid) = process_named("chronyd") {
        if let Ok(maps) = std::fs::read_to_string(format!("/proc/{pid}/maps")) {
            files.extend(mapped_paths(&maps));
        }
    }
    files
}

/// Read every file in `files` through, once per distinct file, except those `record` holds
/// that are resident whole.
fn warm(files: &BTreeSet<PathBuf>, record: &Record) -> Warmed {
    let started = Instant::now();
    let mut warmed = Warmed::default();
    let mut seen = BTreeSet::new();
    let mut read = Vec::new();
    for path in files {
        let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        if !seen.insert(real.clone()) {
            continue;
        }
        if record.holds(path) && resident(&real).unwrap_or(false) {
            warmed.resident += 1;
            continue;
        }
        match read_through(&real) {
            Ok(bytes) => {
                warmed.files += 1;
                warmed.bytes += bytes;
                read.push(real);
            }
            Err(error) => warmed.failed.push((real, error.to_string())),
        }
    }
    // A second read of each page marks it accessed again, which moves a page the first pass
    // left on the inactive list to the active list.
    let second = Instant::now();
    for real in &read {
        let _ = read_through(real);
    }
    warmed.second_ms = second.elapsed().as_secs_f64() * 1000.0;
    warmed.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    warmed
}

/// The warm-up the prepare runs: [`restore_files`], read through, recorded and logged.
pub fn warm_restore_files() -> Warmed {
    let recorded = Path::new(RECORD);
    let record = Record::load(recorded);
    let files = restore_files(&record);
    let warmed = warm(&files, &record);
    eprintln!(
        "[fc-agent] restore warm-up read {} files, {} KiB, in {:.1} ms (second pass {:.1} ms); \
         {} already resident",
        warmed.files,
        warmed.bytes / 1024,
        warmed.elapsed_ms,
        warmed.second_ms,
        warmed.resident
    );
    let read = Record(
        files
            .iter()
            .filter_map(|path| Some((path.clone(), identity(&std::fs::metadata(path).ok()?))))
            .collect(),
    );
    if read != record && warmed.failed.is_empty() {
        if let Err(error) = read.save(recorded) {
            eprintln!(
                "[fc-agent] restore warm-up could not record what it read in {RECORD}: {error}"
            );
        }
    }
    for (path, error) in &warmed.failed {
        eprintln!(
            "[fc-agent] restore warm-up could not read {}: {error}",
            path.display()
        );
    }
    warmed
}

fn read_through(path: &Path) -> std::io::Result<u64> {
    let mut file = std::fs::File::open(path)?;
    if !file.metadata()?.is_file() {
        return Ok(0);
    }
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0u64;
    loop {
        match file.read(&mut buf) {
            Ok(0) => return Ok(total),
            Ok(n) => total += n as u64,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// Whether every page of the file at `path` is in the page cache. mincore(2) answers from
/// the page cache without touching a page, so a restored guest does not fault the file's
/// memory in from the host to ask.
fn resident(path: &Path) -> std::io::Result<bool> {
    let file = std::fs::File::open(path)?;
    let len = file.metadata()?.len() as usize;
    if len == 0 {
        return Ok(true);
    }
    // SAFETY: a fresh read-only mapping of a file this function holds open; it is only
    // named to mincore and munmap, never read.
    let map = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        )
    };
    if map == libc::MAP_FAILED {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: sysconf reads a constant.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    let mut pages = vec![0u8; len.div_ceil(page)];
    // SAFETY: the mapping is `len` bytes and the vector holds one byte for each of its pages.
    let asked = unsafe { libc::mincore(map, len, pages.as_mut_ptr().cast()) };
    let error = std::io::Error::last_os_error();
    // SAFETY: the mapping made above, which nothing else names.
    unsafe { libc::munmap(map, len) };
    if asked != 0 {
        return Err(error);
    }
    Ok(pages.iter().all(|page| page & 1 == 1))
}

/// The paths in `ldd` output: the target of `name => /path (addr)`, and a bare `/path (addr)`
/// (the loader itself).
fn ldd_paths(out: &str) -> Vec<PathBuf> {
    out.lines()
        .filter_map(|line| {
            let line = line.trim();
            let target = match line.split_once("=>") {
                Some((_, rest)) => rest.trim(),
                None => line,
            };
            let path = target.split_whitespace().next()?;
            path.starts_with('/').then(|| PathBuf::from(path))
        })
        .collect()
}

/// The file paths in a `/proc/<pid>/maps`, without deleted files.
fn mapped_paths(maps: &str) -> Vec<PathBuf> {
    maps.lines()
        .filter_map(|line| {
            let path = line.splitn(6, char::is_whitespace).nth(5)?.trim();
            (path.starts_with('/') && !path.ends_with(" (deleted)")).then(|| PathBuf::from(path))
        })
        .collect()
}

fn process_named(name: &str) -> Option<u32> {
    std::fs::read_dir("/proc")
        .ok()?
        .flatten()
        .find_map(|entry| {
            let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
            let comm = std::fs::read_to_string(entry.path().join("comm")).ok()?;
            (comm.trim() == name).then_some(pid)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ldd_output_yields_each_resolved_library_and_the_loader() {
        let out = "\tlinux-vdso.so.1 (0x0000ffff9c1d0000)\n\
                   \tlibedit.so.2 => /lib/aarch64-linux-gnu/libedit.so.2 (0x0000ffff9c120000)\n\
                   \tlibgnutls.so.30 => /lib/aarch64-linux-gnu/libgnutls.so.30 (0x0000ffff9bf00000)\n\
                   \tlibmissing.so.1 => not found\n\
                   \t/lib/ld-linux-aarch64.so.1 (0x0000ffff9c190000)\n";
        assert_eq!(
            ldd_paths(out),
            vec![
                PathBuf::from("/lib/aarch64-linux-gnu/libedit.so.2"),
                PathBuf::from("/lib/aarch64-linux-gnu/libgnutls.so.30"),
                PathBuf::from("/lib/ld-linux-aarch64.so.1"),
            ]
        );
    }

    #[test]
    fn maps_yield_mapped_files_but_not_anonymous_or_deleted_ones() {
        let maps = "aaaab0000000-aaaab0040000 r-xp 00000000 fe:00 1234   /usr/sbin/chronyd\n\
                    aaaab0050000-aaaab0060000 rw-p 00000000 00:00 0 \n\
                    ffff9bf00000-ffff9c080000 r-xp 00000000 fe:00 5678   /usr/lib/aarch64-linux-gnu/libgnutls.so.30.37.1\n\
                    ffff9c200000-ffff9c201000 r--p 00000000 fe:00 9999   /tmp/gone (deleted)\n\
                    ffffd0000000-ffffd0021000 rw-p 00000000 00:00 0      [stack]\n";
        assert_eq!(
            mapped_paths(maps),
            vec![
                PathBuf::from("/usr/sbin/chronyd"),
                PathBuf::from("/usr/lib/aarch64-linux-gnu/libgnutls.so.30.37.1"),
            ]
        );
    }

    #[test]
    fn a_warm_up_reads_each_distinct_file_through_and_reports_what_it_could_not() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        std::fs::write(&a, vec![7u8; 3 << 20]).unwrap();
        let link = dir.path().join("link-to-a");
        std::os::unix::fs::symlink(&a, &link).unwrap();
        let files: BTreeSet<PathBuf> = [a.clone(), link, dir.path().join("missing")].into();
        let warmed = warm(&files, &Record::default());
        assert_eq!(
            warmed.files, 1,
            "a file reached through a link is read once"
        );
        assert_eq!(
            warmed.bytes,
            3 << 20,
            "the whole file is read, not its first buffer"
        );
        assert_eq!(warmed.failed.len(), 1);
    }

    /// A second warm-up reads nothing while the files it recorded are unchanged and
    /// resident, and reads a file that has changed or lost a page. The record survives a
    /// save and a load.
    #[test]
    fn a_file_an_earlier_warm_up_read_is_read_again_only_when_changed_or_evicted() {
        // On a disk: a tmpfs file is resident whatever is dropped.
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let [kept, changed, evicted] = ["kept", "changed", "evicted"].map(|name| {
            let path = dir.path().join(name);
            std::fs::write(&path, vec![7u8; 1 << 20]).unwrap();
            std::fs::File::open(&path).unwrap().sync_all().unwrap();
            path
        });
        let files: BTreeSet<PathBuf> = [kept.clone(), changed.clone(), evicted.clone()].into();
        let first = warm(&files, &Record::default());
        assert_eq!((first.files, first.resident), (3, 0));
        let saved = dir.path().join("record");
        Record(
            files
                .iter()
                .map(|path| (path.clone(), identity(&std::fs::metadata(path).unwrap())))
                .collect(),
        )
        .save(&saved)
        .unwrap();
        let record = Record::load(&saved);

        let again = warm(&files, &record);
        assert_eq!(
            (again.files, again.bytes, again.resident),
            (0, 0, 3),
            "unchanged, resident files were read again"
        );

        std::fs::write(&changed, vec![8u8; 2 << 20]).unwrap();
        let file = std::fs::File::open(&evicted).unwrap();
        // SAFETY: advice on a descriptor this test owns.
        let dropped =
            unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
        assert_eq!(dropped, 0);
        assert!(!resident(&evicted).unwrap(), "the file was not evicted");
        let after = warm(&files, &record);
        assert_eq!(
            (after.files, after.bytes, after.resident),
            (2, 3 << 20, 1),
            "a changed or evicted file was not read"
        );
    }
}
