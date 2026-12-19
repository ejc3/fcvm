//! Walking the holes of a file that was just written, on btrfs.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::time::{Duration, Instant};

use fcvm::uffd::try_for_each_data_run;

const PAGE: u64 = 4096;
/// Pages of data, each with a page of hole behind it.
const RUNS: u64 = 60_000;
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
    let data_dir = fcvm::paths::data_dir();
    std::fs::create_dir_all(&data_dir).unwrap();
    let file = tempfile::tempfile_in(&data_dir).unwrap();
    assert_eq!(
        nix::sys::statfs::fstatfs(&file).unwrap().filesystem_type(),
        nix::sys::statfs::BTRFS_SUPER_MAGIC,
        "{} is not on btrfs, where this test could not fail",
        data_dir.display()
    );
    let len = RUNS * 2 * PAGE;
    file.set_len(len).unwrap();
    let data = [0xAB; PAGE as usize];
    for run in 0..RUNS {
        file.write_all_at(&data, run * 2 * PAGE).unwrap();
    }

    let started = Instant::now();
    let (walked, read) = std::thread::scope(|scope| {
        let reader = scope.spawn(|| read_holes(&file));
        let mut runs = 0;
        let walked = try_for_each_data_run(&file, len, |start, end| {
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
