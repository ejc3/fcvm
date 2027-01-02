//! What root makes in a directory another user owns is that user's (#2839).
//!
//! Root and a store's owner share one store: `sudo fcvm podman run --network bridged` uses
//! the data directory its owner's rootless runs use. Its pre-start snapshot, the snapshot's
//! directory, its files and its `<tag>.lock` and `<tag>.stage-lock` were root's 0644 in the
//! owner's `snapshots/`, so the owner could not open the locks for writing nor remove the
//! directory's entries, and every `snapshots prune` of the owner ended in an error.
//!
//! The rule, as for the runtime and state directories (`runtime_dir`, `state::manager`):
//! what root makes in a directory whose owner is another user is handed to that user before
//! it has its public name. A directory is staged (`<tag>.creating`) and handed whole before
//! its rename ([`hand_staged_dir`]); a file is made under a private name, handed, then
//! renamed into place ([`hand_file`]). Nothing is handed after it is published, so no one
//! sees it root's at its name, and a root killed in between leaves only a private name.
//!
//! Every maker of an entry under a snapshots directory goes through here:
//! `utils::open_shared_lock_file` for a lock (a snapshot's `.lock` and `.stage-lock`, the
//! working set's sidecar lock, the write set's claim), [`hand_staged_dir`] for a snapshot
//! directory (a create, a disk-only create, an import, an overlay), and [`hand_new_file`]
//! for a file written beside a published generation (the working set and the write set).
//!
//! The directories those entries are in are the owner's too, whoever makes them first
//! (#2904): `paths::ensure_dir` makes a directory that sits directly in the data or the
//! assets directory (`snapshots`, `vm-disks`, `image-cache`, `kernels` and the rest) with
//! [`make_dir_for`], and so does the pmem store.

use std::ffi::OsStr;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use anyhow::{Context, Result};
use nix::fcntl::{AtFlags, OFlag};
use nix::sys::stat::Mode;

/// The prefix of a directory [`make_dir_for`] is making, before it is renamed to its name.
pub const STAGED_PREFIX: &str = ".fcvm-staged.";

/// The user that root hands what it makes in one directory to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Heir {
    pub uid: u32,
    pub gid: u32,
}

/// A directory another user owns, held open by root, and that user: who gets what root makes
/// in it.
///
/// Both come from one lookup of the path. The user can own a directory above it, and put a
/// link to another directory at the path at any time, so an owner read by path says nothing
/// about the directory the next use of the path reaches. What is given away is made, or
/// found, relative to `dir`.
pub struct OwnedDir {
    pub dir: OwnedFd,
    pub heir: Heir,
}

