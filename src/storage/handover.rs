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

use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use anyhow::{Context, Result};
use nix::fcntl::{AtFlags, OFlag};
use nix::sys::stat::Mode;

/// The user that root hands what it makes in one directory to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Heir {
    pub uid: u32,
    pub gid: u32,
}

/// Who gets what this process makes in `dir`: the directory's owner, when this process is
/// root and the owner is not. None otherwise, and when `dir` cannot be read (what is made
/// there then stays root's, as before).
pub fn heir_of_entries_in(dir: &Path) -> Option<Heir> {
    if !nix::unistd::geteuid().is_root() {
        return None;
    }
    let metadata = std::fs::metadata(dir).ok()?;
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

    /// [`Heir::hand_file`], logging a refusal: a fuse-pipe mapped store refuses chown, and
    /// what is made there stays root's, as it did before.
    pub fn hand_file_or_warn(&self, file: &impl AsFd, path: &Path) {
        if let Err(error) = self.hand_file(file) {
            tracing::warn!(
                path = %path.display(),
                uid = self.uid,
                %error,
                "cannot hand a file root made to the owner of its directory"
            );
        }
    }
}

/// Hand the open file `file`, just made under a private name in `dir`, to `dir`'s owner when
/// this process is root and the owner is not ([`heir_of_entries_in`]), before the caller
/// renames it into place.
pub fn hand_new_file(file: &impl AsFd, dir: &Path, path: &Path) {
    if let Some(heir) = heir_of_entries_in(dir) {
        heir.hand_file_or_warn(file, path);
    }
}

/// Hand the staged directory `staging`, which is about to be renamed to `final_dir`, and
/// everything in it that this process owns, to the owner of the directory `final_dir` is
/// in, when this process is root and that owner is not. Called by every publisher of a
/// snapshot directory right before its rename.
pub fn hand_staged_dir(staging: &Path, final_dir: &Path) -> Result<()> {
    let Some(heir) = final_dir.parent().and_then(heir_of_entries_in) else {
        return Ok(());
    };
    let refused = hand_tree(staging, heir);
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

fn is_chown_refused(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<nix::errno::Errno>()
            .is_some_and(|errno| {
                matches!(
                    errno,
                    nix::errno::Errno::EPERM
                        | nix::errno::Errno::ENOSYS
                        | nix::errno::Errno::EOPNOTSUPP
                        | nix::errno::Errno::EINVAL
                )
            })
    })
}

/// Hand `dir` and what is in it to `heir`, at any depth.
///
/// Every entry is opened once, without following a link (`O_PATH | O_NOFOLLOW`), and its
/// type, owner and link count are read from that descriptor, which is also what is handed
/// (`AT_EMPTY_PATH`): an entry renamed or replaced after it was looked at is not the one
/// handed. A link in the tree is handed itself and nothing it points at is, except a memory
/// file `snapshot create --memory-dir` made ([`hand_linked_memory`]). Only entries this
/// process owns are handed (what it made), and a regular file with another link is left as
/// it is: handing it would hand that other name's file too.
pub fn hand_tree(dir: &Path, heir: Heir) -> Result<()> {
    let fd = nix::fcntl::open(
        dir,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .with_context(|| format!("opening {}", dir.display()))?;
    let made_by = nix::unistd::geteuid().as_raw();
    hand_linked_memory(&fd, dir, heir, made_by)?;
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

/// A snapshot made with `--memory-dir` has `memory.bin` as a link to a file outside the
/// snapshot directory (`storage::disk::create_linked_memory_file`), and its removal
/// (`storage::disk::remove_linked_memory_file`) takes that file only when its owner is the
/// snapshot directory's. Handing the directory and not the file would leave the file behind
/// at every delete, root's included, so the file goes with the directory: when the link names
/// a file of that name pattern this process owns, with no other link.
fn hand_linked_memory(dir: &OwnedFd, path: &Path, heir: Heir, made_by: u32) -> Result<()> {
    let memory = crate::storage::snapshot::SNAPSHOT_MEMORY_FILE;
    let target = match nix::fcntl::readlinkat(dir, memory) {
        Ok(target) => std::path::PathBuf::from(target),
        // Not there, or not a link: the memory file is in the tree.
        Err(nix::errno::Errno::ENOENT | nix::errno::Errno::EINVAL) => return Ok(()),
        Err(errno) => {
            return Err(errno).with_context(|| format!("reading {}", path.join(memory).display()))
        }
    };
    let named = target.is_absolute()
        && target
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name.starts_with(crate::storage::disk::LINKED_MEMORY_PREFIX)
                    && name.ends_with(".bin")
            });
    if !named {
        return Ok(());
    }
    let file = match nix::fcntl::open(
        &target,
        OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(file) => file,
        Err(nix::errno::Errno::ENOENT) => return Ok(()),
        Err(errno) => return Err(errno).with_context(|| format!("opening {}", target.display())),
    };
    let stat =
        nix::sys::stat::fstat(&file).with_context(|| format!("inspecting {}", target.display()))?;
    if stat.st_mode & libc::S_IFMT == libc::S_IFREG && stat.st_uid == made_by && stat.st_nlink == 1
    {
        hand_bound(&file, heir)
            .with_context(|| format!("giving {} to uid {}", target.display(), heir.uid))?;
    }
    Ok(())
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
        let at = path.join(std::ffi::OsStr::from_bytes(name.to_bytes()));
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
    if let Some(dir) = temporary.parent() {
        hand_new_file(&file, dir, temporary);
    }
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

    /// Every maker of an entry under a snapshots directory goes through the hand-over (the
    /// module doc's list). Each publisher of a staged snapshot directory hands it before its
    /// rename, every opener of a lock there opens it with `open_shared_lock_file`, and every
    /// file written beside a published generation is handed under its private name. RED
    /// BEFORE THE FIX (#2839): none of them handed anything.
    #[test]
    fn every_maker_under_a_snapshots_directory_hands_what_it_makes() {
        let common = production("src/commands/common.rs");
        let replace = body_of(&common, "async fn replace_dir(");
        let handed = replace
            .find("hand_staged_dir(")
            .expect("replace_dir hands its staging");
        let renamed = replace
            .find("tokio::fs::rename(")
            .expect("replace_dir renames");
        assert!(
            handed < renamed,
            "replace_dir hands the staging before its rename"
        );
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
        // A `--memory-dir` create's memory file, outside the store, in a directory of root's.
        let memory_dir = tempfile::tempdir().unwrap();
        let linked = crate::storage::disk::linked_memory_target(memory_dir.path());
        crate::storage::disk::create_linked_memory_file(&linked, &staging.join("memory.bin"))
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
        entries.push(created.join("memory.bin"));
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
        // The memory file goes with its snapshot, so a delete removes it: its removal takes
        // a linked file only when its owner is the snapshot directory's.
        assert_eq!(
            std::fs::symlink_metadata(&linked).unwrap().uid(),
            OWNER,
            "owner of the linked memory file"
        );
        crate::storage::disk::remove_linked_memory_file(&created).unwrap();
        assert!(
            !linked.exists(),
            "deleting the snapshot leaves its linked memory file"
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
}
