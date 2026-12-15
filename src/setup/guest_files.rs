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
use tracing::info;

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
    tokio::task::spawn_blocking(move || copy_in(&given, &dir, prefix, suffix))
        .await
        .context("copying a guest file into the store")?
}

fn copy_in(given: &Path, dir: &Path, prefix: &str, suffix: &str) -> Result<PathBuf> {
    let named = || format!("[guest] {} in rootfs-config.toml", given.display());
    let digest = crate::utils::image_disk_digest(given).with_context(named)?;
    let short = &digest.trim_start_matches("sha256:")[..12];
    let stored = dir.join(format!("{prefix}{short}{suffix}"));
    if stored.exists() {
        return Ok(stored);
    }
    crate::paths::ensure_dir(dir)?;
    let temp = super::StoreTemp::new(&stored)?;
    let from = std::fs::File::open(given).with_context(named)?;
    let to = std::fs::File::create_new(temp.path())
        .with_context(|| format!("creating {}", temp.path().display()))?;
    crate::storage::pmem_store::copy_image(&from, &to, from.metadata()?.len())
        .with_context(|| format!("copying {} into the store", given.display()))?;
    to.sync_all().context("syncing a guest file")?;
    anyhow::ensure!(
        crate::utils::image_disk_digest(given)? == digest,
        "{} changed while it was copied",
        given.display()
    );
    temp.rename_into(&stored)
        .with_context(|| format!("publishing {}", stored.display()))?;
    super::give_store_entry_to_invoker(&stored);
    info!(given = %given.display(), stored = %stored.display(), "copied a guest file into the store");
    Ok(stored)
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
        std::fs::write(&given, [7u8; 9000]).unwrap();
        let first = copy_in(&given, &store, "given-", ".raw").unwrap();
        assert_eq!(first.parent(), Some(store.as_path()));
        assert_eq!(std::fs::read(&first).unwrap(), [7u8; 9000]);
        assert_eq!(copy_in(&given, &store, "given-", ".raw").unwrap(), first);

        std::fs::write(&given, [8u8; 9001]).unwrap();
        let second = copy_in(&given, &store, "given-", ".raw").unwrap();
        assert_ne!(second, first);
        assert_eq!(std::fs::read(&second).unwrap(), [8u8; 9001]);
        assert_eq!(std::fs::read(&first).unwrap(), [7u8; 9000]);
        assert_eq!(
            std::fs::read_dir(&store).unwrap().count(),
            2,
            "a temp is left"
        );
    }

    #[test]
    fn a_given_file_that_is_missing_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let error = copy_in(&dir.path().join("no.ext4"), dir.path(), "given-", ".raw").unwrap_err();
        let error = format!("{error:#}");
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
