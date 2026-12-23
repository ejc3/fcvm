//! A directory held open, and the names in it.
//!
//! Root and the state directory's owner share the state directory, and the owner can put
//! anything at any name in it at any time. So the state directory is opened once, a directory
//! in it is opened from there without following a link, who owns it is read from that
//! descriptor, and what is made, renamed or removed in it is named relative to that descriptor.
//! A held directory that is removed is not looked for again: what is made in it fails with
//! ENOENT, and nothing is made in what is at its path by then.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};

use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, OpenHow, ResolveFlag};
use nix::sys::stat::{FileStat, Mode};
use nix::unistd::UnlinkatFlags;

use crate::storage::handover::Heir;

/// How a directory is held: `O_PATH` serves every `*at` call and does not call the
/// filesystem's open, which on btrfs takes the directory's inode lock. The one that is listed
/// when it is opened ([`HeldDir::open_and_list`]) is held as it was opened for that.
const HOLD: OFlag = OFlag::O_PATH
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_CLOEXEC);

/// An open directory and the path it was opened at, which is for messages.
#[derive(Debug)]
pub(super) struct HeldDir {
    fd: File,
    path: PathBuf,
    /// Whose it is, read from the descriptor when this process is root. No other process has
    /// a use for it: it can give nothing away.
    owner: Option<Heir>,
    /// Whether this process is root, asked once for the directory everything is below.
    root: bool,
}

impl AsFd for HeldDir {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl HeldDir {
    /// The directory at `path`. The links in it are the caller's and are followed.
    pub(super) fn open(path: &Path) -> std::io::Result<Self> {
        let fd = nix::fcntl::open(path, HOLD, Mode::empty())?;
        Self::hold(fd, path.into(), nix::unistd::geteuid().is_root())
    }

    /// [`Self::open`], and the names in the directory, with one open for both.
    pub(super) fn open_and_list(path: &Path) -> std::io::Result<(Self, Vec<OsString>)> {
        let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
        let mut dir = nix::dir::Dir::open(path, flags, Mode::empty())?;
        let names = names_in(&mut dir)?;
        let fd = dir.as_fd().try_clone_to_owned()?;
        let held = Self::hold(fd, path.into(), nix::unistd::geteuid().is_root())?;
        Ok((held, names))
    }

    fn hold(fd: OwnedFd, path: PathBuf, root: bool) -> std::io::Result<Self> {
        let owner = if root {
            let stat = nix::sys::stat::fstat(&fd)?;
            Some(Heir {
                uid: stat.st_uid,
                gid: stat.st_gid,
            })
        } else {
            None
        };
        Ok(Self {
            fd: fd.into(),
            path,
            owner,
            root,
        })
    }

    /// The directory at `names`, one name or several joined by `/`, below this one. A link at
    /// any of them is not followed. `None` when there is nothing there, and `NotADirectory`
    /// when there is something else.
    pub(super) fn below(&self, names: &str) -> std::io::Result<Option<Self>> {
        let how = OpenHow::new()
            .flags(HOLD | OFlag::O_NOFOLLOW)
            .resolve(ResolveFlag::RESOLVE_NO_SYMLINKS);
        let opened = match nix::fcntl::openat2(&self.fd, names, how) {
            // A sandbox or an emulator without the call: a name at a time.
            Err(Errno::ENOSYS | Errno::EPERM) => self.walk(names),
            opened => opened,
        };
        match opened {
            Ok(fd) => Self::hold(fd, self.path.join(names), self.root).map(Some),
            Err(Errno::ENOENT) => Ok(None),
            Err(Errno::ELOOP) => Err(Errno::ENOTDIR.into()),
            Err(errno) => Err(errno.into()),
        }
    }

