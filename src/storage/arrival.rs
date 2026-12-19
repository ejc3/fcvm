//! A disk file that another process is still filling.
//!
//! Beside such a file, at its path with `.arriving` added, lies a table of 32-bit words in the
//! host's byte order: the piece size in bytes, then one state per piece. Firecracker's block
//! device waits for the pieces a request touches, so a VM can start on such a disk. The process
//! that fills it checks each piece before it stores [`PRESENT`]. It never removes the table: by
//! then the path can be another file's. A table in which every piece is present says that the
//! file is whole, and since when ([`digest_of_arrived`]).
//! The table may also be a link to one that lies in memory, where no store waits for the disk.
//! What fcvm does with the file until then:
//!
//! - a clone takes the file and its table (a copy would lack what arrives later);
//! - nothing reads it whole, to hash or to sync it;
//! - a VM on it is not snapshotted, its snapshot is not exported, and no VM boots on it without
//!   a memory image ([`ensure_whole`]);
//! - it is one of a snapshot's disks or a storage image, no other file;
//! - an image disk in this state counts as one that this host does not have: whoever filled it
//!   may be gone. It is replaced under the lock of its image, and a restore holds that lock from
//!   its check of the disk until the VMM has it open.

use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// The state of a piece that has arrived.
pub const PRESENT: u32 = 1;

/// The table of the file at `path`, whether it has one or not.
pub fn table_of(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".arriving");
    PathBuf::from(name)
}

/// The mark beside a disk whose reads are recorded ([`super::disk_reads`]). Its table says
/// that every piece is missing although the disk has them all, until the guest uses each one,
/// so what [`ensure_whole`] refuses is a recording, not an arrival.
pub fn recording_mark_of(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".recorded");
    PathBuf::from(name)
}

/// Whether `path` is where the table of a file belongs.
pub fn is_table(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == "arriving")
}

/// Whether the file at `path` lacks pieces.
pub fn is_incomplete(path: &Path) -> Result<bool> {
    let table = table_of(path);
    let words = match std::fs::read(&table) {
        Ok(words) => words,
        // A link whose table is gone, as one in memory is after a restart, says that the file was
        // arriving, and not that it is whole.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(std::fs::symlink_metadata(&table).is_ok())
        }
        Err(error) => return Err(error).with_context(|| format!("reading {}", table.display())),
    };
    Ok(words
        .chunks(4)
        .skip(1)
        .any(|word| word != PRESENT.to_ne_bytes()))
}

/// Whether the file at `path` is there and has all its pieces. It stays so: only a file that
/// lacks pieces is replaced.
pub fn is_whole(path: &Path) -> Result<bool> {
    is_whole_with(path, is_incomplete)
}

/// [`is_whole`] with the look at the table passed in, for the test.
fn is_whole_with(path: &Path, is_incomplete: impl Fn(&Path) -> Result<bool>) -> Result<bool> {
    // A replacement removes the file, then its table, and then links another file. So where the
    // same file is there before and after the look, the table was its own.
    let inode = || std::fs::metadata(path).ok().map(|found| found.ino());
    let before = inode();
    Ok(before.is_some() && !is_incomplete(path)? && inode() == before)
}

/// Refuse to `act` on the disk at `path` while it lacks pieces: whoever copies it, reads it as a
/// whole or gives it to a VMM that was not asked whether it waits gets zeros for them.
pub fn ensure_whole(path: &Path, act: &str) -> Result<()> {
    if is_whole(path)? {
        return Ok(());
    }
    if let Err(error) = std::fs::metadata(path) {
        // A clone took the disk while it was still arriving, and left its marker (#2775).
        let marker = super::disk::taken_marker_of(path);
        if error.kind() == std::io::ErrorKind::NotFound
            && std::fs::symlink_metadata(&marker).is_ok()
        {
            anyhow::bail!(super::disk::taken_disk_refusal(path, &marker, act));
        }
        return Err(error).with_context(|| format!("looking for the disk {}", path.display()));
    }
    if std::fs::symlink_metadata(recording_mark_of(path)).is_ok() {
        anyhow::bail!(
            "the reads of the disk {} are being recorded (--record-disk-reads), so it counts as \
             incomplete until the guest has used every piece of it; {act} once the guest has \
             used every piece of its disks, or use a clone started without --record-disk-reads",
            path.display()
        )
    }
    anyhow::bail!(
        "the disk {} is still arriving from the archive its snapshot came in; {act} once it is \
         whole",
        path.display()
    )
}

/// The files in `dir` that lack pieces: a snapshot's disks, or a VM's.
pub fn incomplete_in(dir: &Path) -> Result<Vec<PathBuf>> {
    let context = || format!("reading {}", dir.display());
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(context)? {
        let table = entry.with_context(context)?.path();
        if is_table(&table) {
            let file = table.with_extension("");
            if is_incomplete(&file)? {
                found.push(file);
            }
        }
    }
    found.sort();
    Ok(found)
}

