//! Walking the holes of a file that was just written, on btrfs.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::FileExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use fcvm::uffd::try_for_each_data_run;

const PAGE: u64 = 4096;
/// Pages of data, each with a page of hole behind it. Each is a write of its own for the disk.
/// Most flushes of 60,000 took under a second, but one in twelve took 12 to 22 s, with one
/// write in flight at a time. This many leave room for that within the bounds.
const RUNS: u64 = 15_000;
/// For the whole walk. The kernel starts to write a dirty page back after 30 s by itself, so
/// the bound is below that.
const WALK: Duration = Duration::from_secs(20);
/// For reading the page of every hole beside the walk.
const READS: Duration = Duration::from_secs(10);

/// The holes of a memory image that is still dirty in the page cache are listed within the
/// bound, and so are reads of it at the same time.
///
/// btrfs answers SEEK_DATA and SEEK_HOLE under a lock on the rest of the file, and looks at
/// every dirty run of it meanwhile. A walk of n dirty runs is then n * n work, and the reads
/// that miss the page cache, and the writeback that would end it, wait for the same lock: a
/// memory server started on such a file served its clone nothing for 15 minutes.
#[test]
fn a_file_with_many_dirty_runs_is_walked_and_read_in_time() {
    walk_and_read_dirty_runs(&tempfile::tempfile_in(btrfs_store()).unwrap());
}

/// The same on an overlay that is mounted `volatile` over btrfs, where `fsync` and `fdatasync`
/// return at once and write nothing. podman mounts the root of a `--rm` container so.
#[test]
fn a_file_with_many_dirty_runs_is_walked_in_time_on_a_volatile_overlay() {
    let overlay = VolatileOverlay::new();
    walk_and_read_dirty_runs(&overlay.create("memory"));
}

fn btrfs_store() -> std::path::PathBuf {
    let data_dir = fcvm::paths::data_dir();
    std::fs::create_dir_all(&data_dir).unwrap();
    assert_eq!(
        nix::sys::statfs::statfs(&data_dir)
            .unwrap()
            .filesystem_type(),
        nix::sys::statfs::BTRFS_SUPER_MAGIC,
        "{} is not on btrfs, where this test could not fail",
        data_dir.display()
    );
    data_dir
}

/// An overlay mounted `volatile` over the btrfs store, in a mount namespace of its own that its
/// process keeps. The process removes what the overlay wrote once its stdin is closed, which
/// happens also when this test is killed.
struct VolatileOverlay {
    keeper: Child,
    dir: std::path::PathBuf,
}

impl VolatileOverlay {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("volatile-overlay-")
            .tempdir_in(btrfs_store())
            .unwrap()
            .keep();
        let script = "cd \"$1\" && mkdir lower upper work merged \
            && mount -t overlay overlay \
                -o lowerdir=lower,upperdir=upper,workdir=work,userxattr,volatile merged \
            && echo mounted && cat; cd / && umount -l \"$1/merged\"; rm -rf \"$1\"";
        let mut keeper = Command::new("unshare")
            .args(["--user", "--map-root-user", "--mount"])
            .args(["sh", "-c", script, "sh"])
            .arg(&dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut said = String::new();
        BufReader::new(keeper.stdout.take().unwrap())
            .read_line(&mut said)
            .unwrap();
        assert_eq!(said, "mounted\n", "the overlay was not mounted");
        Self { keeper, dir }
    }

    /// Make the file `name` on the overlay, as its process sees it.
    fn create(&self, name: &str) -> File {
        let merged = self.dir.join("merged");
        let root = format!("/proc/{}/root", self.keeper.id());
        let path = std::path::Path::new(&root).join(merged.strip_prefix("/").unwrap());
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path.join(name))
            .unwrap();
        assert_eq!(
            nix::sys::statfs::fstatfs(&file).unwrap().filesystem_type(),
            nix::sys::statfs::OVERLAYFS_SUPER_MAGIC
        );
        file
    }
}

impl Drop for VolatileOverlay {
    fn drop(&mut self) {
        drop(self.keeper.stdin.take());
        let _ = self.keeper.wait();
    }
}

fn walk_and_read_dirty_runs(file: &File) {
    let len = RUNS * 2 * PAGE;
    file.set_len(len).unwrap();
    let data = [0xAB; PAGE as usize];
    for run in 0..RUNS {
        file.write_all_at(&data, run * 2 * PAGE).unwrap();
    }

    let started = Instant::now();
    let (walked, read) = std::thread::scope(|scope| {
        let reader = scope.spawn(|| read_holes(file));
        let mut runs = 0;
        let walked = try_for_each_data_run(file, len, |start, end| {
            anyhow::ensure!(
                started.elapsed() < WALK,
                "{runs} of {RUNS} runs in {WALK:?}"
            );
            assert_eq!((start, end), (runs * 2 * PAGE, (runs * 2 + 1) * PAGE));
            runs += 1;
            Ok(())
        })
        .map(|()| (runs, started.elapsed()));
        (walked, reader.join().unwrap())
    });
    println!("walked: {walked:?}, holes read: {read:?}");
    assert!(
        matches!(walked, Ok((RUNS, took)) if took < WALK)
            && matches!(read, (RUNS, took) if took < READS),
        "walked: {walked:?}, holes read: {read:?}"
    );
}

/// Read the page of each hole, none of which is in the page cache, until the bound: how many
/// were read, and in what time.
fn read_holes(file: &File) -> (u64, Duration) {
    // One page a read, as a fault of the guest is.
    let advice = nix::fcntl::PosixFadviseAdvice::POSIX_FADV_RANDOM;
    nix::fcntl::posix_fadvise(file, 0, 0, advice).unwrap();
    let started = Instant::now();
    let mut page = [0xFF; PAGE as usize];
    let mut read = 0;
    while read < RUNS && started.elapsed() < READS {
        file.read_exact_at(&mut page, (read * 2 + 1) * PAGE)
            .unwrap();
        assert_eq!(page, [0; PAGE as usize]);
        read += 1;
    }
    (read, started.elapsed())
}
