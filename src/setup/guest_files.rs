//! A guest kernel and root disk made elsewhere (`[guest]` in rootfs-config.toml).
//!
//! `fcvm setup` downloads a kernel and makes the root disk by booting a VM that installs
//! packages from the network. A container whose image already holds both has neither the
//! network nor podman for that. `[guest]` names the two files, and they stand in for the
//! default profile's.
//!
//! Each file is copied into the store once, under a name with its content's digest. A VM's
//! root disk is a reflink of the store's, which must be on the same filesystem, and a cached
//! snapshot's key names these paths, so another file at the same path is another key.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;
use tracing::{info, warn};

use crate::storage::arrival;

/// `[guest]`.
#[derive(Debug, Default, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GuestFiles {
    /// The kernel the default profile boots, in place of the released one.
    pub kernel: Option<PathBuf>,
    /// The root disk, in place of the one `fcvm setup` makes: one ext4 filesystem with no
    /// partition table, holding systemd, podman 6 or later and what fc-agent runs.
    pub rootfs: Option<PathBuf>,
}

/// The store's copy of `given`, in `dir` under `prefix`, its digest and `suffix`.
pub(super) async fn in_store(
    given: &Path,
    dir: PathBuf,
    prefix: &'static str,
    suffix: &'static str,
) -> Result<PathBuf> {
    let given = given.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let name = |digest: &str| format!("{prefix}{}{suffix}", &digest[..12]);
        copy_under_digest_by(&given, &dir, name, copy_in_few_pieces)
            .with_context(|| format!("[guest] {} in rootfs-config.toml", given.display()))
    })
    .await
    .context("copying a guest file into the store")?
}

/// Where podman 6 looks for its only network backend, whenever it starts a container.
const NETAVARK: &str = "/usr/libexec/podman/netavark";

/// Fails unless the root disk `stored`, the store's copy of `given`, has the container runtime
/// that fc-agent is written for. With an older podman the VM boots, and its container ends with
/// a message of podman's own about its storage or its network.
pub(super) fn ensure_runtime(stored: &Path, given: &Path) -> Result<()> {
    crate::version_cache::derived(stored, "guest-rootfs-has-netavark", || {
        let found = crate::image_archive::debugfs(stored, &format!("stat {NETAVARK}"))?;
        anyhow::ensure!(
            String::from_utf8_lossy(&found.stdout).contains("Inode:"),
            "[guest] {} in rootfs-config.toml has no {NETAVARK}: {}. The guest needs podman 6 or \
             later with its netavark, as scripts/container-runtime-build.sh builds them",
            given.display(),
            String::from_utf8_lossy(&found.stderr).trim()
        );
        Ok("yes".to_string())
    })
    .map(drop)
}

/// A copy of `given` in `dir`, named by `name` after the SHA-256 of its bytes, in hex. One that
/// is there already is returned as it is. The digest is the copy's own, so a file replaced
/// while it is read never stands under another file's digest.
///
/// The bytes are read for their digest once. A podman store of 33.5 GB takes 31 s a time, and it
/// was read three times: as it was given, as the copy, and for the snapshot key, which asks for
/// `image_disk_digest` of the copy. So the digest that names the given file is read from its
/// copy, and is recorded as the copy's.
pub(crate) fn copy_under_digest(
    given: &Path,
    dir: &Path,
    name: impl Fn(&str) -> String,
) -> Result<PathBuf> {
    copy_under_digest_by(given, dir, name, copy_beside)
}

/// [`copy_under_digest`] with the function that makes the copy.
fn copy_under_digest_by(
    given: &Path,
    dir: &Path,
    name: impl Fn(&str) -> String,
    copy_beside: impl Fn(&std::fs::File, &Path, &Path) -> Result<(super::StoreTemp, std::fs::File)>,
) -> Result<PathBuf> {
    read_by(given, dir, name, &copy_beside)?.put_by(copy_beside)
}

