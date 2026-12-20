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

use crate::setup::storage::{store_fs, StoreFs};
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
        copy_under_digest(&given, &dir, name)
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
    let mut made = None;
    let digest = crate::utils::given_file_digest_by_copy(given, |from| {
        let copied = made.insert(copy_beside(from, given, dir));
        // Without a copy (a full disk) the digest is the file's own: the store may have it.
        let bytes = copied.as_ref().map_or(from, |(_, copy)| copy);
        Ok(bytes.try_clone()?)
    })?;
    let stored = dir.join(name(digest.trim_start_matches("sha256:")));
    // Another launch may be checking its copy of the same image, or have put only the copy's table
    // there so far: it holds the lock meanwhile.
    crate::paths::ensure_dir(dir)?;
    let _lock = crate::commands::podman::lock_incomplete_image_disk(&stored)?;
    if arrival::is_whole(&stored)? {
        return Ok(stored);
    }
    arrival::discard_incomplete(&stored)?;
    let (temp, copy) = match made {
        Some(made) => made?,
        // The digest was known, and the store has no copy: this one is checked against it.
        None => {
            let (temp, copy) = copy_beside(&std::fs::File::open(given)?, given, dir)?;
            anyhow::ensure!(
                crate::utils::given_file_digest(temp.path())? == digest,
                "{} changed while it was copied",
                given.display()
            );
            (temp, copy)
        }
    };
    publish_read(temp, &copy, &digest, given, &stored)?;
    Ok(stored)
}

/// Give the `copy` of `given`, which was read and has `digest`, its name `stored`.
fn publish_read(
    temp: super::StoreTemp,
    copy: &std::fs::File,
    digest: &str,
    given: &Path,
    stored: &Path,
) -> Result<()> {
    temp.rename_into(stored)
        .with_context(|| format!("publishing {}", stored.display()))?;
    super::give_store_entry_to_invoker(stored);
    if let Err(error) = crate::utils::remember_image_disk_digest(stored, copy, digest) {
        warn!(
            stored = %stored.display(),
            error = %format!("{error:#}"),
            "could not record the copy's digest; whoever asks for it reads the copy again"
        );
    }
    info!(given = %given.display(), stored = %stored.display(), "copied a file into the store");
    Ok(())
}

/// Copies whose digest a caller named.
static CHECKS: std::sync::Mutex<DigestChecks> = std::sync::Mutex::new(DigestChecks {
    running: Vec::new(),
    failed: None,
});

struct DigestChecks {
    /// Each copy with the thread that computes its digest.
    running: Vec<DigestCheck>,
    /// Why the first check that failed did. It stays: a VM of this process may run on that copy,
    /// so every later snapshot is refused too.
    failed: Option<String>,
}

struct DigestCheck {
    stored: PathBuf,
    thread: std::thread::JoinHandle<Result<()>>,
}

/// [`copy_under_digest`] for a caller that names the digest of `given`, `sha256` in hex: the copy
/// is returned before its bytes are read, and a thread of its own reads them. The store of a www
/// VM has 33.5 GB, and its VM started 51 s later for it.
///
/// Until the thread is done, the copy counts as a disk that is still arriving
/// (`storage::arrival`): nobody else boots on it or exports it, and one that a killed fcvm left is
/// replaced. `lock` is the lock of the image, under which such a disk is replaced. The thread
/// holds it, so another launch of the same image waits for the check. [`finish_checks`] waits
/// for the thread. A copy with another digest is removed by then.
///
/// The lock does not hold between VMs that share the store through a FUSE map, so on FUSE the
/// copy is read before it gets its name. A host and its guest can still share a store: only a
/// process of the host puts a copy there that nobody has read, or removes one
/// ([`arrival::discard_incomplete`]), and those exclude each other by the lock. A guest can only
/// put a copy there that it has read, and a check that finds that one in the place of its own
/// fails and leaves it.
pub(crate) fn copy_named(
    given: &Path,
    sha256: &str,
    dir: &Path,
    name: impl Fn(&str) -> String,
    lock: std::fs::File,
) -> Result<PathBuf> {
    crate::paths::ensure_dir(dir)?;
    let fs = store_fs(dir);
    copy_named_by(fs, given, sha256, dir, name, lock, crate::utils::sha256_of)
}