impl OwnedDir {
    /// None when this process is not root, when `dir` is root's, and when it cannot be opened
    /// (what is made there then stays root's, as before).
    pub fn open(dir: &Path) -> Option<Self> {
        if !nix::unistd::geteuid().is_root() {
            return None;
        }
        let fd = nix::fcntl::open(
            dir,
            OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .ok()?;
        let stat = nix::sys::stat::fstat(&fd).ok()?;
        #[cfg(all(test, feature = "privileged-tests"))]
        owner_read_hook::run();
        (stat.st_uid != 0).then_some(Self {
            dir: fd,
            heir: Heir {
                uid: stat.st_uid,
                gid: stat.st_gid,
            },
        })
    }

    /// Give the open file `file` to the owner, if it is what this directory holds at `name` and
    /// a regular file with no other name, which would be given away too. A directory is
    /// never handed after it is made: [`make_dir_for`] makes it for its owner.
    fn hand_entry(&self, name: &OsStr, file: &impl AsFd) -> Result<()> {
        let held = nix::fcntl::openat(
            &self.dir,
            name,
            OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .context("looking for it in the directory its path names now")?;
        let (held, stat) = (nix::sys::stat::fstat(&held)?, nix::sys::stat::fstat(file)?);
        anyhow::ensure!(
            (held.st_dev, held.st_ino) == (stat.st_dev, stat.st_ino),
            "it is not in the directory its path names now"
        );
        anyhow::ensure!(
            stat.st_mode & libc::S_IFMT == libc::S_IFREG,
            "it is not a regular file"
        );
        anyhow::ensure!(stat.st_nlink == 1, "it has another name");
        Ok(self.heir.hand_file(file)?)
    }
}

/// Tests run a step right after root has read who owns a directory, where that user can put
/// another directory at its path.
#[cfg(all(test, feature = "privileged-tests"))]
pub(crate) mod owner_read_hook {
    use std::cell::RefCell;
    type Step = Box<dyn FnOnce()>;
    thread_local!(static STEP: RefCell<Option<Step>> = const { RefCell::new(None) });
    /// Run `step` once, at this thread's next read.
    pub(crate) fn set(step: impl FnOnce() + 'static) {
        STEP.with(|s| *s.borrow_mut() = Some(Box::new(step)));
    }
    pub(super) fn run() {
        if let Some(step) = STEP.with(|s| s.borrow_mut().take()) {
            step();
        }
    }
}

/// Tests run a step right after root has made a directory for another user, where that user
/// can put another directory at its name.
#[cfg(all(test, feature = "privileged-tests"))]
pub(crate) mod made_dir_hook {
    use std::cell::RefCell;
    use std::path::Path;
    type Step = Box<dyn FnOnce(&Path)>;
    thread_local!(static STEP: RefCell<Option<Step>> = const { RefCell::new(None) });
    /// Run `step` once, with the name the caller made the next directory of this thread at.
    pub(crate) fn set(step: impl FnOnce(&Path) + 'static) {
        STEP.with(|s| *s.borrow_mut() = Some(Box::new(step)));
    }
    pub(crate) fn run(made: &Path) {
        if let Some(step) = STEP.with(|s| s.borrow_mut().take()) {
            step(made);
        }
    }
}

/// Who gets what this process makes in the open directory whose metadata is `metadata`: its
/// owner, when this process is root and the owner is not.
pub fn heir_in(metadata: &std::fs::Metadata) -> Option<Heir> {
    if !nix::unistd::geteuid().is_root() {
        return None;
    }
    (metadata.uid() != 0).then_some(Heir {
        uid: metadata.uid(),
        gid: metadata.gid(),
    })
}

impl Heir {
    /// Give the open file `file` to this user.
    pub fn hand_file(&self, file: &impl AsFd) -> std::io::Result<()> {
        nix::unistd::fchown(
            file.as_fd(),
            Some(nix::unistd::Uid::from_raw(self.uid)),
            Some(nix::unistd::Gid::from_raw(self.gid)),
        )
        .map_err(std::io::Error::from)
    }
}

/// Hand the open file `file`, just made at `path`, to the owner of the directory it is in when this process is root and the owner is not ([`OwnedDir`]), before the caller
/// renames it into place. One that is not in the directory `path` leads to now, and a file
/// with another name, stay root's. That, and a refused chown (a fuse-pipe mapped store), is
/// logged.
pub fn hand_new_file(file: &impl AsFd, path: &Path) {
    if let Err(error) = try_hand_new_file(file, path) {
        tracing::warn!(
            path = %path.display(),
            error = %format!("{error:#}"),
            "cannot hand what root made to the owner of its directory, so it stays root's"
        );
    }
}

/// [`hand_new_file`], returning what it would log.
pub fn try_hand_new_file(file: &impl AsFd, path: &Path) -> Result<()> {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Ok(());
    };
    match OwnedDir::open(dir) {
        Some(owned) => owned.hand_entry(name, file),
        None => Ok(()),
    }
}

/// Make the directory `name`, at `path`, in the open directory `parent` for `heir`: with the
/// permission bits a plain mkdir gives, and `heir`'s before it has its name.
///
/// It is made under a private name with no access for anyone else, checked through a
/// descriptor to be the directory made ([`is_new_dir`]), given its bits and its owner through
/// that descriptor, and renamed to `name` without replacing anything (RENAME_NOREPLACE). So
/// another process finds nothing at `name`, or a directory `heir` can use; a root killed in
/// between leaves an empty directory at a private name; and nothing that was at `name`
/// already, or that `parent`'s owner put at the private name, is given away. When something
/// is at `name` first it stands, whatever it is: the caller looks at what is there.
///
/// Any other failure is returned with nothing made at `name`.
pub fn make_dir_for(parent: &impl AsFd, name: &OsStr, path: &Path, heir: Heir) -> Result<()> {
    make_dir_for_with(parent, name, path, heir, None, |_| {}, || {})
}

/// The directory `dir`, open, for root to make a directory in that it gives to `heir`, whose
/// owner is known from elsewhere than `dir` (the owner of a store, for its runtime directory).
///
/// In a directory of `heir`'s own nothing is given away that is not theirs to have. Any other
/// directory (`/run`, an operator's base) has to be reached without following a link: `heir`
/// can put one in a directory above, and root would make them a directory wherever it leads.
pub fn open_to_make_for(dir: &Path, heir: Heir) -> Result<OwnedFd> {
    if let Some(owned) = OwnedDir::open(dir).filter(|owned| owned.heir.uid == heir.uid) {
        return Ok(owned.dir);
    }
    let how = nix::fcntl::OpenHow::new()
        .flags(OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC)
        .resolve(nix::fcntl::ResolveFlag::RESOLVE_NO_SYMLINKS);
    nix::fcntl::openat2(nix::fcntl::AT_FDCWD, dir, how).map_err(|errno| {
        let opening = format!("opening {}", dir.display());
        anyhow::Error::new(errno).context(if errno == nix::errno::Errno::ELOOP {
            format!(
                "{opening} to make a directory for uid {} in it: it is not theirs, so it must \
                 be named by a path without symbolic links",
                heir.uid
            )
        } else {
            opening
        })
    })
}

/// [`make_dir_for`], calling `made` with the private name right after the mkdir and
/// `publishing` right before the rename (for tests). With `exactly` the directory has those
/// permission bits, whatever the umask and the parent say.
pub fn make_dir_for_with(
    parent: &impl AsFd,
    name: &OsStr,
    path: &Path,
    heir: Heir,
    exactly: Option<u32>,
    made: impl FnOnce(&str),
    publishing: impl FnOnce(),
) -> Result<()> {
    let staged = format!("{STAGED_PREFIX}{}", uuid::Uuid::new_v4().simple());
    let context = || format!("making {} for uid {}", path.display(), heir.uid);
    nix::sys::stat::mkdirat(parent, staged.as_str(), Mode::S_IRWXU).with_context(context)?;
    made(&staged);
    // Whether it was renamed to `name`, so nothing is left at the private name.
    let published = (|| -> Result<bool> {
        let dir = nix::fcntl::openat(
            parent,
            staged.as_str(),
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?;
        let stat = nix::sys::stat::fstat(&dir)?;
        anyhow::ensure!(
            is_new_dir(&dir, &stat)?,
            "the directory at its private name is not the one just made"
        );
        let bits = match exactly {
            Some(bits) => bits,
            // A setgid parent passes the bit on, and a plain mkdir keeps it.
            None => 0o777 & !crate::utils::process_umask()? | (stat.st_mode & libc::S_ISGID),
        };
        nix::sys::stat::fchmod(&dir, Mode::from_bits_truncate(bits))?;
        heir.hand_file(&dir).map_err(|error| {
            let errno = error.raw_os_error().map(nix::errno::Errno::from_raw);
            let error = anyhow::Error::new(error);
            match errno {
                Some(errno) if refuses_chown(errno) => error.context(ChownRefused),
                _ => error,
            }
        })?;
        publishing();
        match nix::fcntl::renameat2(
            parent,
            staged.as_str(),
            parent,
            name,
            nix::fcntl::RenameFlags::RENAME_NOREPLACE,
        ) {
            Ok(()) => Ok(true),
            Err(nix::errno::Errno::EEXIST) => Ok(false),
            Err(errno) => Err(errno.into()),
        }
    })();
    if !matches!(published, Ok(true)) {
        // Only an empty directory can be removed.
        let _ = nix::unistd::unlinkat(
            parent,
            staged.as_str(),
            nix::unistd::UnlinkatFlags::RemoveDir,
        );
    }
    published.map(drop).with_context(context)
}

/// Make the file `name` in the open directory `dir`, holding `contents`, mode 0644 whatever
/// the umask, and return it. AlreadyExists when anything is at `name`, a link included:
/// nothing that is there is opened or changed. The file is written and given its mode through
/// the descriptor that made it, so what is at `name` by then does not matter.
///
/// `name` can be a path when `dir` is `AT_FDCWD`; the directories in it are followed.
pub fn write_new_file(
    dir: &impl AsFd,
    name: &Path,
    contents: &[u8],
) -> std::io::Result<std::fs::File> {
    use std::io::Write;
    let file = nix::fcntl::openat(
        dir,
        name,
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::S_IRUSR | Mode::S_IWUSR,
    )?;
    let mut file = std::fs::File::from(file);
    file.write_all(contents)?;
    nix::sys::stat::fchmod(&file, Mode::from_bits_truncate(0o644))?;
    Ok(file)
}

/// Make the directory `name` in the open directory `parent`, mode 0755, with one file in it:
/// `file`, holding `contents` ([`write_new_file`]). With `heir`, both are that user's.
///
/// The order is what makes it safe in a directory `heir` owns:
///
/// 1. mkdir at `name` with no access for anyone else. AlreadyExists when anything is there.
/// 2. Open it without following a link, and look that it is the directory just made
///    ([`ensure_new_dir`]): `heir` can put another at `name` in between.
/// 3. Make the file in it, through that descriptor, with its contents and its mode.
/// 4. Give the directory its mode, the file its owner and the directory its owner, through
///    their descriptors.
///
/// So the directory is empty, or gains a name, only while it is this process's, and nothing
/// in it is opened after it is `heir`'s. On an error what was made stays at `name`, for the
/// caller to remove. A refused chown (a fuse-pipe mapped store) is logged and leaves this
/// process the owner.
///
/// `name` can be a path when `parent` is `AT_FDCWD`. `made` runs after step 1 (for tests).
pub fn make_dir_with_file(
    parent: &impl AsFd,
    name: &Path,
    heir: Option<Heir>,
    file: &Path,
    contents: &[u8],
    made: impl FnOnce(),
) -> std::io::Result<()> {
    nix::sys::stat::mkdirat(parent, name, Mode::S_IRWXU)?;
    made();
    let dir = nix::fcntl::openat(
        parent,
        name,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    if let Some(heir) = heir {
        ensure_new_dir(&dir, heir.uid)?;
    }
    let file = write_new_file(&dir, file, contents)?;
    nix::sys::stat::fchmod(&dir, Mode::from_bits_truncate(0o755))?;
    if let Some(heir) = heir {
        if let Err(error) = heir.hand_file(&file).and_then(|()| heir.hand_file(&dir)) {
            tracing::warn!(
                name = %name.display(),
                uid = heir.uid,
                %error,
                "cannot hand what root made to the owner of its directory, so it stays root's"
            );
        }
    }
    Ok(())
}

/// Fail unless the directory open at `dir`, made for `uid` in a directory of theirs and opened
/// by its name, is the one just made ([`is_new_dir`]). One that is `uid`'s passes: a mapped
/// store can make what root makes the store owner's from the start, and what is then made in
/// it or changed was to be theirs anyway.
pub(crate) fn ensure_new_dir(dir: &OwnedFd, uid: u32) -> std::io::Result<()> {
    let stat = nix::sys::stat::fstat(dir)?;
    if stat.st_uid == uid || is_new_dir(dir, &stat)? {
        return Ok(());
    }
    Err(std::io::Error::other(
        "the directory at its name is not the one just made",
    ))
}

/// Whether the directory open at `dir`, whose `fstat` is `stat`, is as the mkdir of
/// [`make_dir_for`] and [`make_dir_with_file`] leaves it: this process's, closed to everyone else, and empty. Whoever owns the
/// parent can put another directory at the private name before it is opened. One they do not
/// own but can write, such as a shared sticky directory, has bits this refuses.
fn is_new_dir(dir: &OwnedFd, stat: &nix::sys::stat::FileStat) -> nix::Result<bool> {
    if stat.st_uid != nix::unistd::geteuid().as_raw() || stat.st_mode & 0o1077 != 0 {
        return Ok(false);
    }
    let mut entries = nix::dir::Dir::openat(
        dir,
        ".",
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    for entry in entries.iter() {
        if !matches!(entry?.file_name().to_bytes(), b"." | b"..") {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Hand the staged directory `staging`, which is about to be renamed to `final_dir`, and
/// everything in it that this process owns, to the owner of the directory `final_dir` is
/// in, when this process is root and that owner is not. Called by every publisher of a
/// snapshot directory right before its rename.
pub fn hand_staged_dir(staging: &Path, final_dir: &Path) -> Result<()> {
    let Some(owned) = final_dir.parent().and_then(OwnedDir::open) else {
        return Ok(());
    };
    let heir = owned.heir;
    anyhow::ensure!(
        staging.parent() == final_dir.parent(),
        "{} is not staged beside {}",
        staging.display(),
        final_dir.display()
    );
    let name = staging
        .file_name()
        .with_context(|| format!("{} has no name", staging.display()))?;
    let refused = hand_tree(&owned.dir, name, staging, heir);
    if let Err(error) = &refused {
        // A refusal of chown itself (a fuse-pipe mapped store) leaves the snapshot root's,
        // as before; anything else fails the publication.
        if is_chown_refused(error) {
            tracing::warn!(
                staging = %staging.display(),
                uid = heir.uid,
                error = %format!("{error:#}"),
                "cannot hand a snapshot root made to the owner of its store"
            );
            return Ok(());
        }
    }
    refused
}

/// Whether `errno`, from a chown, is a filesystem's refusal to give files to another owner.
fn refuses_chown(errno: nix::errno::Errno) -> bool {
    use nix::errno::Errno;
    matches!(
        errno,
        Errno::EPERM | Errno::ENOSYS | Errno::EOPNOTSUPP | Errno::EINVAL
    )
}

fn is_chown_refused(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<nix::errno::Errno>()
            .is_some_and(|errno| refuses_chown(*errno))
    })
}

/// In the error of [`make_dir_for_with`] when it was the chown that the filesystem refused,
/// and not another step that failed with the same errno. The next chown there will be too.
#[derive(Debug)]
pub(crate) struct ChownRefused;

impl std::fmt::Display for ChownRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the filesystem refused to change its owner")
    }
}

/// Hand the directory `name` of `parent`, at `dir`, and what is in it to `heir`, at any depth.
///
/// Every entry is opened once, without following a link (`O_PATH | O_NOFOLLOW`), and its
/// type, owner and link count are read from that descriptor, which is also what is handed
/// (`AT_EMPTY_PATH`): an entry renamed or replaced after it was looked at is not the one
/// handed. A link in the tree is handed itself and nothing it points at is. Only entries this
/// process owns are handed (what it made), and a regular file with another link is left as
/// it is: handing it would hand that other name's file too.
///
/// A snapshot made with `--memory-dir` is not handed at all and stays root's, its memory file
/// with it. That file is in a directory only root can write, so the store's owner could not
/// remove it, and `storage::disk::remove_linked_memory_file` takes it only when its owner is
/// the snapshot directory's: a snapshot handed without its file would leave the file behind
/// at every delete. The file is not handed either: the store's owner can write the store, so
/// what the link names is not proof of which file this process made.
fn hand_tree(parent: &impl AsFd, name: &OsStr, dir: &Path, heir: Heir) -> Result<()> {
    let fd = nix::fcntl::openat(
        parent,
        name,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .with_context(|| format!("opening {}", dir.display()))?;
    let made_by = nix::unistd::geteuid().as_raw();
    if memory_is_linked(&fd, dir)? {
        return Ok(());
    }
    hand_dir(fd, dir, heir, made_by)
}

/// Give the entry open at `entry` to `heir`: the inode the descriptor holds, never a name
/// looked up again.
fn hand_bound(entry: &OwnedFd, heir: Heir) -> nix::Result<()> {
    nix::unistd::fchownat(
        entry,
        "",
        Some(nix::unistd::Uid::from_raw(heir.uid)),
        Some(nix::unistd::Gid::from_raw(heir.gid)),
        AtFlags::AT_EMPTY_PATH,
    )
}

/// Whether the snapshot directory open at `dir` was made with `--memory-dir`: its
/// `memory.bin` is a link to a file outside it (`storage::disk::create_linked_memory_file`).
fn memory_is_linked(dir: &OwnedFd, path: &Path) -> Result<bool> {
    let memory = crate::storage::snapshot::SNAPSHOT_MEMORY_FILE;
    match nix::fcntl::readlinkat(dir, memory) {
        Ok(_) => Ok(true),
        // Not there, or not a link: the memory file is in the tree.
        Err(nix::errno::Errno::ENOENT | nix::errno::Errno::EINVAL) => Ok(false),
        Err(errno) => {
            Err(errno).with_context(|| format!("reading {}", path.join(memory).display()))
        }
    }
}

fn hand_dir(dir: OwnedFd, path: &Path, heir: Heir, made_by: u32) -> Result<()> {
    let mut entries = nix::dir::Dir::from_fd(
        nix::unistd::dup(&dir).with_context(|| format!("reading {}", path.display()))?,
    )
    .with_context(|| format!("reading {}", path.display()))?;
    let mut names = Vec::new();
    for entry in entries.iter() {
        let entry = entry.with_context(|| format!("reading {}", path.display()))?;
        let name = entry.file_name().to_owned();
        if name.to_bytes() != b"." && name.to_bytes() != b".." {
            names.push(name);
        }
    }
    drop(entries);
    for name in names {
        let at = path.join(OsStr::from_bytes(name.to_bytes()));
        let entry = match nix::fcntl::openat(
            &dir,
            name.as_c_str(),
            OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        ) {
            Ok(entry) => entry,
            // Removed meanwhile: nothing to hand.
            Err(nix::errno::Errno::ENOENT) => continue,
            Err(errno) => return Err(errno).with_context(|| format!("opening {}", at.display())),
        };
        let stat = nix::sys::stat::fstat(&entry)
            .with_context(|| format!("inspecting {}", at.display()))?;
        let kind = stat.st_mode & libc::S_IFMT;
        if kind == libc::S_IFDIR {
            // The directory the descriptor holds, opened for reading through it.
            let child = nix::fcntl::openat(
                &entry,
                ".",
                OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .with_context(|| format!("opening {}", at.display()))?;
            hand_dir(child, &at, heir, made_by)?;
            continue;
        }
        let single = kind == libc::S_IFLNK || (kind == libc::S_IFREG && stat.st_nlink == 1);
        if stat.st_uid == made_by && single {
            hand_bound(&entry, heir)
                .with_context(|| format!("giving {} to uid {}", at.display(), heir.uid))?;
        }
    }
    let own =
        nix::sys::stat::fstat(&dir).with_context(|| format!("inspecting {}", path.display()))?;
    if own.st_uid == made_by {
        nix::unistd::fchown(
            &dir,
            Some(nix::unistd::Uid::from_raw(heir.uid)),
            Some(nix::unistd::Gid::from_raw(heir.gid)),
        )
        .with_context(|| format!("giving {} to uid {}", path.display(), heir.uid))?;
    }
    Ok(())
}

/// Write `contents` to a new file at the private name `temporary`, handed to the owner of the
/// directory it is in ([`hand_new_file`]), for the caller to rename into place.
pub fn write_private(temporary: &Path, contents: &[u8]) -> std::io::Result<std::fs::File> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temporary)?;
    hand_new_file(&file, temporary);
    file.write_all(contents)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    /// The production part of `file` (before its test module), from the crate root.
    fn production(file: &str) -> String {
        let text = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(file))
            .unwrap_or_else(|e| panic!("reading {file}: {e}"));
        match text.find("\n#[cfg(test)]\nmod ") {
            Some(at) => text[..at].to_string(),
            None => text,
        }
    }

    /// The body of `signature` in `source`: from it to the first `}` in column 0.
    fn body_of<'a>(source: &'a str, signature: &str) -> &'a str {
        let start = source
            .find(signature)
            .unwrap_or_else(|| panic!("{signature} not found"));
        let end = source[start..]
            .find("\n}\n")
            .map_or(source.len(), |e| start + e);
        &source[start..end]
    }

