//! Reads into the guest's page cache, before a snapshot's prepare, the files a restored clone
//! execs after its restore, so that every clone resumes with them cached.
//!
//! A restore retires the chronyd it inherited, steps the clock, and starts a fresh chronyd,
//! then waits on `chronyc -n sources` (`agent::spawn_chronyd`, `restore::FreshChronyd`). The
//! fresh exec maps chronyd and its TLS stack, and chronyc maps its line-editing libraries.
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

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Instant;

pub const CHRONYD: &str = "/usr/sbin/chronyd";
pub const CHRONYC: &str = "/usr/bin/chronyc";

/// What one warm-up read.
#[derive(Debug, Default)]
pub struct Warmed {
    pub files: usize,
    pub bytes: u64,
    pub failed: Vec<(PathBuf, String)>,
    pub elapsed_ms: f64,
    pub second_ms: f64,
}

/// The files a restore execs or maps: chronyd and chronyc, the libraries the dynamic loader
/// resolves for each, and every file the running chronyd maps (which also covers a library
/// it opened at run time).
pub fn restore_files() -> BTreeSet<PathBuf> {
    let mut files = BTreeSet::new();
    for exe in [CHRONYD, CHRONYC] {
        files.insert(PathBuf::from(exe));
        if let Ok(out) = std::process::Command::new("ldd").arg(exe).output() {
            files.extend(ldd_paths(&String::from_utf8_lossy(&out.stdout)));
        }
    }
    if let Some(pid) = process_named("chronyd") {
        if let Ok(maps) = std::fs::read_to_string(format!("/proc/{pid}/maps")) {
            files.extend(mapped_paths(&maps));
        }
    }
    files
}

/// Read every file in `files` through, once per distinct file.
pub fn warm(files: &BTreeSet<PathBuf>) -> Warmed {
    let started = Instant::now();
    let mut warmed = Warmed::default();
    let mut seen = BTreeSet::new();
    for path in files {
        let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        if !seen.insert(real.clone()) {
            continue;
        }
        match read_through(&real) {
            Ok(bytes) => {
                warmed.files += 1;
                warmed.bytes += bytes;
            }
            Err(error) => warmed.failed.push((real, error.to_string())),
        }
    }
    // A second read of each page marks it accessed again, which moves a page the first pass
    // left on the inactive list to the active list.
    let second = Instant::now();
    for real in &seen {
        let _ = read_through(real);
    }
    warmed.second_ms = second.elapsed().as_secs_f64() * 1000.0;
    warmed.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    warmed
}

/// The warm-up the prepare runs: [`restore_files`], read through, and logged.
pub fn warm_restore_files() -> Warmed {
    let warmed = warm(&restore_files());
    eprintln!(
        "[fc-agent] restore warm-up read {} files, {} KiB, in {:.1} ms (second pass {:.1} ms)",
        warmed.files,
        warmed.bytes / 1024,
        warmed.elapsed_ms,
        warmed.second_ms
    );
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
        let warmed = warm(&files);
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
}
