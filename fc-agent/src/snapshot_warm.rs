//! Read the files a restored clone runs into the page cache before a snapshot pause.
//!
//! A memory snapshot holds the guest's page cache, and a clone of it reads from its own
//! copy of the disks every file page the snapshot does not hold. A source that has never
//! been restored (a cold boot) holds little of what a restore runs: the container's
//! loader and binary, fc-agent, and the programs the restore spawns. Measured on clones of
//! a cold-booted nginx source, each read 25 files and 4.5 to 5.1 MB from its disk between
//! restore and healthy; clones of a source that had itself been restored read 1.3 to
//! 3.4 MB.
//!
//! So before every snapshot the prepare reads, each file once:
//! - every regular file mapped by any process in the guest (`/proc/<pid>/maps`), opened
//!   through that process's root, so a container's files are read from its overlay;
//! - the programs the restore spawns ([`crate::restore_programs`]) and the shared
//!   libraries they load (as `ldd` resolves them).
//!
//! It is bounded by bytes ([`WARM_BUDGET_BYTES`], files larger than
//! [`WARM_MAX_FILE_BYTES`] are skipped) and by time ([`WARM_DEADLINE`]). Files are opened
//! with `O_NOATIME`, so the reads leave no inode for the clones to write back. The
//! snapshot is correct without it; only its clones' reads depend on it.

use std::collections::HashSet;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The most the prepare reads.
pub const WARM_BUDGET_BYTES: u64 = 64 << 20;
/// A file larger than this is not read (podman's binary is 35 MB).
pub const WARM_MAX_FILE_BYTES: u64 = 16 << 20;
/// How long the prepare reads before it goes on without the rest.
pub const WARM_DEADLINE: Duration = Duration::from_secs(5);

/// What one warm-up read.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Warmed {
    pub files: usize,
    pub bytes: u64,
    /// Files skipped because they were larger than the per-file cap.
    pub too_large: usize,
    /// Files left unread because the byte budget or the deadline ran out.
    pub left: usize,
    pub errors: usize,
    pub first_error: Option<String>,
}

/// The paths of the regular files a `/proc/<pid>/maps` listing maps: the sixth field
/// onwards of each line whose inode is not 0, except deleted files and devices.
pub fn mapped_paths(maps: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for line in maps.lines() {
        let mut rest = line;
        let mut fields = Vec::with_capacity(5);
        for _ in 0..5 {
            let rest_trimmed = rest.trim_start();
            let end = rest_trimmed.find(' ').unwrap_or(rest_trimmed.len());
            fields.push(&rest_trimmed[..end]);
            rest = &rest_trimmed[end..];
        }
        let path = rest.trim();
        if fields.len() < 5 || fields[4] == "0" || !path.starts_with('/') {
            continue;
        }
        if path.ends_with(" (deleted)") || path.starts_with("/dev/") || path.starts_with("/memfd:")
        {
            continue;
        }
        if !paths.iter().any(|p| p == path) {
            paths.push(path.to_string());
        }
    }
    paths
}

/// The files every process maps, each as a path through that process's root.
fn mapped_files(proc_root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return files;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .filter(|n| n.bytes().all(|b| b.is_ascii_digit()))
        else {
            continue;
        };
        let dir = proc_root.join(pid);
        let Ok(maps) = std::fs::read_to_string(dir.join("maps")) else {
            continue;
        };
        for path in mapped_paths(&maps) {
            files.push(dir.join("root").join(path.trim_start_matches('/')));
        }
    }
    files
}

/// The shared libraries and loader an `ldd` listing names, as absolute paths.
pub fn ldd_paths(listing: &str) -> Vec<PathBuf> {
    listing
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            let path = match line.split_once(" => ") {
                Some((_, right)) => right.split(" (").next()?,
                None => line.split(" (").next()?,
            };
            path.starts_with('/').then(|| PathBuf::from(path))
        })
        .collect()
}

/// `program` as a path: itself when absolute, else the first match on `PATH`.
fn resolve(program: &str, path_var: &str) -> Option<PathBuf> {
    if program.starts_with('/') {
        return Some(PathBuf::from(program));
    }
    path_var
        .split(':')
        .map(|dir| Path::new(dir).join(program))
        .find(|candidate| candidate.is_file())
}

/// The restore's programs and the libraries they load.
fn program_files(programs: &[String]) -> Vec<PathBuf> {
    let path_var = std::env::var("PATH")
        .unwrap_or_else(|_| "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into());
    let mut files = Vec::new();
    for program in programs {
        let Some(binary) = resolve(program, &path_var) else {
            continue;
        };
        if let Ok(out) = std::process::Command::new("ldd").arg(&binary).output() {
            files.extend(ldd_paths(&String::from_utf8_lossy(&out.stdout)));
        }
        files.push(binary);
    }
    files
}

/// Read each of `paths` once (by inode), in order, within `budget` bytes and before
/// `deadline`.
pub fn read_files(paths: &[PathBuf], budget: u64, max_file: u64, deadline: Instant) -> Warmed {
    let mut warmed = Warmed::default();
    let mut seen = HashSet::new();
    let mut buffer = vec![0u8; 1 << 20];
    for (index, path) in paths.iter().enumerate() {
        if Instant::now() >= deadline || warmed.bytes >= budget {
            warmed.left = paths.len() - index;
            break;
        }
        let opened = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOATIME)
            .open(path)
            .or_else(|_| std::fs::File::open(path));
        let mut file = match opened {
            Ok(file) => file,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    warmed.errors += 1;
                    warmed
                        .first_error
                        .get_or_insert(format!("{}: {error}", path.display()));
                }
                continue;
            }
        };
        let Ok(meta) = file.metadata() else {
            continue;
        };
        if !meta.is_file() || !seen.insert((meta.dev(), meta.ino())) {
            continue;
        }
        if meta.len() > max_file || warmed.bytes + meta.len() > budget {
            warmed.too_large += usize::from(meta.len() > max_file);
            warmed.left += usize::from(meta.len() <= max_file);
            continue;
        }
        loop {
            match file.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => warmed.bytes += n as u64,
                Err(error) => {
                    warmed.errors += 1;
                    warmed
                        .first_error
                        .get_or_insert(format!("{}: {error}", path.display()));
                    break;
                }
            }
        }
        warmed.files += 1;
    }
    warmed
}

