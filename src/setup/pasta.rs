//! Build pasta (passt) from a pinned upstream commit plus eleven carried patches.
//!
//! The pin contains the upstream addr_seen fix for issue #661, the fix that
//! keeps `-a`, `-g` and `-n` on a host without IPv4, and e055de0, which keeps
//! the `flow_log_()` macro from reading the state of a NULL flow, so a
//! published UDP port's listening socket cannot crash pasta on a socket error
//! (fcvm carried it as a patch until upstream merged it). On top of it fcvm
//! carries six patches (`scripts/passt-*.patch`) for the pastas of a namespace
//! pool: `--no-neigh-notify`, a four-patch series that gives the control
//! socket a reset request answered with a status (`crate::network::pesto`), and
//! a patch that skips empty `fwd_listen_sync()` / idle `fwd_scan_ports()` timer
//! ticks so pooled pastas with `-t none -u none -T none -U none` do not spawn
//! periodic `NS_CALL` child processes. A seventh, for every rootless VM, keeps
//! pasta from sending the guest's traffic to the bridge after the bridge sent a
//! frame of its own. An eighth, also for every rootless VM, has pasta go through
//! its table of connections only for its timed tasks and to free closed ones,
//! where it did so after every eight events. A ninth keeps pasta from writing all of
//! its empty packet tables at start, 8 MiB of memory for each VM. The last two size the
//! TCP window a guest gets for a connection to this host by the space in pasta's send
//! buffer, so an upload to a slow reader does not wait for the guest's own timers.
//! The series is prepared for upstream, as `git format-patch` wrote it. fcvm builds pasta on demand into the
//! content-addressed shared assets directory, so rootless networking does not
//! depend on the host's distro pasta version.
//!
//! Build and publication rules:
//! - The source is ONE ARCHIVE, the pinned commit with the patches already applied,
//!   made and uploaded by `scripts/publish-passt-archive.sh` and verified here by
//!   `[pasta] archive_sha256`. Nothing is patched at build time, so the fcvm binary
//!   carries none of passt's (GPL-2.0-or-later) code; `tests/test_pasta_pin.rs`
//!   fails if a source embeds a patch again.
//! - The upstream ref is a PINNED COMMIT, not a branch, and the binary path is a hash
//!   of the archive's checksum: computable offline (no ls-remote, no network-failure
//!   fallback paths), and a new patch set, which is a new archive, is a new binary.
//! - Installs are atomic (temp file + rename) and serialized by an exclusive
//!   flock, double-checked after acquisition. The temp file's name is unique to
//!   the builder, because that flock does not hold between VMs that share the
//!   store over FUSE.

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tokio::process::Command;
use tracing::{debug, info};

use crate::paths;
use crate::setup::rootfs::PastaConfig;

/// Content hash for the pasta binary: upstream repo + pinned commit + the checksum
/// of the patched source archive + the host libc (dynamically linked binaries must
/// not be shared across incompatible C libraries — same rule as firecracker).
fn compute_pasta_sha(config: &PastaConfig) -> String {
    let mut hasher = Sha256::new();
    hasher.update(config.repo.as_bytes());
    hasher.update(config.commit.as_bytes());
    hasher.update(config.archive_sha256.as_bytes());
    hasher.update(super::kernel::libc_version_tag().as_bytes());
    let result = hasher.finalize();
    hex::encode(&result[..6])
}

/// Content-addressed path for the pasta binary. Pure computation — works
/// offline because the upstream ref is a pinned commit.
pub fn pasta_bin_path(config: &PastaConfig) -> PathBuf {
    let sha = compute_pasta_sha(config);
    paths::assets_dir()
        .join("pasta")
        .join(format!("pasta-{}.bin", sha))
}

/// Resolve the pasta binary to run.
///
/// With a `[pasta]` config section, the content-addressed build is REQUIRED:
/// a missing binary is an error pointing at `fcvm setup`, not a silent
/// fallback to a distro pasta without the upstream fixes and the carried patches.
/// Without the section, the system pasta from PATH is used unchanged.
pub fn get_pasta_for_config(config: Option<&PastaConfig>) -> Result<PathBuf> {
    match config {
        Some(cfg) => {
            let path = pasta_bin_path(cfg);
            if !path.exists() {
                bail!(
                    "pinned pasta not found at {}. Run 'fcvm setup' (or 'make setup-fcvm') \
                     to build it from {} @ {}",
                    path.display(),
                    cfg.repo,
                    &cfg.commit[..cfg.commit.len().min(12)]
                );
            }
            Ok(path)
        }
        None => which::which("pasta").context("pasta not found in PATH"),
    }
}

/// Ensure the pinned pasta binary exists, building it if needed.
/// Returns `Ok(None)` when no `[pasta]` section is configured.
pub async fn ensure_pasta(config: Option<&PastaConfig>) -> Result<Option<PathBuf>> {
    let config = match config {
        Some(c) => c,
        None => return Ok(None),
    };

    let bin_path = pasta_bin_path(config);
    if bin_path.exists() {
        info!(path = %bin_path.display(), "pasta binary exists");
        return Ok(Some(bin_path));
    }

    // Serialize concurrent builds of the same binary (parallel `fcvm setup`).
    let flock = super::lock_store_dir(&bin_path.with_extension("lock"), "pasta build").await?;

    // Another process may have finished the build while we waited.
    if bin_path.exists() {
        debug!(path = %bin_path.display(), "pasta exists (built by another process)");
        flock.unlock().map_err(|(_, err)| err)?;
        return Ok(Some(bin_path));
    }

    let sha = compute_pasta_sha(config);
    println!(
        "  → Building pasta from {} @ {} with fcvm's patches (sha: {})...",
        config.repo,
        &config.commit[..config.commit.len().min(12)],
        sha
    );

    let build_dir = PathBuf::from(format!("/tmp/pasta-build-{}", sha));
    if build_dir.exists() {
        tokio::fs::remove_dir_all(&build_dir)
            .await
            .context("removing old pasta build directory")?;
    }

    if let Err(e) = build_pasta(config, &build_dir, &bin_path).await {
        // Failures keep the build tree for debugging; never leave a partial
        // binary behind (build_pasta installs atomically).
        let _ = flock.unlock();
        return Err(e);
    }

    let _ = tokio::fs::remove_dir_all(&build_dir).await;
    flock.unlock().map_err(|(_, err)| err)?;
    println!("  ✓ pasta ready: {}", bin_path.display());
    Ok(Some(bin_path))
}