    /// A directory made for an owner has its name only once it is finished, and only the
    /// directory just made is given away: a link, another user's shared directory or a
    /// directory with something in it, put at the private name in between, is refused and
    /// left as it was, and what is at the final name first stands. The heir is this user,
    /// so the test needs no root.
    #[test]
    fn a_directory_made_for_an_owner_is_published_finished_and_nothing_planted_is_taken() {
        use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
        let root = tempfile::tempdir().unwrap();
        let store = root.path().join("store");
        std::fs::create_dir(&store).unwrap();
        let parent = std::fs::File::open(&store).unwrap();
        let own = parent.metadata().unwrap();
        let heir = super::Heir {
            uid: own.uid(),
            gid: own.gid(),
        };
        let path = store.join("snapshots");
        let make = |made: &dyn Fn(&str), publishing: &dyn Fn()| {
            super::make_dir_for_with(
                &parent,
                "snapshots".as_ref(),
                &path,
                heir,
                None,
                made,
                publishing,
            )
        };
        let names = || {
            let mut names: Vec<_> = std::fs::read_dir(&store)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        let bits = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;

        let victim = root.path().join("victim");
        std::fs::create_dir(&victim).unwrap();
        let shared = root.path().join("shared");
        let full = root.path().join("full");
        for (dir, mode) in [(&shared, 0o1777), (&full, 0o700)] {
            std::fs::create_dir(dir).unwrap();
            std::fs::set_permissions(dir, PermissionsExt::from_mode(mode)).unwrap();
        }
        std::fs::write(full.join("file"), b"").unwrap();
        std::fs::set_permissions(&victim, PermissionsExt::from_mode(0o700)).unwrap();
        for plant in ["link", "shared", "full"] {
            let swap = |staged: &str| {
                let at = store.join(staged);
                std::fs::remove_dir(&at).unwrap();
                match plant {
                    "link" => symlink(&victim, &at).unwrap(),
                    "shared" => std::fs::rename(&shared, &at).unwrap(),
                    _ => std::fs::rename(&full, &at).unwrap(),
                }
            };
            make(&swap, &|| {}).expect_err(plant);
            assert!(!path.exists(), "{plant} was published");
            assert_eq!(
                bits(&victim),
                0o700,
                "{plant}: the link's target was changed"
            );
            for name in names() {
                let left = store.join(name);
                if left.is_dir() && !left.is_symlink() {
                    std::fs::remove_dir_all(&left).unwrap();
                } else {
                    std::fs::remove_file(&left).unwrap();
                }
            }
        }

        make(&|_| {}, &|| {
            assert!(!path.exists(), "seen before it was finished");
            let staged = store.join(&names()[0]);
            assert_eq!(
                bits(&staged),
                0o777 & !crate::utils::process_umask().unwrap()
            );
        })
        .unwrap();
        assert_eq!(names(), ["snapshots"]);

        // Another process's directory, there first, stands with what it holds.
        std::fs::remove_dir(&path).unwrap();
        make(&|_| {}, &|| {
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("theirs"), b"").unwrap();
        })
        .unwrap();
        assert!(path.join("theirs").exists());
        assert_eq!(names(), ["snapshots"]);
    }