    fn walk(&self, names: &str) -> nix::Result<OwnedFd> {
        let mut at: Option<OwnedFd> = None;
        for name in names.split('/') {
            let from = at.as_ref().map_or(self.fd.as_fd(), |fd| fd.as_fd());
            let next = nix::fcntl::openat(from, name, HOLD | OFlag::O_NOFOLLOW, Mode::empty())?;
            at = Some(next);
        }
        at.ok_or(Errno::ENOENT)
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn file(&self) -> &File {
        &self.fd
    }

    /// Whose the directory is, when this process is root.
    pub(super) fn owner(&self) -> Option<Heir> {
        self.owner
    }

    /// Who gets what this process makes here: the owner, when this process is root and they
    /// are not.
    pub(super) fn heir(&self) -> Option<Heir> {
        self.owner.filter(|owner| owner.uid != 0)
    }

    /// What is at `name`, a link itself and not where it leads.
    pub(super) fn stat(&self, name: &str) -> std::io::Result<FileStat> {
        Ok(nix::sys::stat::fstatat(
            &self.fd,
            name,
            AtFlags::AT_SYMLINK_NOFOLLOW,
        )?)
    }

    pub(super) fn exists(&self, name: &str) -> bool {
        self.stat(name).is_ok()
    }

    /// The text of the file `name`, which is not a link.
    pub(super) fn read_to_string(&self, name: &str) -> std::io::Result<String> {
        read_at(self, Path::new(name))
    }

    /// Unlink `name`. Nothing there is not an error.
    pub(super) fn remove_file(&self, name: &str) -> std::io::Result<()> {
        remove_at(self, Path::new(name))
    }

    /// Remove the empty directory `name`.
    pub(super) fn remove_dir(&self, name: &str) -> std::io::Result<()> {
        Ok(nix::unistd::unlinkat(
            &self.fd,
            name,
            UnlinkatFlags::RemoveDir,
        )?)
    }

    /// Remove the directory `name` and everything in it. That no link is followed, at `name` or
    /// below it, rests on the standard library's `remove_dir_all`.
    pub(super) fn remove_tree(&self, name: &str) -> std::io::Result<()> {
        use std::os::fd::AsRawFd;
        // The standard library has no `*at` form; this leads to the directory held.
        std::fs::remove_dir_all(format!("/proc/self/fd/{}/{name}", self.fd.as_raw_fd()))
    }

    /// The names in this directory.
    pub(super) fn names(&self) -> std::io::Result<Vec<OsString>> {
        self.list(".").map(|(_, names)| names)
    }

    /// The directory `name`, open for `*at` calls, and the names in it. A link is not followed.
    pub(super) fn list(&self, name: &str) -> std::io::Result<(nix::dir::Dir, Vec<OsString>)> {
        let mut dir = nix::dir::Dir::openat(
            &self.fd,
            name,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?;
        let names = names_in(&mut dir)?;
        Ok((dir, names))
    }
}

fn names_in(dir: &mut nix::dir::Dir) -> std::io::Result<Vec<OsString>> {
    use std::os::unix::ffi::OsStrExt;
    let mut names = Vec::new();
    for entry in dir.iter() {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        if name != b"." && name != b".." {
            names.push(OsStr::from_bytes(name).to_os_string());
        }
    }
    Ok(names)
}

/// The text of the file at `path` from `dir`, which is not a link.
pub(super) fn read_at(dir: &impl AsFd, path: &Path) -> std::io::Result<String> {
    let file = nix::fcntl::openat(
        dir,
        path,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    // Room for a state, and `take` keeps the standard library from asking the file's size and
    // offset first: a start reads its state in every write.
    let mut text = String::with_capacity(4096);
    File::from(file).take(u64::MAX).read_to_string(&mut text)?;
    Ok(text)
}

/// Unlink `path` from `dir`. Nothing there is not an error.
pub(super) fn remove_at(dir: &impl AsFd, path: &Path) -> std::io::Result<()> {
    match nix::unistd::unlinkat(dir, path, UnlinkatFlags::NoRemoveDir) {
        Ok(()) | Err(Errno::ENOENT) => Ok(()),
        Err(errno) => Err(errno.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory below is reached through directories alone, by the one call and by the
    /// walk that stands in for it: a link at any name on the way is an error, whatever it
    /// leads to, and so is a file.
    #[test]
    fn a_directory_below_is_reached_through_no_link() {
        let (dir, elsewhere) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::create_dir_all(dir.path().join("vms/ab")).unwrap();
        std::fs::create_dir(elsewhere.path().join("ab")).unwrap();
        std::fs::write(dir.path().join("file"), "").unwrap();
        for link in ["link", "vms/link"] {
            std::os::unix::fs::symlink(elsewhere.path(), dir.path().join(link)).unwrap();
        }
        let held = HeldDir::open(dir.path()).unwrap();
        for (names, expected) in [
            ("vms", "there"),
            ("vms/ab", "there"),
            ("vms/cd", "nothing"),
            ("names/ab", "nothing"),
            ("file", "refused"),
            ("link", "refused"),
            ("link/ab", "refused"),
            ("vms/link", "refused"),
        ] {
            let found = match held.below(names) {
                Ok(Some(_)) => "there",
                Ok(None) => "nothing",
                Err(error) => {
                    assert_eq!(error.kind(), std::io::ErrorKind::NotADirectory, "{names}");
                    "refused"
                }
            };
            assert_eq!(found, expected, "{names}");
            let walked = match held.walk(names) {
                Ok(_) => "there",
                Err(Errno::ENOENT) => "nothing",
                Err(_) => "refused",
            };
            assert_eq!(walked, expected, "{names}, a name at a time");
        }
    }

    /// What is done in a held directory is done in that one, wherever it is by then and
    /// whatever is at its path.
    #[test]
    fn a_held_directory_is_the_one_that_was_opened() {
        let dir = tempfile::tempdir().unwrap();
        let (first, moved) = (dir.path().join("first"), dir.path().join("moved"));
        std::fs::create_dir(&first).unwrap();
        std::fs::write(first.join("name"), "first").unwrap();
        let held = HeldDir::open(&first).unwrap();
        std::fs::rename(&first, &moved).unwrap();
        std::fs::create_dir(&first).unwrap();
        std::fs::write(first.join("name"), "second").unwrap();

        assert_eq!(held.read_to_string("name").unwrap(), "first");
        assert_eq!(held.names().unwrap(), ["name"]);
        held.remove_file("name").unwrap();
        held.remove_file("name").unwrap();
        assert!(!held.exists("name") && !moved.join("name").exists());
        assert!(first.join("name").exists());
    }
}
