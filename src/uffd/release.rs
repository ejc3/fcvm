//! Releasing idle snapshots' memory files from the page cache when a memory server starts.
//!
//! A memory server reads its snapshot's recorded working set through the page cache, and in
//! copy mode it copies each page into the clone. When the page cache still holds another
//! snapshot's memory file that recent restores used, the kernel keeps those pages and evicts
//! the pages the new restore has just read, which are then read again. Measured on a host
//! with 236 GB of memory and two snapshots, A and B, of a 128 GiB guest whose recorded sets
//! are 40 to 42 GiB (#1066):
//!
//! | restore | page cache before it | guest ACK | healthy | read from disk |
//! |---|---|---|---|---|
//! | A | B's memory file, in use for the previous hour | 180 s | 7m20s | 465 GiB |
//! | B | A's memory file, just in use | 58 s | 4m20s | 254 GiB |
//! | A | B's memory file dropped first | 65 s | 2m02s | 112 GiB |
//! | B | A's memory file dropped first | 59 s | 1m51s | 87 GiB |
//!
//! A memory file that is not in the page cache costs its next restore about 40 s (60 s to
//! guest ACK with none of it there, 24 s straight afterwards), so keeping an idle snapshot
//! cached is worth much less than it can cost the next restore of another one. A server that
//! starts therefore asks the kernel to drop the memory file of every other snapshot that
//! nothing is reading.
//!
//! **In use is a lock on the memory file, not a line in fcvm's state.** A memory server holds
//! a shared `flock` on its snapshot's memory file for as long as it serves ([`mark_in_use`],
//! taken before the server maps the file). A pass takes the lock exclusively, without
//! waiting, around each drop. So a pass either finds a server and leaves the file alone, or
//! holds the file while it drops it and a server that starts meanwhile waits those
//! milliseconds and then reads. Two servers that start together cannot drop each other's
//! file, which a scan of the state directory allowed: a server publishes its state after it
//! has started reading. The kernel releases the lock when its holder dies, however it dies,
//! and a snapshot that a running VM was only created from, or is the diff base of, has no
//! server and is released.
//!
//! A restore whose VMM maps the memory file itself (the File backend) starts no server. Its
//! VM manager holds the mark instead, for as long as that VMM process runs
//! (`firecracker::vm::VmManager::mark_memory_in_use`), so a relaunch after a guest reboot or
//! a cold boot after a rejected load does not keep it.
//!
//! `snapshot export` reads a whole memory file through the page cache. It holds the mark
//! while it reads, and when it has read the file it gives it back itself
//! ([`release_unless_in_use`]): dropped at once unless a server or a VM holds the mark, not
//! left for the next server that starts.
//!
//! A snapshot create works beside the snapshot it writes: `<tag>.creating` holds the next
//! generation, and the one it replaces after the two are exchanged. An earlier fcvm moved that
//! one to `<tag>.old`. Its creator holds the tag's
//! lock (`<tag>.lock`) exclusively, not a lock on their memory files, and a drop there would
//! make the create read its own output back from disk. A tag can also end in `.creating` or
//! `.old` and be a complete snapshot of its own, so the name does not tell them apart and the
//! lock does: a pass holds `<tag>.lock` shared, without waiting, while it works on such a
//! directory, and leaves the directory alone when a create holds that lock. A directory a
//! crashed create left behind holds no lock, nothing reads it, and it is released.
//!
//! `POSIX_FADV_DONTNEED` drops the clean pages of a file that no process has mapped. A
//! snapshot in use is skipped whole all the same: the pages its server has read ahead and
//! not touched yet are not mapped, and dropping them would make that server read them again.
//!
//! Not measured: minor mode, hugepage snapshots, and a host whose memory holds both recorded
//! sets and both clones at once.

use nix::fcntl::{posix_fadvise, PosixFadviseAdvice};
use std::fs::File;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;
use tracing::{info, warn};

use crate::storage::snapshot::SNAPSHOT_MEMORY_FILE as MEMORY_FILE;

/// The suffixes `commands::common::snapshot_sibling` gives the directories a snapshot create
/// works in beside the snapshot it writes.
const STAGING_SUFFIXES: [&str; 2] = ["creating", "old"];

/// The tag a directory named `name` would be the staging directory of, if any.
pub(crate) fn staging_tag(name: &str) -> Option<&str> {
    STAGING_SUFFIXES
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix)?.strip_suffix('.'))
        .filter(|tag| !tag.is_empty())
}

