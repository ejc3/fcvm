//! A per-start entry in a store directory, spread over 256 buckets that each store makes once.
//!
//! Every call that creates a directory entry (a mkdir, an open with O_CREAT, a rename's
//! target) takes the directory's inode lock for writing, and on btrfs the holder can wait out
//! a transaction commit (every clone's disk is a subvolume snapshot, which ends in one). So
//! the starts that write into one directory take turns, and the start rate is bounded by how
//! many starts share each directory. A directory that holds one entry per VM, or per owner of
//! host resources, is split into 256 buckets named by the first byte of sha256 of the
//! entry's key, so a bucket is shared by one start in 256.
//!
//! What a start costs is a lookup: [`ensure`] looks the bucket up and does nothing else when
//! it exists, and [`open`] opens it `O_PATH`, which does not call the filesystem's open
//! (opening a directory on btrfs takes its inode lock). A start that finds its bucket missing
//! makes that bucket and no other: under a name of its own, given the parent's owner and
//! permission bits, then renamed into place without replacing one another process made first
//! (RENAME_NOREPLACE). So no start finds a bucket it cannot use (root and a user share a data
//! directory), and nothing rests on a lock, which does not cross a FUSE map in a nested
//! guest. A launch never pays for buckets it does not use: on a data directory of its own
//! over FUSE (each nested guest has one) making all 256 took 0.3 s at one layer and 2.9 s at
//! two, and a store holds at most 256 buckets over its life whatever it is asked for.
//!
//! The readers of a bucket family ([`names`], [`open`]) skip a bucket that is not there.
//!
//! Callers: the VMs' runtime directories (`vm-disks/<b>/<vm_id>`, `crate::paths`) and the
//! owner records of host resources and their locks (`reclaim/<euid>/<b>/<id>.*`,
//! `crate::reclaim`).

use anyhow::{Context, Result};
use nix::fcntl::{AtFlags, OFlag};
use nix::sys::stat::Mode;
use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;

/// How many buckets a store directory is split into.
pub const COUNT: usize = 256;

/// The bucket of `key`: the first byte of sha256(key) as two lowercase hex digits. A pure
/// function of the key, so whoever knows the key finds the entry again.
pub fn name(key: &str) -> String {
    use sha2::Digest;
    format!("{:02x}", sha2::Sha256::digest(key.as_bytes())[0])
}