/// [`copy_named`], which reads the copy when `wait` gets a word.
#[cfg(test)]
pub(crate) fn copy_named_that_waits(
    wait: std::sync::mpsc::Receiver<()>,
    given: &Path,
    sha256: &str,
    dir: &Path,
) -> Result<PathBuf> {
    let read = move |file: &std::fs::File| {
        wait.recv().map_err(std::io::Error::other)?;
        crate::utils::sha256_of(file)
    };
    let name = |digest: &str| format!("{digest}.storage-v2.img");
    let lock = tempfile::tempfile()?;
    copy_named_by(StoreFs::Other, given, sha256, dir, name, lock, read)
}

/// [`copy_named`] with the filesystem of `dir` and the function that reads the copy.
fn copy_named_by(
    fs: StoreFs,
    given: &Path,
    sha256: &str,
    dir: &Path,
    name: impl Fn(&str) -> String,
    lock: std::fs::File,
    sha256_of: impl FnOnce(&std::fs::File) -> std::io::Result<String> + Send + 'static,
) -> Result<PathBuf> {
    let stored = dir.join(name(sha256));
    let digest = format!("sha256:{sha256}");
    if arrival::is_whole(&stored)? {
        // The disk of a `localhost/` image has a name of the same form, with the image's digest. The
        // digest of a copy that was read is recorded, so this reads no copy again.
        let found = crate::utils::image_disk_digest(&stored)?;
        anyhow::ensure!(
            found == digest,
            "{} has {found}, and the caller named {digest}: name the sha256 of the file itself, \
             not the digest of an image",
            stored.display()
        );
        return Ok(stored);
    }
    arrival::discard_incomplete_on(fs, &stored)?;
    let (temp, copy) = copy_beside(&std::fs::File::open(given)?, given, dir)?;
    if fs == StoreFs::Fuse {
        ensure_named(&sha256_of(&copy)?, &digest)
            .with_context(|| format!("checking the copy of {}", given.display()))?;
        publish_read(temp, &copy, &digest, given, &stored)?;
        return Ok(stored);
    }
    // The table goes before the file, so nobody finds the file there without it.
    let table_at = arrival::table_of(&stored);
    let table = super::StoreTemp::new(&table_at)?;
    let said = std::fs::File::create(table.path())
        .and_then(|mut said| {
            use std::io::Write;
            said.write_all(&[CHECKED_AS_ONE, 0].map(u32::to_ne_bytes).concat())?;
            Ok(said)
        })
        .with_context(|| format!("writing {}", table.path().display()))?;
    arrival::declare(&stored, &digest, &copy)?;
    table
        .rename_into(&table_at)
        .with_context(|| format!("publishing {}", table_at.display()))?;
    temp.rename_into(&stored)
        .with_context(|| format!("publishing {}", stored.display()))?;
    super::give_store_entry_to_invoker(&stored);
    super::give_store_entry_to_invoker(&table_at);
    info!(given = %given.display(), stored = %stored.display(), "copied a file into the store; its digest is checked beside the launch");
    let (path, given) = (stored.clone(), given.to_path_buf());
    let thread = std::thread::Builder::new()
        .name("fcvm-digest".to_string())
        .spawn(move || {
            let _lock = lock;
            check_copy(&copy, &said, &path, &digest, sha256_of)
                .with_context(|| format!("checking the copy of {}", given.display()))
                .inspect_err(|_| {
                    let discarded = is_at(&copy, &path).and_then(|own| match own {
                        true => arrival::discard(&path),
                        false => Ok(()),
                    });
                    if let Err(error) = discarded {
                        warn!(path = %path.display(), error = %format!("{error:#}"), "removing a copy with another digest");
                    }
                })
        })
        .context("starting the thread that reads the copy")?;
    CHECKS.lock().unwrap().running.push(DigestCheck {
        stored: stored.clone(),
        thread,
    });
    Ok(stored)
}

/// The piece size in the table of a copy that is checked as a whole. Nobody waits for a piece of
/// it: its bytes are all there.
const CHECKED_AS_ONE: u32 = 4 << 20;