/// Read the restore's programs and every mapped file into the page cache. Logs what it
/// read and never fails: a snapshot taken without it is correct.
pub async fn warm_page_cache() {
    let started = Instant::now();
    let task = tokio::task::spawn_blocking(move || {
        let mut paths = program_files(&crate::restore_programs::programs());
        paths.extend(mapped_files(Path::new("/proc")));
        read_files(
            &paths,
            WARM_BUDGET_BYTES,
            WARM_MAX_FILE_BYTES,
            started + WARM_DEADLINE,
        )
    });
    match task.await {
        Ok(warmed) => eprintln!(
            "[fc-agent] snapshot prepare read the restore's files into the page cache: \
             files={} bytes={} too_large={} left={} errors={}{} elapsed_ms={}",
            warmed.files,
            warmed.bytes,
            warmed.too_large,
            warmed.left,
            warmed.errors,
            warmed
                .first_error
                .map(|e| format!(" first_error=\"{e}\""))
                .unwrap_or_default(),
            started.elapsed().as_millis()
        ),
        Err(error) => {
            eprintln!("[fc-agent] snapshot prepare: the page cache warm-up failed: {error}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_name_each_regular_file_once() {
        let maps = "\
aaaa-bbbb r--p 00000000 fd:01 1234   /usr/sbin/nginx
bbbb-cccc r-xp 00010000 fd:01 1234   /usr/sbin/nginx
cccc-dddd rw-p 00000000 00:00 0      [heap]
dddd-eeee rw-s 00000000 00:01 77     /dev/zero (deleted)
eeee-ffff r--p 00000000 00:05 88     /memfd:x (deleted)
ffff-0000 r--p 00000000 fd:01 99     /usr/lib/a file with spaces.so
0000-1111 r--p 00000000 fd:01 55     /var/lib/gone.so (deleted)
1111-2222 rw-p 00000000 00:00 0
";
        assert_eq!(
            mapped_paths(maps),
            vec!["/usr/sbin/nginx", "/usr/lib/a file with spaces.so"]
        );
    }

    #[test]
    fn ldd_listings_give_the_loaded_paths() {
        let listing = "\tlinux-vdso.so.1 (0x0000ebb5a444f000)\n\
\tlibm.so.6 => /lib/aarch64-linux-gnu/libm.so.6 (0x0000ebb5a42e0000)\n\
\tlibgone.so.1 => not found\n\
\t/lib/ld-linux-aarch64.so.1 (0x0000ebb5a4410000)\n";
        assert_eq!(
            ldd_paths(listing),
            vec![
                PathBuf::from("/lib/aarch64-linux-gnu/libm.so.6"),
                PathBuf::from("/lib/ld-linux-aarch64.so.1")
            ]
        );
    }

    /// Each inode is read once, a file over the per-file cap is skipped, and the byte
    /// budget stops the reads.
    #[test]
    fn reads_are_once_per_inode_and_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        let big = dir.path().join("big");
        std::fs::write(&a, vec![1u8; 3000]).unwrap();
        std::fs::write(&b, vec![2u8; 5000]).unwrap();
        std::fs::write(&big, vec![3u8; 9000]).unwrap();
        let link = dir.path().join("a-link");
        std::fs::hard_link(&a, &link).unwrap();
        let far = Instant::now() + Duration::from_secs(60);
        let paths = vec![
            a.clone(),
            link,
            big.clone(),
            dir.path().join("missing"),
            b.clone(),
        ];
        let warmed = read_files(&paths, 1 << 20, 8192, far);
        assert_eq!((warmed.files, warmed.bytes, warmed.too_large), (2, 8000, 1));
        assert_eq!(warmed.errors, 0);
        let warmed = read_files(&[a, b], 4000, 8192, far);
        assert_eq!((warmed.files, warmed.bytes, warmed.left), (1, 3000, 1));
    }

    /// The prepare warms the page cache before its boundary, while the container still
    /// runs and the gate is open, as it does for every snapshot.
    #[test]
    fn the_prepare_warms_the_page_cache_before_its_boundary() {
        let source = include_str!("snapshot_network.rs");
        let start = source
            .find("pub async fn prepare_snapshot_network(")
            .expect("prepare_snapshot_network is gone");
        let body = &source[start..start + source[start..].find("\n}\n").unwrap()];
        let warmed = body
            .find("crate::snapshot_warm::warm_page_cache().await;")
            .expect("the prepare no longer warms the page cache");
        let boundary = body
            .find("prepare_snapshot_network_in(")
            .expect("the prepare no longer runs its boundary");
        assert!(warmed < boundary, "warmed={warmed} boundary={boundary}");
    }
}