/// Whether `name` is a bucket's name (two lowercase hex digits).
pub fn is_name(name: &str) -> bool {
    name.len() == 2
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Every bucket's name, in order.
pub fn names() -> impl Iterator<Item = String> {
    (0..=u8::MAX).map(|byte| format!("{byte:02x}"))
}

/// Whether the directory `parent` holds a directory named `name`, without following a link.
fn exists(parent: &impl AsFd, name: &str) -> nix::Result<bool> {
    match nix::sys::stat::fstatat(parent, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(stat.st_mode & libc::S_IFMT == libc::S_IFDIR),
        Err(nix::errno::Errno::ENOENT) => Ok(false),
        Err(errno) => Err(errno),
    }
}

/// Make sure the directory `parent` (open, `O_PATH` or not, at `parent_path`) holds the
/// bucket `bucket`, and no other. Returns how many buckets this call made: 0 when it exists,
/// which costs one lookup, and 1 when this call put it there.
///
/// No lock is taken: the bucket is made under a name of its own and renamed into place with
/// RENAME_NOREPLACE, so of any number of starts that find it missing one rename wins and the
/// others find it there (EEXIST) and remove their staged directory. That holds through a FUSE
/// map in a nested guest, where a flock would be granted locally and exclude nothing.
pub fn ensure_at(parent: &impl AsFd, parent_path: &Path, bucket: &str) -> Result<usize> {
    if exists(parent, bucket).with_context(|| at(parent_path, bucket))? {
        return Ok(0);
    }
    let owner = nix::sys::stat::fstat(parent)
        .with_context(|| format!("reading {}", parent_path.display()))?;
    let made = make(parent, bucket, &owner)
        .with_context(|| format!("making the bucket {}", parent_path.join(bucket).display()))?;
    Ok(usize::from(made))
}

/// [`ensure_at`] by path. `parent` is made only when it is missing: a mkdir of a directory
/// that exists fails with EEXIST but still takes the lock of the directory it would be made
/// in, for writing, which every start would then queue on.
pub fn ensure(parent: &Path, bucket: &str) -> Result<usize> {
    let open = || {
        nix::fcntl::open(
            parent,
            OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
    };
    let fd = match open() {
        Ok(fd) => fd,
        Err(nix::errno::Errno::ENOENT) => {
            crate::paths::ensure_dir(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
            open().with_context(|| format!("opening {}", parent.display()))?
        }
        Err(errno) => return Err(errno).with_context(|| format!("opening {}", parent.display())),
    };
    ensure_at(&fd, parent, bucket)
}

/// The bucket `bucket` of `parent`, opened `O_PATH` without following a link: a descriptor
/// for `fstat` and as the directory of `*at` calls. `None` when there is none.
pub fn open(parent: &impl AsFd, bucket: &str) -> nix::Result<Option<OwnedFd>> {
    match nix::fcntl::openat(
        parent,
        bucket,
        OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => Ok(Some(fd)),
        Err(nix::errno::Errno::ENOENT) => Ok(None),
        Err(errno) => Err(errno),
    }
}

/// One bucket made under a name of its own, given the parent's owner and mode, then renamed
/// into place unless another process put one there first.
fn make(parent: &impl AsFd, name: &str, owner: &nix::sys::stat::FileStat) -> Result<bool> {
    let staged = format!(".{name}.{}", uuid::Uuid::new_v4().simple());
    nix::sys::stat::mkdirat(parent, staged.as_str(), Mode::from_bits_truncate(0o700))
        .with_context(|| format!("creating {staged}"))?;
    let made = (|| -> Result<bool> {
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            nix::unistd::fchownat(
                parent,
                staged.as_str(),
                Some(nix::unistd::Uid::from_raw(owner.st_uid)),
                Some(nix::unistd::Gid::from_raw(owner.st_gid)),
                AtFlags::AT_SYMLINK_NOFOLLOW,
            )
            .context("giving the bucket to its parent's owner")?;
        }
        nix::sys::stat::fchmodat(
            parent,
            staged.as_str(),
            Mode::from_bits_truncate(owner.st_mode & 0o7777),
            nix::sys::stat::FchmodatFlags::FollowSymlink,
        )
        .context("giving the bucket its parent's permission bits")?;
        match nix::fcntl::renameat2(
            parent,
            staged.as_str(),
            parent,
            name,
            nix::fcntl::RenameFlags::RENAME_NOREPLACE,
        ) {
            Ok(()) => Ok(true),
            // Another process put the bucket there first.
            Err(nix::errno::Errno::EEXIST) => Ok(false),
            Err(errno) => Err(errno).context("renaming the bucket into place"),
        }
    })();
    let _ = nix::unistd::unlinkat(
        parent,
        staged.as_str(),
        nix::unistd::UnlinkatFlags::RemoveDir,
    );
    made
}

fn at(parent: &Path, name: &str) -> String {
    format!("looking up {}", parent.join(name).display())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn store() -> (tempfile::TempDir, std::path::PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("records");
        std::fs::create_dir(&parent).unwrap();
        (root, parent)
    }

    fn buckets_in(parent: &Path) -> (usize, Vec<String>) {
        let mut buckets = 0;
        let mut other = Vec::new();
        for entry in std::fs::read_dir(parent).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            if is_name(&name) {
                buckets += 1;
            } else {
                other.push(name);
            }
        }
        (buckets, other)
    }

    /// A start makes the bucket it needs and no other: a fresh store holds one bucket after
    /// the first start, however many buckets there could be, and a wave of starts makes each
    /// distinct bucket once, through the missing-bucket path with the parent given `O_PATH`.
    #[test]
    fn a_start_makes_only_its_own_bucket() {
        let (_root, parent) = store();
        assert_eq!(ensure(&parent, "7f").unwrap(), 1);
        let (buckets, other) = buckets_in(&parent);
        assert_eq!(buckets, 1, "one bucket after the first start");
        assert!(other.is_empty(), "staging directories left: {other:?}");
        assert_eq!(
            ensure(&parent, "7f").unwrap(),
            0,
            "a made bucket costs a lookup"
        );

        let made: Vec<usize> = std::thread::scope(|scope| {
            let starts: Vec<_> = (0..32u8)
                .map(|start| {
                    let parent = &parent;
                    // Four starts per bucket over 8 buckets (70 to 77), none made yet.
                    scope.spawn(move || {
                        ensure(parent, &format!("{:02x}", 0x70 + start % 8)).unwrap()
                    })
                })
                .collect();
            starts
                .into_iter()
                .map(|start| start.join().unwrap())
                .collect()
        });
        let (buckets, other) = buckets_in(&parent);
        assert_eq!(buckets, 9, "7f and the eight the wave needed, no others");
        assert!(other.is_empty(), "staging directories left: {other:?}");
        assert_eq!(
            made.iter().sum::<usize>(),
            8,
            "each missing bucket was made once: {made:?}"
        );
    }

    /// A bucket has its parent's permission bits, not the umask's.
    #[test]
    fn a_bucket_has_the_permission_bits_of_its_parent() {
        let (_root, parent) = store();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o1777)).unwrap();
        ensure(&parent, "7f").unwrap();
        let mode = std::fs::metadata(parent.join("7f"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(mode, 0o1777);
    }

    /// An open bucket is a descriptor for fstat and for `*at` calls: a file made through it
    /// lands in the bucket.
    #[test]
    fn an_open_bucket_serves_fstat_and_at_calls() {
        let (_root, parent) = store();
        let fd = nix::fcntl::open(
            &parent,
            OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        assert!(open(&fd, "3c").unwrap().is_none(), "no bucket yet");
        ensure_at(&fd, &parent, "3c").unwrap();
        let bucket = open(&fd, "3c").unwrap().unwrap();
        assert!(nix::sys::stat::fstat(&bucket).unwrap().st_mode & libc::S_IFMT == libc::S_IFDIR);
        let file: OwnedFd = nix::fcntl::openat(
            &bucket,
            "x.lock",
            OFlag::O_CREAT | OFlag::O_WRONLY | OFlag::O_CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )
        .unwrap();
        drop(file);
        assert!(parent.join("3c/x.lock").is_file());
    }

    #[test]
    fn a_name_is_two_hex_digits_of_the_key() {
        assert_eq!(name("vm-0123456789abcdef0123456789abcdef").len(), 2);
        assert!(is_name(&name("anything")));
        assert!(!is_name("7") && !is_name("7F") && !is_name("vm"));
        assert_eq!(names().count(), COUNT);
    }
}
