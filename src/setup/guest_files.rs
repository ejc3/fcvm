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
pub(crate) fn copy_under_digest(
    given: &Path,
    dir: &Path,
    name: impl Fn(&str) -> String,
) -> Result<PathBuf> {
    let digest = crate::utils::given_file_digest(given)?;
    let digest = digest.trim_start_matches("sha256:");
    let stored = dir.join(name(digest));
    if stored.exists() {
        return Ok(stored);
    }
    crate::paths::ensure_dir(dir)?;
    let temp = super::StoreTemp::new(&stored)?;
    let from = std::fs::File::open(given)?;
    let to = std::fs::File::create_new(temp.path())
        .with_context(|| format!("creating {}", temp.path().display()))?;
    crate::storage::pmem_store::copy_image(&from, &to, from.metadata()?.len())
        .with_context(|| format!("copying {} into the store", given.display()))?;
    to.sync_all().context("syncing the copy")?;
    anyhow::ensure!(
        crate::utils::given_file_digest(temp.path())?.ends_with(digest),
        "{} changed while it was copied",
        given.display()
    );
    temp.rename_into(&stored)
        .with_context(|| format!("publishing {}", stored.display()))?;
    super::give_store_entry_to_invoker(&stored);
    info!(given = %given.display(), stored = %stored.display(), "copied a file into the store");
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

    /// The name of a stored file is the digest of the stored bytes, not of the given file read
    /// a second time, which can have been another one while it was copied.
    #[test]
    fn the_stored_bytes_are_the_ones_that_are_checked() {
        let source = include_str!("guest_files.rs");
        let copied = &source[source.find("copy_image(&from").unwrap()..];
        let published = copied.find("temp.rename_into(").unwrap();
        assert!(copied[..published].contains("given_file_digest(temp.path())"));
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