    /// Every maker of an entry under a snapshots directory goes through the hand-over (the
    /// module doc's list). Each publisher of a staged snapshot directory hands it before its
    /// rename, every opener of a lock there opens it with `open_shared_lock_file`, and every
    /// file written beside a published generation is handed under its private name. RED
    /// BEFORE THE FIX (#2839): none of them handed anything.
    #[test]
    fn every_maker_under_a_snapshots_directory_hands_what_it_makes() {
        let common = production("src/commands/common.rs");
        for publisher in [
            "async fn publish_snapshot_dir(",
            "pub async fn create_disk_only_snapshot_core(",
        ] {
            let body = body_of(&common, publisher);
            let handed = body.find("hand_over_staged(");
            let renamed = body.find("replace_dir(");
            assert!(
                handed.is_some() && handed < renamed,
                "{publisher} hands the staging before its rename"
            );
        }
        // The rename comes when a VM that moves has ended: nothing else there may fail.
        let replace = body_of(&common, "async fn replace_dir(");
        assert!(replace.contains("rename_exchange(") && !replace.contains("hand_"));
        let disk_only = body_of(&common, "pub async fn create_disk_only_snapshot_core(");
        assert!(
            disk_only.contains("replace_dir(&temp_snapshot_dir, &snapshot_dir)")
                && !disk_only.contains("tokio::fs::rename("),
            "a disk-only create publishes through replace_dir"
        );
        let import = production("src/commands/snapshot_import.rs");
        let place = body_of(&import, "pub(crate) fn put_in_place(");
        assert!(
            place.find("hand_staged_dir(").unwrap() < place.find("renameat2(").unwrap(),
            "an import (and an overlay) hands its staging before its rename"
        );
        assert!(
            body_of(&common, "fn open_lock_file(").contains("open_shared_lock_file("),
            "a snapshot's .lock and .stage-lock"
        );
        let working_set = production("src/uffd/working_set.rs");
        assert_eq!(
            working_set
                .matches("crate::utils::open_shared_lock_file(")
                .count(),
            4,
            "the working set's generation and sidecar locks"
        );
        assert!(
            !working_set.contains(".create(true)"),
            "no other lock is made in the working set's code"
        );
        assert!(body_of(&working_set, "fn write_set(").contains("hand_new_file("));
        let write_set = production("src/storage/write_set.rs");
        assert!(write_set.contains("open_shared_lock_file(&path)"));
        assert_eq!(write_set.matches("handover::write_private(").count(), 3);
        assert!(!write_set.contains("std::fs::write("));
        assert!(production("src/storage/prefault_list.rs").contains("hand_new_file("));
        assert!(production("src/uffd/release.rs").contains("open_shared_lock_file(&lock)"));
        assert!(production("src/reclaim.rs").contains("open_shared_lock_file(&lock_path)"));
    }