/// A given file whose digest is known. Its copy has no name in the store yet.
pub(crate) struct ReadFile {
    given: PathBuf,
    digest: String,
    /// The copy that the digest was read from, or why there is none. `None` if the digest was known.
    made: Option<Result<(super::StoreTemp, std::fs::File)>>,
    stored: PathBuf,
}

/// The first half of [`copy_under_digest`]. [`ReadFile::put`] is the second, for a caller that has
/// to lock the copy's name in between.
pub(crate) fn read_under_digest(
    given: &Path,
    dir: &Path,
    name: impl Fn(&str) -> String,
) -> Result<ReadFile> {
    read_by(given, dir, name, copy_beside)
}

fn read_by(
    given: &Path,
    dir: &Path,
    name: impl Fn(&str) -> String,
    copy_beside: impl Fn(&std::fs::File, &Path, &Path) -> Result<(super::StoreTemp, std::fs::File)>,
) -> Result<ReadFile> {
    let mut made = None;
    let digest = crate::utils::given_file_digest_by_copy(given, |from| {
        let copied = made.insert(copy_beside(from, given, dir));
        // Without a copy (a full disk) the digest is the file's own: the store may have it.
        let bytes = copied.as_ref().map_or(from, |(_, copy)| copy);
        Ok(bytes.try_clone()?)
    })?;
    let stored = dir.join(name(digest.trim_start_matches("sha256:")));
    Ok(ReadFile {
        given: given.to_path_buf(),
        digest,
        made,
        stored,
    })
}

impl ReadFile {
    /// Where the store has the copy, or will have it.
    pub(crate) fn stored(&self) -> &Path {
        &self.stored
    }

    /// Give the copy its name, unless the store has a whole file there. A disk that an import left
    /// unfinished is replaced. For an image disk the caller holds the lock of the image.
    /// `check` runs on the bytes first: on the copy before it is given its name, or on the file
    /// the store already has. A refusal publishes nothing, and the copy is
    /// removed with its temporary name, so a refused file is not kept in the store.
    pub(crate) fn put_checked<T>(
        self,
        mut check: impl FnMut(&Path) -> Result<T>,
    ) -> Result<(PathBuf, T)> {
        let mut checked = None;
        let stored = self.put_with(copy_beside, |path| {
            checked = Some(check(path)?);
            Ok(())
        })?;
        Ok((stored, checked.expect("the check ran on the stored file")))
    }

    fn put_by(
        self,
        copy_beside: impl Fn(&std::fs::File, &Path, &Path) -> Result<(super::StoreTemp, std::fs::File)>,
    ) -> Result<PathBuf> {
        self.put_with(copy_beside, |_| Ok(()))
    }

    fn put_with(
        self,
        copy_beside: impl Fn(&std::fs::File, &Path, &Path) -> Result<(super::StoreTemp, std::fs::File)>,
        mut check: impl FnMut(&Path) -> Result<()>,
    ) -> Result<PathBuf> {
        let Self {
            given,
            digest,
            made,
            stored,
        } = self;
        if arrival::is_whole(&stored)? {
            check(&stored)?;
            return Ok(stored);
        }
        arrival::discard_incomplete(&stored)?;
        let (temp, copy) = match made {
            Some(made) => made?,
            // The digest was known, and the store has no copy: this one is checked against it.
            None => {
                let dir = stored.parent().context("a stored file has a directory")?;
                let (temp, copy) = copy_beside(&std::fs::File::open(&given)?, &given, dir)?;
                anyhow::ensure!(
                    crate::utils::given_file_digest(temp.path())? == digest,
                    "{} changed while it was copied",
                    given.display()
                );
                (temp, copy)
            }
        };
        check(temp.path())?;
        // A link and not a rename, which would replace a disk that another machine that shares the
        // store, which the lock does not reach, gave the name meanwhile (#2820).
        match std::fs::hard_link(temp.path(), &stored) {
            Ok(()) => drop(temp),
            Err(error)
                if error.kind() == std::io::ErrorKind::AlreadyExists
                    && arrival::is_whole(&stored)? =>
            {
                info!(stored = %stored.display(), "the store has the file now; it is kept");
                check(&stored)?;
                return Ok(stored);
            }
            Err(error) => {
                return Err(error).with_context(|| format!("publishing {}", stored.display()))
            }
        }
        super::give_store_entry_to_invoker(&stored);
        if let Err(error) = crate::utils::remember_image_disk_digest(&stored, &copy, &digest) {
            warn!(
                stored = %stored.display(),
                error = %format!("{error:#}"),
                "could not record the copy's digest; whoever asks for it reads the copy again"
            );
        }
        info!(given = %given.display(), stored = %stored.display(), "copied a file into the store");
        Ok(stored)
    }
}