/// [`ensure_whole`] for every file in `dir`.
pub fn ensure_all_whole(dir: &Path, act: &str) -> Result<()> {
    incomplete_in(dir)?
        .iter()
        .try_for_each(|file| ensure_whole(file, act))
}

/// Take the arriving file at `from` to `to`, a path of the caller's own, and its table after
/// it. Of two that take it at the same time one gets the file and the other an error: while
/// the file is at `from`, so is its table, so nobody finds it there without one.
pub fn take(
    from: &Path,
    to: &Path,
    rename: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    rename(from, to)?;
    move_table(from, to, rename).map(drop)
}

/// Where [`declare`] keeps the digest of the file at `path`.
fn declared_at(path: &Path) -> PathBuf {
    let mut name = table_of(path).into_os_string();
    name.push(".sha256");
    PathBuf::from(name)
}

/// Record the digest that `file` will have when it is whole. The caller is about to give it the
/// name `path`, and moves its table there after this. Nobody can compute the digest before then.
/// The file's inode is recorded too, since the record stays when another file takes the path, and
/// so is the boot of the host ([`digest_of_arrived`]).
pub fn declare(path: &Path, digest: &str, file: &File) -> Result<()> {
    let at = declared_at(path);
    let inode = file.metadata()?.ino();
    let boot = crate::runtime_dir::Host::current()?.boot_id;
    std::fs::write(&at, format!("{digest}\n{inode}\n{boot}\n"))
        .with_context(|| format!("writing {}", at.display()))
}

/// The digest that the file at `path`, which is still arriving, will have.
pub fn declared(path: &Path) -> Result<String> {
    let at = declared_at(path);
    let text = std::fs::read_to_string(&at).with_context(|| format!("reading {}", at.display()))?;
    Ok(text.lines().next().unwrap_or_default().to_string())
}

/// The digest of `file`, open from `path`, when it arrived here piece by piece and nothing has
/// written to it since: the digest that its archive gave it. Reading a disk of tens of GiB to
/// learn that again takes half a minute. `None` for every other file, whose bytes have to be
/// read.
///
/// The process that fills a file stores the last piece's state in the table after the file's
/// last byte, so only a file whose ctime is earlier than its table's mtime is surely unchanged
/// since. With the same time on both, a write may have come after that store within one tick of
/// the filesystem's clock. The file's own mtime would not do, because a copy can set that to any
/// time. The two times do not show a write that comes after the host's clock was set back; nothing
/// writes to an image disk once it is whole.
///
/// It holds until the host starts again. Nothing syncs the file, so after a crash of the host the
/// table can say that it is whole while the file lacks bytes.
pub fn digest_of_arrived(path: &Path, file: &File) -> Result<Option<String>> {
    // The table before the record: an import that replaces the file writes its record first.
    let Ok(table) = std::fs::metadata(table_of(path)) else {
        return Ok(None);
    };
    if is_incomplete(path)? {
        return Ok(None);
    }
    let Ok(text) = std::fs::read_to_string(declared_at(path)) else {
        return Ok(None);
    };
    let found = file
        .metadata()
        .with_context(|| format!("stat {}", path.display()))?;
    let mut lines = text.lines();
    let (digest, inode, boot) = (lines.next(), lines.next(), lines.next());
    let is_the_one = inode == Some(found.ino().to_string().as_str());
    let is_this_boot =
        crate::runtime_dir::Host::current().is_ok_and(|host| boot == Some(host.boot_id.as_str()));
    let is_unchanged = (found.ctime(), found.ctime_nsec()) < (table.mtime(), table.mtime_nsec());
    Ok(digest
        .filter(|_| is_the_one && is_this_boot && is_unchanged)
        .map(str::to_string))
}

/// Remove the file at `path` if it lacks pieces, and its table. Whether it did. For an image
/// disk the caller holds the lock of its image.
pub fn discard_incomplete(path: &Path) -> Result<bool> {
    if !is_incomplete(path)? {
        return Ok(false);
    }
    // A table without its file is the state that a kill leaves here, and it is removed the
    // next time.
    for file in [path.to_path_buf(), table_of(path)] {
        match std::fs::remove_file(&file) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            removed => removed.with_context(|| format!("removing {}", file.display()))?,
        }
    }
    Ok(true)
}