    /// What fcvm writes in the state and runtime directories, whose owner can put a link at any
    /// name in them, it writes through a descriptor of the file or directory it made
    /// (`write_new_file`, `make_dir_with_file`, `mkdir_exact_at`), and it opens their locks with
    /// `open_lock_file_for_all_users`. RED BEFORE THE FIX: 18 calls that name a path.
    #[test]
    fn state_and_runtime_files_are_made_and_changed_through_descriptors() {
        let mut by_path = Vec::new();
        for file in [
            "src/state/manager.rs",
            "src/state/held.rs",
            "src/runtime_dir.rs",
            "src/store_buckets.rs",
        ] {
            let source = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(file))
                .unwrap_or_else(|e| panic!("reading {file}: {e}"));
            let end = source.find("\nmod tests {").expect("a test module");
            for (at, line) in source[..end].lines().enumerate() {
                let calls = [
                    "fs::write(",
                    "File::create(",
                    ".create(true)",
                    "fs::set_permissions(",
                    "fs::create_dir(",
                    "fchownat(",
                    "fchmodat(",
                ];
                if calls.iter().any(|call| line.contains(call)) {
                    by_path.push(format!("{file}:{}: {}", at + 1, line.trim()));
                }
            }
        }
        assert!(by_path.is_empty(), "{by_path:#?}");
    }

    /// The token is in the claim, and both have their modes, before the claim changes hands.
    /// RED BEFORE THE FIX: the claim was handed empty and the token written into it by path.
    #[test]
    fn a_directory_changes_hands_with_its_file_in_it() {
        let handover = production("src/storage/handover.rs");
        let make = body_of(&handover, "pub fn make_dir_with_file(");
        let at = |step: &str| make.find(step).unwrap_or_else(|| panic!("no {step}"));
        let steps = [
            at("mkdirat("),
            at("ensure_new_dir("),
            at("write_new_file(&dir"),
            at("fchmod(&dir"),
            at("hand_file(&file)"),
            at("hand_file(&dir)"),
        ];
        assert!(steps.is_sorted(), "{steps:?}");
    }

    /// A directory opened by the name of one just made for a user is taken when it is new, or
    /// when it is that user's already, as a mapped store makes it: whatever its mode and
    /// whatever is in it. Any other is refused.
    #[cfg(feature = "privileged-tests")]
    #[test]
    fn a_directory_that_is_the_heirs_already_is_taken() {
        use super::{ensure_new_dir, OwnedFd};
        use std::os::unix::fs::{chown, PermissionsExt};
        const HEIR: u32 = 54321;
        let root = tempfile::tempdir().unwrap();
        let mut taken = Vec::new();
        for (case, uid, mode, filled) in [
            ("new", 0, 0o700, false),
            ("the heir's", HEIR, 0o755, true),
            ("another user's", HEIR + 1, 0o700, false),
            ("root's, open to others", 0, 0o755, false),
            ("root's, with a file", 0, 0o700, true),
        ] {
            let dir = root.path().join(case);
            std::fs::create_dir(&dir).unwrap();
            if filled {
                std::fs::write(dir.join("file"), "").unwrap();
            }
            std::fs::set_permissions(&dir, PermissionsExt::from_mode(mode)).unwrap();
            chown(&dir, Some(uid), Some(uid)).unwrap();
            let open = OwnedFd::from(std::fs::File::open(&dir).unwrap());
            if ensure_new_dir(&open, HEIR).is_ok() {
                taken.push(case);
            }
        }
        assert_eq!(taken, ["new", "the heir's"]);
    }

    /// The walk hands the inode it looked at: each entry is opened once with `O_PATH |
    /// O_NOFOLLOW`, inspected with `fstat` on that descriptor and handed through it with
    /// `AT_EMPTY_PATH`. A diff's staging is a snapshot of its parent's directory, which the
    /// store's owner owns and can change while root walks it; a name inspected and then
    /// handed by name again could be another file by the time it is handed. RED BEFORE THE
    /// FIX: the walk inspected with `fstatat` and handed with `fchownat` by name.
    #[test]
    fn the_walk_hands_the_inode_it_inspected() {
        let handover = production("src/storage/handover.rs");
        let walk = body_of(&handover, "fn hand_dir(");
        assert!(
            !handover.contains("fstatat(") && !handover.contains("AT_SYMLINK_NOFOLLOW"),
            "an entry is inspected and handed through one descriptor, not by name"
        );
        assert!(walk.contains("OFlag::O_PATH | OFlag::O_NOFOLLOW"));
        assert!(walk.contains("hand_bound(&entry, heir)"));
        assert!(body_of(&handover, "fn hand_bound(").contains("AtFlags::AT_EMPTY_PATH"));
    }

    /// Root making a snapshot in a store another user owns hands the user every entry it
    /// makes there, before the entry has its name: the snapshot's `.lock` and `.stage-lock`,
    /// a created snapshot's directory and files (`atomic_replace_dir`, every memory create),
    /// an imported or overlaid one (`put_in_place`), and a file written beside a published
    /// generation (`write_private`). The owner then locks and removes all of it. RED BEFORE
    /// THE FIX (#2839): everything was root's 0644 and the owner's open of the lock failed
    /// with EACCES, so `snapshots prune` ended in an error.
    #[cfg(feature = "privileged-tests")]
    #[tokio::test]
    async fn root_hands_a_snapshot_and_its_locks_to_the_stores_owner() {
        use std::os::unix::fs::MetadataExt;
        const OWNER: u32 = 54321;
        let data = tempfile::tempdir().unwrap();
        std::os::unix::fs::chown(data.path(), Some(OWNER), Some(OWNER)).unwrap();
        std::fs::set_permissions(
            data.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        let snapshots = data.path().join("snapshots");
        std::fs::create_dir(&snapshots).unwrap();
        std::os::unix::fs::chown(&snapshots, Some(OWNER), Some(OWNER)).unwrap();

        // Each publisher of a staged directory, with what a create puts in one: files, a
        // disk subdirectory and a link.
        let stage = |tag: &str| {
            let staging = snapshots.join(format!("{tag}.creating"));
            std::fs::create_dir_all(staging.join("disk")).unwrap();
            std::fs::write(staging.join("config.json"), b"{}").unwrap();
            std::fs::write(staging.join("vmstate.bin"), b"state").unwrap();
            std::fs::write(staging.join("disk/disk.raw"), b"disk").unwrap();
            std::os::unix::fs::symlink("/etc/hostname", staging.join("link")).unwrap();
            staging
        };
        let created = snapshots.join("created");
        let imported = snapshots.join("imported");
        let mut locks = Vec::new();
        for dir in [&created, &imported] {
            locks.push(
                crate::commands::common::acquire_snapshot_dir_lock(dir, true)
                    .await
                    .unwrap(),
            );
            locks.push(
                crate::commands::common::acquire_snapshot_stage_lock(dir, true)
                    .await
                    .unwrap(),
            );
        }
        let staging = stage("created");
        crate::commands::common::hand_over_staged(&staging, &created)
            .await
            .unwrap();
        crate::commands::common::atomic_replace_dir(&staging, &created)
            .await
            .unwrap();
        let staging = stage("imported");
        crate::commands::snapshot_import::put_in_place(&snapshots, &staging, &imported, "imported")
            .unwrap();
        let beside = created.join("memory.bin.working-set");
        let temporary = created.join("memory.bin.working-set.tmp");
        super::write_private(&temporary, b"set").unwrap();
        std::fs::rename(&temporary, &beside).unwrap();
        drop(locks);

        let mut entries = Vec::new();
        for dir in [&created, &imported] {
            for suffix in ["lock", "stage-lock"] {
                entries.push(crate::commands::common::snapshot_sibling(dir, suffix));
            }
            entries.push(dir.to_path_buf());
            for name in [
                "config.json",
                "vmstate.bin",
                "disk",
                "disk/disk.raw",
                "link",
            ] {
                entries.push(dir.join(name));
            }
        }
        entries.push(beside);
        for entry in &entries {
            let meta = std::fs::symlink_metadata(entry).unwrap();
            assert_eq!(
                (meta.uid(), meta.gid()),
                (OWNER, OWNER),
                "owner of {}",
                entry.display()
            );
        }
        assert_eq!(
            std::fs::metadata("/etc/hostname").unwrap().uid(),
            0,
            "a link's target is not handed"
        );
        // The owner locks each snapshot for deletion and removes it, as `snapshots delete`
        // does.
        let script = "set -e; for tag in created imported; do \
               exec 8>>\"$1/$tag.lock\"; flock -n 8; exec 9>>\"$1/$tag.stage-lock\"; flock -n 9; \
               rm -r \"$1/$tag\" \"$1/$tag.lock\" \"$1/$tag.stage-lock\"; done";
        let status = std::process::Command::new("setpriv")
            .arg(format!("--reuid={OWNER}"))
            .arg(format!("--regid={OWNER}"))
            .args(["--clear-groups", "sh", "-c", script, "sh"])
            .arg(&snapshots)
            .status()
            .unwrap();
        assert!(status.success(), "the owner's delete: {status}");
        assert_eq!(std::fs::read_dir(&snapshots).unwrap().count(), 0);
    }

    /// A `--memory-dir` snapshot stays root's with its memory file, so root's delete removes
    /// both, and whatever file its link names keeps its owner.
    #[cfg(feature = "privileged-tests")]
    #[tokio::test]
    async fn a_snapshot_with_its_memory_outside_the_store_stays_roots() {
        use std::os::unix::fs::MetadataExt;
        const OWNER: u32 = 54321;
        let data = tempfile::tempdir().unwrap();
        let snapshots = data.path().join("snapshots");
        std::fs::create_dir(&snapshots).unwrap();
        std::os::unix::fs::chown(&snapshots, Some(OWNER), Some(OWNER)).unwrap();
        let staging = snapshots.join("created.creating");
        std::fs::create_dir(&staging).unwrap();
        std::fs::write(staging.join("config.json"), b"{}").unwrap();
        let memory_dir = tempfile::tempdir().unwrap();
        let linked = crate::storage::disk::linked_memory_target(memory_dir.path());
        crate::storage::disk::create_linked_memory_file(&linked, &staging.join("memory.bin"))
            .unwrap();
        let created = snapshots.join("created");
        crate::commands::common::hand_over_staged(&staging, &created)
            .await
            .unwrap();
        crate::commands::common::atomic_replace_dir(&staging, &created)
            .await
            .unwrap();
        for entry in [&created, &created.join("config.json"), &linked] {
            assert_eq!(
                std::fs::symlink_metadata(entry).unwrap().uid(),
                0,
                "owner of {}",
                entry.display()
            );
        }
        crate::storage::disk::remove_snapshot_dir(&created)
            .await
            .unwrap();
        assert!(!linked.exists() && !created.exists());
    }
}