/// A synced copy of `from`, the open `given`, under a temporary name in `dir`. It shares the
/// file's blocks where the filesystem can.
fn copy_beside(
    from: &std::fs::File,
    given: &Path,
    dir: &Path,
) -> Result<(super::StoreTemp, std::fs::File)> {
    let (temp, copy) = temp_in(dir)?;
    crate::storage::pmem_store::copy_image(from, &copy, from.metadata()?.len())
        .with_context(|| format!("copying {} into the store", given.display()))?;
    copy.sync_all().context("syncing the copy")?;
    Ok((temp, copy))
}

/// An empty file under a temporary name in `dir`.
fn temp_in(dir: &Path) -> Result<(super::StoreTemp, std::fs::File)> {
    crate::paths::ensure_dir(dir)?;
    let temp = super::StoreTemp::new(&dir.join("given"))?;
    let file = std::fs::File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(temp.path())
        .with_context(|| format!("creating {}", temp.path().display()))?;
    Ok((temp, file))
}

/// The extents a guest file's copy may share with the file it is of.
const MAX_SHARED_EXTENTS: u64 = 512;

/// [`copy_beside`] for what every VM's disk is a reflink of. A reflink costs its source's
/// extents, and the reflinks of one file wait for each other. A btrfs that compresses cuts a
/// file into extents of 128 KiB: a snapshot's disk of 4,998 took 15 ms to copy, and starts from it
/// stopped at 43 a second on a machine that then did 256. So the copy shares the blocks of a
/// file in few extents, and any other is written uncompressed (nodatacow), which its reflinks
/// are too: a file in many extents, and one of another filesystem, whatever its extents are.
fn copy_in_few_pieces(
    from: &std::fs::File,
    given: &Path,
    dir: &Path,
) -> Result<(super::StoreTemp, std::fs::File)> {
    let (temp, copy) = temp_in(dir)?;
    // A filesystem that does not say how many there are may still share them.
    let few = crate::storage::extents::extents_up_to(from, MAX_SHARED_EXTENTS)
        .map_or(true, |extents| extents <= MAX_SHARED_EXTENTS);
    if !few || crate::storage::disk::reflink_into(from, &copy).is_err() {
        crate::storage::inode_flags::make_nodatacow(&copy);
        crate::storage::pmem_store::copy_data_runs(from, &copy, from.metadata()?.len())
            .with_context(|| format!("copying {} into the store", given.display()))?;
    }
    copy.sync_all().context("syncing the copy")?;
    Ok((temp, copy))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file is stored once under its content: the same bytes answer with the same path, and
    /// other bytes at the same path with another one. A store entry named after the given path
    /// would let a cached snapshot answer for a disk that was replaced.
    #[test]
    fn a_given_file_is_stored_under_its_content() {
        let dir = tempfile::tempdir().unwrap();
        let (given, store) = (dir.path().join("rootfs.ext4"), dir.path().join("rootfs"));
        let name = |digest: &str| format!("given-{digest}.raw");
        std::fs::write(&given, [7u8; 9000]).unwrap();
        let first = copy_under_digest(&given, &store, name).unwrap();
        assert_eq!(first.parent(), Some(store.as_path()));
        assert_eq!(std::fs::read(&first).unwrap(), [7u8; 9000]);
        assert_eq!(copy_under_digest(&given, &store, name).unwrap(), first);

        std::fs::write(&given, [8u8; 9001]).unwrap();
        let second = copy_under_digest(&given, &store, name).unwrap();
        assert_ne!(second, first);
        assert_eq!(std::fs::read(&second).unwrap(), [8u8; 9001]);
        assert_eq!(std::fs::read(&first).unwrap(), [7u8; 9000]);
        assert_eq!(
            std::fs::read_dir(&store).unwrap().count(),
            2,
            "a temp is left"
        );
    }

    /// The store's copy of `given`, in `dir`, and how many extents it has.
    async fn stored_in(dir: &Path, given: &Path) -> (std::fs::File, u64) {
        let stored = in_store(given, dir.to_path_buf(), "given-", ".raw").await;
        let stored = std::fs::File::open(stored.unwrap()).unwrap();
        let extents = crate::storage::extents::extents_up_to(&stored, u64::MAX).unwrap();
        (stored, extents)
    }

    /// Every VM's disk is a reflink of the store's root disk, and a reflink costs its source's
    /// extents. A file in many of them, as a compressed one is, is stored in few; one in few
    /// shares its blocks with the store's copy.
    #[tokio::test]
    async fn a_root_disk_in_many_extents_is_stored_in_few() {
        use crate::storage::extents::{extents_up_to, unshared_ranges};
        use std::os::unix::fs::FileExt;
        let dir = tempfile::tempdir_in("/mnt/fcvm-btrfs").unwrap();
        let store = dir.path().join("rootfs");
        // Blocks written last to first, each to the disk before the next, are an extent each,
        // with no hole between them.
        let (given, blocks) = (dir.path().join("many.ext4"), MAX_SHARED_EXTENTS + 88);
        let file = std::fs::File::create_new(&given).unwrap();
        for block in (0..blocks).rev() {
            file.write_all_at(&[block as u8 | 1; 4096], block * 4096)
                .unwrap();
            file.sync_data().unwrap();
        }
        let many = extents_up_to(&std::fs::File::open(&given).unwrap(), u64::MAX).unwrap();
        assert!(many > MAX_SHARED_EXTENTS, "control: {many} extents");
        let (copy, extents) = stored_in(&store, &given).await;
        assert!(
            extents <= MAX_SHARED_EXTENTS && extents < many,
            "the copy of a file of {many} extents has {extents}"
        );
        let mut got = vec![0; (blocks * 4096) as usize];
        copy.read_exact_at(&mut got, 0).unwrap();
        assert!(
            got == std::fs::read(&given).unwrap(),
            "the copy has other bytes"
        );

        let given = dir.path().join("few.ext4");
        std::fs::write(&given, [5u8; 1 << 20]).unwrap();
        std::fs::File::open(&given).unwrap().sync_all().unwrap();
        let (copy, _) = stored_in(&store, &given).await;
        assert_eq!(unshared_ranges(&copy).unwrap(), []);
    }

    /// A file of another filesystem cannot share its blocks, and its bytes went into a file that
    /// a store on a compressing btrfs cut into extents of 128 KiB.
    #[tokio::test]
    async fn a_root_disk_of_another_filesystem_is_stored_in_few_extents() {
        use crate::storage::inode_flags::{inode_flags, set_inode_flags, FS_COMPR_FL};
        use std::os::fd::{AsRawFd, FromRawFd};
        let dir = tempfile::tempdir_in("/mnt/fcvm-btrfs").unwrap();
        // A memfd and not a file in /dev/shm, which is 64 MiB in a container.
        // SAFETY: the name is a C string, and the descriptor is checked and owned here alone.
        let memory = unsafe {
            let fd = libc::memfd_create(c"rootfs".as_ptr(), libc::MFD_CLOEXEC);
            assert!(fd >= 0, "{}", std::io::Error::last_os_error());
            std::fs::File::from_raw_fd(fd)
        };
        std::io::Write::write_all(&mut &memory, &vec![7u8; 80 << 20]).unwrap();
        let given = PathBuf::from(format!("/proc/self/fd/{}", memory.as_raw_fd()));
        let store = std::fs::File::open(dir.path()).unwrap();
        set_inode_flags(&store, inode_flags(&store).unwrap() | FS_COMPR_FL).unwrap();

        let plain = dir.path().join("plain-copy");
        std::fs::copy(&given, &plain).unwrap();
        let plain = std::fs::File::open(&plain).unwrap();
        plain.sync_all().unwrap();
        let cut = crate::storage::extents::extents_up_to(&plain, u64::MAX).unwrap();
        assert!(cut > MAX_SHARED_EXTENTS, "control: {cut} extents");
        let (_, extents) = stored_in(dir.path(), &given).await;
        assert!(extents <= MAX_SHARED_EXTENTS, "{extents} extents");
    }

    /// A build that fixes its times and lengths can differ in one byte alone. The lookup's
    /// sampled fingerprint does not read that byte, and the first file's copy answered for it.
    #[test]
    fn a_byte_changed_under_the_same_times_is_another_file() {
        use std::os::unix::fs::FileExt;
        let dir = tempfile::tempdir().unwrap();
        let given = dir.path().join("rootfs.ext4");
        let name = |digest: &str| digest.to_string();
        std::fs::write(&given, vec![0u8; 16 << 20]).unwrap();
        let file = std::fs::File::options().write(true).open(&given).unwrap();
        let mtime = file.metadata().unwrap().modified().unwrap();
        let first = copy_under_digest(&given, dir.path(), name).unwrap();
        file.write_all_at(&[1], (3 << 20) + (64 << 10)).unwrap();
        file.set_modified(mtime).unwrap();
        assert_ne!(copy_under_digest(&given, dir.path(), name).unwrap(), first);
    }

    /// A file that is new to the store is hashed once: the name comes from the copy's bytes, and
    /// the snapshot key finds the copy's digest recorded. Reading the copy for either again
    /// took 31 s more for a podman store of 33.5 GB. The copy is changed here under its length and
    /// times, where the sampled fingerprint does not look, so a second read answers otherwise.
    #[test]
    fn the_copys_digest_is_recorded_and_the_copy_not_read_again() {
        use std::os::unix::fs::FileExt;
        let dir = tempfile::tempdir().unwrap();
        let given = dir.path().join("store.ext4");
        std::fs::write(&given, vec![0u8; 16 << 20]).unwrap();
        let digest = crate::utils::given_file_digest(&given).unwrap();
        let given = dir.path().join("same.ext4");
        std::fs::write(&given, vec![0u8; 16 << 20]).unwrap();
        let name = |digest: &str| format!("sha256:{digest}.img");
        let stored = copy_under_digest(&given, &dir.path().join("cache"), name).unwrap();
        assert_eq!(
            stored.file_name().unwrap(),
            format!("{digest}.img").as_str()
        );

        let file = std::fs::File::options().write(true).open(&stored).unwrap();
        let mtime = file.metadata().unwrap().modified().unwrap();
        file.write_all_at(&[1], (3 << 20) + (64 << 10)).unwrap();
        file.set_modified(mtime).unwrap();
        assert_eq!(crate::utils::image_disk_digest(&stored).unwrap(), digest);
    }

    /// #2820, the second case. A guest has the host's store through a FUSE map, and a flock does
    /// not reach between them. A launch in the guest found no disk under the name, an import on
    /// the host gave its table the name, and the launch put its copy there. The host could not
    /// link its own disk and failed, and its table beside the guest's whole copy said that a
    /// piece was missing, so every launch refused the copy.
    #[test]
    fn a_launchs_copy_does_not_get_the_table_of_an_import_on_the_host() {
        use crate::storage::arrival::{self, Next};
        let dir = tempfile::tempdir().unwrap();
        let (given, cache) = (dir.path().join("store.ext4"), dir.path().join("cache"));
        let owners = crate::reclaim::owner_dir_in(dir.path()).unwrap();
        std::fs::write(&given, [5u8; 8192]).unwrap();
        let name = |digest: &str| format!("{digest}.storage-v2.img");
        let stored = copy_under_digest(&given, &cache, name).unwrap();
        // The digest stays known, so the next launch copies the file after its look at the name.
        std::fs::remove_file(&stored).unwrap();
        let host = cache.join("host.tmp");
        std::fs::write(&host, [5u8; 8192]).unwrap();
        let table = [4096u32, arrival::PRESENT, 0].map(u32::to_ne_bytes);
        std::fs::write(arrival::table_of(&host), table.concat()).unwrap();
        let host_file = std::fs::File::open(&host).unwrap();

        let (steps, at) = std::sync::mpsc::channel();
        let (go, gone) = std::sync::mpsc::channel::<()>();
        let (put, hosted) = std::thread::scope(|scope| {
            let importer = std::cell::RefCell::new(None);
            let (host, host_file, stored, owners) = (&host, &host_file, &stored, &owners);
            let import = std::cell::RefCell::new(Some(move || {
                arrival::publish_staged_by(
                    host,
                    host_file,
                    stored,
                    None,
                    super::super::storage::StoreFs::Other,
                    owners,
                    &|next| {
                        steps.send(next).unwrap();
                        gone.recv().unwrap();
                    },
                )
            }));
            let put = copy_under_digest_by(&given, &cache, name, |from, given, dir| {
                // The launch found no disk under the name. The import on the host gives it its
                // table now.
                let import = import.borrow_mut().take().unwrap();
                importer.replace(Some(scope.spawn(import)));
                assert_eq!(at.recv().unwrap(), Next::Table);
                go.send(()).unwrap();
                assert_eq!(at.recv().unwrap(), Next::Disk);
                copy_beside(from, given, dir)
            });
            let _ = go.send(());
            while at.recv().is_ok() {
                let _ = go.send(());
            }
            let hosted = importer.take().unwrap().join().unwrap();
            (put, hosted)
        });
        assert_eq!(put.unwrap(), stored);
        assert!(hosted.is_ok(), "{hosted:?}");
        assert_eq!(std::fs::read(&stored).unwrap(), [5u8; 8192]);
        assert!(arrival::is_whole(&stored).unwrap());
    }

    /// A file the store has already is used when no copy can be made of the given one, as on a
    /// full disk. One the store does not have fails with the copy's error.
    #[test]
    fn a_stored_file_is_used_when_no_copy_can_be_made() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let name = |digest: &str| digest.to_string();
        let full = |_: &std::fs::File, _: &Path, _: &Path| {
            Err(std::io::Error::from(std::io::ErrorKind::StorageFull).into())
        };
        let write = |file: &str, byte: u8| {
            let path = dir.path().join(file);
            std::fs::write(&path, [byte; 9000]).unwrap();
            path
        };
        let stored = copy_under_digest(&write("first", 1), &store, name).unwrap();
        // Another file of the same bytes, whose digest nobody remembers.
        let again = copy_under_digest_by(&write("again", 1), &store, name, full);
        assert_eq!(again.unwrap(), stored);
        let error = copy_under_digest_by(&write("other", 2), &store, name, full).unwrap_err();
        let error = error.downcast::<std::io::Error>().unwrap();
        assert_eq!(error.kind(), std::io::ErrorKind::StorageFull);
    }

    /// A file's name can take up all 255 bytes the filesystem allows; the temporary copy's does
    /// not grow with it.
    #[test]
    fn a_given_file_may_have_the_longest_name() {
        let dir = tempfile::tempdir().unwrap();
        let given = dir.path().join("n".repeat(255));
        std::fs::write(&given, [3u8; 9000]).unwrap();
        let name = |digest: &str| digest.to_string();
        let stored = copy_under_digest(&given, &dir.path().join("store"), name).unwrap();
        assert_eq!(std::fs::read(stored).unwrap(), [3u8; 9000]);
    }

    /// A file rewritten in place while it is copied, its times set back, leaves a copy of two
    /// versions. Its ctime tells, and nobody can set that.
    #[test]
    fn a_file_rewritten_under_its_old_times_while_it_is_copied_is_refused() {
        use std::os::unix::fs::FileExt;
        let dir = tempfile::tempdir().unwrap();
        let given = dir.path().join("rootfs.ext4");
        std::fs::write(&given, [1u8; 9000]).unwrap();
        let read = crate::utils::given_file_digest_by_copy(&given, |from| {
            let mtime = from.metadata()?.modified()?;
            // The clock that ctime is read from moves in steps of up to 10 ms.
            std::thread::sleep(std::time::Duration::from_millis(50));
            let writer = std::fs::File::options().write(true).open(&given)?;
            writer.write_all_at(&[2], 0)?;
            writer.set_modified(mtime)?;
            Ok(from.try_clone()?)
        });
        let error = format!("{:#}", read.unwrap_err());
        assert!(error.contains("changed while it was hashed"), "{error}");
    }

    /// The name of a stored file is the digest of the stored bytes, not of the given file read
    /// a second time, which can have been another one while it was copied.
    #[test]
    fn the_digest_is_read_from_the_copy() {
        let dir = tempfile::tempdir().unwrap();
        let given = dir.path().join("rootfs.ext4");
        let copy = dir.path().join("copy");
        std::fs::write(&given, [1u8; 9000]).unwrap();
        std::fs::write(&copy, [2u8; 9000]).unwrap();
        let of_copy = crate::utils::given_file_digest(&copy).unwrap();
        let read =
            crate::utils::given_file_digest_by_copy(&given, |_| Ok(std::fs::File::open(&copy)?));
        assert_eq!(read.unwrap(), of_copy);
    }

    /// A disk with a distribution's older podman boots, and only its container fails.
    #[test]
    fn a_root_disk_without_netavark_is_refused_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree");
        let podman = tree.join("usr/libexec/podman");
        std::fs::create_dir_all(&podman).unwrap();
        let checked = |name: &str| {
            let disk = dir.path().join(name);
            std::fs::File::create(&disk)
                .unwrap()
                .set_len(4 << 20)
                .unwrap();
            let made = crate::utils::sbin_command("mkfs.ext4")
                .args(["-q", "-F", "-d"])
                .args([&tree, &disk])
                .output()
                .unwrap();
            assert!(made.status.success(), "{made:?}");
            ensure_runtime(&disk, Path::new("/opt/given.ext4"))
        };
        let refused = format!("{:#}", checked("old.ext4").unwrap_err());
        for part in ["/opt/given.ext4", NETAVARK, "podman 6"] {
            assert!(refused.contains(part), "{refused}");
        }
        std::fs::write(podman.join("netavark"), "").unwrap();
        checked("new.ext4").unwrap();
    }

    #[tokio::test]
    async fn a_given_file_that_is_missing_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let given = dir.path().join("no.ext4");
        let stored = in_store(&given, dir.path().to_path_buf(), "given-", ".raw").await;
        let error = format!("{:#}", stored.unwrap_err());
        assert!(
            error.contains("[guest]") && error.contains("no.ext4"),
            "{error}"
        );
    }

    /// Setup and every run ask for the files through these two functions, and a given file
    /// must answer before either looks for a download or a VM to make one.
    #[test]
    fn given_files_answer_before_setup_looks_for_its_own() {
        for (source, function, own) in [
            (
                include_str!("rootfs.rs"),
                "pub async fn ensure_rootfs(",
                "generate_setup_script(",
            ),
            (
                include_str!("kernel.rs"),
                "pub async fn ensure_kernel(",
                "ensure_url_kernel(",
            ),
        ] {
            let body = &source[source.find(function).expect(function)..];
            let body = &body[..body.find("\n}\n").unwrap()];
            let given = body.find("guest_files::in_store(").expect(function);
            assert!(given < body.find(own).expect(own), "{function}");
        }
    }
}