/// Hold `tag`'s snapshot lock shared, without waiting, so no create of `tag` can start while
/// a pass works on a directory that would be its staging directory. `None` when a create
/// holds it. The lock file is created when it is missing, as every holder of it does: a
/// create makes it before its staging directory, so a pass that found none and went on
/// without it could miss a create that starts meanwhile.
fn hold_unless_created(snapshot_dir: &Path, tag: &str) -> std::io::Result<Option<File>> {
    let lock = crate::commands::common::snapshot_sibling(&snapshot_dir.join(tag), "lock");
    let file = crate::utils::open_shared_lock_file(&lock)?;
    match file.try_lock_shared().map_err(std::io::Error::from) {
        Ok(()) => Ok(Some(file)),
        Err(error) if error.kind() == ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(error),
    }
}

/// How long a server waits between attempts while a pass holds its memory file.
const IN_USE_RETRY: Duration = Duration::from_millis(10);

/// Mark an open memory file in use for as long as `file`, or a duplicate of it, stays open.
///
/// The mark is a shared `flock`. A release pass holds the file exclusively only around one
/// `posix_fadvise` call, so the wait here is that call's length.
///
/// A reader that cannot take the mark must not read: `snapshot create --consume-parent` takes a
/// memory file without another mark as one that only its own VM reads, and gives its blocks back
/// or writes that VM's pages into it.
pub async fn mark_in_use(file: &File) -> std::io::Result<()> {
    failpoint::fails("memory_file.mark_in_use")?;
    loop {
        // Fully qualified: `std::fs::File` has inherent `try_lock_*` methods with another
        // error type, and inherent methods win over trait methods.
        match file.try_lock_shared().map_err(std::io::Error::from) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                tokio::time::sleep(IN_USE_RETRY).await;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Ask the kernel to drop `file` from the page cache unless a reader holds it in use, which
/// is what a release pass does to each memory file it finds. `Ok(true)` when the request was
/// made, `Ok(false)` when a reader's mark refused it.
///
/// `file` may carry the caller's own mark, so a reader that has finished can give its file
/// back: `flock` converts the lock of the one open file description, so the caller's shared
/// lock does not refuse the exclusive one, and any other reader's does. The caller's mark is
/// released on return, whatever the outcome.
pub fn release_unless_in_use(file: &File) -> std::io::Result<bool> {
    drop_unless_in_use(file, &mut |file| {
        posix_fadvise(file, 0, 0, PosixFadviseAdvice::POSIX_FADV_DONTNEED)
            .map_err(std::io::Error::from)
    })
}

/// Hold `file` exclusively, without waiting, around one `advise` call: a reader's shared lock
/// refuses it (`Ok(false)`), and while it is held a reader that starts waits in
/// [`mark_in_use`]. No lock of this open file description is left behind.
fn drop_unless_in_use(
    file: &File,
    advise: &mut dyn FnMut(&File) -> std::io::Result<()>,
) -> std::io::Result<bool> {
    let outcome = match file.try_lock().map_err(std::io::Error::from) {
        Ok(()) => advise(file).map(|()| true),
        Err(error) if error.kind() == ErrorKind::WouldBlock => Ok(false),
        Err(error) => Err(error),
    };
    // A refused conversion may or may not have dropped the lock it was converting
    // (flock(2)), so the unlock is unconditional.
    let _ = file.unlock();
    outcome
}

/// What one pass over the snapshot directory did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Released {
    /// Memory files the kernel was asked to drop.
    pub released: u64,
    /// Memory files left alone because a reader holds them in use.
    pub in_use: u64,
    /// Directories left alone because a snapshot create holds the lock of the tag they
    /// would be the staging directory of.
    pub staging: u64,
    /// Memory files the kernel refused the lock or the request for.
    pub failed: u64,
}

/// Ask the kernel to drop from the page cache the memory file of every snapshot under
/// `snapshot_dir` that nothing holds in use, except `serving`.
///
/// Best effort: a directory that cannot be read, or a file the kernel refuses, is logged
/// and the restore goes on as it would have without this.
pub fn release_idle_snapshots(snapshot_dir: &Path, serving: &str) -> Released {
    release_with(snapshot_dir, serving, |file| {
        posix_fadvise(file, 0, 0, PosixFadviseAdvice::POSIX_FADV_DONTNEED)
            .map_err(std::io::Error::from)
    })
}

/// [`release_idle_snapshots`] with the kernel call passed in, so a test can refuse it or
/// look at the file while the pass holds it.
fn release_with(
    snapshot_dir: &Path,
    serving: &str,
    mut advise: impl FnMut(&File) -> std::io::Result<()>,
) -> Released {
    let mut done = Released::default();
    let entries = match std::fs::read_dir(snapshot_dir) {
        Ok(entries) => entries,
        Err(error) => {
            if error.kind() != ErrorKind::NotFound {
                warn!(
                    target: "uffd",
                    snapshot_dir = %snapshot_dir.display(),
                    error = %error,
                    "could not list the snapshots to release idle ones from the page cache"
                );
            }
            return done;
        }
    };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name == serving {
            continue;
        }
        // Anything without a memory file is not one: a lock file beside the snapshots, a
        // disk-only snapshot, a snapshot that is being deleted.
        let Ok(file) = File::open(entry.path().join(MEMORY_FILE)) else {
            continue;
        };
        // A directory that would be a staging directory of another tag: held until the drop
        // below is done, so a create of that tag waits for it.
        let no_create = match staging_tag(&name).map(|tag| hold_unless_created(snapshot_dir, tag)) {
            None => Ok(None),
            Some(Ok(Some(lock))) => Ok(Some(lock)),
            Some(Ok(None)) => {
                done.staging += 1;
                continue;
            }
            Some(Err(error)) => Err(error),
        };
        let outcome = match no_create {
            Err(error) => Err(error),
            Ok(_no_create) => drop_unless_in_use(&file, &mut advise),
        };
        match outcome {
            Ok(true) => done.released += 1,
            Ok(false) => done.in_use += 1,
            Err(error) => {
                done.failed += 1;
                if done.failed == 1 {
                    warn!(
                        target: "uffd",
                        snapshot = %name,
                        error = %error,
                        "the kernel refused to lock or to drop an idle snapshot's memory file; \
                         further refusals in this pass are only counted"
                    );
                }
            }
        }
    }
    info!(
        target: "uffd",
        serving,
        released = done.released,
        in_use = done.in_use,
        staging = done.staging,
        failed = done.failed,
        "released the memory files of idle snapshots from the page cache"
    );
    done
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uffd::warmup::testing::{disk_dir, resident_pages, write_incompressible, MIB};
    use memmap2::{Mmap, MmapOptions};

    const LEN: u64 = 4 * MIB;

    /// A snapshot `name` under `root` whose memory file is `LEN` bytes, every one of them in
    /// the page cache. The mapping is for `mincore` only: no page is touched through it, so
    /// none is mapped and the kernel is free to drop them.
    fn cached_snapshot(root: &Path, name: &str) -> Mmap {
        let dir = root.join(name);
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join(MEMORY_FILE);
        let mut file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        write_incompressible(&mut file, LEN).unwrap();
        assert_eq!(std::fs::read(&path).unwrap().len() as u64, LEN);
        // SAFETY: the file is private to this test and is not written again.
        let mmap = unsafe { MmapOptions::new().len(LEN as usize).map(&file) }.unwrap();
        assert!(
            resident_pages(&mmap, 0, LEN) > 0,
            "control: a file that was just written and read is in the page cache"
        );
        mmap
    }

    /// Mechanism: real files, the real page cache, the real posix_fadvise and the real
    /// lock. The idle snapshot's memory file leaves the page cache. The one being served and
    /// the one a reader holds in use keep every page they had.
    #[tokio::test]
    async fn a_pass_drops_idle_snapshots_and_keeps_the_served_one_and_those_in_use() {
        let root = tempfile::tempdir_in(disk_dir()).unwrap();
        let served = cached_snapshot(root.path(), "served");
        let idle = cached_snapshot(root.path(), "idle");
        let named = cached_snapshot(root.path(), "held");
        std::fs::create_dir(root.path().join("no-memory-file")).unwrap();
        std::fs::write(root.path().join("served.lock"), b"").unwrap();
        // A reader of the third snapshot, as a memory server is of its own.
        let reader = File::open(root.path().join("held").join(MEMORY_FILE)).unwrap();
        mark_in_use(&reader).await.unwrap();
        let before = (
            resident_pages(&served, 0, LEN),
            resident_pages(&named, 0, LEN),
        );

        let done = release_idle_snapshots(root.path(), "served");

        assert_eq!(
            done,
            Released {
                released: 1,
                in_use: 1,
                staging: 0,
                failed: 0
            }
        );
        assert_eq!(
            resident_pages(&idle, 0, LEN),
            0,
            "the idle snapshot's memory file is still in the page cache"
        );
        assert_eq!(
            (
                resident_pages(&served, 0, LEN),
                resident_pages(&named, 0, LEN)
            ),
            before,
            "the served snapshot or the one a reader holds in use lost pages"
        );

        // The reader is gone: the same snapshot is idle and the next pass drops it.
        drop(reader);
        let done = release_idle_snapshots(root.path(), "served");
        assert_eq!(done.in_use, 0);
        assert_eq!(
            resident_pages(&named, 0, LEN),
            0,
            "a snapshot whose reader is gone stayed in the page cache"
        );
    }

    /// The race two servers that start together could lose (#1067): a pass decides a file
    /// is idle, the file's own server starts reading, and the pass then drops what that
    /// server read ahead. The pass holds the file exclusively across the drop, so a reader
    /// cannot get its mark in between, and gets it as soon as the pass has moved on.
    #[test]
    fn a_reader_cannot_start_between_a_pass_finding_a_file_idle_and_dropping_it() {
        let root = tempfile::tempdir_in(disk_dir()).unwrap();
        let _idle = cached_snapshot(root.path(), "idle");
        let path = root.path().join("idle").join(MEMORY_FILE);
        let mut refused_during_the_drop = None;

        let done = release_with(root.path(), "served", |_file| {
            let reader = File::open(&path).unwrap();
            refused_during_the_drop = Some(
                reader
                    .try_lock_shared()
                    .map_err(std::io::Error::from)
                    .err()
                    .map(|error| error.kind()),
            );
            Ok(())
        });

        assert_eq!(done.released, 1);
        assert_eq!(
            refused_during_the_drop,
            Some(Some(ErrorKind::WouldBlock)),
            "a reader got its mark while the pass was dropping the file it had found idle"
        );
        let reader = File::open(&path).unwrap();
        reader
            .try_lock_shared()
            .map_err(std::io::Error::from)
            .expect("the pass kept the file locked after it had moved on");
    }

    /// The lock a snapshot create of `tag` holds exclusively for as long as it works in
    /// `<tag>.creating` and `<tag>.old`.
    fn creating(root: &Path, tag: &str) -> File {
        let lock = File::create(root.join(format!("{tag}.lock"))).unwrap();
        lock.try_lock().unwrap();
        lock
    }

    /// A snapshot that is still being written, and the one a create has just replaced, sit
    /// beside the installed snapshots under the names a tag could also have. While their
    /// create holds the tag's lock a pass leaves both alone (#1067), and once it has gone,
    /// what it left behind is released (#1068).
    #[test]
    fn a_staging_directory_is_left_alone_while_its_create_holds_the_tag_lock() {
        let root = tempfile::tempdir_in(disk_dir()).unwrap();
        let writing = cached_snapshot(root.path(), "next.creating");
        let replaced = cached_snapshot(root.path(), "next.old");
        let idle = cached_snapshot(root.path(), "idle");
        let create = creating(root.path(), "next");
        let before = (
            resident_pages(&writing, 0, LEN),
            resident_pages(&replaced, 0, LEN),
        );

        let done = release_idle_snapshots(root.path(), "served");

        assert_eq!(
            done,
            Released {
                released: 1,
                in_use: 0,
                staging: 2,
                failed: 0
            }
        );
        assert_eq!(resident_pages(&idle, 0, LEN), 0);
        assert_eq!(
            (
                resident_pages(&writing, 0, LEN),
                resident_pages(&replaced, 0, LEN)
            ),
            before,
            "a pass dropped pages of a snapshot that a create is writing or has just replaced"
        );

        drop(create);
        let done = release_idle_snapshots(root.path(), "served");
        assert_eq!((done.released, done.staging), (3, 0));
        assert_eq!(
            (
                resident_pages(&writing, 0, LEN),
                resident_pages(&replaced, 0, LEN)
            ),
            (0, 0),
            "what a finished or crashed create left behind stayed in the page cache"
        );
    }

    /// A tag may end in `.old` or `.creating` (#1068): with no create of `daily` running,
    /// `daily.old` and `daily.creating` are snapshots of their own and are released like any.
    #[test]
    fn a_tag_that_ends_like_a_staging_directory_is_released() {
        let root = tempfile::tempdir_in(disk_dir()).unwrap();
        let old = cached_snapshot(root.path(), "daily.old");
        let creating = cached_snapshot(root.path(), "daily.creating");

        let done = release_idle_snapshots(root.path(), "served");

        assert_eq!(
            done,
            Released {
                released: 2,
                in_use: 0,
                staging: 0,
                failed: 0
            }
        );
        assert_eq!(
            (
                resident_pages(&old, 0, LEN),
                resident_pages(&creating, 0, LEN)
            ),
            (0, 0),
            "a snapshot whose tag ends in .old or .creating stayed in the page cache"
        );
    }

    /// A pass that found no create of `daily` running holds `daily.lock` while it drops
    /// `daily.old`, so a create that starts meanwhile waits, instead of moving the snapshot
    /// it replaces into `daily.old` while its pages are being dropped.
    #[test]
    fn a_create_cannot_start_while_a_pass_drops_a_directory_it_could_stage() {
        let root = tempfile::tempdir_in(disk_dir()).unwrap();
        let _old = cached_snapshot(root.path(), "daily.old");
        let lock = root.path().join("daily.lock");
        let mut refused_during_the_drop = None;

        let done = release_with(root.path(), "served", |_file| {
            let create = File::open(&lock).unwrap();
            refused_during_the_drop = Some(
                create
                    .try_lock()
                    .map_err(std::io::Error::from)
                    .err()
                    .map(|error| error.kind()),
            );
            Ok(())
        });

        assert_eq!(done.released, 1);
        assert_eq!(
            refused_during_the_drop,
            Some(Some(ErrorKind::WouldBlock)),
            "a create could start while a pass was dropping a directory it could stage"
        );
        let create = File::open(&lock).unwrap();
        create
            .try_lock()
            .map_err(std::io::Error::from)
            .expect("the pass kept the tag's lock after it had moved on");
    }

    #[test]
    fn a_snapshot_directory_that_does_not_exist_releases_nothing() {
        let root = tempfile::tempdir_in(disk_dir()).unwrap();
        let done = release_idle_snapshots(&root.path().join("missing"), "served");
        assert_eq!(done, Released::default());
    }

    /// A refusal is counted and the pass goes on to the other snapshots.
    #[test]
    fn a_refused_request_is_counted_and_the_other_snapshots_are_still_released() {
        let root = tempfile::tempdir_in(disk_dir()).unwrap();
        let _maps = [
            cached_snapshot(root.path(), "one"),
            cached_snapshot(root.path(), "two"),
            cached_snapshot(root.path(), "three"),
        ];
        let mut asked = 0;
        let done = release_with(root.path(), "served", |_file| {
            asked += 1;
            if asked == 1 {
                Err(std::io::Error::from_raw_os_error(libc::EINVAL))
            } else {
                Ok(())
            }
        });
        assert_eq!(
            done,
            Released {
                released: 2,
                in_use: 0,
                staging: 0,
                failed: 1
            }
        );
    }

    /// A reader that has finished gives its own file back (`release_unless_in_use`): the
    /// file stays when another reader holds it and leaves the page cache when none does.
    /// The reader's own mark never refuses the request and is gone afterwards either way.
    #[tokio::test]
    async fn a_finished_reader_drops_its_file_unless_another_reader_holds_it() {
        let root = tempfile::tempdir_in(disk_dir()).unwrap();
        let cached = cached_snapshot(root.path(), "read");
        let path = root.path().join("read").join(MEMORY_FILE);
        let finished = File::open(&path).unwrap();
        mark_in_use(&finished).await.unwrap();
        let other = File::open(&path).unwrap();
        mark_in_use(&other).await.unwrap();
        let before = resident_pages(&cached, 0, LEN);

        assert!(!release_unless_in_use(&finished).unwrap());
        assert_eq!(
            resident_pages(&cached, 0, LEN),
            before,
            "a file another reader holds in use lost pages"
        );

        // The other reader is gone. `finished` is still open and its mark went with the
        // refused request, or it would refuse this reader's request too.
        drop(other);
        let last = File::open(&path).unwrap();
        mark_in_use(&last).await.unwrap();
        assert!(release_unless_in_use(&last).unwrap());
        assert_eq!(
            resident_pages(&cached, 0, LEN),
            0,
            "a file no reader holds is still in the page cache"
        );
        let pass = File::open(&path).unwrap();
        pass.try_lock()
            .map_err(std::io::Error::from)
            .expect("a reader that gave its file back still holds its mark");
    }
}
