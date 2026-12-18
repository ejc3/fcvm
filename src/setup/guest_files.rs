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

/// `[guest]`.
#[derive(Debug, Default, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GuestFiles {
    /// The kernel the default profile boots, in place of the released one.
    pub kernel: Option<PathBuf>,
    /// The root disk, in place of the one `fcvm setup` makes: one ext4 filesystem with no
    /// partition table, holding systemd, podman and what fc-agent runs.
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
    let mut made = None;
    let digest = crate::utils::given_file_digest_by_copy(given, |from| {
        let (temp, copy) = copy_beside(from, given, dir)?;
        let bytes = copy.try_clone()?;
        made = Some((temp, copy));
        Ok(bytes)
    })?;
    let stored = dir.join(name(digest.trim_start_matches("sha256:")));
    if stored.exists() {
        return Ok(stored);
    }
    let (temp, copy) = match made {
        Some(made) => made,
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
    temp.rename_into(&stored)
        .with_context(|| format!("publishing {}", stored.display()))?;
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

/// A synced copy of `from`, the open `given`, under a temporary name in `dir`. It shares the
/// file's blocks where the filesystem can.
fn copy_beside(
    from: &std::fs::File,
    given: &Path,
    dir: &Path,
) -> Result<(super::StoreTemp, std::fs::File)> {
    crate::paths::ensure_dir(dir)?;
    let temp = super::StoreTemp::new(&dir.join(given.file_name().context("not a file's path")?))?;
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
        assert_eq!(
            std::fs::read_dir(&store).unwrap().count(),
            2,
            "a temp is left"
        );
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