/// Refuse a file that has the digest `found`, and not the one that the caller named.
fn ensure_named(found: &str, digest: &str) -> Result<()> {
    anyhow::ensure!(
        found == digest,
        "the file has {found}, and the caller named {digest}"
    );
    Ok(())
}

/// Whether the file at `path` is still `copy`, and not that of another launch.
fn is_at(copy: &std::fs::File, path: &Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let of = |meta: std::fs::Metadata| (meta.dev(), meta.ino());
    match std::fs::symlink_metadata(path) {
        Ok(found) => Ok(of(found) == of(copy.metadata()?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

/// Read `copy`, which was put at `path`, and say in its table `said` that it is whole when it has
/// `digest`. Neither is reached by its path: another launch's may be there by now.
fn check_copy(
    copy: &std::fs::File,
    said: &std::fs::File,
    path: &Path,
    digest: &str,
    sha256_of: impl FnOnce(&std::fs::File) -> std::io::Result<String>,
) -> Result<()> {
    use std::os::unix::fs::FileExt;
    let began = std::time::Instant::now();
    ensure_named(&sha256_of(copy)?, digest)?;
    let replaced = || {
        format!(
            "another launch replaced {} while it was read",
            path.display()
        )
    };
    anyhow::ensure!(is_at(copy, path)?, replaced());
    // One word is written in place: a table that is cut short on its way says that a file is whole.
    said.write_all_at(&arrival::PRESENT.to_ne_bytes(), 4)?;
    anyhow::ensure!(is_at(copy, path)? && arrival::is_whole(path)?, replaced());
    if let Err(error) = crate::utils::remember_image_disk_digest(path, copy, digest) {
        warn!(path = %path.display(), error = %format!("{error:#}"), "could not record the copy's digest");
    }
    info!(path = %path.display(), seconds = began.elapsed().as_secs(), "the copy has the digest that the caller named");
    Ok(())
}

/// The digest that the caller named for the copy at `path`, while it is being checked.
pub(crate) fn named_digest(path: &Path) -> Result<Option<String>> {
    if !CHECKS
        .lock()
        .unwrap()
        .running
        .iter()
        .any(|check| check.stored == path)
    {
        return Ok(None);
    }
    arrival::declared(path).map(Some)
}

/// Wait until every copy that this process made under a digest its caller named has been read.
/// Fails when one has another digest, now and whenever it is asked again: no snapshot may name
/// it. The wait ends with the future, so a signal can end a launch in it. The thread then ends
/// with the process, and the next launch replaces the copy.
pub(crate) async fn finish_checks() -> Result<()> {
    while !checks_are_done()? {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    Ok(())
}

/// Whether no check runs any more. Fails when one has failed.
fn checks_are_done() -> Result<bool> {
    let mut checks = CHECKS.lock().unwrap();
    while let Some(at) = checks
        .running
        .iter()
        .position(|check| check.thread.is_finished())
    {
        let DigestCheck { stored, thread } = checks.running.swap_remove(at);
        let checked = thread.join().unwrap_or_else(|_| {
            Err(anyhow::anyhow!(
                "the thread that read {} died",
                stored.display()
            ))
        });
        if let Err(error) = checked {
            checks.failed.get_or_insert(format!("{error:#}"));
        }
    }
    match &checks.failed {
        Some(failed) => anyhow::bail!("{failed}"),
        None => Ok(checks.running.is_empty()),
    }
}

/// A synced copy of `from`, the open `given`, under a temporary name in `dir`. It shares the
/// file's blocks where the filesystem can.
fn copy_beside(
    from: &std::fs::File,
    given: &Path,
    dir: &Path,
) -> Result<(super::StoreTemp, std::fs::File)> {
    crate::paths::ensure_dir(dir)?;
    let temp = super::StoreTemp::new(&dir.join("given"))?;
    let copy = std::fs::File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(temp.path())
        .with_context(|| format!("creating {}", temp.path().display()))?;
    crate::storage::pmem_store::copy_image(from, &copy, from.metadata()?.len())
        .with_context(|| format!("copying {} into the store", given.display()))?;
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
        let left = std::fs::read_dir(&store)
            .unwrap()
            .map(|it| it.unwrap().path());
        let left = left.filter(|path| path.extension() != Some("lock".as_ref()));
        assert_eq!(left.count(), 2, "a temp is left");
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

    /// The digest of `bytes`, in hex, and a lock file to give away.
    fn named(dir: &Path, bytes: &[u8]) -> (String, std::fs::File) {
        use sha2::{Digest, Sha256};
        let lock = std::fs::File::create(dir.join("lock")).unwrap();
        lock.lock().unwrap();
        (hex::encode(Sha256::digest(bytes)), lock)
    }

    /// A caller that names the digest has its copy before the bytes are read. Until they are,
    /// the copy is none that the store has: the lock is held, and a second launch does not get
    /// it. Without a check the caller's word would stand in the snapshot as the disk's digest.
    #[tokio::test]
    async fn a_copy_under_a_named_digest_is_whole_only_once_it_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let (given, store) = (dir.path().join("store.ext4"), dir.path().join("cache"));
        std::fs::write(&given, [7u8; 9000]).unwrap();
        let (sha256, lock) = named(dir.path(), &[7u8; 9000]);
        let name = |digest: &str| format!("{digest}.storage-v2.img");
        let (go, gate) = std::sync::mpsc::channel::<()>();
        let read = move |file: &std::fs::File| {
            gate.recv().unwrap();
            crate::utils::sha256_of(file)
        };
        let stored =
            copy_named_by(StoreFs::Other, &given, &sha256, &store, name, lock, read).unwrap();
        assert_eq!(stored, store.join(name(&sha256)));
        assert_eq!(std::fs::read(&stored).unwrap(), [7u8; 9000]);
        assert!(arrival::is_incomplete(&stored).unwrap());
        assert!(arrival::ensure_whole(&stored, "boot a VM with it").is_err());
        let digest = format!("sha256:{sha256}");
        assert_eq!(named_digest(&stored).unwrap(), Some(digest.clone()));
        crate::utils::verify_image_disk_identity(&stored, &digest).unwrap();
        let other = std::fs::File::open(dir.path().join("lock")).unwrap();
        assert!(other.try_lock().is_err(), "a second launch would not wait");

        // Whoever waits can be told to stop meanwhile.
        let asked = std::time::Instant::now();
        let hurry = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(3));
            go.send(()).unwrap();
        });
        let stopped = std::time::Duration::from_millis(50);
        assert!(tokio::time::timeout(stopped, finish_checks())
            .await
            .is_err());
        assert!(asked.elapsed() < std::time::Duration::from_secs(2));
        assert!(other.try_lock().is_err());

        finish_checks().await.unwrap();
        hurry.join().unwrap();
        other.try_lock().unwrap();
        assert!(arrival::is_whole(&stored).unwrap());
        assert_eq!(crate::utils::image_disk_digest(&stored).unwrap(), digest);
        // The next launch takes the copy that is there and reads nothing.
        let unread = |_: &std::fs::File| panic!("the copy is read again");
        assert_eq!(
            copy_named_by(StoreFs::Other, &given, &sha256, &store, name, other, unread).unwrap(),
            stored
        );
        assert_eq!(named_digest(&stored).unwrap(), None);
    }

    /// A store on FUSE is shared with VMs that the lock does not reach, so a copy gets its name there
    /// only when it has been read. A table beside it could be mixed with the copy of another VM.
    #[tokio::test]
    async fn a_named_copy_on_fuse_is_read_before_it_gets_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let (given, store) = (dir.path().join("store.ext4"), dir.path().join("cache"));
        std::fs::write(&given, [7u8; 9000]).unwrap();
        let name = |digest: &str| format!("{digest}.storage-v2.img");
        let copy = |bytes: [u8; 9000]| {
            let (sha256, lock) = named(dir.path(), &bytes);
            let there = store.clone();
            let read = move |file: &std::fs::File| {
                let names = std::fs::read_dir(&there).unwrap();
                let names = names.map(|entry| entry.unwrap().file_name().into_string().unwrap());
                let early: Vec<_> = names.filter(|name| !name.ends_with(".tmp")).collect();
                assert!(early.is_empty(), "there before it was read: {early:?}");
                crate::utils::sha256_of(file)
            };
            copy_named_by(StoreFs::Fuse, &given, &sha256, &store, name, lock, read)
        };
        let count = || std::fs::read_dir(&store).unwrap().count();
        let refused = format!("{:#}", copy([8u8; 9000]).unwrap_err());
        assert!(refused.contains("the caller named sha256:"), "{refused}");
        assert_eq!(count(), 0, "a refused copy left something");
        let stored = copy([7u8; 9000]).unwrap();
        assert_eq!(named_digest(&stored).unwrap(), None);
        assert_eq!(std::fs::read(&stored).unwrap(), [7u8; 9000]);
        assert_eq!(count(), 1, "a table or a temp is left");
    }

    /// A wrong digest gives no snapshot, however often one is asked for, and leaves no file under
    /// its name.
    #[tokio::test]
    async fn a_copy_with_another_digest_than_the_named_one_goes_and_no_snapshot_is_taken() {
        let dir = tempfile::tempdir().unwrap();
        let (given, store) = (dir.path().join("store.ext4"), dir.path().join("cache"));
        std::fs::write(&given, [7u8; 9000]).unwrap();
        let (sha256, lock) = named(dir.path(), &[8u8; 9000]);
        let name = |digest: &str| format!("{digest}.storage-v2.img");
        let stored = copy_named(&given, &sha256, &store, name, lock).unwrap();
        let disks = dir.path().join("disks");
        std::fs::create_dir(&disks).unwrap();
        std::fs::write(disks.join("rootfs.raw"), "disk").unwrap();
        let root = disks.join("rootfs.raw");
        for time in ["first", "second"] {
            let refused = crate::commands::common::ensure_the_vms_disks_are_whole(&root, None)
                .await
                .expect_err(time);
            let refused = format!("{refused:#}");
            assert!(refused.contains("the caller named sha256:"), "{refused}");
        }
        assert!(!stored.exists() && !arrival::table_of(&stored).exists());
    }

    /// The locks of a host and its guest do not exclude each other, and a guest can put its copy in
    /// the place of one that the host still reads. The first check then says nothing of the second
    /// copy, and fails. The second one removes its own copy for its wrong digest, whatever the table
    /// says that it finds there.
    #[tokio::test]
    async fn a_check_says_nothing_of_a_copy_that_another_launch_put_in_its_place() {
        let dir = tempfile::tempdir().unwrap();
        let (given, store) = (dir.path().join("store.ext4"), dir.path().join("cache"));
        let (sha256, _) = named(dir.path(), &[7u8; 9000]);
        let launch = |bytes: [u8; 9000]| {
            std::fs::write(&given, bytes).unwrap();
            let (read, wait) = std::sync::mpsc::channel();
            let stored = copy_named_that_waits(wait, &given, &sha256, &store).unwrap();
            (read, stored)
        };
        let (first, _) = launch([7u8; 9000]);
        let (second, stored) = launch([8u8; 9000]);
        first.send(()).unwrap();
        // The second check still waits, so only a first one that failed ends this wait.
        let limit = std::time::Duration::from_secs(10);
        let ended = tokio::time::timeout(limit, finish_checks()).await;
        let refused = format!("{:#}", ended.expect("the first check passed").unwrap_err());
        assert!(refused.contains("another launch replaced"), "{refused}");
        assert_eq!(std::fs::read(&stored).unwrap(), [8u8; 9000]);
        assert!(arrival::is_incomplete(&stored).unwrap());

        let whole = [CHECKED_AS_ONE, arrival::PRESENT].map(u32::to_ne_bytes);
        std::fs::write(arrival::table_of(&stored), whole.concat()).unwrap();
        second.send(()).unwrap();
        let asked = std::time::Instant::now();
        while stored.exists() || arrival::table_of(&stored).exists() {
            assert!(asked.elapsed() < limit);
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    /// A launch puts the table of its copy there first. One that names no digest and comes before the
    /// copy is there removed that table, and the copy then passed for one that was read.
    #[test]
    fn a_launch_waits_for_one_that_has_put_only_its_table_there() {
        let dir = tempfile::tempdir().unwrap();
        let (given, store) = (dir.path().join("store.ext4"), dir.path().join("cache"));
        std::fs::write(&given, [7u8; 9000]).unwrap();
        std::fs::create_dir(&store).unwrap();
        let name = |digest: &str| format!("{digest}.storage-v2.img");
        let (sha256, _) = named(dir.path(), &[7u8; 9000]);
        let stored = store.join(name(&sha256));
        let table = arrival::table_of(&stored);
        let held = crate::commands::podman::lock_image_cache_entries(&store, &sha256).unwrap();
        std::fs::write(&table, [CHECKED_AS_ONE, 0].map(u32::to_ne_bytes).concat()).unwrap();
        let second = {
            let (given, store) = (given.clone(), store.clone());
            std::thread::spawn(move || copy_under_digest(&given, &store, name))
        };
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(table.exists(), "the table of the first launch is gone");
        assert!(!second.is_finished());
        std::fs::write(&stored, [7u8; 9000]).unwrap();
        let whole = [CHECKED_AS_ONE, arrival::PRESENT].map(u32::to_ne_bytes);
        std::fs::write(&table, whole.concat()).unwrap();
        drop(held);
        assert_eq!(second.join().unwrap().unwrap(), stored);
        assert!(arrival::is_whole(&stored).unwrap() && table.exists());
    }

    /// The disk of a `localhost/` image is in the cache under the image's digest. A caller that named
    /// that digest for its file got the image, whatever its file held.
    #[test]
    fn a_named_digest_that_is_an_images_does_not_get_that_image() {
        let dir = tempfile::tempdir().unwrap();
        let (given, store) = (dir.path().join("store.ext4"), dir.path().join("cache"));
        std::fs::write(&given, [7u8; 9000]).unwrap();
        std::fs::create_dir(&store).unwrap();
        let name = |digest: &str| format!("{digest}.storage-v2.img");
        let (image, lock) = named(dir.path(), b"the manifest of an image");
        std::fs::write(store.join(name(&image)), [9u8; 9000]).unwrap();
        let refused = copy_named(&given, &image, &store, name, lock).unwrap_err();
        let refused = refused.to_string();
        assert!(refused.contains("not the digest of an image"), "{refused}");
        assert_eq!(std::fs::read(store.join(name(&image))).unwrap(), [9; 9000]);
    }

    /// A launch that fails before its copy has its name leaves neither the copy nor its table.
    #[test]
    fn a_named_copy_whose_digest_cannot_be_recorded_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (given, store) = (dir.path().join("store.ext4"), dir.path().join("cache"));
        std::fs::write(&given, [7u8; 9000]).unwrap();
        let (sha256, lock) = named(dir.path(), &[7u8; 9000]);
        let name = |digest: &str| format!("{digest}.storage-v2.img");
        // No file can be renamed over a directory.
        let record = format!("{}.arriving.sha256", name(&sha256));
        crate::paths::ensure_dir(store.join(&record)).unwrap();
        copy_named(&given, &sha256, &store, name, lock).unwrap_err();
        let left = std::fs::read_dir(&store).unwrap();
        let left: Vec<_> = left.map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!(left, [record.as_str()]);
    }

    /// The copy that a killed fcvm did not finish checking is not used, whether the next caller
    /// names a digest or not.
    #[tokio::test]
    async fn a_copy_that_nobody_checked_to_the_end_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let (given, store) = (dir.path().join("store.ext4"), dir.path().join("cache"));
        std::fs::write(&given, [7u8; 9000]).unwrap();
        let name = |digest: &str| format!("{digest}.storage-v2.img");
        let (sha256, _) = named(dir.path(), &[7u8; 9000]);
        let stored = store.join(name(&sha256));
        for names_it in [false, true] {
            std::fs::create_dir_all(&store).unwrap();
            std::fs::write(&stored, "cut off").unwrap();
            std::fs::write(arrival::table_of(&stored), [0u8; 8]).unwrap();
            let again = if names_it {
                let lock = std::fs::File::create(dir.path().join("lock")).unwrap();
                copy_named(&given, &sha256, &store, name, lock)
            } else {
                copy_under_digest(&given, &store, name)
            };
            assert_eq!(again.unwrap(), stored);
            finish_checks().await.unwrap();
            assert_eq!(std::fs::read(&stored).unwrap(), [7u8; 9000], "{names_it}");
            assert!(arrival::is_whole(&stored).unwrap());
        }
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