async fn build_pasta(config: &PastaConfig, build_dir: &Path, bin_path: &Path) -> Result<()> {
    // The whole build runs as the sudo invoker (see run_build_as_sudo_invoker):
    // the deterministic /tmp/pasta-build-{sha} tree must never be left
    // root-owned by a failed root build, or the next rootless build dies
    // removing it.
    let status = super::run_build_as_sudo_invoker(Command::new("mkdir").arg("-p").arg(build_dir))
        .status()
        .await
        .context("creating the pasta build directory")?;
    if !status.success() {
        bail!("failed to create {}", build_dir.display());
    }
    let archive = build_dir.join("passt.tar.xz");
    super::fetch_verified_archive(
        "pasta",
        &config.archives,
        &config.archive_sha256,
        &archive,
        super::ARCHIVE_RETRY_DELAY,
    )
    .await?;
    let status = super::run_build_as_sudo_invoker(
        Command::new("tar")
            .args(["-xJf", "passt.tar.xz", "--strip-components=1"])
            .current_dir(build_dir),
    )
    .status()
    .await
    .context("extracting the pasta source archive")?;
    if !status.success() {
        bail!("failed to extract {}", archive.display());
    }

    let status = super::run_build_as_sudo_invoker(
        Command::new("make")
            .arg("pasta")
            // The archive has no .git, so name the version as scripts/build-passt.sh does.
            .arg(format!("VERSION={}", config.commit))
            .current_dir(build_dir),
    )
    .status()
    .await
    .context("building pasta (is a C toolchain installed? apt install gcc make)")?;
    if !status.success() {
        bail!(
            "pasta build failed (build tree kept at {})",
            build_dir.display()
        );
    }

    let built = build_dir.join("pasta");
    if !built.exists() {
        bail!("pasta binary not found at {} after build", built.display());
    }

    // Atomic install: a killed copy must never leave a partial binary that
    // later runs treat as valid.
    let staged = stage_pasta_binary(&built, bin_path).await?;
    if let Err(e) = super::publish_store_entry(&staged, bin_path, "pasta binary").await {
        let _ = tokio::fs::remove_file(&staged).await;
        return Err(e);
    }
    Ok(())
}

/// Where one builder stages a binary inside the store before renaming it onto
/// `bin_path`. The name is the builder's own. The build lock is an flock, and on
/// a store that several VMs share over FUSE each guest kernel grants it by
/// itself, so it does not keep two VMs from building the same binary at once.
/// The nonce is a uuid and not a PID: separate PID namespaces reuse numbers.
fn pasta_install_temp_path(bin_path: &Path, nonce: uuid::Uuid) -> PathBuf {
    let name = bin_path
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_else(|| "pasta".into());
    bin_path.with_file_name(format!(".{name}.{nonce}.tmp"))
}

/// Copy a built binary into the store beside its final path, ready to be renamed
/// onto it.
async fn stage_pasta_binary(built: &Path, bin_path: &Path) -> Result<PathBuf> {
    let temp_path = pasta_install_temp_path(bin_path, uuid::Uuid::new_v4());
    if let Err(e) = tokio::fs::copy(built, &temp_path).await {
        let _ = tokio::fs::remove_file(&temp_path).await;
        return Err(e).context("staging pasta binary");
    }
    Ok(temp_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The store can be a directory several VMs share over FUSE. The build lock
    /// is an flock, which each guest kernel grants on its own there, so two VMs
    /// can build the same binary at once. A staging name fixed per binary is
    /// then one file both builders write: the first to publish renames a file
    /// the second is still writing onto the final path.
    #[tokio::test]
    async fn two_builders_of_one_binary_stage_to_separate_files() {
        let store = tempfile::tempdir().unwrap();
        let bin_path = store.path().join("pasta-0123456789ab.bin");
        let first_built = store.path().join("first-build-tree-pasta");
        let second_built = store.path().join("second-build-tree-pasta");
        std::fs::write(&first_built, b"first builder").unwrap();
        std::fs::write(&second_built, b"second builder").unwrap();

        // The second builder stages after the first has staged and before the
        // first has published.
        let first = stage_pasta_binary(&first_built, &bin_path).await.unwrap();
        let second = stage_pasta_binary(&second_built, &bin_path).await.unwrap();
        crate::setup::publish_store_entry(&first, &bin_path, "pasta binary")
            .await
            .unwrap();

        assert_eq!(
            std::fs::read(&bin_path).unwrap(),
            b"first builder",
            "the first builder published the file the second builder was writing"
        );
        assert_eq!(std::fs::read(&second).unwrap(), b"second builder");
        assert_eq!(first.parent(), bin_path.parent());
        assert_eq!(second.parent(), bin_path.parent());
    }
}
