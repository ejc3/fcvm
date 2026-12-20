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

/// A GPU restore copies the memory file into its hugepages and waits for that copy. When a fleet
/// host wakes, its store was unpacked seconds before, and the copy must not wait until the file
/// has reached the disk: the phones took 17 to 19 s to restore that way, against 7 s before.
///
/// The pages of the file are still waiting for the disk after the copy. The kernel may write them
/// out by itself at any moment, so one file of ten has to wait before and after its copy. A copy
/// that writes the file out leaves none waiting. The walk that does write them out is the control.
#[test]
fn a_fill_of_guest_memory_does_not_wait_for_the_disk() {
    let dir = tempfile::tempdir_in(btrfs_store()).unwrap();
    let left_waiting = (0..10).any(|n| {
        let path = dir.path().join(format!("memory-{n}.bin"));
        let waited = write_and_fill(&path);
        println!("file {n} waits for the disk before and after the fill: {waited:?}");
        waited == (true, true)
    });
    assert!(
        left_waiting,
        "the fill wrote the memory file to the disk first"
    );
}

/// Write a memory file at `path` and fill guest memory from it. Returns whether the file waits for
/// the disk before the fill, and after it.
fn write_and_fill(path: &std::path::Path) -> (bool, bool) {
    let file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
        .unwrap();
    let len = 64 << 20;
    file.set_len(len).unwrap();
    file.write_all_at(&vec![0xAB; 16 << 20], 0).unwrap();
    file.write_all_at(&vec![0xCD; 16 << 20], 32 << 20).unwrap();
    let before = waits_for_the_disk(&file);

    let filled = tempfile::tempfile().unwrap();
    filled.set_len(len).unwrap();
    let stats = fcvm::storage::hugepage_spares::fill_from(&filled, path, 4, None).unwrap();
    let after = waits_for_the_disk(&file);
    assert_eq!(stats.data_mib + stats.hole_mib, 64);
    let (mut want, mut got) = (vec![0; len as usize], vec![0; len as usize]);
    file.read_exact_at(&mut want, 0).unwrap();
    filled.read_exact_at(&mut got, 0).unwrap();
    assert!(want == got, "the fill's copy differs from the memory file");

    try_for_each_data_run(&file, len, |_, _| Ok(())).unwrap();
    assert!(!waits_for_the_disk(&file), "the control wrote nothing");
    (before, after)
}

/// Whether the first data of `file` is only in the page cache: FIEMAP, asked not to write
/// anything, says that its place on the disk is not chosen yet.
fn waits_for_the_disk(file: &File) -> bool {
    use std::os::fd::AsRawFd;
    const FS_IOC_FIEMAP: libc::c_ulong = 0xC020_660B;
    const FIEMAP_EXTENT_DELALLOC: u32 = 4;
    #[repr(C)]
    #[derive(Default)]
    struct Fiemap {
        start: u64,
        length: u64,
        flags: u32,
        mapped_extents: u32,
        extent_count: u32,
        reserved: u32,
        /// The first extent: its offsets and length, then its flags.
        extent: [u64; 5],
        extent_flags: u32,
        extent_reserved: [u32; 3],
    }
    let mut map = Fiemap {
        length: u64::MAX,
        extent_count: 1,
        ..Default::default()
    };
    // SAFETY: `map` is a struct fiemap with room for one struct fiemap_extent.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), FS_IOC_FIEMAP as _, &mut map) };
    assert_eq!(rc, 0, "FIEMAP: {}", std::io::Error::last_os_error());
    assert_eq!(map.mapped_extents, 1, "the file has no data");
    map.extent_flags & FIEMAP_EXTENT_DELALLOC != 0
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