/// Move the table of the file at `from` to where the table of `to` belongs, before the file
/// itself moves there: at a path that others look at, a file without its table would pass for a
/// whole one. Whether there was a table.
pub fn move_table(
    from: &Path,
    to: &Path,
    rename: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<bool> {
    match rename(&table_of(from), &table_of(to)) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_incomplete_until_every_piece_is_present() {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join("disk.raw");
        let write = |states: &[u32]| {
            let words: Vec<u8> = std::iter::once(&(4u32 << 20))
                .chain(states)
                .flat_map(|word| word.to_ne_bytes())
                .collect();
            std::fs::write(table_of(&disk), words).unwrap();
        };
        assert!(!is_incomplete(&disk).unwrap());
        assert!(!is_whole(&disk).unwrap(), "no file is there");
        std::fs::write(&disk, "disk").unwrap();
        for (states, incomplete) in [
            (&[PRESENT, 0][..], true),
            (&[PRESENT, 2], true),
            (&[PRESENT, 3], true),
            (&[PRESENT, PRESENT], false),
        ] {
            write(states);
            assert_eq!(is_incomplete(&disk).unwrap(), incomplete, "{states:?}");
            assert_eq!(ensure_whole(&disk, "copy it").is_err(), incomplete);
        }
    }

    /// The process that fills a disk may keep the table in memory, with a link to it beside the
    /// disk, since a store to a page that is being written out waits for the disk.
    #[test]
    fn a_file_whose_table_is_behind_a_link_is_whole_only_while_the_table_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let (disk, moved) = (dir.path().join("disk.raw"), dir.path().join("moved.raw"));
        let table = dir.path().join("in-memory");
        let write = |state: u32| {
            std::fs::write(&table, [4u32 << 20, state].map(u32::to_ne_bytes).concat()).unwrap();
        };
        std::fs::write(&disk, "disk").unwrap();
        write(0);
        std::os::unix::fs::symlink(&table, table_of(&disk)).unwrap();
        take(&disk, &moved, |a, b| std::fs::rename(a, b)).unwrap();
        assert!(is_incomplete(&moved).unwrap());
        write(PRESENT);
        assert!(is_whole(&moved).unwrap());
        std::fs::remove_file(&table).unwrap();
        assert!(
            is_incomplete(&moved).unwrap(),
            "nobody can say what arrived"
        );
        assert!(discard_incomplete(&moved).unwrap());
        assert!(!moved.exists() && std::fs::symlink_metadata(table_of(&moved)).is_err());
    }

    /// A look at the table that falls between the two halves of a replacement finds none.
    #[test]
    fn a_file_that_is_replaced_meanwhile_does_not_pass_for_whole() {
        let dir = tempfile::tempdir().unwrap();
        let (disk, next) = (dir.path().join("disk"), dir.path().join("next"));
        std::fs::write(&disk, "abandoned").unwrap();
        std::fs::write(table_of(&disk), "table").unwrap();
        std::fs::write(&next, "arriving").unwrap();
        let whole = is_whole_with(&disk, |disk| {
            assert!(discard_incomplete(disk)?);
            let incomplete = is_incomplete(disk)?;
            assert!(!incomplete);
            std::fs::write(table_of(disk), "table").unwrap();
            std::fs::hard_link(&next, disk).unwrap();
            Ok(incomplete)
        });
        assert!(!whole.unwrap());
    }

    /// A second clone that comes between the two renames of the first gets nothing: a disk
    /// without its table would give its guest zeros for what has not arrived.
    #[test]
    fn of_two_that_take_an_arriving_file_one_gets_it() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("disk"), dir.path().join("first"));
        std::fs::write(&from, "disk").unwrap();
        std::fs::write(table_of(&from), "table").unwrap();
        let second = dir.path().join("second");
        let tried = std::cell::Cell::new(0);
        take(&from, &to, |a, b| {
            std::fs::rename(a, b)?;
            if tried.replace(tried.get() + 1) == 0 {
                take(&from, &second, |a, b| std::fs::rename(a, b)).unwrap_err();
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(tried.get(), 2);
        assert!(to.exists() && table_of(&to).exists());
        assert!(!second.exists() && !table_of(&second).exists());
    }

    #[test]
    fn one_disk_that_lacks_pieces_makes_its_directory_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let (root, small) = (
            dir.path().join("disk.raw"),
            dir.path().join("disk-dir-0.raw"),
        );
        for disk in [&root, &small] {
            std::fs::write(disk, "disk").unwrap();
        }
        let table = |state: u32| [4u32 << 20, state].map(u32::to_ne_bytes).concat();
        std::fs::write(table_of(&root), table(PRESENT)).unwrap();
        ensure_all_whole(dir.path(), "copy them").unwrap();
        std::fs::write(table_of(&small), table(0)).unwrap();
        assert_eq!(
            incomplete_in(dir.path()).unwrap(),
            std::slice::from_ref(&small)
        );
        let refused = ensure_all_whole(dir.path(), "copy them").unwrap_err();
        assert!(refused.to_string().contains("disk-dir-0.raw"), "{refused}");
        incomplete_in(&dir.path().join("none")).unwrap_err();
    }

    #[test]
    fn a_table_moves_to_the_new_path_of_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("a"), dir.path().join("b"));
        assert!(!move_table(&from, &to, |a, b| std::fs::rename(a, b)).unwrap());
        std::fs::write(table_of(&from), "table").unwrap();
        assert!(move_table(&from, &to, |a, b| std::fs::rename(a, b)).unwrap());
        assert_eq!(std::fs::read(table_of(&to)).unwrap(), b"table");
        assert!(!table_of(&from).exists());
    }
}
