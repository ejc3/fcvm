use anyhow::{bail, Context, Result};
use glob::glob;
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tokio::process::Command;
use tracing::{debug, info, warn};

use crate::paths;
use crate::setup::rootfs::{get_kernel_profile, KernelProfile};
use crate::utils::run_streaming;

/// Compute SHA256 of bytes, return hex string (first 12 chars)
fn compute_sha256_short(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let result = hasher.finalize();
    hex::encode(&result[..6]) // 12 hex chars
}

// ============================================================================
// Unified Kernel API
// ============================================================================

/// Ensure kernel exists, downloading or building if needed.
///
/// Every kernel is a profile. The shipped default, nested, and btrfs profiles
/// are source-built and normally downloaded as content-addressed releases;
/// user profiles may also point at an archive URL.
///
/// If `allow_create` is false, bails if kernel doesn't exist.
/// If `allow_build` is true, falls back to local build for custom profiles.
pub async fn ensure_kernel(
    profile_name: &str,
    allow_create: bool,
    allow_build: bool,
) -> Result<PathBuf> {
    let profile = get_kernel_profile(profile_name)?.ok_or_else(|| {
        anyhow::anyhow!(
            "kernel profile '{}' not found in config. \
             Add [kernel_profiles.{}] section to rootfs-config.toml",
            profile_name,
            profile_name
        )
    })?;

    if profile_name == "default" {
        if let Some(given) = &super::rootfs::load_plan()?.0.guest.kernel {
            return super::guest_files::in_store(given, paths::kernel_dir(), "given-", ".bin")
                .await;
        }
    }

    if profile.inherits_kernel() {
        // Runtime-only profile — uses default kernel
        if profile_name == "default" {
            bail!(
                "'default' kernel profile must define kernel_url or \
                 kernel_version/kernel_repo — cannot inherit from itself"
            );
        }
        debug!(profile = %profile_name, "profile inherits kernel from default");
        return Box::pin(ensure_kernel("default", allow_create, allow_build)).await;
    }

    if profile.is_url_based() {
        ensure_url_kernel(&profile, allow_create).await
    } else {
        ensure_custom_kernel(&profile, profile_name, allow_create, allow_build).await
    }
}

/// Rebuild a source-built profile's kernel from source, bypassing the release
/// download entirely, and return its content-addressed path.
///
/// [`ensure_kernel`] prefers a published release and only builds after a FAILED
/// download, so a release-refresh job cannot force a rebuild by deleting the
/// cached file: the release it is about to replace is still published, the
/// download succeeds, and the job republishes the exact artifact the operator
/// asked to replace. A post-run "the file exists" assertion cannot catch that,
/// because a download produces the same file. This is the path for "the
/// published content is wrong, build it again from source".
pub async fn rebuild_kernel_from_source(profile_name: &str) -> Result<PathBuf> {
    let profile = get_kernel_profile(profile_name)?.ok_or_else(|| {
        anyhow::anyhow!(
            "kernel profile '{}' not found in config. \
             Add [kernel_profiles.{}] section to rootfs-config.toml",
            profile_name,
            profile_name
        )
    })?;
    anyhow::ensure!(
        !profile.inherits_kernel(),
        "kernel profile '{}' inherits its kernel; rebuild the profile it inherits from instead",
        profile_name
    );
    anyhow::ensure!(
        !profile.is_url_based(),
        "kernel profile '{}' is URL-based; there is no source to rebuild from",
        profile_name
    );

    let sha = compute_profile_kernel_sha(&profile)?;
    let filename = custom_kernel_filename(profile_name, &profile.kernel_version, &sha);
    let kernel_dir = paths::kernel_dir();
    let kernel_path = kernel_dir.join(&filename);

    let flock = super::lock_store_dir(
        &kernel_dir.join(format!("{}.lock", filename)),
        "kernel rebuild",
    )
    .await?;

    // build_kernel_locally builds to a unique sibling and renames it into place,
    // so a build that fails partway leaves the existing artifact untouched
    // instead of destroying a usable cached kernel (measured: an early version
    // deleted first, and a build that died on a DNS failure took the cache with
    // it).
    println!("⚙️  Rebuilding kernel from source (profile: {profile_name})...");
    info!(profile = %profile_name, path = %kernel_path.display(), "forced source rebuild, skipping release download");
    let publish_result = build_kernel_locally(&profile, profile_name, &kernel_path).await;
    flock.unlock().map_err(|(_, err)| err)?;
    publish_result?;
    println!("  ✓ Kernel rebuilt from source (profile: {profile_name})");
    Ok(kernel_path)
}

/// Get kernel path (without downloading/building).
///
/// Returns the path where the kernel should exist.
/// Used to check existence before running VM.
pub fn get_kernel_path(profile_name: &str) -> Result<PathBuf> {
    let profile = get_kernel_profile(profile_name)?
        .ok_or_else(|| anyhow::anyhow!("kernel profile '{}' not found in config", profile_name))?;

    if profile.inherits_kernel() {
        if profile_name == "default" {
            bail!(
                "'default' kernel profile must define kernel_url or \
                 kernel_version/kernel_repo — cannot inherit from itself"
            );
        }
        return get_kernel_path("default");
    }

    if profile.is_url_based() {
        get_url_kernel_path(&profile)
    } else {
        get_custom_kernel_path(&profile, profile_name)
    }
}

/// Get the kernel identity hash for a profile.
/// For URL-based profiles, this is the URL hash.
/// Used by callers that need the selected kernel's content identity.
pub fn get_kernel_url_hash(profile_name: &str) -> Result<String> {
    let profile = get_kernel_profile(profile_name)?
        .ok_or_else(|| anyhow::anyhow!("kernel profile '{}' not found in config", profile_name))?;

    if profile.inherits_kernel() {
        if profile_name == "default" {
            bail!(
                "'default' kernel profile must define kernel_url or \
                 kernel_version/kernel_repo — cannot inherit from itself"
            );
        }
        return get_kernel_url_hash("default");
    }

    if let Some(ref url) = profile.kernel_url {
        Ok(compute_sha256_short(url.as_bytes()))
    } else {
        compute_profile_kernel_sha(&profile)
    }
}

// ============================================================================
// URL-Based Kernel (profiles backed by an archive URL)
// ============================================================================

fn get_url_kernel_path(profile: &KernelProfile) -> Result<PathBuf> {
    let url = profile
        .kernel_url
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("kernel profile missing kernel_url"))?;
    let url_hash = compute_sha256_short(url.as_bytes());
    Ok(paths::kernel_dir().join(format!("vmlinux-{}.bin", url_hash)))
}

async fn ensure_url_kernel(profile: &KernelProfile, allow_create: bool) -> Result<PathBuf> {
    // Check for local path first
    if let Some(ref local_path) = profile.kernel_local_path {
        let path = PathBuf::from(local_path);
        if !path.exists() {
            bail!("Kernel local_path not found: {}", path.display());
        }
        info!(path = %path.display(), "using local kernel");
        return Ok(path);
    }

    let url = profile.kernel_url.as_ref().ok_or_else(|| {
        anyhow::anyhow!("kernel profile must specify kernel_url or kernel_local_path")
    })?;
    let archive_path = profile
        .kernel_archive_path
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("kernel profile must specify kernel_archive_path"))?;

    if url.is_empty() {
        bail!("Kernel config must specify 'kernel_url' or 'kernel_local_path'");
    }

    let kernel_dir = paths::kernel_dir();
    let url_hash = compute_sha256_short(url.as_bytes());
    let kernel_path = kernel_dir.join(format!("vmlinux-{}.bin", url_hash));

    // Fast path: already exists
    if kernel_path.exists() {
        info!(path = %kernel_path.display(), url_hash = %url_hash, "kernel already exists");
        return Ok(kernel_path);
    }

    if !allow_create {
        bail!("Kernel not found. Run 'fcvm setup' first, or use --setup flag.");
    }

    // Create directory and acquire lock
    let flock = super::lock_store_dir(
        &kernel_dir.join(format!("vmlinux-{}.lock", url_hash)),
        "kernel download",
    )
    .await?;

    // Double-check after lock
    if kernel_path.exists() {
        debug!(path = %kernel_path.display(), "kernel exists (created by another process)");
        flock.unlock().map_err(|(_, err)| err)?;
        return Ok(kernel_path);
    }

    // Download
    println!("⚙️  Downloading kernel...");
    info!(url = %url, path_in_archive = %archive_path, "downloading kernel");

    let cache_dir = paths::cache_dir();
    crate::paths::ensure_dir_async(&cache_dir).await?;
    super::give_store_entry_to_invoker(&cache_dir);

    let tarball_path = cache_dir.join(format!("kernel-{}.tar.zst", url_hash));

    // Download tarball if not cached (atomic: download to a temp of this
    // builder's own, then rename; the temp is removed if it is not published)
    if !tarball_path.exists() {
        println!("  → Downloading tarball...");
        let tarball_temp = super::StoreTemp::new(&tarball_path)?;

        let output = tarball_temp
            .command("curl")?
            .args(["-fSL", url, "-o"])
            .arg(tarball_temp.path())
            .output()
            .await
            .context("running curl")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let _ = flock.unlock();
            bail!("Failed to download kernel: {}", stderr);
        }

        // Atomic rename on success
        tarball_temp
            .publish(&tarball_path, "downloaded kernel tarball")
            .await?;
    } else {
        info!(path = %tarball_path.display(), "using cached tarball");
    }

    // Extract kernel from tarball (atomic: extract to temp, then move)
    println!("  → Extracting kernel...");
    let extract_dir = super::StoreTemp::new(&cache_dir.join(format!("kernel-{}", url_hash)))?;
    let extract_temp = extract_dir.path();
    crate::paths::ensure_dir_async(extract_temp).await?;
    // A killed root run leaves this directory behind; hand it to the invoker so
    // a rootless operator can remove it.
    super::give_store_entry_to_invoker(extract_temp);

    let extract_path = format!("./{}", archive_path);
    let output = extract_dir
        .command("tar")?
        .args(["--use-compress-program=zstd", "-xf"])
        .arg(&tarball_path)
        .arg("-C")
        .arg(extract_temp)
        .arg(&extract_path)
        .output()
        .await
        .context("extracting kernel from tarball")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        // Delete corrupted tarball so next run re-downloads
        let _ = tokio::fs::remove_file(&tarball_path).await;
        let _ = flock.unlock();
        bail!("Failed to extract kernel: {}", stderr);
    }

    // Move to final location
    let extracted_path = extract_temp.join(archive_path);
    if !extracted_path.exists() {
        let _ = flock.unlock();
        bail!(
            "Kernel not found after extraction at {}",
            extracted_path.display()
        );
    }

    // Copy to a temp name in the same directory, then atomically rename onto the
    // final content-addressed path. An interrupted or failed copy (kill, ENOSPC)
    // must never leave a partial file that later runs treat as a valid kernel.
    let kernel_temp = super::StoreTemp::new(&kernel_path)?;
    if let Err(e) = tokio::fs::copy(&extracted_path, kernel_temp.path()).await {
        let _ = flock.unlock();
        return Err(e).context("copying kernel to staging location");
    }
    if let Err(e) = kernel_temp.publish(&kernel_path, "downloaded kernel").await {
        let _ = flock.unlock();
        return Err(e);
    }

    // Clean up temp extraction dir
    drop(extract_dir);

    println!("  ✓ Kernel ready");
    info!(path = %kernel_path.display(), url_hash = %url_hash, "kernel ready");

    flock.unlock().map_err(|(_, err)| err)?;
    Ok(kernel_path)
}

// ============================================================================
// Source-Built Kernel (default and named profiles such as nested or btrfs)
// ============================================================================

fn get_custom_kernel_path(profile: &KernelProfile, profile_name: &str) -> Result<PathBuf> {
    let sha = compute_profile_kernel_sha(profile)?;
    let filename = custom_kernel_filename(profile_name, &profile.kernel_version, &sha);
    Ok(paths::kernel_dir().join(filename))
}

/// What setup says for a table with `published = false` and no --build-kernels.
fn unpublished_kernel_message(profile_name: &str) -> String {
    format!(
        "kernel profile '{profile_name}' is not published as a release (published = false in \
         rootfs-config.toml). Build it: fcvm setup --kernel-profile {profile_name} --build-kernels"
    )
}

async fn ensure_custom_kernel(
    profile: &KernelProfile,
    profile_name: &str,
    allow_create: bool,
    allow_build: bool,
) -> Result<PathBuf> {
    let sha = compute_profile_kernel_sha(profile)?;
    let filename = custom_kernel_filename(profile_name, &profile.kernel_version, &sha);
    let kernel_dir = paths::kernel_dir();
    let kernel_path = kernel_dir.join(&filename);

    // Fast path: already exists
    if kernel_path.exists() {
        info!(
            path = %kernel_path.display(),
            profile = %profile_name,
            sha = %sha,
            "kernel already exists"
        );
        return Ok(kernel_path);
    }

    if !allow_create {
        bail!(
            "Kernel not found for profile '{}' at {}.\n\
             Run: fcvm setup --kernel-profile {}",
            profile_name,
            kernel_path.display(),
            profile_name
        );
    }

    if !profile.is_published() && !allow_build {
        bail!("{}", unpublished_kernel_message(profile_name));
    }

    // Create directory and acquire lock
    let flock =
        super::lock_store_dir(&kernel_dir.join(format!("{}.lock", filename)), "kernel").await?;

    // Double-check after lock
    if kernel_path.exists() {
        debug!(path = %kernel_path.display(), "kernel exists (created by another process)");
        flock.unlock().map_err(|(_, err)| err)?;
        return Ok(kernel_path);
    }

    // A table no job publishes has no release to ask for.
    if !profile.is_published() {
        println!(
            "  → Building kernel profile '{}' locally (no release is published; may take 10-20 minutes)...",
            profile_name
        );
        let built = build_kernel_locally(profile, profile_name, &kernel_path).await;
        flock.unlock().map_err(|(_, err)| err)?;
        built?;
        println!("  ✓ Kernel built (profile: {})", profile_name);
        return Ok(kernel_path);
    }

    // A release is downloaded only when the table records the digest of its bytes:
    // the name says which inputs built it, not what was uploaded under that name.
    let Some(artifact_sha256) = profile.kernel_artifact_sha256.as_deref() else {
        let message = format!(
            "kernel profile '{profile_name}' records no kernel_artifact_sha256 for its release, \
             so the release is not downloaded"
        );
        if allow_build {
            println!("  → {message}; building locally (may take 10-20 minutes)...");
            let built = build_kernel_locally(profile, profile_name, &kernel_path).await;
            flock.unlock().map_err(|(_, err)| err)?;
            built?;
            println!("  ✓ Kernel built (profile: {})", profile_name);
            return Ok(kernel_path);
        }
        flock.unlock().map_err(|(_, err)| err)?;
        bail!("{message}. Record it in rootfs-config.toml, or build: fcvm setup --kernel-profile {profile_name} --build-kernels");
    };

    // Try to download from GitHub releases
    let tag = custom_kernel_release_tag(profile_name, &profile.kernel_version, &sha);
    let download_url = format!(
        "https://github.com/{}/releases/download/{}/{}",
        profile.kernel_repo, tag, filename
    );

    println!("⚙️  Downloading kernel (profile: {})...", profile_name);
    info!(url = %download_url, tag = %tag, "downloading kernel from GitHub releases");

    let download_result =
        download_kernel_binary(&download_url, artifact_sha256, &kernel_path).await;

    match download_result {
        Ok(_) => {
            println!("  ✓ Kernel ready (profile: {})", profile_name);
            info!(path = %kernel_path.display(), profile = %profile_name, "kernel ready");
            flock.unlock().map_err(|(_, err)| err)?;
            Ok(kernel_path)
        }
        Err(e) => {
            warn!(error = %e, profile = %profile_name, "download failed");

            if allow_build {
                println!("  → Building locally (may take 10-20 minutes)...");
                build_kernel_locally(profile, profile_name, &kernel_path).await?;
                println!("  ✓ Kernel built (profile: {})", profile_name);
                flock.unlock().map_err(|(_, err)| err)?;
                Ok(kernel_path)
            } else {
                flock.unlock().map_err(|(_, err)| err)?;
                bail!(
                    "Failed to download '{}' kernel: {}\n\n\
                     Options:\n\
                     1. Build locally: fcvm setup --kernel-profile {} --build-kernels\n\
                     2. Build manually: ./kernel/build.sh\n\
                     3. Wait for CI to publish pre-built kernel",
                    profile_name,
                    e,
                    profile_name
                );
            }
        }
    }
}

// ============================================================================
// Custom Kernel Helpers
// ============================================================================

/// Whether `dir` is the root of an fcvm checkout.
fn is_checkout(dir: &Path) -> bool {
    dir.join("Cargo.toml").exists() && dir.join("rootfs-config.toml").exists()
}

/// The fcvm checkout that holds `dir`, if any.
pub(crate) fn checkout_above(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .find(|dir| is_checkout(dir))
        .map(Path::to_path_buf)
}

/// The fcvm checkout to build from: the one that holds the current directory, or this
/// binary's own.
pub(crate) fn find_repo_root() -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    find_repo_root_from(&cwd, std::env::current_exe().ok().as_deref())
}

fn find_repo_root_from(cwd: &Path, exe: Option<&Path>) -> Option<PathBuf> {
    if let Some(root) = checkout_above(cwd) {
        return Some(root);
    }
    // The checkout `make build` recorded beside the binary. `target/` can be a symlink out
    // of the checkout, and then no directory above the executable is the checkout.
    let exe = exe?;
    let recorded = super::rootfs::build_checkout_path_beside(exe)
        .and_then(|record| std::fs::read(record).ok())
        .map(|path| PathBuf::from(OsString::from_vec(path)));
    if let Some(root) = recorded.filter(|root| is_checkout(root)) {
        return Some(root);
    }
    // A few levels up from target/release/fcvm.
    exe.parent()?
        .ancestors()
        .take(5)
        .find(|dir| is_checkout(dir))
        .map(Path::to_path_buf)
}

/// Compute SHA for custom kernel based on build inputs from profile config.
///
/// Reads the files listed in `profile.build_inputs` (supports globs) and
/// computes SHA256 of their concatenated contents. This is purely config-driven -
/// the binary has no hardcoded knowledge of which files matter.
///
/// Patterns are resolved relative to the repo root (directory containing Cargo.toml
/// and rootfs-config.toml).
///
/// Errors when configured build inputs cannot be resolved (no matching files, or a
/// matched file cannot be read). Silently degrading the cache key would make the
/// content-addressed kernel name stop reflecting the configured patches/config.
pub fn compute_profile_kernel_sha(profile: &KernelProfile) -> Result<String> {
    compute_profile_kernel_sha_at_root(profile, find_repo_root().as_deref())
}

/// Resolve a profile's content-addressed artifact SHA.
///
/// In a source checkout the manifest value is never trusted blindly: the
/// configured inputs are hashed and must match. A packaged binary has no
/// `kernel/` tree, so a published profile's validated manifest SHA is the
/// authoritative release identifier there.
pub fn compute_profile_kernel_sha_at_root(
    profile: &KernelProfile,
    repo_root: Option<&Path>,
) -> Result<String> {
    let manifest_sha = profile
        .kernel_sha
        .as_deref()
        .map(validate_manifest_kernel_sha)
        .transpose()?;

    if repo_root.is_none() {
        if let Some(sha) = manifest_sha {
            return Ok(sha.to_string());
        }
    }

    let computed = compute_profile_kernel_sha_from_inputs(profile, repo_root)?;
    if let Some(expected) = manifest_sha {
        if computed != expected {
            bail!(
                "kernel_sha '{}' does not match build_inputs hash '{}'; update the manifest and publish the new artifact",
                expected,
                computed
            );
        }
    }

    Ok(computed)
}

fn validate_manifest_kernel_sha(sha: &str) -> Result<&str> {
    if sha.len() != 12
        || !sha
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        bail!("kernel_sha must be exactly 12 lowercase hexadecimal characters, got '{sha}'");
    }
    Ok(sha)
}

fn compute_profile_kernel_sha_from_inputs(
    profile: &KernelProfile,
    repo_root: Option<&Path>,
) -> Result<String> {
    if profile.build_inputs.is_empty() {
        warn!("kernel profile has no build_inputs, using empty SHA");
        return Ok("000000000000".to_string());
    }

    // Resolve relative inputs from the supplied source checkout.
    if let Some(root) = repo_root {
        debug!(repo_root = %root.display(), "found repo root for build_inputs");
    } else {
        debug!("repo root not found, using CWD for build_inputs");
    }

    let mut content = Vec::new();

    for pattern in &profile.build_inputs {
        // If pattern is relative and we have a repo root, prepend it
        let full_pattern = if !pattern.starts_with('/') {
            if let Some(root) = repo_root {
                root.join(pattern).to_string_lossy().into_owned()
            } else {
                pattern.clone()
            }
        } else {
            pattern.clone()
        };

        // Expand glob pattern
        let paths: Vec<PathBuf> = {
            let entries = glob(&full_pattern)
                .with_context(|| format!("invalid build_inputs glob pattern: {}", full_pattern))?;
            let mut all_matches: Vec<PathBuf> = entries.filter_map(|e| e.ok()).collect();
            // Every configured pattern must match at least one file on disk; otherwise a
            // misspelled or moved pattern would be silently dropped from the cache key
            // and the kernel name would stop reflecting the configured input set.
            // (.disabled files count as matches so patches can be disabled without
            // breaking the pattern check.)
            if all_matches.is_empty() {
                bail!(
                    "kernel build_inputs pattern '{}' matched no files (resolved to '{}'). \
                     Fix the pattern in rootfs-config.toml or run from the fcvm repository",
                    pattern,
                    full_pattern
                );
            }
            // Filter out .disabled files (allows disabling patches without changing SHA)
            all_matches.retain(|p| !p.to_string_lossy().ends_with(".disabled"));
            all_matches.sort(); // Deterministic order
            all_matches
        };

        if paths.is_empty() {
            debug!(pattern = %full_pattern, "all files matched by pattern are .disabled");
        }

        for path in paths {
            let data = std::fs::read(&path)
                .with_context(|| format!("reading kernel build input {}", path.display()))?;
            debug!(path = %path.display(), bytes = data.len(), "hashing build input");
            content.extend(data);
        }
    }

    if content.is_empty() {
        bail!(
            "no kernel build input files matched build_inputs {:?} (repo root: {}). \
             Cannot compute the kernel cache key without them - run from the fcvm \
             repository or fix build_inputs in rootfs-config.toml",
            profile.build_inputs,
            repo_root
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "not found".to_string()),
        );
    }

    Ok(compute_sha256_short(&content))
}

/// Get the release tag a custom kernel is published under and downloaded from.
///
/// scripts/kernel-release-identity.py derives the same tag for the jobs that
/// publish; tests/test_default_kernel_release.rs compares the two.
pub fn custom_kernel_release_tag(profile_name: &str, kernel_version: &str, sha: &str) -> String {
    format!(
        "kernel-{}-{}-{}-{}",
        profile_name,
        kernel_version,
        std::env::consts::ARCH,
        sha
    )
}

/// Get the custom kernel filename.
pub fn custom_kernel_filename(profile_name: &str, kernel_version: &str, sha: &str) -> String {
    format!(
        "vmlinux-{}-{}-{}-{}.bin",
        profile_name,
        kernel_version,
        std::env::consts::ARCH,
        sha
    )
}

/// Download a release kernel to `dest`, refusing bytes whose SHA-256 is not
/// `sha256`.
async fn download_kernel_binary(url: &str, sha256: &str, dest: &Path) -> Result<()> {
    let temp = super::StoreTemp::new(dest)?;
    download_kernel_into(temp, url, sha256, dest, std::time::Duration::from_secs(5)).await
}

/// [`download_kernel_binary`] into a store temp the caller made (the tests record its owner
/// elsewhere), with the wait between attempts given.
async fn download_kernel_into(
    temp: super::StoreTemp,
    url: &str,
    sha256: &str,
    dest: &Path,
    retry_delay: std::time::Duration,
) -> Result<()> {
    anyhow::ensure!(
        sha256.len() == 64
            && sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "kernel_artifact_sha256 '{sha256}' is not 64 lowercase hex digits"
    );
    let temp_path = temp.path();
    let max_retries = 3;

    for attempt in 1..=max_retries {
        let output = temp
            .command("curl")?
            .args(["-fSL", url, "-o"])
            .arg(temp_path)
            .output()
            .await
            .context("running curl")?;

        if output.status.success() {
            break;
        }

        let stderr = String::from_utf8_lossy(&output.stderr);
        let _ = tokio::fs::remove_file(temp_path).await;

        if attempt < max_retries {
            warn!(
                attempt,
                max_retries,
                error = %stderr.trim(),
                "kernel download failed, retrying"
            );
            tokio::time::sleep(retry_delay).await;
        } else {
            bail!("curl failed after {} attempts: {}", max_retries, stderr);
        }
    }

    let got = crate::commands::snapshot_export::sha256_hex(temp_path)?;
    if got != sha256 {
        bail!(
            "the release asset {url} has SHA-256 {got}, but rootfs-config.toml records \
             {sha256} for it (kernel_artifact_sha256): refusing it, since a release asset \
             can be replaced under the same name"
        );
    }

    // Verify it's a valid kernel binary
    let output = temp
        .command("file")?
        .arg(temp_path)
        .output()
        .await
        .context("running file command")?;

    let file_type = String::from_utf8_lossy(&output.stdout);
    if !file_type.contains("ELF") && !file_type.contains("Linux kernel") {
        bail!("Downloaded file is not a valid kernel: {}", file_type);
    }

    temp.publish(dest, "release kernel").await?;

    Ok(())
}

/// Shared shell fragment for publishing a complete kernel-source archive.
///
/// VM and host builds deliberately use the same protocol so a cancelled setup
/// cannot leave either build path permanently pinned to a partial tarball.
fn kernel_source_cache_shell() -> &'static str {
    r#"# A valid final-name tarball is a commit marker. Never remove or write it
# while downloading: stage into a unique sibling, validate the entire archive,
# then replace the marker atomically. A setup process killed during curl leaves
# the prior marker untouched, and the next run validates and retries it.
validate_kernel_tarball() {
    tar -tJf "$1" >/dev/null 2>&1
}

if ! validate_kernel_tarball "$KERNEL_TARBALL"; then
    if [[ -f "$KERNEL_TARBALL" ]]; then
        echo "Cached kernel source archive is incomplete; replacing it..."
    fi
    echo "Downloading kernel source..."
    KERNEL_TARBALL_TEMP=$(mktemp "${KERNEL_TARBALL}.downloading.XXXXXX")
    cleanup_kernel_tarball_temp() {
        if [[ -n "${KERNEL_TARBALL_TEMP:-}" ]]; then
            rm -f -- "$KERNEL_TARBALL_TEMP"
        fi
    }
    trap cleanup_kernel_tarball_temp EXIT

    if ! curl -fSL "$KERNEL_URL" -o "$KERNEL_TARBALL_TEMP"; then
        echo "ERROR: Failed to download kernel source" >&2
        exit 1
    fi
    if ! validate_kernel_tarball "$KERNEL_TARBALL_TEMP"; then
        echo "ERROR: Downloaded kernel source is not a complete tar.xz archive" >&2
        exit 1
    fi

    mv -f -- "$KERNEL_TARBALL_TEMP" "$KERNEL_TARBALL"
    KERNEL_TARBALL_TEMP=""
fi"#
}

/// Every kernel fcvm builds carries BTF. Kconfig drops CONFIG_DEBUG_INFO_BTF without a word
/// when pahole is missing or too old, so both generated build scripts run this before they
/// download anything, and [`BTF_CONFIG_CHECK_SHELL`] after their last `olddefconfig`.
const BTF_PAHOLE_PREFLIGHT_SHELL: &str = r#"if ! command -v pahole >/dev/null 2>&1; then
    echo "ERROR: pahole not found; the kernel's BTF needs it. Install it with: sudo apt-get install dwarves" >&2
    exit 1
fi"#;

const BTF_CONFIG_CHECK_SHELL: &str = r#"if ! grep -qx "CONFIG_DEBUG_INFO_BTF=y" .config; then
    echo "ERROR: CONFIG_DEBUG_INFO_BTF=y is not in the final .config: pahole is older than Kconfig requires (package dwarves), or another option excludes BTF" >&2
    exit 1
fi"#;

/// The directory, relative to the repo root, whose `*.patch` files a kernel
/// build applies, given a table's `patches_dir`.
///
/// An omitted value applies `kernel/patches`; only an explicit empty string
/// applies none. scripts/kernel-patch.sh reads an omitted value differently: on
/// arm64 it falls back to `kernel/patches-arm64`. So every shipped profile
/// table names its directory, and lists those patches in `build_inputs` so its
/// tag changes when they do. tests/test_default_kernel_release.rs holds the
/// tables to both.
fn patches_dir_or_default(patches_dir: Option<&str>) -> Option<&str> {
    match patches_dir {
        Some("") => None,
        Some(dir) => Some(dir),
        None => Some("kernel/patches"),
    }
}

/// [`patches_dir_or_default`] for a VM kernel profile.
pub fn vm_kernel_patches_dir(profile: &KernelProfile) -> Option<&str> {
    patches_dir_or_default(profile.patches_dir.as_deref())
}

/// Generate VM kernel build script dynamically from profile config.
///
/// The script is written to a temp file and executed. This allows us to:
/// - Factor common logic between VM and host kernel builds
/// - Drive all config (version, URLs, paths) from TOML
/// - Not maintain separate shell scripts in source control
///
/// `post_build` is a shell stage run in the configured source tree after the
/// image is built. When it is set the build also runs `make modules`, so the
/// tree holds `Module.symvers` and out-of-tree modules link against this
/// exact build (src/setup/nvidia.rs). Without it the script is unchanged.
pub(crate) fn generate_vm_kernel_build_script(
    profile: &KernelProfile,
    profile_name: &str,
    sha: &str,
    dest: &Path,
    repo_root: &Path,
    post_build: Option<&str>,
) -> Result<String> {
    let kernel_version = &profile.kernel_version;
    let kernel_major = kernel_version.split('.').next().unwrap_or(kernel_version);

    // Get architecture-specific values
    let (kernel_arch, kernel_image) = match std::env::consts::ARCH {
        "aarch64" => ("arm64", "Image"),
        "x86_64" => ("x86_64", "bzImage"),
        arch => bail!("Unsupported architecture: {}", arch),
    };

    // Get config from profile
    let patches_dir = vm_kernel_patches_dir(profile).map(|p| repo_root.join(p));

    let kernel_config = profile.kernel_config.as_deref().map(|p| repo_root.join(p));

    let base_config_url = profile
        .base_config_url
        .as_deref()
        .ok_or_else(|| {
            anyhow::anyhow!(
                "kernel profile must specify base_config_url (e.g., firecracker microvm-kernel-ci config)"
            )
        })?;

    let script = format!(
        r##"#!/bin/bash
# Generated VM kernel build script
# DO NOT EDIT - generated by fcvm from rootfs-config.toml
set -euo pipefail

KERNEL_VERSION="{kernel_version}"
KERNEL_MAJOR="{kernel_major}"
# Per-asset build dir: concurrent builds of different profiles/SHAs hold different
# locks, so they must not share a build tree (one would rm -rf the other's source).
BUILD_DIR="${{BUILD_DIR:-/tmp/kernel-build-{profile_name}-{sha}}}"
NPROC="${{NPROC:-$(nproc)}}"
SOURCE_DIR="$BUILD_DIR/linux-${{KERNEL_VERSION}}"
SHA_MARKER="$SOURCE_DIR/.fcvm-patches-sha"
BUILD_SHA="{sha}"
KERNEL_PATH="{kernel_path}"
{patches_dir_line}
KERNEL_ARCH="{kernel_arch}"
KERNEL_IMAGE="{kernel_image}"
BASE_CONFIG_URL="{base_config_url}"
{kernel_config_line}

echo "=== fcvm VM Kernel Build ==="
echo "Kernel version: $KERNEL_VERSION"
echo "Architecture: $KERNEL_ARCH"
echo "Build SHA: $BUILD_SHA"
echo "Output: $KERNEL_PATH"
echo ""

# Check if already built
if [[ -f "$KERNEL_PATH" ]]; then
    echo "Kernel already exists: $KERNEL_PATH"
    echo "Skipping build."
    exit 0
fi

{btf_preflight}

# Create directories
mkdir -p "$(dirname "$KERNEL_PATH")" "$BUILD_DIR"
cd "$BUILD_DIR"

# Download kernel source if needed
KERNEL_TARBALL="linux-${{KERNEL_VERSION}}.tar.xz"
KERNEL_URL="https://cdn.kernel.org/pub/linux/kernel/v${{KERNEL_MAJOR}}.x/${{KERNEL_TARBALL}}"

{kernel_source_cache}

# Check if source exists and has matching SHA
if [[ -d "$SOURCE_DIR" ]]; then
    if [[ -f "$SHA_MARKER" ]] && [[ "$(cat "$SHA_MARKER")" == "$BUILD_SHA" ]]; then
        echo "Source already patched with current SHA, reusing..."
    else
        echo "Source exists but SHA mismatch (patches changed), re-extracting..."
        rm -rf "$SOURCE_DIR"
    fi
fi

if [[ ! -d "$SOURCE_DIR" ]]; then
    echo "Extracting kernel source..."
    tar xf "$KERNEL_TARBALL"
fi

cd "$SOURCE_DIR"

{apply_patches_block}

# Download Firecracker base config
echo "Downloading Firecracker base config..."
curl -fSL "$BASE_CONFIG_URL" -o .config

# Apply options from config fragment
{apply_config_fragment}

# Update config with defaults for new options
make ARCH="$KERNEL_ARCH" olddefconfig

# Every requested built-in option is part of the artifact contract. Kconfig can
# silently turn an option off when a dependency is missing; catch that before a
# kernel which cannot implement its profile is published.
if [[ -n "${{KERNEL_CONFIG:-}}" ]] && [[ -f "$KERNEL_CONFIG" ]]; then
    while IFS= read -r line; do
        if [[ "$line" =~ ^(CONFIG_[A-Z0-9_]+)=y ]]; then
            opt="${{BASH_REMATCH[1]}}"
            if ! grep -qx "${{opt}}=y" .config; then
                # To stderr: the runner only surfaces the script's stderr, so an
                # error on stdout leaves CI failing with no visible reason.
                echo "ERROR: requested kernel option ${{opt}}=y was disabled by Kconfig" >&2
                exit 1
            fi
        fi
    done < "$KERNEL_CONFIG"
fi

{btf_config_check}

# Show enabled options
echo ""
echo "Verifying configuration:"
if ! grep -E "^CONFIG_(FUSE_FS|KVM|VIRTUALIZATION|BTRFS_FS|TUN|VETH|INET_DIAG|INET_DIAG_DESTROY|PACKET)=" .config; then
    echo "ERROR: built kernel exposes none of the profile summary options" >&2
    exit 1
fi
echo ""

# Build kernel
echo "Building kernel with $NPROC parallel jobs..."
make ARCH="$KERNEL_ARCH" -j"$NPROC" "$KERNEL_IMAGE"{modules_target}

# Copy output (Firecracker needs uncompressed ELF vmlinux, not bzImage).
# KERNEL_PATH is a staging path unique to this build; the caller renames it
# into the store, so an interrupted copy never reaches the content-addressed path.
echo "Copying kernel to $KERNEL_PATH..."
# The arm64 Image carries no debug sections. The x86_64 vmlinux is the ELF file itself, so
# its DWARF, which only pahole needed, is stripped; .BTF stays.
case "$KERNEL_ARCH" in
    arm64)  cp "arch/arm64/boot/Image" "$KERNEL_PATH" ;;
    x86_64) objcopy --strip-debug vmlinux "$KERNEL_PATH" ;;
esac

echo ""
echo "=== Build Complete ==="
echo "Kernel: $KERNEL_PATH"
echo "Size: $(du -h "$KERNEL_PATH" | cut -f1)"
{post_build}"##,
        kernel_version = kernel_version,
        kernel_major = kernel_major,
        profile_name = profile_name,
        sha = sha,
        kernel_path = dest.display(),
        modules_target = if post_build.is_some() { " modules" } else { "" },
        post_build = post_build.unwrap_or(""),
        btf_preflight = BTF_PAHOLE_PREFLIGHT_SHELL,
        btf_config_check = BTF_CONFIG_CHECK_SHELL,
        patches_dir_line = patches_dir
            .as_ref()
            .map(|p| format!("PATCHES_DIR=\"{}\"", p.display()))
            .unwrap_or_else(|| "# No patches directory".to_string()),
        apply_patches_block = if patches_dir.is_some() {
            r#"# Apply patches (VM kernel applies all: *.patch + *.vm.patch)
if [[ -f "$SHA_MARKER" ]] && [[ "$(cat "$SHA_MARKER")" == "$BUILD_SHA" ]]; then
    echo "Patches already applied (SHA: $BUILD_SHA)"
else
    echo "Applying patches..."

    # Track applied patches to avoid duplicates (*.patch glob also matches *.vm.patch)
    declare -A applied_patches

    for patch_file in "$PATCHES_DIR"/*.patch "$PATCHES_DIR"/*.vm.patch; do
        [[ ! -f "$patch_file" ]] && continue
        [[ -n "${applied_patches[$patch_file]:-}" ]] && continue
        applied_patches[$patch_file]=1
        patch_name=$(basename "$patch_file")

        echo "  Checking $patch_name..."
        if patch -p1 --forward --dry-run < "$patch_file" >/dev/null 2>&1; then
            echo "  Applying $patch_name..."
            patch -p1 --forward < "$patch_file"
        else
            # Check if already applied (reversed)
            if patch -p1 --reverse --dry-run < "$patch_file" >/dev/null 2>&1; then
                echo "    Already applied: $patch_name"
            else
                echo "    ERROR: Patch does not apply cleanly: $patch_name"
                patch -p1 --forward --dry-run < "$patch_file" || true
                cd "$BUILD_DIR"
                rm -rf "$SOURCE_DIR"
                echo "    Re-run this script to rebuild from fresh source."
                exit 1
            fi
        fi
    done

    echo "$BUILD_SHA" > "$SHA_MARKER"
    echo "Patches applied successfully (SHA: $BUILD_SHA)"
fi"#
        } else {
            "# No patches to apply"
        },
        kernel_arch = kernel_arch,
        kernel_image = kernel_image,
        kernel_source_cache = kernel_source_cache_shell(),
        base_config_url = base_config_url,
        kernel_config_line = kernel_config
            .as_ref()
            .map(|p| format!("KERNEL_CONFIG=\"{}\"", p.display()))
            .unwrap_or_default(),
        apply_config_fragment = if kernel_config.is_some() {
            r#"if [[ -n "${KERNEL_CONFIG:-}" ]] && [[ -f "$KERNEL_CONFIG" ]]; then
    echo "Applying options from $KERNEL_CONFIG..."
    while IFS= read -r line; do
        [[ "$line" =~ ^[[:space:]]*# ]] && continue
        [[ -z "${line// }" ]] && continue
        if [[ "$line" =~ ^(CONFIG_[A-Z0-9_]+)=y ]]; then
            opt="${BASH_REMATCH[1]}"
            echo "  Enabling $opt"
            ./scripts/config --enable "$opt"
        fi
    done < "$KERNEL_CONFIG"
fi"#
        } else {
            "# No config fragment specified"
        },
    );

    Ok(script)
}

/// Where a guest kernel builds.
enum BuildTree {
    /// `$BUILD_DIR`, set by the caller (a pre-seeded source archive): used, never removed.
    Caller(PathBuf),
    /// A tree of this invocation's own, removed after the build. Two setups building the
    /// same profile and SHA into different stores hold different store locks, so a tree
    /// named only by profile and SHA would let one remove the other's mid-compile.
    /// `<tree>.owner` is held locked by this process and, inherited, by the build child,
    /// so a later build reclaims the tree of a setup killed mid-compile once both are gone.
    Owned {
        path: PathBuf,
        _owner: std::fs::File,
    },
}

impl BuildTree {
    fn for_build(profile_name: &str, sha: &str) -> Result<Self> {
        Self::for_build_in(
            &std::env::temp_dir(),
            std::env::var_os("BUILD_DIR"),
            profile_name,
            sha,
        )
    }

    fn for_build_in(
        temp: &Path,
        caller_dir: Option<std::ffi::OsString>,
        profile_name: &str,
        sha: &str,
    ) -> Result<Self> {
        if let Some(dir) = caller_dir.filter(|d| !d.is_empty()) {
            return Ok(Self::Caller(PathBuf::from(dir)));
        }
        reclaim_abandoned_build_trees(temp);
        let path = temp.join(format!(
            "kernel-build-{profile_name}-{sha}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let owner = lock_build_tree_owner(&path)?;
        Ok(Self::Owned {
            path,
            _owner: owner,
        })
    }

    fn path(&self) -> &Path {
        match self {
            Self::Caller(p) | Self::Owned { path: p, .. } => p,
        }
    }
}

fn build_tree_owner(tree: &Path) -> PathBuf {
    PathBuf::from(format!("{}.owner", tree.display()))
}

/// Create `<tree>.owner` already locked: the lock is taken under a temporary name and the
/// file renamed into place, so a reclaim pass never sees an owner file it could lock before
/// its creator does. The descriptor is left inheritable, so the build child keeps the lock
/// if this process is killed first.
fn lock_build_tree_owner(tree: &Path) -> Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    let staged = PathBuf::from(format!("{}.owner.tmp", tree.display()));
    let file =
        std::fs::File::create(&staged).with_context(|| format!("creating {}", staged.display()))?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        bail!(
            "locking {}: {}",
            staged.display(),
            std::io::Error::last_os_error()
        );
    }
    std::fs::rename(&staged, build_tree_owner(tree))
        .with_context(|| format!("publishing the owner of {}", tree.display()))?;
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0) } != 0 {
        bail!(
            "making the owner of {} inheritable: {}",
            tree.display(),
            std::io::Error::last_os_error()
        );
    }
    Ok(file)
}

/// Whether `name` is an owner file `for_build_in` creates:
/// `kernel-build-<profile>-<12 hex sha>-<32 hex id>.owner`. Returns the tree's name.
fn owned_build_tree_name(name: &str) -> Option<&str> {
    let tree = name.strip_suffix(".owner")?;
    let rest = tree.strip_prefix("kernel-build-")?;
    let (head, id) = rest.rsplit_once('-')?;
    let (_, sha) = head.rsplit_once('-')?;
    let hex = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit());
    (hex(id, 32) && hex(sha, 12)).then_some(tree)
}

/// Remove every kernel build tree under `dir` whose owner lock nobody holds: its setup and
/// build child are gone (a setup killed mid-compile skips its own cleanup). Only owner files
/// this code names are considered, opened without blocking or following a link, and only a
/// regular file the current user owns counts, so nothing planted in a shared temp dir can
/// stall the pass or point it at another tree.
fn reclaim_abandoned_build_trees(dir: &Path) {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let euid = nix::unistd::geteuid().as_raw();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(tree) = owned_build_tree_name(&name) else {
            continue;
        };
        let Ok(owner) = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(entry.path())
        else {
            continue;
        };
        match owner.metadata() {
            Ok(m) if m.file_type().is_file() && m.uid() == euid => {}
            _ => continue,
        }
        if unsafe { libc::flock(owner.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            continue;
        }
        let tree = dir.join(tree);
        match std::fs::remove_dir_all(&tree) {
            Ok(()) => info!(dir = %tree.display(), "reclaimed an abandoned kernel build tree"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                warn!(dir = %tree.display(), error = %e, "could not reclaim a kernel build tree");
                continue;
            }
        }
        let _ = std::fs::remove_file(entry.path());
    }
}

/// Remove a kernel build tree, returning whether it is gone. A failure is logged, not
/// returned as an error: the kernel is already built or the build already failed, and a
/// leftover tree costs disk, not correctness.
async fn remove_kernel_build_dir(build_dir: &Path) -> bool {
    match tokio::fs::remove_dir_all(build_dir).await {
        Ok(()) => {
            info!(dir = %build_dir.display(), "removed kernel build tree");
            true
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(e) => {
            warn!(dir = %build_dir.display(), error = %e, "could not remove kernel build tree");
            false
        }
    }
}

/// Run a guest kernel build script in `tree` and, when the tree is this build's own, remove
/// it afterwards, whether the build succeeded or not. It holds the source archive, the
/// extracted source and every object (several GiB); a built kernel is published to the
/// store, and a rebuild after a failure downloads again, so nothing reads it after this.
async fn run_kernel_build(
    mut cmd: Command,
    tree: &BuildTree,
    label: &str,
) -> Result<std::process::ExitStatus> {
    cmd.env("BUILD_DIR", tree.path());
    let status = run_streaming(cmd, label).await;
    // The owner file goes only with the tree: a tree left behind keeps it, so a later
    // build's reclaim pass still finds the tree.
    if let BuildTree::Owned { path, .. } = tree {
        if remove_kernel_build_dir(path).await {
            let _ = tokio::fs::remove_file(build_tree_owner(path)).await;
        }
    }
    status
}

async fn build_kernel_locally(
    profile: &KernelProfile,
    profile_name: &str,
    dest: &Path,
) -> Result<()> {
    // Find repo root for config file paths
    let repo_root = find_repo_root().ok_or_else(|| {
        anyhow::anyhow!(
            "Cannot find fcvm repository root.\n\n\
             Local builds require the fcvm git repository.\n\
             Clone it and run: cargo run -- setup --kernel-profile {} --build-kernels",
            profile_name
        )
    })?;

    // Compute SHA for this build
    let sha = compute_profile_kernel_sha(profile)?;

    // The build writes a staging path of its own, renamed onto `dest` only when
    // it succeeds, so a failed build leaves an existing kernel untouched and two
    // builders sharing the store never write the same file.
    let staging = super::StoreTemp::new(dest)?;

    // Generate the build script
    let script_content = generate_vm_kernel_build_script(
        profile,
        profile_name,
        &sha,
        staging.path(),
        &repo_root,
        None,
    )?;

    // Write to temp file
    let script_path = std::env::temp_dir().join(format!("fcvm-kernel-build-{}.sh", sha));
    std::fs::write(&script_path, &script_content).context("writing build script")?;
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))
        .context("setting script permissions")?;

    info!(script = %script_path.display(), "generated kernel build script");

    // Kernel compilation needs no privilege (the rootless Makefile path runs
    // this same script as the user); under sudo, drop the child so a failed
    // build cannot leave a root-owned /tmp build tree that blocks the next
    // rootless build of the same profile.
    // The script writes the staging path; a setup killed while it runs leaves it running,
    // and the staging path's record must stay live until it exits.
    let mut cmd = staging.command(&script_path)?;
    super::run_build_as_sudo_invoker(&mut cmd);
    let status = run_kernel_build(
        cmd,
        &BuildTree::for_build(profile_name, &sha)?,
        "kernel_build",
    )
    .await
    .context("running build script")?;

    // Clean up script
    let _ = std::fs::remove_file(&script_path);

    if !status.success() {
        bail!("Kernel build failed with exit code: {:?}", status.code());
    }

    if !staging.path().exists() {
        bail!(
            "Build completed but kernel not found at {}",
            staging.path().display()
        );
    }

    staging.publish(dest, "built kernel").await
}

// ============================================================================
// Host Kernel Installation (for EC2 setup)
// ============================================================================

use crate::setup::rootfs::HostKernelConfig;

/// The host kernel's pinned Kconfig lines as a build script block: each is set on top of
/// the running kernel's config, and after `olddefconfig` each must hold, or the build stops.
/// The rest of the host kernel's config comes from whichever kernel the builder runs, which
/// is how a factory builder from Ubuntu produced a host with ENA as a module (ejc3/aws#823).
fn host_config_fragment_block(config: &HostKernelConfig, repo_root: &Path) -> Result<String> {
    let Some(fragment) = config.config_fragment.as_deref() else {
        return Ok(String::new());
    };
    let path = repo_root.join(fragment);
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("reading host kernel config fragment {}", path.display()))?;
    let mut set = Vec::new();
    let mut check = Vec::new();
    for line in text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        let (name, value) = line
            .split_once('=')
            .filter(|(n, v)| {
                n.starts_with("CONFIG_")
                    && n[7..]
                        .chars()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
                    && matches!(*v, "y" | "m" | "n")
            })
            .ok_or_else(|| {
                anyhow::anyhow!("{}: '{}' is not CONFIG_NAME=y|m|n", path.display(), line)
            })?;
        let option = match value {
            "y" => "--enable",
            "m" => "--module",
            _ => "--disable",
        };
        set.push(format!("scripts/config {} {}", option, &name[7..]));
        check.push(if value == "n" {
            format!(
                "! grep -q '^{name}=' .config || {{ echo \"ERROR: {name} is set, the fragment says n\"; exit 1; }}"
            )
        } else {
            format!(
                "grep -qx '{name}={value}' .config || {{ echo \"ERROR: {name} is not {value} after olddefconfig (a dependency is missing)\"; exit 1; }}"
            )
        });
    }
    if set.is_empty() {
        bail!("{} sets nothing", path.display());
    }
    Ok(format!(
        "\n# Pinned host config ({fragment}), checked after olddefconfig\n{}\nmake ARCH=\"$KERNEL_ARCH\" olddefconfig\n{}\n",
        set.join("\n"),
        check.join("\n")
    ))
}

/// Generate host kernel build script dynamically from config.
///
/// Uses the running kernel's config as base (includes EC2/AWS modules),
/// applies fcvm patches (only *.patch, skips *.vm.patch), and builds deb packages.
fn generate_host_kernel_build_script(
    config: &HostKernelConfig,
    sha: &str,
    repo_root: &Path,
) -> Result<String> {
    let kernel_version = &config.kernel_version;
    let kernel_major = kernel_version.split('.').next().unwrap_or(kernel_version);

    let patches_dir =
        patches_dir_or_default(config.patches_dir.as_deref()).map(|p| repo_root.join(p));

    let script = format!(
        r##"#!/bin/bash
# Generated host kernel build script
# DO NOT EDIT - generated by fcvm from rootfs-config.toml
#
# Uses the running kernel's config as base (includes EC2/AWS modules),
# applies fcvm patches, and builds deb packages for installation.
set -euo pipefail

KERNEL_VERSION="{kernel_version}"
KERNEL_MAJOR="{kernel_major}"
BUILD_DIR="${{BUILD_DIR:-/tmp/kernel-build-host}}"
NPROC="${{NPROC:-$(nproc)}}"
SOURCE_DIR="$BUILD_DIR/linux-${{KERNEL_VERSION}}"
SHA_MARKER="$SOURCE_DIR/.fcvm-patches-sha"
BUILD_SHA="{sha}"
{patches_dir_line}
LOCALVERSION="-fcvm-${{BUILD_SHA}}"
DEB_NAME="linux-image-${{KERNEL_VERSION}}${{LOCALVERSION}}"

echo "=== fcvm Host Kernel Build ==="
echo "Kernel version: $KERNEL_VERSION"
echo "Build SHA: $BUILD_SHA"
echo "LOCALVERSION: $LOCALVERSION"
echo ""

# Check if already built (look for installed deb or deb file)
if dpkg -l 2>/dev/null | grep -q "${{DEB_NAME}}"; then
    echo "Kernel already installed: ${{DEB_NAME}}"
    echo "Skipping build."
    exit 0
fi

if ls "$BUILD_DIR"/${{DEB_NAME}}*.deb 2>/dev/null | head -1; then
    echo "Deb already built: $(ls "$BUILD_DIR"/${{DEB_NAME}}*.deb | head -1)"
    echo "Run: sudo dpkg -i $BUILD_DIR/${{DEB_NAME}}*.deb"
    exit 0
fi

{btf_preflight}

# Create build directory
mkdir -p "$BUILD_DIR"
cd "$BUILD_DIR"

# Download kernel source if needed
KERNEL_TARBALL="linux-${{KERNEL_VERSION}}.tar.xz"
KERNEL_URL="https://cdn.kernel.org/pub/linux/kernel/v${{KERNEL_MAJOR}}.x/${{KERNEL_TARBALL}}"

{kernel_source_cache}

# Check if source exists and has matching SHA
if [[ -d "$SOURCE_DIR" ]]; then
    if [[ -f "$SHA_MARKER" ]] && [[ "$(cat "$SHA_MARKER")" == "$BUILD_SHA" ]]; then
        echo "Source already patched with current SHA, reusing..."
    else
        echo "Source exists but SHA mismatch (patches changed), re-extracting..."
        rm -rf "$SOURCE_DIR"
    fi
fi

if [[ ! -d "$SOURCE_DIR" ]]; then
    echo "Extracting kernel source..."
    tar xf "$KERNEL_TARBALL"
fi

cd "$SOURCE_DIR"

{apply_patches_block}

# Copy current kernel config as base (includes all EC2/AWS modules)
echo "Using current kernel config as base..."
CURRENT_VERSION=$(uname -r)
if [[ -f "/boot/config-${{CURRENT_VERSION}}" ]]; then
    cp "/boot/config-${{CURRENT_VERSION}}" .config
    echo "  Copied /boot/config-${{CURRENT_VERSION}}"
elif [[ -f /proc/config.gz ]]; then
    zcat /proc/config.gz > .config
    echo "  Extracted from /proc/config.gz"
else
    echo "ERROR: Cannot find current kernel config"
    exit 1
fi

# Detect kernel architecture from running system
case "$(uname -m)" in
    x86_64)  KERNEL_ARCH="x86" ;;
    aarch64) KERNEL_ARCH="arm64" ;;
    *)       echo "Unsupported architecture: $(uname -m)"; exit 1 ;;
esac
echo "Detected architecture: $KERNEL_ARCH"

# Update config for new kernel version
echo "Updating config for kernel ${{KERNEL_VERSION}}..."
make ARCH="$KERNEL_ARCH" olddefconfig

# Disable module signing (we don't have AWS signing keys)
echo "Disabling module signing..."
scripts/config --disable MODULE_SIG
scripts/config --disable MODULE_SIG_ALL
scripts/config --set-str SYSTEM_TRUSTED_KEYS ""
scripts/config --set-str SYSTEM_REVOCATION_KEYS ""
make ARCH="$KERNEL_ARCH" olddefconfig
{config_fragment_block}
{btf_config_check}

# Build deb packages
echo ""
echo "Building kernel deb packages with $NPROC parallel jobs..."
echo "LOCALVERSION=$LOCALVERSION"
echo "This takes 15-30 minutes..."
echo ""

# dpkg-deb compresses each package into a temporary file under TMPDIR: keep it on the build
# tree's filesystem, which the preflight checked has room, not on a small root disk's /tmp.
export TMPDIR="$BUILD_DIR/tmp"
mkdir -p "$TMPDIR"
# The config has debug info for pahole, and bindeb-pkg would package it as a -dbg deb.
export DEB_BUILD_PROFILES="pkg.linux-upstream.nokerneldbg"
make -j"$NPROC" ARCH="$KERNEL_ARCH" LOCALVERSION="$LOCALVERSION" bindeb-pkg

echo ""
echo "=== Build Complete ==="
echo "Deb packages:"
ls -la "$BUILD_DIR"/*.deb | grep -v dbg || true
echo ""
echo "To install:"
echo "  sudo dpkg -i $BUILD_DIR/linux-image-${{KERNEL_VERSION}}${{LOCALVERSION}}*.deb"
echo "  sudo update-grub"
echo "  sudo reboot"
"##,
        kernel_version = kernel_version,
        kernel_major = kernel_major,
        sha = sha,
        kernel_source_cache = kernel_source_cache_shell(),
        config_fragment_block = host_config_fragment_block(config, repo_root)?,
        btf_preflight = BTF_PAHOLE_PREFLIGHT_SHELL,
        btf_config_check = BTF_CONFIG_CHECK_SHELL,
        patches_dir_line = patches_dir
            .as_ref()
            .map(|p| format!("PATCHES_DIR=\"{}\"", p.display()))
            .unwrap_or_else(|| "# No patches directory".to_string()),
        apply_patches_block = if patches_dir.is_some() {
            r#"# Apply patches (host kernel: *.patch only, skip *.vm.patch)
if [[ -f "$SHA_MARKER" ]] && [[ "$(cat "$SHA_MARKER")" == "$BUILD_SHA" ]]; then
    echo "Patches already applied (SHA: $BUILD_SHA)"
else
    echo "Applying patches..."
    for patch_file in "$PATCHES_DIR"/*.patch; do
        [[ ! -f "$patch_file" ]] && continue
        [[ "$patch_file" == *.vm.patch ]] && continue  # Skip VM-only patches
        patch_name=$(basename "$patch_file")

        echo "  Checking $patch_name..."
        if patch -p1 --forward --dry-run < "$patch_file" >/dev/null 2>&1; then
            echo "  Applying $patch_name..."
            patch -p1 --forward < "$patch_file"
        else
            # Check if already applied (reversed)
            if patch -p1 --reverse --dry-run < "$patch_file" >/dev/null 2>&1; then
                echo "    Already applied: $patch_name"
            else
                echo "    ERROR: Patch does not apply cleanly: $patch_name"
                patch -p1 --forward --dry-run < "$patch_file" || true
                cd "$BUILD_DIR"
                rm -rf "$SOURCE_DIR"
                echo "    Re-run this script to rebuild from fresh source."
                exit 1
            fi
        fi
    done

    # Mark source as patched with this SHA
    echo "$BUILD_SHA" > "$SHA_MARKER"
    echo "Patches applied successfully (SHA: $BUILD_SHA)"
fi"#
        } else {
            "# No patches to apply"
        },
    );

    Ok(script)
}

/// Compute SHA for host kernel build from config.
/// Includes: kernel version + patches (*.patch only) + current host kernel config.
fn compute_host_kernel_sha(config: &HostKernelConfig, repo_root: &Path) -> Result<String> {
    let mut content = Vec::new();

    // Include kernel version in SHA
    content.extend(config.kernel_version.as_bytes());

    // NOTE: We intentionally do NOT include the running kernel's config in the SHA.
    // The host kernel uses the running kernel's config as a base, but the SHA should
    // only reflect what WE control (version + patches). This makes builds reproducible
    // across reboots and different base kernels. The stored package's name carries a digest
    // of that base config instead (`host_kernel_store_path`).

    // Read patches from build_inputs (with *.vm.patch filter)
    for pattern in &config.build_inputs {
        let full_pattern = repo_root.join(pattern).to_string_lossy().into_owned();

        let paths: Vec<PathBuf> = match glob(&full_pattern) {
            Ok(entries) => {
                let mut paths: Vec<PathBuf> = entries
                    .filter_map(|e| e.ok())
                    // Skip .vm.patch files (VM-only)
                    .filter(|p| !p.to_string_lossy().ends_with(".vm.patch"))
                    .collect();
                paths.sort();
                paths
            }
            Err(e) => {
                warn!(pattern = %full_pattern, error = %e, "invalid glob pattern");
                continue;
            }
        };

        for path in paths {
            if let Ok(data) = std::fs::read(&path) {
                debug!(path = %path.display(), bytes = data.len(), "hashing host kernel build input");
                content.extend(data);
            }
        }
    }

    if content.is_empty() {
        bail!("No build inputs found for host kernel");
    }

    Ok(compute_sha256_short(&content))
}

/// Run a host kernel build in `tree`, then `install` the package it built, and remove the
/// tree whatever the outcome. The tree is this install's own, so no other install can be
/// compiling in it, and a later install builds a fresh tree rather than reuse this one's debs.
async fn run_host_kernel_install<F, Fut>(
    mut cmd: Command,
    tree: &BuildTree,
    install: F,
) -> Result<()>
where
    F: FnOnce(PathBuf) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    cmd.env("BUILD_DIR", tree.path());
    let result = async {
        let status = run_streaming(cmd, "host_kernel_build")
            .await
            .context("running host kernel build script")?;
        if !status.success() {
            bail!(
                "Host kernel build failed with exit code: {:?}",
                status.code()
            );
        }
        install(tree.path().to_path_buf()).await
    }
    .await;
    if let BuildTree::Owned { path, .. } = tree {
        if remove_kernel_build_dir(path).await {
            let _ = tokio::fs::remove_file(build_tree_owner(path)).await;
        }
    }
    result
}

/// Directory in the configured assets store that holds built host kernel packages.
/// `fcvm setup --install-host-kernel` points its build and data paths at a temporary
/// directory, so this reads the store from the config, as the other installs do
/// ([`paths::configured_assets_dir`]).
fn host_kernel_store_dir(plan: &crate::setup::rootfs::Plan) -> PathBuf {
    paths::configured_assets_dir(plan)
        .join("kernels")
        .join("host")
}

/// The base config a host kernel build starts from: the one the build script copies,
/// `/boot/config-<running release>`, else the running kernel's `/proc/config.gz`.
async fn read_host_kernel_base_config() -> Result<Vec<u8>> {
    let release = nix::sys::utsname::uname()
        .context("reading the running kernel release")?
        .release()
        .to_string_lossy()
        .into_owned();
    let boot_config = PathBuf::from(format!("/boot/config-{release}"));
    if let Ok(bytes) = std::fs::read(&boot_config) {
        return Ok(bytes);
    }
    let output = Command::new("zcat")
        .arg("/proc/config.gz")
        .output()
        .await
        .context("reading /proc/config.gz")?;
    if !output.status.success() || output.stdout.is_empty() {
        bail!(
            "cannot find the running kernel's config ({} or /proc/config.gz)",
            boot_config.display()
        );
    }
    Ok(output.stdout)
}

/// Where a built host kernel package lives in the store. The name carries the package name
/// (version and build-input SHA), a digest of the base config the build started from, so a
/// package built from one base is never installed on a host whose base differs, and a digest
/// of the build script (`recipe`, from [`host_kernel_recipe`]), so a change to how the
/// package is built is a new name.
fn host_kernel_store_path(
    store_dir: &Path,
    package: &str,
    base_config: &[u8],
    recipe: &str,
) -> PathBuf {
    store_dir.join(format!(
        "{package}_base-{}_recipe-{}.deb",
        compute_sha256_short(base_config),
        compute_sha256_short(recipe.as_bytes())
    ))
}

/// The build script as the store's key sees it: with the checkout's path taken out of the
/// line that names the patches directory, so two checkouts of one tree name the same
/// package. Only that value is replaced: the same text elsewhere in the script (a short
/// checkout path is a prefix of other paths) is part of the recipe. The patches and the
/// config fragment are in it by content (the build-input SHA and the fragment's lines).
fn host_kernel_recipe(script: &str, repo_root: &Path) -> String {
    let root = repo_root.display().to_string();
    let root = root.trim_end_matches('/');
    let mut recipe = String::with_capacity(script.len());
    for line in script.split_inclusive('\n') {
        match line.strip_prefix("PATCHES_DIR=\"") {
            Some(value) => {
                recipe.push_str("PATCHES_DIR=\"");
                match value
                    .strip_prefix(root)
                    .filter(|rest| rest.starts_with('/') || rest.starts_with('"'))
                {
                    Some(rest) => {
                        recipe.push_str("<repo>");
                        recipe.push_str(rest);
                    }
                    None => recipe.push_str(value),
                }
            }
            None => recipe.push_str(line),
        }
    }
    recipe
}

/// Root's record of the packages this host published to the store: the SHA-256 of each,
/// by its stored name. The store belongs to the invoking user and can be mapped read-write
/// into guests, so an install trusts a stored package only when it matches this record.
/// A host that did not publish the package has no record of it and builds.
const HOST_KERNEL_DIGEST_DIR: &str = "/var/lib/fcvm/host-kernel-packages";

/// Make `dir` if it is missing (mode 0700) and check it ([`check_private_dir`]). Its missing
/// parents are made 0755 whatever the umask: `/var/lib/fcvm` also holds state other users
/// read (`/var/lib/fcvm/gpu`), and a parent made 0700 here would lock them out of it.
fn ensure_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let mut missing = Vec::new();
    let mut parent = dir.parent();
    while let Some(p) = parent {
        if p.as_os_str().is_empty() || p.exists() {
            break;
        }
        missing.push(p);
        parent = p.parent();
    }
    for p in missing.into_iter().rev() {
        match std::fs::DirBuilder::new().mode(0o755).create(p) {
            // Only a directory this call made gets its mode set.
            Ok(()) => std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755))
                .with_context(|| format!("setting the mode of {}", p.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).with_context(|| format!("creating {}", p.display())),
        }
    }
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).with_context(|| format!("creating {}", dir.display())),
    }
    check_private_dir(dir)
}

/// Check that `dir` is a directory of this user's that nobody else can write or read in.
fn check_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let meta =
        std::fs::symlink_metadata(dir).with_context(|| format!("reading {}", dir.display()))?;
    let euid = nix::unistd::geteuid().as_raw();
    if !meta.is_dir() || meta.uid() != euid || meta.mode() & 0o077 != 0 {
        bail!(
            "{} must be a directory of uid {euid} with mode 0700 (it is uid {}, mode {:o})",
            dir.display(),
            meta.uid(),
            meta.mode() & 0o7777
        );
    }
    Ok(())
}

fn digest_record_path(digests: &Path, stored: &Path) -> PathBuf {
    let name = stored
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    digests.join(format!("{name}.sha256"))
}

/// What root recorded when it stored a package: the SHA-256 of its bytes and their number.
#[derive(Debug, PartialEq)]
struct RecordedPackage {
    sha256: String,
    len: u64,
}

/// The record for `stored`, or None when this host has no record of it. A missing record
/// directory is no record, and reading makes nothing.
fn read_recorded_digest(digests: &Path, stored: &Path) -> Result<Option<RecordedPackage>> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata(digests) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        _ => check_private_dir(digests)?,
    }
    let path = digest_record_path(digests, stored);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    if !meta.is_file() || meta.uid() != nix::unistd::geteuid().as_raw() || meta.mode() & 0o022 != 0
    {
        bail!("{} is not a file of this user's", path.display());
    }
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let mut fields = text.split_ascii_whitespace();
    let (Some(digest), Some(len), None) = (fields.next(), fields.next(), fields.next()) else {
        bail!("{} does not hold a SHA-256 and a length", path.display());
    };
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("{} does not hold a SHA-256", path.display());
    }
    let len = len
        .parse::<u64>()
        .with_context(|| format!("{} does not hold a length", path.display()))?;
    Ok(Some(RecordedPackage {
        sha256: digest.to_ascii_lowercase(),
        len,
    }))
}

/// Record `package` for `stored`: a [`super::StoreTemp`] whose record is in `owners`, synced
/// and renamed into place, so a record write killed part way leaves a temp that a reclaim
/// pass of `owners` removes.
fn record_digest(
    digests: &Path,
    owners: &Path,
    stored: &Path,
    package: &RecordedPackage,
) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    ensure_private_dir(digests)?;
    let path = digest_record_path(digests, stored);
    let temp = super::StoreTemp::new_in(owners, &path)?;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(temp.path())
        .and_then(|mut f| {
            std::io::Write::write_all(
                &mut f,
                format!("{} {}\n", package.sha256, package.len).as_bytes(),
            )?;
            f.sync_all()
        })
        .and_then(|_| temp.rename_into(&path))
        .and_then(|_| std::fs::File::open(digests).and_then(|d| d.sync_all()))
        .with_context(|| format!("recording {}", path.display()))
}

/// Copy `src` into `to`, reading at most `limit` bytes, and return what was read: its
/// SHA-256 and length. `to` is synced.
fn copy_hashing(
    mut src: impl std::io::Read,
    to: &mut std::fs::File,
    limit: u64,
) -> Result<RecordedPackage> {
    use std::io::{Read, Write};
    let mut src = (&mut src).take(limit);
    let mut hasher = Sha256::new();
    let mut len = 0u64;
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = src.read(&mut buf).context("reading")?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        len += n as u64;
        to.write_all(&buf[..n]).context("writing the copy")?;
    }
    to.sync_all().context("syncing the copy")?;
    Ok(RecordedPackage {
        sha256: hex::encode(hasher.finalize()),
        len,
    })
}

/// Publish `deb` as `final_path` and record its digest in `digests`.
///
/// The package is staged in a [`super::StoreTemp`] beside `final_path` whose record is in the
/// owner directory of `data_dir` (the configured one, which outlives this install's own
/// temporary data directory and a reboot), so a publish killed part way leaves a temp that
/// the next reclaim pass of that data directory removes. Two installs that race each publish
/// a complete package and the last rename wins; the builds are not byte-identical, but each
/// is a valid build of the same inputs, and a record that names the other's bytes makes the
/// next install build.
///
/// Nothing is created unless `<assets>/kernels`, the parent of the store directory, already
/// exists: it does on a host whose assets directory is set up, and does not while that
/// directory is unmounted, where a publish would write into the mount point. The same holds
/// for a data directory that is itself such a mount point: one that exists, is empty and sits
/// on its parent's device is refused before anything is made (a data directory below an
/// unmounted mount point is not detected).
async fn publish_host_kernel_package(
    deb: &Path,
    final_path: &Path,
    data_dir: &Path,
    digests: &Path,
) -> Result<()> {
    let dir = final_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("no parent directory for {}", final_path.display()))?;
    let kernels = dir
        .parent()
        .ok_or_else(|| anyhow::anyhow!("no parent directory for {}", dir.display()))?;
    if !kernels.is_dir() {
        bail!(
            "{} does not exist, so the assets directory is not set up or not mounted; \
             mount it or run `fcvm setup`, then install again to store the package",
            kernels.display()
        );
    }
    // The temp's record goes in the data directory. An existing data directory with nothing
    // in it that sits on its parent's device is a mount point whose volume is not mounted: a
    // record made there would sit under the mount and be hidden by it. An empty directory
    // that is a mount point of its own (a fresh volume) is fine.
    if data_dir_is_unmounted(data_dir) {
        bail!(
            "{} is empty and on its parent's device, so the data directory is not set up or \
             not mounted; mount it or run `fcvm setup`, then install again to store the package",
            data_dir.display()
        );
    }
    match std::fs::create_dir(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).with_context(|| format!("creating {}", dir.display())),
    }
    let owners = crate::reclaim::owner_dir_in(data_dir)?;
    // A publish or a record write killed part way left a temp recorded here; this install
    // runs with a data directory of its own, so nothing else is sure to sweep this one.
    crate::reclaim::reclaim_abandoned_in(&owners).await;
    let temp = super::StoreTemp::new_in(&owners, final_path)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp.path())
        .with_context(|| format!("creating {}", temp.path().display()))?;
    let src = std::fs::File::open(deb).with_context(|| format!("opening {}", deb.display()))?;
    let digest = copy_hashing(src, &mut file, u64::MAX)
        .with_context(|| format!("copying {} to {}", deb.display(), temp.path().display()))?;
    drop(file);
    temp.publish(final_path, "host kernel package").await?;
    // The rename is a directory entry: syncing the file does not persist it.
    std::fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .with_context(|| format!("syncing {}", dir.display()))?;
    record_digest(digests, &owners, final_path, &digest)
}

async fn dpkg_install(deb: &Path) -> Result<()> {
    let output = Command::new("dpkg")
        .arg("-i")
        .arg(deb)
        .output()
        .await
        .context("running dpkg -i")?;
    if !output.status.success() {
        bail!(
            "dpkg -i failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

/// Where an install got its package.
#[derive(Debug, PartialEq, Eq)]
enum HostKernelSource {
    Store,
    Built,
}

/// The stored package was not used and nothing of it was unpacked, so a build can still
/// install: this host has no record of it, it differs from the record, or it is not a
/// readable archive. Any other failure of the stored install leaves dpkg's state as it is
/// and is returned, since a build would install into the same state.
#[derive(Debug)]
struct UnusableStoredPackage(String);

impl std::fmt::Display for UnusableStoredPackage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "stored host kernel package not used: {}", self.0)
    }
}

impl std::error::Error for UnusableStoredPackage {}

fn unusable(reason: impl Into<String>) -> anyhow::Error {
    UnusableStoredPackage(reason.into()).into()
}

/// A copy of a stored package that matched this host's record and reads as an archive, in a
/// sealed memfd: whoever can write the store cannot change it between the check and dpkg.
struct CheckedPackage {
    file: std::fs::File,
}

impl CheckedPackage {
    /// A path a child process can open: this process's descriptor of the memfd.
    fn path(&self) -> PathBuf {
        use std::os::fd::AsRawFd;
        PathBuf::from(format!(
            "/proc/{}/fd/{}",
            nix::unistd::getpid(),
            self.file.as_raw_fd()
        ))
    }
}

/// Copy `stored` into a sealed memfd, compare its SHA-256 with the record in `digests`, and
/// check the archive's control and payload (`dpkg-deb --info`, `dpkg-deb --fsys-tarfile`).
/// Each refusal is [`UnusableStoredPackage`].
async fn check_stored_package(stored: &Path, digests: &Path) -> Result<CheckedPackage> {
    use std::os::fd::FromRawFd;
    let recorded = match read_recorded_digest(digests, stored) {
        Ok(Some(digest)) => digest,
        Ok(None) => return Err(unusable("this host has no record of storing it")),
        Err(e) => return Err(unusable(format!("{e:#}"))),
    };
    // SAFETY: the name is a valid C string; the descriptor is owned by the File below.
    let fd = unsafe {
        libc::memfd_create(
            c"fcvm-host-kernel".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("memfd_create");
    }
    // SAFETY: memfd_create returned a new descriptor that nothing else owns.
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    // The store's writer can put anything at this name: open no symlink as its last
    // component, wait on no FIFO, and read no more than the recorded length. A directory
    // above it that the writer replaced is followed; the length and digest checks still hold.
    let src = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(stored)
            .map_err(|e| unusable(format!("opening it: {e}")))?
    };
    let meta = src
        .metadata()
        .map_err(|e| unusable(format!("reading it: {e}")))?;
    if !meta.is_file() || meta.len() != recorded.len {
        return Err(unusable(format!(
            "it is not a file of the {} bytes this host recorded when it stored it",
            recorded.len
        )));
    }
    let digest = copy_hashing(src, &mut file, recorded.len.saturating_add(1))
        .map_err(|e| unusable(format!("{e:#}")))?;
    if digest != recorded {
        return Err(unusable(format!(
            "its SHA-256 is {} ({} bytes), and this host recorded {} ({} bytes) when it stored it",
            digest.sha256, digest.len, recorded.sha256, recorded.len
        )));
    }
    let seals = libc::F_SEAL_SEAL | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE;
    // SAFETY: fcntl on a descriptor this function owns.
    if unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, seals) } != 0 {
        return Err(std::io::Error::last_os_error()).context("sealing the package copy");
    }
    let checked = CheckedPackage { file };
    for (arg, what) in [("--info", "control"), ("--fsys-tarfile", "payload")] {
        let output = Command::new("dpkg-deb")
            .arg(arg)
            .arg(checked.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .output()
            .await
            .with_context(|| format!("running dpkg-deb {arg}"))?;
        if !output.status.success() {
            return Err(unusable(format!(
                "its {what} is unreadable: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
    }
    Ok(checked)
}

/// Install the stored package from its checked copy ([`check_stored_package`]).
async fn install_stored_deb(stored: &Path, digests: &Path) -> Result<()> {
    let checked = check_stored_package(stored, digests).await?;
    dpkg_install(&checked.path()).await
}

/// Install from the stored package when there is one, else `build`. A stored package that is
/// not used ([`UnusableStoredPackage`]) is reported and the build runs, which publishes a new
/// one over it.
async fn install_stored_or_build<I, IFut, B, BFut>(
    stored: &Path,
    install_deb: I,
    build: B,
) -> Result<HostKernelSource>
where
    I: FnOnce(PathBuf) -> IFut,
    IFut: std::future::Future<Output = Result<()>>,
    B: FnOnce() -> BFut,
    BFut: std::future::Future<Output = Result<()>>,
{
    if stored.is_file() {
        println!(
            "  → Installing from the store, no build: {}",
            stored.display()
        );
        match install_deb(stored.to_path_buf()).await {
            Ok(()) => return Ok(HostKernelSource::Store),
            Err(e) if e.downcast_ref::<UnusableStoredPackage>().is_some() => warn!(
                package = %stored.display(),
                error = %e,
                "building instead"
            ),
            Err(e) => return Err(e),
        }
    }
    build().await?;
    Ok(HostKernelSource::Built)
}

/// Environment variable naming the host kernel build directory.
/// `scripts/check-host-kernel-build.sh` (run by `make install-host-kernel`)
/// picks it: a directory on the scratch disk when `/tmp` is on the root disk.
const HOST_KERNEL_BUILD_DIR_ENV: &str = "FCVM_HOST_KERNEL_BUILD_DIR";

/// The directory host kernel builds make their trees in, when nothing names one. Each install
/// builds in a tree of its own beneath it, `kernel-build-host-<sha>-<id>`.
const DEFAULT_HOST_KERNEL_BUILD_DIR: &str = "/tmp/kernel-build-host";

/// The build directory, made absolute: the build script changes into it before it changes
/// into the source directory beneath it, so a relative path would resolve twice.
fn host_kernel_build_dir_from(value: Option<std::ffi::OsString>) -> PathBuf {
    let dir = match value {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from(DEFAULT_HOST_KERNEL_BUILD_DIR),
    };
    std::path::absolute(&dir).unwrap_or(dir)
}

fn host_kernel_build_dir() -> PathBuf {
    host_kernel_build_dir_from(std::env::var_os(HOST_KERNEL_BUILD_DIR_ENV))
}

/// An existing, empty `data_dir` on the same device as its parent: a mount point with
/// nothing mounted on it.
fn data_dir_is_unmounted(data_dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let empty = std::fs::read_dir(data_dir).is_ok_and(|mut entries| entries.next().is_none());
    let dev = |path: &Path| std::fs::metadata(path).ok().map(|m| m.dev());
    let parent = data_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    is_unmounted_mount_point(empty, dev(data_dir), dev(parent))
}

/// The decision of [`data_dir_is_unmounted`]: empty, and on the device of its parent.
fn is_unmounted_mount_point(empty: bool, own_dev: Option<u64>, parent_dev: Option<u64>) -> bool {
    empty && matches!((own_dev, parent_dev), (Some(own), Some(up)) if own == up)
}

/// Remove the temps of host kernel publishes that were killed part way. A publish records
/// its temp in the configured data directory's owner records, and a publish that dies runs
/// no teardown. It runs after its package was installed, so the next install usually
/// returns at "already installed" without publishing: every install sweeps here first.
/// Nothing is swept when that data directory has no `reclaim/` (it may be an unmounted
/// mount point); a `reclaim/` that only holds other users' records gets this user's own
/// empty directory. A failure is logged, never fatal: the install does not depend on it.
async fn sweep_killed_publishes() {
    let plan = match crate::setup::rootfs::load_config(None) {
        Ok((plan, _, _)) => plan,
        Err(e) => {
            warn!(error = %e, "not sweeping killed publishes: reading the setup config failed");
            return;
        }
    };
    sweep_killed_publishes_in(&paths::configured_data_dir(&plan)).await;
}

async fn sweep_killed_publishes_in(data_dir: &Path) {
    if !data_dir.join("reclaim").is_dir() {
        return;
    }
    match crate::reclaim::owner_dir_in(data_dir) {
        Ok(owners) => {
            crate::reclaim::reclaim_abandoned_in(&owners).await;
        }
        Err(e) => {
            warn!(error = %e, data_dir = %data_dir.display(), "not sweeping killed publishes");
        }
    }
}

/// Build and install host kernel with fcvm patches.
///
/// Uses the running kernel's config as base (includes EC2/AWS modules),
/// applies fcvm patches, and builds deb packages for installation.
///
/// `boot_args` are the host kernel's parameters (`host_kernel.boot_args` in the profile,
/// e.g. "kvm-arm.mode=nested arm64.nv2"). These are added to GRUB_CMDLINE_LINUX_DEFAULT.
pub async fn install_host_kernel(profile: &KernelProfile, boot_args: Option<&str>) -> Result<()> {
    if !nix::unistd::geteuid().is_root() {
        bail!("Installing host kernel requires root privileges. Run with sudo.");
    }

    // Get host kernel config from profile
    let host_config = profile.host_kernel.as_ref().ok_or_else(|| {
        anyhow::anyhow!(
            "Profile does not have host_kernel configuration.\n\
             Add [kernel_profiles.<name>.host_kernel] section to rootfs-config.toml"
        )
    })?;

    // Find repo root for config file paths
    let repo_root = find_repo_root().ok_or_else(|| {
        anyhow::anyhow!(
            "Cannot find fcvm repository root.\n\n\
             Host kernel builds require the fcvm git repository."
        )
    })?;

    // Reclaim the trees of installs killed part way, on every path, the installed one too.
    let build_base = host_kernel_build_dir();
    crate::paths::ensure_dir(&build_base)
        .with_context(|| format!("creating {}", build_base.display()))?;
    reclaim_abandoned_build_trees(&build_base);
    // A publish killed part way runs after its package was installed, so the next install
    // usually returns below without publishing: sweep the temps it recorded first.
    sweep_killed_publishes().await;

    // Compute SHA from build inputs
    let sha = compute_host_kernel_sha(host_config, &repo_root)?;
    let kernel_version = &host_config.kernel_version;
    let localversion = format!("-fcvm-{}", sha);
    let expected_pkg = format!("linux-image-{}{}", kernel_version, localversion);

    info!(sha = %sha, package = %expected_pkg, "computed host kernel SHA");

    // Check if already installed
    let output = Command::new("dpkg")
        .args(["-l", &expected_pkg])
        .output()
        .await
        .context("checking installed packages")?;

    if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        if stdout.contains("ii ") {
            println!("  ✓ Host kernel already installed: {}", expected_pkg);
            println!();

            // Still select it for the next boot: another kernel may have been installed
            // since, and boot_args may have changed.
            let kernel_name = format!("{}{}", kernel_version, localversion);
            update_grub_config(&kernel_name, boot_args).await?;

            println!("  ⚠️  Reboot if not already running this kernel: sudo reboot");
            return Ok(());
        }
    }

    let base_config = read_host_kernel_base_config().await?;
    let (plan, _, _) = crate::setup::rootfs::load_config(None)?;
    let script_content = generate_host_kernel_build_script(host_config, &sha, &repo_root)?;
    let stored = host_kernel_store_path(
        &host_kernel_store_dir(&plan),
        &expected_pkg,
        &base_config,
        &host_kernel_recipe(&script_content, &repo_root),
    );
    let data_dir = paths::configured_data_dir(&plan);
    let digests = Path::new(HOST_KERNEL_DIGEST_DIR);
    let kernel_name = format!("{}{}", kernel_version, localversion);

    let source = install_stored_or_build(
        &stored,
        |deb| async move { install_stored_deb(&deb, digests).await },
        || async {
            println!("Building host kernel with fcvm patches...");
            println!("  SHA: {}", sha);
            println!("  This takes 15-30 minutes...");
            println!();

            let script_path =
                std::env::temp_dir().join(format!("fcvm-host-kernel-build-{}.sh", sha));
            std::fs::write(&script_path, &script_content).context("writing build script")?;
            std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))
                .context("setting script permissions")?;
            info!(script = %script_path.display(), "generated host kernel build script");

            // Stays root by design: this interactive EC2 flow pairs the build with
            // dpkg -i and update-grub, which require root anyway.
            let tree = BuildTree::for_build_in(&build_base, None, "host", &sha)?;
            let expected_pkg_ref = &expected_pkg;
            let stored_ref = &stored;
            let data_dir_ref = &data_dir;
            let result = run_host_kernel_install(
                Command::new(&script_path),
                &tree,
                |build_dir| async move {
                    let expected_pkg = expected_pkg_ref;
                    // Find the linux-image deb for THIS build (exclude dbg packages).
                    let pattern = format!("{}/{}_*.deb", build_dir.display(), expected_pkg);
                    let debs: Vec<_> = glob::glob(&pattern)
                        .context("globbing for deb files")?
                        .filter_map(|r| r.ok())
                        .filter(|p| !p.to_string_lossy().contains("-dbg"))
                        .collect();
                    let Some(deb_path) = debs.first() else {
                        bail!(
                            "No {} deb found in {} after build",
                            expected_pkg,
                            build_dir.display()
                        );
                    };
                    println!("  → Installing {}", deb_path.display());
                    dpkg_install(deb_path).await?;

                    // The store is a cache: a failed publish costs the next host a build.
                    match publish_host_kernel_package(deb_path, stored_ref, data_dir_ref, digests)
                        .await
                    {
                        Ok(()) => println!("  → Stored {}", stored_ref.display()),
                        Err(e) => {
                            warn!(error = %format!("{e:#}"), "could not store the host kernel package")
                        }
                    }
                    Ok(())
                },
            )
            .await;
            let _ = std::fs::remove_file(&script_path);
            result
        },
    )
    .await?;

    update_grub_config(&kernel_name, boot_args).await?;
    if source == HostKernelSource::Store {
        println!("  (installed from the store, not built)");
    }

    println!("  ✓ Host kernel installed: {}", expected_pkg);
    println!();
    println!("  ⚠️  Reboot required: sudo reboot");

    Ok(())
}

// ============================================================================
// Profile Firecracker Setup
// ============================================================================

/// Parse the commit selected for a Firecracker ref.
///
/// Kept separate from the command runner so ref-resolution identity can be
/// tested without mutating process-global PATH or contacting GitHub.
fn parse_firecracker_remote_commit(stdout: &str) -> Result<String> {
    let commits: Vec<&str> = stdout
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    if commits.len() != 1 {
        bail!(
            "expected exactly one firecracker ref, found {}",
            commits.len()
        );
    }
    validate_full_git_commit(commits[0], "resolved firecracker ref")?;
    Ok(commits[0].to_string())
}

/// Fetch the commit selected for a Firecracker repo/ref.
async fn fetch_remote_firecracker_commit(repo: &str, branch: &str) -> Result<String> {
    let url = format!("https://github.com/{}", repo);
    let output = tokio::process::Command::new("git")
        .args(["ls-remote", "--refs", &url, branch])
        .output()
        .await
        .context("running git ls-remote for firecracker")?;

    if !output.status.success() {
        bail!(
            "git ls-remote failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    parse_firecracker_remote_commit(&String::from_utf8_lossy(&output.stdout))
}

/// Verify that the clone used for a build has the source identity we selected.
fn verify_firecracker_checkout_commit(expected: &str, actual: &str) -> Result<()> {
    validate_full_git_commit(expected, "selected firecracker commit")?;
    validate_full_git_commit(actual, "cloned firecracker commit")?;
    if expected != actual {
        bail!(
            "cloned firecracker commit {} does not match selected commit {}",
            actual,
            expected
        );
    }
    Ok(())
}

fn validate_full_git_commit(commit: &str, source: &str) -> Result<()> {
    if commit.len() != 40
        || !commit
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        bail!(
            "{} must be a full 40-character lowercase Git commit, got {:?}",
            source,
            commit
        );
    }
    Ok(())
}

/// What a Firecracker build takes from the machine and the config besides its
/// source. Every field is part of the binary's name.
#[derive(Clone, Copy)]
struct FirecrackerBuildEnvironment<'a> {
    arch: &'a str,
    libc_tag: &'a str,
    /// Content hash of the pinned libseccomp archive the build links
    /// (`super::libseccomp::content_hash`), or empty when the config has no
    /// `[libseccomp]` section and the build links the host's library. The
    /// build script compiles the binary's seccomp policy with it.
    libseccomp: &'a str,
}

impl<'a> FirecrackerBuildEnvironment<'a> {
    /// A build on this machine's architecture.
    fn host(libc_tag: &'a str, libseccomp: &'a str) -> Self {
        Self {
            arch: std::env::consts::ARCH,
            libc_tag,
            libseccomp,
        }
    }
}

/// The libseccomp identity of `profile`'s Firecracker builds
/// ([`FirecrackerBuildEnvironment::libseccomp`]). Config loading gives every
/// profile the `[libseccomp]` pin, so setup and launch compute one value.
fn profile_libseccomp_identity(profile: &KernelProfile) -> String {
    profile
        .firecracker_libseccomp
        .as_ref()
        .map(super::libseccomp::content_hash)
        .unwrap_or_default()
}

/// Compute SHA for a profile Firecracker binary.
///
/// Repo, ref, full commit, architecture, libc, and the libseccomp the build
/// links all affect the executable; every one is part of the cache identity.
fn compute_firecracker_sha_for_fields(
    repo: &str,
    branch: &str,
    commit_hash: &str,
    build: FirecrackerBuildEnvironment<'_>,
) -> String {
    let FirecrackerBuildEnvironment {
        arch,
        libc_tag,
        libseccomp,
    } = build;
    let mut hasher = Sha256::new();
    hasher.update(b"fcvm-firecracker-cache-v3\0");
    // Length-prefix every field so shifting a byte across a field boundary
    // cannot alias another valid source/build identity.
    for field in [repo, branch, commit_hash, arch, libc_tag, libseccomp] {
        hasher.update((field.len() as u64).to_le_bytes());
        hasher.update(field.as_bytes());
    }
    let result = hasher.finalize();
    hex::encode(&result[..6]) // 12 hex chars
}

fn profile_firecracker_path_for_build(
    dir: &Path,
    profile_name: &str,
    repo: &str,
    branch: &str,
    commit_hash: &str,
    build: FirecrackerBuildEnvironment<'_>,
) -> PathBuf {
    let sha = compute_firecracker_sha_for_fields(repo, branch, commit_hash, build);
    dir.join(format!("firecracker-{profile_name}-{sha}.bin"))
}

fn firecracker_install_temp_path(bin_path: &Path, nonce: uuid::Uuid) -> PathBuf {
    let name = bin_path
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_else(|| "firecracker".into());
    bin_path.with_file_name(format!(".{name}.{nonce}.tmp"))
}

/// A checkout directory for one build of the binary installed at `bin_path`.
fn firecracker_build_dir(bin_path: &Path, nonce: uuid::Uuid) -> PathBuf {
    let stem = bin_path
        .file_stem()
        .map(|stem| stem.to_string_lossy())
        .unwrap_or_else(|| "firecracker".into());
    PathBuf::from(format!("/tmp/{stem}-build-{nonce}"))
}

/// Return a string identifying the C library (e.g. "glibc-2.39" or "musl-1.2.4").
/// Used to namespace the firecracker binary cache per build environment.
///
/// Memoised for the lifetime of the process: the host's libc cannot change while
/// fcvm runs, and several content-addressed SHAs (firecracker, pasta,
/// cloud-hypervisor) mix it in, which otherwise costs one `ldd --version` exec
/// each on the VM-launch path.
pub(crate) fn libc_version_tag() -> String {
    static TAG: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TAG.get_or_init(probe_libc_version_tag).clone()
}

fn probe_libc_version_tag() -> String {
    probe_libc_version_tag_using("ldd")
}

/// `ldd` names the program the non-glibc path asks; the glibc path never runs it.
fn probe_libc_version_tag_using(ldd: &str) -> String {
    // On glibc the running libc says its own version. `ldd` is a bash script
    // there, so asking it needs a shell, and a host where none can start would
    // hash a different tag into the pasta and Firecracker paths (#2669).
    #[cfg(target_env = "gnu")]
    {
        // SAFETY: returns a pointer to a static NUL-terminated string.
        let version = unsafe { std::ffi::CStr::from_ptr(libc::gnu_get_libc_version()) };
        if let Some(tag) = glibc_version_tag(&version.to_string_lossy()) {
            return tag;
        }
    }
    probe_libc_version_tag_with_ldd(ldd)
}

/// `libc-2.39` from the version string glibc reports ("2.39"); `None` when it
/// holds no dotted version.
#[cfg_attr(not(target_env = "gnu"), allow(dead_code))]
fn glibc_version_tag(version: &str) -> Option<String> {
    let version = version.trim();
    version.contains('.').then(|| format!("libc-{version}"))
}

/// Other libcs (musl): ask `ldd --version`. When that cannot run, the tag is
/// `libc-unknown` on purpose: the binary built for an unidentified libc is not
/// shared with any other host.
fn probe_libc_version_tag_with_ldd(ldd: &str) -> String {
    if let Ok(output) = std::process::Command::new(ldd).arg("--version").output() {
        // ldd --version prints to stdout on glibc, stderr on musl
        let text = String::from_utf8_lossy(&output.stdout);
        let text = if text.is_empty() {
            String::from_utf8_lossy(&output.stderr).to_string()
        } else {
            text.to_string()
        };
        // Extract version like "2.39" from "ldd (Ubuntu GLIBC 2.39-0ubuntu8.4) 2.39"
        for line in text.lines() {
            if let Some(ver) = line.split_whitespace().last() {
                if ver.contains('.') {
                    return format!("libc-{}", ver);
                }
            }
        }
    }
    "libc-unknown".to_string()
}

// ============================================================================
// Profile Firecracker resolution cache
// ============================================================================

/// Default freshness window for a cached firecracker resolution.
const FIRECRACKER_RESOLVE_TTL_DEFAULT_SECS: u64 = 3600;

/// Env var overriding the resolution TTL, in seconds. `0` forces a remote refresh.
const FIRECRACKER_RESOLVE_TTL_ENV: &str = "FCVM_FIRECRACKER_RESOLVE_TTL_SECS";

/// A previously completed remote resolution of a profile's firecracker binary.
///
/// Persisted under `assets_dir/firecracker/` with a profile plus full
/// repo/ref/architecture/libc/libseccomp identity so VM launches can reuse it
/// instead of paying a `git ls-remote` round trip to GitHub. Independent build
/// environments never overwrite one another's record.
///
/// Concurrency: written with a unique temp file + atomic rename, never a lock —
/// `assets_dir` can be shared across nesting levels over fuse-pipe, where
/// `flock` does not cross the VM boundary (see the cross-VM cache race notes in
/// AGENTS.md). Readers therefore always see a whole file. Two writers racing
/// resolve the *same* repo/branch, so the loser's entry is equally valid; if the
/// branch moved between them the older commit simply expires at the next TTL,
/// and `fcvm setup` rewrites the entry unconditionally.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct FirecrackerResolution {
    repo: String,
    branch: String,
    commit_hash: String,
    resolved_path: PathBuf,
    /// Unix seconds at which the `git ls-remote` that produced `commit_hash` ran.
    resolved_at_secs: u64,
}

/// Directory holding the profile firecracker binaries and their resolution cache.
fn firecracker_cache_dir() -> PathBuf {
    paths::assets_dir().join("firecracker")
}

fn firecracker_resolution_identity(
    repo: &str,
    branch: &str,
    build: FirecrackerBuildEnvironment<'_>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"fcvm-firecracker-resolution-v2\0");
    for field in [repo, branch, build.arch, build.libc_tag, build.libseccomp] {
        hasher.update((field.len() as u64).to_le_bytes());
        hasher.update(field.as_bytes());
    }
    hex::encode(hasher.finalize())
}

#[cfg(test)]
fn firecracker_resolution_path(
    dir: &Path,
    profile_name: &str,
    repo: &str,
    branch: &str,
) -> PathBuf {
    firecracker_resolution_path_for_build(
        dir,
        profile_name,
        repo,
        branch,
        FirecrackerBuildEnvironment::host(&libc_version_tag(), ""),
    )
}

fn firecracker_resolution_path_for_build(
    dir: &Path,
    profile_name: &str,
    repo: &str,
    branch: &str,
    build: FirecrackerBuildEnvironment<'_>,
) -> PathBuf {
    let identity = firecracker_resolution_identity(repo, branch, build);
    dir.join(format!("{profile_name}-{identity}.resolved.json"))
}

/// How long a cached resolution stays usable before the remote is re-queried.
fn firecracker_resolve_ttl_secs() -> u64 {
    parse_resolve_ttl(std::env::var(FIRECRACKER_RESOLVE_TTL_ENV).ok().as_deref())
}

/// Parse `FCVM_FIRECRACKER_RESOLVE_TTL_SECS`. Unset or unparsable falls back to
/// the default; `0` means "always re-query the remote".
fn parse_resolve_ttl(raw: Option<&str>) -> u64 {
    let Some(raw) = raw else {
        return FIRECRACKER_RESOLVE_TTL_DEFAULT_SECS;
    };
    raw.trim().parse::<u64>().unwrap_or_else(|_| {
        warn!(
            var = FIRECRACKER_RESOLVE_TTL_ENV,
            value = %raw,
            default = FIRECRACKER_RESOLVE_TTL_DEFAULT_SECS,
            "invalid firecracker resolve TTL, using default"
        );
        FIRECRACKER_RESOLVE_TTL_DEFAULT_SECS
    })
}

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// [`fresh_cached_firecracker_resolution_in_for_build`] for a build on this host
/// with no libseccomp pin.
#[cfg(test)]
fn fresh_cached_firecracker_resolution_in(
    dir: &Path,
    profile_name: &str,
    repo: &str,
    branch: &str,
    ttl_secs: u64,
) -> Option<PathBuf> {
    fresh_cached_firecracker_resolution_in_for_build(
        dir,
        profile_name,
        repo,
        branch,
        ttl_secs,
        FirecrackerBuildEnvironment::host(&libc_version_tag(), ""),
    )
}

/// Return the cached resolution for `profile_name` if it is usable right now:
/// same repo/branch and build environment, within the TTL, and pointing at a
/// binary that still exists.
///
/// Any parse/IO problem is a miss (the caller re-resolves), never an error:
/// a corrupt cache must not be able to block a VM launch.
fn fresh_cached_firecracker_resolution_in_for_build(
    dir: &Path,
    profile_name: &str,
    repo: &str,
    branch: &str,
    ttl_secs: u64,
    build: FirecrackerBuildEnvironment<'_>,
) -> Option<PathBuf> {
    if ttl_secs == 0 {
        return None;
    }
    let path = firecracker_resolution_path_for_build(dir, profile_name, repo, branch, build);
    let raw = std::fs::read_to_string(&path).ok()?;
    let entry: FirecrackerResolution = match serde_json::from_str(&raw) {
        Ok(e) => e,
        Err(e) => {
            warn!(path = %path.display(), error = %e, "ignoring unreadable firecracker resolution cache");
            return None;
        }
    };
    if let Err(error) = validate_full_git_commit(&entry.commit_hash, "cached firecracker commit") {
        warn!(
            path = %path.display(),
            error = %error,
            "ignoring firecracker resolution cache without a full commit identity"
        );
        return None;
    }
    if entry.repo != repo || entry.branch != branch {
        return None;
    }
    let expected_path = profile_firecracker_path_for_build(
        dir,
        profile_name,
        repo,
        branch,
        &entry.commit_hash,
        build,
    );
    if entry.resolved_path != expected_path {
        warn!(
            path = %path.display(),
            recorded_path = %entry.resolved_path.display(),
            expected_path = %expected_path.display(),
            "ignoring firecracker resolution cache for another build identity"
        );
        return None;
    }
    // A resolution stamped in the future (clock moved backwards) is treated as
    // stale rather than as infinitely fresh.
    let age = unix_now_secs().checked_sub(entry.resolved_at_secs)?;
    if age >= ttl_secs {
        return None;
    }
    if !entry.resolved_path.exists() {
        return None;
    }
    debug!(
        profile = %profile_name,
        path = %entry.resolved_path.display(),
        commit = %entry.commit_hash,
        age_secs = age,
        ttl_secs,
        "using cached firecracker resolution (no git ls-remote)"
    );
    Some(entry.resolved_path)
}

/// [`record_firecracker_resolution_in_for_build`] for a build on this host with
/// no libseccomp pin.
#[cfg(test)]
fn record_firecracker_resolution_in(
    dir: &Path,
    profile_name: &str,
    repo: &str,
    branch: &str,
    commit_hash: &str,
    resolved_path: &Path,
) {
    record_firecracker_resolution_in_for_build(
        dir,
        profile_name,
        repo,
        branch,
        commit_hash,
        resolved_path,
        FirecrackerBuildEnvironment::host(&libc_version_tag(), ""),
    );
}

/// Persist a completed remote resolution so later launches can skip the network.
///
/// Written atomically (unique temp + rename) because several fcvm processes may
/// resolve the same profile concurrently; readers then always see a whole file.
/// Only called with a `resolved_path` that exists, so the cache never advertises
/// a binary that was never built.
fn record_firecracker_resolution_in_for_build(
    dir: &Path,
    profile_name: &str,
    repo: &str,
    branch: &str,
    commit_hash: &str,
    resolved_path: &Path,
    build: FirecrackerBuildEnvironment<'_>,
) {
    let entry = FirecrackerResolution {
        repo: repo.to_string(),
        branch: branch.to_string(),
        commit_hash: commit_hash.to_string(),
        resolved_path: resolved_path.to_path_buf(),
        resolved_at_secs: unix_now_secs(),
    };
    let final_path = firecracker_resolution_path_for_build(dir, profile_name, repo, branch, build);
    if let Err(e) = write_json_atomic(&final_path, &entry) {
        // Non-fatal: the next launch just pays the ls-remote again.
        warn!(
            path = %final_path.display(),
            error = %e,
            "could not persist firecracker resolution cache"
        );
        return;
    }
    debug!(
        profile = %profile_name,
        path = %resolved_path.display(),
        commit = %commit_hash,
        "recorded firecracker resolution"
    );
}

/// [`record_firecracker_resolution_in_for_build`] against the real assets dir.
fn record_firecracker_resolution(
    profile_name: &str,
    repo: &str,
    branch: &str,
    commit_hash: &str,
    resolved_path: &Path,
    build: FirecrackerBuildEnvironment<'_>,
) {
    record_firecracker_resolution_in_for_build(
        &firecracker_cache_dir(),
        profile_name,
        repo,
        branch,
        commit_hash,
        resolved_path,
        build,
    );
}

/// Serialize `value` as JSON to `final_path` via a unique temp file + rename.
///
/// The temp name carries a uuid (not a pid — separate PID namespaces reuse
/// numbers) so concurrent writers never share a temp file, and the rename makes
/// the swap atomic for readers.
fn write_json_atomic<T: serde::Serialize>(final_path: &Path, value: &T) -> Result<()> {
    let dir = final_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("no parent directory for {}", final_path.display()))?;
    crate::paths::ensure_dir(dir).with_context(|| format!("creating {}", dir.display()))?;
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        final_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "cache".to_string()),
        uuid::Uuid::new_v4()
    ));
    let json = serde_json::to_vec_pretty(value).context("serializing cache entry")?;
    if let Err(e) = std::fs::write(&tmp, &json) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("writing {}", tmp.display()));
    }
    if let Err(e) = std::fs::rename(&tmp, final_path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("renaming into {}", final_path.display()));
    }
    super::give_store_entry_to_invoker(final_path);
    Ok(())
}

/// Locate `cargo` for source builds (firecracker, cloud-hypervisor).
///
/// `sudo fcvm setup` runs with root's PATH, which does not carry the invoking
/// user's rustup cargo, so spawning bare "cargo" dies with ENOENT (proven by
/// the Build Btrfs Kernel job: `building firecracker: No such file or
/// directory`). Resolution order: `$CARGO`, then PATH, then `.cargo/bin/cargo`
/// under `$HOME` and under the sudo invoker's home.
fn cargo_program() -> Result<PathBuf> {
    let homes = cargo_fallback_homes();
    resolve_cargo(std::env::var_os("CARGO"), std::env::var_os("PATH"), &homes).ok_or_else(|| {
        anyhow::anyhow!(
            "cargo not found: not in $CARGO, not on PATH, and no .cargo/bin/cargo under {}. \
             Building this component needs a Rust toolchain — install rustup, or when running \
             under sudo keep the invoking user's rustup install in place",
            homes
                .iter()
                .map(|h| h.display().to_string())
                .collect::<Vec<_>>()
                .join(", "),
        )
    })
}

fn cargo_fallback_homes() -> Vec<PathBuf> {
    fallback_homes_for(
        crate::setup::sudo_invoker().map(|user| user.dir.clone()),
        std::env::var_os("HOME").map(PathBuf::from),
    )
}

/// Resolve for the identity that will execute. With a sudo invoker, the build
/// child drops to that user, so only their home is a usable fallback: root's
/// $HOME (/root) is typically 0700 and a cargo found there would fail the
/// dropped child's spawn with EACCES despite the invoker's own cargo working.
fn fallback_homes_for(invoker_home: Option<PathBuf>, env_home: Option<PathBuf>) -> Vec<PathBuf> {
    match invoker_home {
        Some(home) => vec![home],
        None => env_home.into_iter().collect(),
    }
}

/// Absolutize a candidate against the caller's cwd, then require a regular
/// executable file. The build command sets current_dir(build_dir), so a
/// relative candidate must be pinned to the file that was validated — the
/// child would otherwise re-resolve it inside the cloned repo. The exec check
/// matches execvp, which skips a PATH candidate it cannot execute and keeps
/// searching.
fn absolute_executable(candidate: &Path) -> Option<PathBuf> {
    let candidate = std::path::absolute(candidate).ok()?;
    let executable = std::fs::metadata(&candidate)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false);
    executable.then_some(candidate)
}

/// The `which` crate is not used here on purpose: `which_in` implements the
/// full POSIX rule where an empty PATH entry means the working directory, and
/// this resolver frequently runs as root — it must never pick up a ./cargo
/// from whatever directory setup happens to run in. Empty entries are skipped
/// instead, and the five tests below pin the rest of the ladder.
fn resolve_cargo(
    cargo_env: Option<std::ffi::OsString>,
    path_env: Option<std::ffi::OsString>,
    homes: &[PathBuf],
) -> Option<PathBuf> {
    if let Some(cargo) = cargo_env {
        if !cargo.is_empty() {
            if let Some(cargo) = absolute_executable(&PathBuf::from(cargo)) {
                return Some(cargo);
            }
        }
    }
    if let Some(path) = path_env {
        for dir in std::env::split_paths(&path) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            if let Some(cargo) = absolute_executable(&dir.join("cargo")) {
                return Some(cargo);
            }
        }
    }
    for home in homes {
        if let Some(cargo) = absolute_executable(&home.join(".cargo/bin/cargo")) {
            return Some(cargo);
        }
    }
    None
}

/// Get the content-addressed path for profile firecracker binary.
/// Uses assets_dir/firecracker/ alongside kernels and other assets.
///
/// Returns `Ok(None)` when the profile does not configure a custom firecracker.
///
/// # Resolution contract
///
/// This runs on the **VM launch / snapshot clone hot path**, so it does NOT
/// contact the network on every call. Resolution order:
///
/// When `firecracker_commit` is set, its exact content-addressed path is
/// computed locally. Launch never contacts the network and never falls back to
/// another cached build. Setup fetches that commit by its hash and checks the
/// checkout's HEAD.
///
/// Without a commit pin, resolution order is:
///
/// 1. The profile's repo/ref/architecture/libc-specific resolution record —
///    the result of the last remote resolution for that exact build identity.
///    Used when it is younger than the TTL and still points at its exact binary.
/// 2. `git ls-remote` against the configured repo/branch, which then rewrites
///    the cache (only when the resolved binary exists).
/// 3. Offline fallback: the same exact identity's stale resolution record.
///    Errors if the remote is unreachable and that record/binary is absent.
///
/// The TTL is `FCVM_FIRECRACKER_RESOLVE_TTL_SECS` seconds (default 3600);
/// setting it to `0` forces a remote refresh on every call.
///
/// **A rebuild must never leave a launcher on a stale binary.**
/// For a profile without a pin, [`ensure_profile_firecracker`] (the
/// `fcvm setup` path, including `--build-kernels` and an explicit
/// `--kernel-profile`) always performs the remote resolution and rewrites
/// this cache with the binary it just installed. So `fcvm setup` is what
/// makes an updated fork visible, and it takes effect immediately rather than
/// after the TTL expires.
pub async fn get_profile_firecracker_path(
    profile: &KernelProfile,
    profile_name: &str,
) -> Result<Option<PathBuf>> {
    get_profile_firecracker_path_in(profile, profile_name, &firecracker_cache_dir()).await
}

async fn get_profile_firecracker_path_in(
    profile: &KernelProfile,
    profile_name: &str,
    firecracker_dir: &Path,
) -> Result<Option<PathBuf>> {
    // Only return path if profile has a custom firecracker configured
    let repo = match profile.firecracker_repo.as_deref() {
        Some(r) => r,
        None if profile.firecracker_commit.is_some() => {
            bail!("firecracker_commit requires firecracker_repo")
        }
        None => return Ok(None),
    };
    let branch = profile.firecracker_branch.as_deref().unwrap_or("main");
    let libc_tag = libc_version_tag();
    let libseccomp = profile_libseccomp_identity(profile);
    let build = FirecrackerBuildEnvironment::host(&libc_tag, &libseccomp);

    // An immutable pin makes the launch path fully offline and forbids falling
    // back to a different cached build. `fcvm setup` fetched this exact commit
    // and checked the checkout's HEAD.
    if let Some(commit_hash) = profile.firecracker_commit.as_deref() {
        validate_full_git_commit(commit_hash, "configured firecracker commit")?;
        let resolved = profile_firecracker_path_for_build(
            firecracker_dir,
            profile_name,
            repo,
            branch,
            commit_hash,
            build,
        );
        return Ok(Some(resolved));
    }

    // Fast path: reuse the last remote resolution and skip the network entirely.
    let ttl_secs = firecracker_resolve_ttl_secs();
    if let Some(cached) = fresh_cached_firecracker_resolution_in_for_build(
        firecracker_dir,
        profile_name,
        repo,
        branch,
        ttl_secs,
        build,
    ) {
        return Ok(Some(cached));
    }

    // Fetch latest commit hash to detect updates
    match fetch_remote_firecracker_commit(repo, branch).await {
        Ok(commit_hash) => {
            let resolved = profile_firecracker_path_for_build(
                firecracker_dir,
                profile_name,
                repo,
                branch,
                &commit_hash,
                build,
            );
            // Only cache resolutions that name a binary that actually exists, so
            // a not-yet-built profile keeps re-resolving (and keeps failing loudly
            // in get_firecracker_for_profile) instead of caching a dead path.
            if resolved.exists() {
                record_firecracker_resolution_in_for_build(
                    firecracker_dir,
                    profile_name,
                    repo,
                    branch,
                    &commit_hash,
                    &resolved,
                    build,
                );
            }
            Ok(Some(resolved))
        }
        Err(e) => match offline_cached_firecracker_resolution_in(
            firecracker_dir,
            profile_name,
            repo,
            branch,
            build,
        )? {
            Some(cached) => {
                warn!(
                    profile = %profile_name,
                    error = %e,
                    path = %cached.display(),
                    "could not query remote firecracker commit; using cached binary"
                );
                Ok(Some(cached))
            }
            None => Err(e.context(format!(
                "could not query remote firecracker commit for profile '{}' and no cached \
                 firecracker-{}-*.bin binary exists",
                profile_name, profile_name
            ))),
        },
    }
}

/// Find the most recently modified cached firecracker binary for a profile.
fn offline_cached_firecracker_resolution_in(
    firecracker_dir: &Path,
    profile_name: &str,
    repo: &str,
    branch: &str,
    build: FirecrackerBuildEnvironment<'_>,
) -> Result<Option<PathBuf>> {
    Ok(fresh_cached_firecracker_resolution_in_for_build(
        firecracker_dir,
        profile_name,
        repo,
        branch,
        u64::MAX,
        build,
    ))
}

/// Get the firecracker binary path for a kernel profile.
///
/// Returns the Firecracker the profile configures (firecracker_repo), and an
/// error when it configures none: PATH is never searched.
///
/// This is the canonical way to get the firecracker path for a profile.
pub async fn get_firecracker_for_profile(
    profile: &KernelProfile,
    profile_name: &str,
) -> Result<PathBuf> {
    // Check for custom firecracker from profile
    if let Some(custom_fc) = get_profile_firecracker_path(profile, profile_name).await? {
        if !custom_fc.exists() {
            bail!(
                "Custom firecracker not found at {}. Run: fcvm setup --kernel-profile {}",
                custom_fc.display(),
                profile_name
            );
        }
        return Ok(custom_fc);
    }

    bail!("no Firecracker is configured: rootfs-config.toml has no [firecracker] section and no kernel profile names a firecracker_repo; add one, or set FCVM_FIRECRACKER_BIN")
}

/// Resolve a profile's explicitly configured Firecracker, if it has one.
///
/// This seam keeps cold boot and snapshot restore on one resolution policy.
pub async fn get_configured_firecracker_for_profile(
    profile: &KernelProfile,
    profile_name: &str,
) -> Result<Option<PathBuf>> {
    if profile.firecracker_repo.is_none() && profile.firecracker_commit.is_none() {
        return Ok(None);
    }
    get_firecracker_for_profile(profile, profile_name)
        .await
        .map(Some)
        .with_context(|| format!("resolving configured Firecracker for profile '{profile_name}'"))
}

/// What setup should do after trying to resolve the remote firecracker commit.
#[derive(Debug)]
enum RemoteResolutionOutcome {
    /// The remote answered; build or reuse against this commit.
    Resolved(String),
    /// The remote did not answer, but this machine already has a recorded
    /// binary for the profile. Keep it, and say why.
    ReuseCached { path: PathBuf, error: anyhow::Error },
}

/// Decide between the freshly resolved commit and an already-built binary.
///
/// Split out from `ensure_profile_firecracker` so the degrade-on-unreachable
/// decision is testable without a network or the global assets dir.
fn resolve_or_reuse_cached(
    fetched: Result<String>,
    cached: impl FnOnce() -> Result<Option<PathBuf>>,
) -> Result<RemoteResolutionOutcome> {
    match fetched {
        Ok(commit) => Ok(RemoteResolutionOutcome::Resolved(commit)),
        Err(error) => match cached()? {
            Some(path) => Ok(RemoteResolutionOutcome::ReuseCached { path, error }),
            // Nothing cached: an unreachable remote really is fatal here,
            // because there is no binary to fall back to.
            None => Err(error),
        },
    }
}

/// Where `fcvm setup` takes a profile's Firecracker source from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FirecrackerSource {
    /// The configured commit, fetched by its hash.
    Pin,
    /// The commit `git ls-remote` resolved the branch to, cloned from the branch.
    BranchTip,
}

/// What `fcvm setup` does for a profile's Firecracker.
///
/// `record_resolution` says whether setup then records `commit` as where the
/// branch points, the record an unpinned launch reads instead of asking the
/// remote. Only a commit `git ls-remote` resolved the branch to is recorded: a
/// pin says nothing about where the branch points.
#[derive(Debug)]
enum FirecrackerSetupStep {
    /// `commit` is already built at `path`.
    Installed {
        commit: String,
        path: PathBuf,
        record_resolution: bool,
    },
    /// Build `commit` from `source` and install it at `path`.
    Build {
        commit: String,
        path: PathBuf,
        source: FirecrackerSource,
        record_resolution: bool,
    },
    /// The remote did not answer, and the branch has a binary built before.
    ReuseCached { path: PathBuf, error: anyhow::Error },
}

/// Decide what `fcvm setup` does for a profile's Firecracker.
///
/// A pinned commit that is already built is kept without the network. One that
/// is not is built, and the build fetches that commit by its hash without
/// resolving the branch. Without a pin, `remote_commit` (the `git ls-remote`
/// of the branch, passed in so tests can count the calls) picks the commit,
/// and when the remote cannot be reached the branch's recorded binary is kept.
/// `libseccomp` is the build's libseccomp identity
/// ([`FirecrackerBuildEnvironment::libseccomp`]).
async fn plan_firecracker_setup<Fut>(
    firecracker_dir: &Path,
    profile_name: &str,
    repo: &str,
    branch: &str,
    pinned_commit: Option<&str>,
    libseccomp: &str,
    remote_commit: impl FnOnce() -> Fut,
) -> Result<FirecrackerSetupStep>
where
    Fut: std::future::Future<Output = Result<String>>,
{
    let libc_tag = libc_version_tag();
    let build = FirecrackerBuildEnvironment::host(&libc_tag, libseccomp);
    let (commit, source) = match pinned_commit {
        // A pin names its binary on its own, so a built one is kept and a
        // missing one is built without asking where the branch points.
        Some(commit) => {
            validate_full_git_commit(commit, "configured firecracker commit")?;
            (commit.to_string(), FirecrackerSource::Pin)
        }
        None => {
            let fetched = remote_commit().await;
            match resolve_or_reuse_cached(fetched, || {
                offline_cached_firecracker_resolution_in(
                    firecracker_dir,
                    profile_name,
                    repo,
                    branch,
                    build,
                )
            })? {
                RemoteResolutionOutcome::Resolved(commit) => (commit, FirecrackerSource::BranchTip),
                RemoteResolutionOutcome::ReuseCached { path, error } => {
                    return Ok(FirecrackerSetupStep::ReuseCached { path, error });
                }
            }
        }
    };
    let path = profile_firecracker_path_for_build(
        firecracker_dir,
        profile_name,
        repo,
        branch,
        &commit,
        build,
    );
    let record_resolution = source == FirecrackerSource::BranchTip;
    Ok(if path.exists() {
        FirecrackerSetupStep::Installed {
            commit,
            path,
            record_resolution,
        }
    } else {
        FirecrackerSetupStep::Build {
            commit,
            path,
            source,
            record_resolution,
        }
    })
}

/// Run one git command as the sudo invoker, so the checkout is not root-owned.
async fn git_as_invoker(args: &[&str], what: &str) -> Result<()> {
    let mut cmd = Command::new("git");
    cmd.args(args);
    super::run_build_as_sudo_invoker(&mut cmd);
    let status = cmd
        .status()
        .await
        .with_context(|| format!("running git to {what}"))?;
    if !status.success() {
        bail!("git could not {what} ({status})");
    }
    Ok(())
}

/// Put the source of `commit` in `build_dir`, which must not exist yet, and
/// check that the checkout's HEAD is `commit`.
async fn checkout_firecracker_source(
    url: &str,
    branch: &str,
    commit: &str,
    source: FirecrackerSource,
    build_dir: &Path,
) -> Result<()> {
    let dir = build_dir
        .to_str()
        .context("the firecracker build directory is not UTF-8")?;
    match source {
        // GitHub serves a commit that is reachable from its refs by its hash,
        // so a pin need not be the branch tip. A remote without the commit
        // fails the fetch.
        FirecrackerSource::Pin => {
            git_as_invoker(&["init", "-q", dir], "create the firecracker checkout").await?;
            git_as_invoker(
                &[
                    "-C",
                    dir,
                    "fetch",
                    "-q",
                    "--depth=1",
                    "--no-tags",
                    url,
                    commit,
                ],
                &format!("fetch firecracker commit {commit} from {url}"),
            )
            .await?;
            git_as_invoker(
                &["-C", dir, "checkout", "-q", "--detach", "FETCH_HEAD"],
                &format!("check out firecracker commit {commit}"),
            )
            .await?;
        }
        FirecrackerSource::BranchTip => {
            git_as_invoker(
                &[
                    "clone",
                    "--depth=1",
                    "--single-branch",
                    "--no-tags",
                    "-b",
                    branch,
                    url,
                    dir,
                ],
                &format!("clone branch {branch} of {url}"),
            )
            .await?;
        }
    }

    let checkout = Command::new("git")
        .args(["-C", dir, "rev-parse", "HEAD"])
        .output()
        .await
        .context("reading cloned firecracker HEAD")?;
    if !checkout.status.success() {
        bail!(
            "git rev-parse failed: {}",
            String::from_utf8_lossy(&checkout.stderr)
        );
    }
    verify_firecracker_checkout_commit(commit, String::from_utf8_lossy(&checkout.stdout).trim())
}

/// Where Firecracker's seccompiler tells rustc to look for libseccomp, ahead of every other
/// directory (`cargo::rustc-link-search` in its build script).
const SECCOMPILER_LINK_SEARCH: &str = "/usr/local/lib";

/// A libseccomp in `dir`, which a link that searches `dir` first would take.
fn libseccomp_in(dir: &Path) -> Option<PathBuf> {
    ["libseccomp.so", "libseccomp.a"]
        .into_iter()
        .map(|name| dir.join(name))
        .find(|path| path.exists())
}

/// Why the search path fcvm adds to `build.rustflags` would not reach the libseccomp link of
/// the Firecracker checked out in `build_dir`, from its cargo configuration, if it would not:
/// - it sets rustc flags for a target (`[target.*] rustflags`), and cargo then takes those
///   in place of `build.rustflags`;
/// - it names a build target. With a target, cargo keeps `build.rustflags` from build
///   scripts, and the libseccomp link is in one.
///
/// `build.rustflags` of its own is no conflict: cargo joins that array with the one fcvm
/// passes (the v1.17.0-based pins set `-Ccodegen-units=1` there).
fn checkout_config_conflict(build_dir: &Path) -> Result<Option<&'static str>> {
    for name in [".cargo/config.toml", ".cargo/config"] {
        let path = build_dir.join(name);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
        };
        let config: toml::Value =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        let target_flags = config
            .get("target")
            .and_then(toml::Value::as_table)
            .is_some_and(|targets| targets.values().any(|t| t.get("rustflags").is_some()));
        if target_flags {
            return Ok(Some(
                "sets rustc flags for a target, which cargo takes in place of build.rustflags",
            ));
        }
        if config
            .get("build")
            .and_then(|build| build.get("target"))
            .is_some()
        {
            return Ok(Some(
                "names a build target, and with one cargo keeps build.rustflags from build \
                 scripts",
            ));
        }
    }
    Ok(None)
}

/// What cargo reads rustc flags from in the environment, each in place of `build.rustflags`,
/// and the variable that names a build target.
const CARGO_ENV_OVERRIDES: [&str; 4] = [
    "CARGO_ENCODED_RUSTFLAGS",
    "RUSTFLAGS",
    "CARGO_BUILD_RUSTFLAGS",
    "CARGO_BUILD_TARGET",
];

/// The name a dynamically linked program records for libseccomp (`DT_NEEDED`), whatever its
/// version suffix.
const SHARED_LIBSECCOMP: &[u8] = b"libseccomp.so";

/// Checks, after a Firecracker build with a libseccomp pin, that the build script cargo
/// reports for the `firecracker` package linked libseccomp statically, which is how the
/// pinned archive is linked: its store entry holds no shared library.
///
/// The build script is the program that compiles the seccomp policy into the binary. If
/// the search path fcvm passes ever stops reaching its link (cargo given a target, a
/// change in how cargo passes flags to build scripts), the link takes the host's shared
/// library, and succeeds wherever that library is new enough. The binary would then be
/// named for a libseccomp it was not built against. A build script that names a shared
/// libseccomp, or no build script to look at, fails the build.
///
/// Where the script is comes from cargo's own messages, not from its build directory's
/// layout, which Cargo 1.100 changed (`crate::cargo_layout`).
fn verify_build_script_links_libseccomp_statically(
    built: &crate::cargo_layout::Artifacts,
) -> Result<()> {
    let scripts = built.build_scripts("firecracker");
    if scripts.is_empty() {
        bail!(
            "cargo reported no build script for the firecracker package, so which \
             libseccomp the build linked cannot be checked"
        );
    }
    for script in scripts {
        let bytes =
            std::fs::read(script).with_context(|| format!("reading {}", script.display()))?;
        if bytes
            .windows(SHARED_LIBSECCOMP.len())
            .any(|window| window == SHARED_LIBSECCOMP)
        {
            bail!(
                "{} is linked against a shared libseccomp, so the Firecracker build did not \
                 link the pinned archive: the library search path fcvm passes did not reach \
                 the build script's link",
                script.display()
            );
        }
    }
    Ok(())
}

/// The cargo command that builds Firecracker in the checkout `build_dir`.
///
/// Firecracker's seccompiler links libseccomp (`-lseccomp`) into the build
/// script that compiles the binary's seccomp policy. With a `[libseccomp]` pin
/// the link takes fcvm's static archive: its directory is given to rustc as a
/// library search path, `-L native=<dir>`, which the linker searches before any
/// directory of its own. It is passed as `--config build.rustflags=[...]`,
/// which cargo joins with the `build.rustflags` of the checkout's own
/// configuration, so the checkout's flags stay.
///
/// `LIBRARY_PATH` does not do this. gcc searches an entry `DIR` of it as
/// `DIR/<multiarch>/<version>/`, `DIR/<multiarch>/` and `DIR/../lib/` ahead of
/// the system directories, and `DIR/` itself only after them
/// (`LIBRARY_PATH=/x cc -print-search-dirs`), so on a host with libseccomp-dev
/// installed the system's `libseccomp.so` was linked and the build ended in
/// `undefined reference to seccomp_export_bpf_mem`.
///
/// With a pin the build's rustc flags come from configuration alone:
/// `RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS` and `CARGO_BUILD_RUSTFLAGS` of this
/// process are not passed on, because cargo takes any of them in place of
/// `build.rustflags`, and neither is `CARGO_BUILD_TARGET`. Three cases are
/// refused before cargo runs, each of which would link another library than the
/// one the binary is named for:
/// - the pin's archive is not in `libseccomp_store` (the error names `fcvm setup`);
/// - `seccompiler_search` holds a libseccomp, which the link would take first;
/// - the checkout's cargo configuration keeps `build.rustflags` from the link
///   (`checkout_config_conflict`).
///
/// After the build, `verify_build_script_links_libseccomp_statically` checks what
/// the build script linked.
fn firecracker_build_command(
    cargo: &Path,
    build_dir: &Path,
    libseccomp: Option<&super::libseccomp::LibseccompConfig>,
    libseccomp_store: &Path,
    seccompiler_search: &Path,
) -> Result<Command> {
    fork_build_command(
        cargo,
        build_dir,
        &["-p", "firecracker"],
        libseccomp,
        libseccomp_store,
        seccompiler_search,
    )
}

/// The `seccompiler-bin` build of the same checkout, for the confined filters
/// ([`ensure_confined_seccomp`]). It links libseccomp as the Firecracker build does, so it
/// takes the same search path and the same refusals ([`firecracker_build_command`]): built
/// against a host libseccomp older than 2.6 its link ends in
/// `undefined reference to seccomp_export_bpf_mem`.
fn seccompiler_build_command(
    cargo: &Path,
    build_dir: &Path,
    libseccomp: Option<&super::libseccomp::LibseccompConfig>,
    libseccomp_store: &Path,
    seccompiler_search: &Path,
) -> Result<Command> {
    fork_build_command(
        cargo,
        build_dir,
        &["-p", "seccompiler", "--bin", "seccompiler-bin"],
        libseccomp,
        libseccomp_store,
        seccompiler_search,
    )
}

/// `cargo build --release <what>` in a checkout of the Firecracker fork, linking the pinned
/// libseccomp when there is one ([`firecracker_build_command`] says how and what is refused).
fn fork_build_command(
    cargo: &Path,
    build_dir: &Path,
    what: &[&str],
    libseccomp: Option<&super::libseccomp::LibseccompConfig>,
    libseccomp_store: &Path,
    seccompiler_search: &Path,
) -> Result<Command> {
    let mut command = Command::new(cargo);
    command
        .args(["build", "--release"])
        .args(what)
        .current_dir(build_dir);
    if let Some(config) = libseccomp {
        let dir = super::libseccomp::libseccomp_dir_in(libseccomp_store, config)
            .context("the firecracker build links the pinned libseccomp")?;
        let dir = dir
            .to_str()
            .with_context(|| format!("the libseccomp store path {} is not UTF-8", dir.display()))?;
        if let Some(other) = libseccomp_in(seccompiler_search) {
            bail!(
                "{} would be linked into the Firecracker build in place of the pinned \
                 libseccomp {}: Firecracker's build searches {} first. Remove it, or drop \
                 the [libseccomp] section to build against the host's library",
                other.display(),
                config.version,
                seccompiler_search.display()
            );
        }
        if let Some(conflict) = checkout_config_conflict(build_dir)? {
            bail!(
                "the Firecracker checkout's cargo configuration {conflict}, so the build \
                 would not link the pinned libseccomp: change how firecracker_build_command \
                 passes its search path"
            );
        }
        // A JSON array of strings is also a TOML array of basic strings: the escapes
        // serde_json writes (\", \\, \n and the like, \uXXXX) are TOML's too.
        let flags = serde_json::to_string(&["-L".to_string(), format!("native={dir}")])
            .context("encoding the libseccomp search path")?;
        command
            .arg("--config")
            .arg(format!("build.rustflags={flags}"));
        for name in CARGO_ENV_OVERRIDES {
            command.env_remove(name);
        }
    }
    Ok(command)
}

/// Ensure the firecracker binary for a kernel profile exists.
///
/// Uses content-addressed naming: firecracker-{profile}-{sha}.bin, where SHA
/// covers repo + ref + full commit + architecture + libc + the pinned
/// libseccomp. A build links that libseccomp, which is built first when the
/// store does not hold it (`super::libseccomp`).
///
/// With a configured commit pin, a built binary for it is kept without
/// contacting the remote. Otherwise setup fetches the pinned commit by its hash,
/// whether or not it is the branch tip, and refuses a checkout whose HEAD is not
/// the pin. A remote that does not have the commit fails the fetch.
///
/// Without a pin, setup always performs the remote resolution
/// (`git ls-remote`), builds the commit the branch resolves to, and rewrites
/// the launch-time resolution cache read by [`get_profile_firecracker_path`].
/// That is what makes an updated fork take effect for VM launches immediately
/// rather than after the cache TTL. `fcvm setup` is the sanctioned way to pick
/// up a new firecracker build.
/// [`ensure_confined_seccomp`], with a failure logged instead of returned: the filters
/// serve only `--confine`, whose start refuses to run without them, so a setup that cannot
/// build them (no network for the source) still sets up everything else.
async fn ensure_confined_seccomp_or_warn(
    firecracker: &Path,
    repo: &str,
    branch: &str,
    commit: &str,
    source: FirecrackerSource,
    libseccomp: Option<&super::libseccomp::LibseccompConfig>,
) {
    if let Err(error) =
        ensure_confined_seccomp(firecracker, repo, branch, commit, source, libseccomp).await
    {
        warn!(
            firecracker = %firecracker.display(),
            error = %format!("{error:#}"),
            "the confined seccomp filters were not built; --confine will refuse to start"
        );
    }
}

/// Compile the confined seccomp policy ([`crate::confine::seccomp_policy`]) in every mode
/// for the Firecracker at `firecracker`, with a `seccompiler-bin` built once from the same
/// commit. Both are content-addressed beside the binary.
///
/// Only for a build of the commit the policy was derived from
/// ([`crate::confine::policy_is_for`]). A Firecracker of another commit (the GPU, phone and
/// nested profiles) gets no filter, and a confined launch refuses a binary without one, so
/// such a build cannot run under a policy its syscalls were never checked against.
async fn ensure_confined_seccomp(
    firecracker: &Path,
    repo: &str,
    branch: &str,
    commit: &str,
    source: FirecrackerSource,
    libseccomp: Option<&super::libseccomp::LibseccompConfig>,
) -> Result<()> {
    use crate::confine::{filter_path, seccompiler_path, SeccompMode, SECCOMP_ARCH};
    if !crate::confine::policy_is_for(commit) {
        debug!(
            firecracker = %firecracker.display(),
            commit,
            "no confined seccomp filter for a Firecracker of another commit than the policy's"
        );
        return Ok(());
    }
    // A filter is rebuilt when it is absent and also when it is not the bytes whose digest
    // was recorded for it: a file that merely exists is not taken as the filter.
    let missing: Vec<(SeccompMode, PathBuf)> = SeccompMode::ALL
        .iter()
        .filter(|mode| crate::confine::verified_filter_bytes(firecracker, **mode).is_err())
        .map(|mode| (*mode, filter_path(firecracker, *mode)))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let compiler = seccompiler_path(firecracker);
    let mut lock_path = compiler.clone().into_os_string();
    lock_path.push(".lock");
    let flock = super::lock_store_dir(Path::new(&lock_path), "seccompiler build").await?;
    let result = async {
        if !compiler.exists() {
            let cargo = cargo_program()?;
            // The compiler links libseccomp as Firecracker does. A Firecracker that was
            // already built leaves this the first build to need the pinned one.
            super::libseccomp::ensure_libseccomp(libseccomp)
                .await
                .context("setting up libseccomp for the seccompiler-bin build")?;
            let build_dir = firecracker_build_dir(&compiler, uuid::Uuid::new_v4());
            let url = format!("https://github.com/{repo}");
            install_seccompiler(
                &compiler,
                &build_dir,
                |dir| async move {
                    checkout_firecracker_source(&url, branch, commit, source, &dir).await
                },
                |dir| async move {
                    let mut build = seccompiler_build_command(
                        &cargo,
                        &dir,
                        libseccomp,
                        &super::libseccomp::store_dir(),
                        Path::new(SECCOMPILER_LINK_SEARCH),
                    )?;
                    super::run_build_as_sudo_invoker(&mut build);
                    let built = crate::cargo_layout::build(&mut build).await?;
                    Ok(built
                        .executable("seccompiler", "seccompiler-bin")?
                        .to_path_buf())
                },
            )
            .await?;
        }
        // A confined launch refuses a filter in a directory its group or every user can
        // write (confine::verified_filter_bytes): the directory of this Firecracker loses
        // those bits here. A sticky directory is left as it is, and accepted.
        if let Some(store) = firecracker.parent() {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = tokio::fs::metadata(store)
                .await
                .with_context(|| format!("reading the mode of {}", store.display()))?
                .permissions()
                .mode();
            if mode & 0o022 != 0 && mode & 0o1000 == 0 {
                tokio::fs::set_permissions(store, std::fs::Permissions::from_mode(mode & !0o022))
                    .await
                    .with_context(|| {
                        format!("making {} writable by its owner only", store.display())
                    })?;
                info!(
                    path = %store.display(),
                    was = %format!("{:o}", mode & 0o7777),
                    "the Firecracker directory is now writable by its owner only"
                );
            }
        }
        let store_mode = || {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::Permissions::from_mode(crate::confine::STORE_FILE_MODE)
        };
        for (mode, path) in &missing {
            let nonce = uuid::Uuid::new_v4();
            let policy = firecracker_install_temp_path(path, nonce).with_extension("json");
            let temp = firecracker_install_temp_path(path, nonce);
            let digest_path = crate::confine::filter_digest_path(path);
            let digest_temp = firecracker_install_temp_path(&digest_path, nonce);
            tokio::fs::write(&policy, crate::confine::seccomp_policy(*mode))
                .await
                .context("writing the confined seccomp policy")?;
            // Under `sudo fcvm setup` the compiler, a binary in a store its invoker can
            // write, runs as that invoker and not as root: it is given the policy and an
            // empty output file it owns, and fcvm reads the result back.
            let staged = async {
                tokio::fs::write(&temp, b"")
                    .await
                    .context("creating the confined seccomp filter's staging file")?;
                super::give_store_entry_to_invoker(&temp);
                let mut compile = Command::new(&compiler);
                compile
                    .arg("--input-file")
                    .arg(&policy)
                    .args(["--target-arch", SECCOMP_ARCH])
                    .arg("--output-file")
                    .arg(&temp);
                super::run_build_as_sudo_invoker(&mut compile);
                let status = compile.status().await.context("running seccompiler-bin")?;
                let compiled = tokio::fs::read(&temp)
                    .await
                    .context("reading the compiled seccomp filter")?;
                anyhow::ensure!(
                    status.success() && !compiled.is_empty(),
                    "seccompiler-bin rejected the confined policy"
                );
                // The filter, then the record of its digest, each writable by its owner
                // only, whatever the umask. A crash between the two leaves a filter whose
                // record does not match: the launch refuses it and the next setup rebuilds
                // it.
                tokio::fs::set_permissions(&temp, store_mode())
                    .await
                    .context("setting the confined seccomp filter's mode")?;
                super::publish_store_entry(&temp, path, "confined seccomp filter").await?;
                tokio::fs::write(
                    &digest_temp,
                    format!("{}\n", crate::confine::filter_bytes_digest(&compiled)),
                )
                .await
                .context("writing the confined seccomp filter's digest")?;
                tokio::fs::set_permissions(&digest_temp, store_mode())
                    .await
                    .context("setting the mode of the confined seccomp filter's digest")?;
                super::publish_store_entry(
                    &digest_temp,
                    &digest_path,
                    "confined seccomp filter digest",
                )
                .await
            }
            .await;
            // Nothing staged outlives a failure.
            let _ = tokio::fs::remove_file(&policy).await;
            if staged.is_err() {
                let _ = tokio::fs::remove_file(&temp).await;
                let _ = tokio::fs::remove_file(&digest_temp).await;
            }
            staged?;
            info!(path = %path.display(), "confined seccomp filter installed");
        }
        Ok(())
    }
    .await;
    flock.unlock().map_err(|(_, err)| err)?;
    result
}

/// How long a recorded `seccompiler-bin` build failure keeps setup from building again.
const SECCOMPILER_RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// Where a failed build of the `seccompiler-bin` at `compiler` is recorded.
fn seccompiler_failure_path(compiler: &Path) -> PathBuf {
    let mut path = compiler.as_os_str().to_owned();
    path.push(".build-failed");
    path.into()
}

/// Build `seccompiler-bin` in `build_dir` and install it at `compiler`: `checkout` fetches
/// the Firecracker source into the directory and `compile` builds there and returns the
/// binary.
///
/// The directory is removed however this ends: a failed build used to leave its checkout
/// in /tmp, one per `fcvm setup`. A failed compile is recorded beside the compiler's path
/// and not tried again for [`SECCOMPILER_RETRY_AFTER`], or until the record is removed:
/// setup runs this for every Firecracker of the policy's commit whose filters are missing,
/// on hosts that never confine a VMM too, and a build that fails for the host's own
/// reasons (no libseccomp headers) fails the same way each time. A failed checkout is not
/// recorded: it leaves nothing and the network can be back at the next setup.
async fn install_seccompiler<Checkout, CheckoutFuture, Compile, CompileFuture>(
    compiler: &Path,
    build_dir: &Path,
    checkout: Checkout,
    compile: Compile,
) -> Result<()>
where
    Checkout: FnOnce(PathBuf) -> CheckoutFuture,
    CheckoutFuture: std::future::Future<Output = Result<()>>,
    Compile: FnOnce(PathBuf) -> CompileFuture,
    CompileFuture: std::future::Future<Output = Result<PathBuf>>,
{
    let failure = seccompiler_failure_path(compiler);
    if let Ok(recorded) = tokio::fs::read_to_string(&failure).await {
        // A record whose age cannot be read counts as fresh.
        let age = tokio::fs::metadata(&failure)
            .await
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .unwrap_or_default();
        if age < SECCOMPILER_RETRY_AFTER {
            bail!(
                "the seccompiler-bin build for this Firecracker failed {} minutes ago and is \
                 not tried again for {} hours ({}). A confined start is refused until it is \
                 built: fix the cause, remove {} and run fcvm setup",
                age.as_secs() / 60,
                SECCOMPILER_RETRY_AFTER.as_secs() / 3600,
                recorded.trim(),
                failure.display()
            );
        }
        let _ = tokio::fs::remove_file(&failure).await;
    }
    let temp = firecracker_install_temp_path(compiler, uuid::Uuid::new_v4());
    let mut compile_failed = false;
    let installed = async {
        checkout(build_dir.to_owned())
            .await
            .context("fetching the Firecracker source for seccompiler-bin")?;
        let built = match compile(build_dir.to_owned()).await {
            Ok(built) => built,
            Err(error) => {
                compile_failed = true;
                return Err(error.context("the seccompiler-bin build failed"));
            }
        };
        tokio::fs::copy(&built, &temp)
            .await
            .context("installing seccompiler-bin")?;
        super::publish_store_entry(&temp, compiler, "seccompiler-bin").await
    }
    .await;
    let _ = tokio::fs::remove_dir_all(build_dir).await;
    if let Err(error) = &installed {
        let _ = tokio::fs::remove_file(&temp).await;
        if compile_failed {
            match tokio::fs::write(&failure, format!("{error:#}\n")).await {
                Ok(()) => super::give_store_entry_to_invoker(&failure),
                Err(write) => warn!(
                    path = %failure.display(),
                    error = %write,
                    "could not record the failed seccompiler-bin build; the next fcvm setup \
                     tries it again"
                ),
            }
        }
    }
    installed
}

pub async fn ensure_profile_firecracker(
    profile: &KernelProfile,
    profile_name: &str,
) -> Result<Option<PathBuf>> {
    ensure_profile_firecracker_from(profile, profile_name, true).await
}

/// [`ensure_profile_firecracker`], taking a published build recorded in `[vmm_artifacts]`
/// when `published` is true, and always building from source when it is false (the build
/// `vmm.yml` publishes must not be a download of an earlier publish).
pub async fn ensure_profile_firecracker_from(
    profile: &KernelProfile,
    profile_name: &str,
    published: bool,
) -> Result<Option<PathBuf>> {
    // Check if profile needs custom firecracker
    let repo = match profile.firecracker_repo.as_deref() {
        Some(r) => r,
        None if profile.firecracker_commit.is_some() => {
            bail!("firecracker_commit requires firecracker_repo")
        }
        None => return Ok(None), // No custom firecracker needed
    };

    let branch = profile.firecracker_branch.as_deref().unwrap_or("main");

    // A transient failure to reach the remote is not a reason to fail setup
    // when this machine has already built and recorded a binary for this
    // profile: setup exists to make the assets present, and they are.
    // `get_firecracker_for_profile` has always degraded this way; the ensure
    // path failing hard on the same blip took a CI job down with every asset
    // already on disk (all 764 unit tests had passed; `git ls-remote` then
    // could not reach GitHub).
    let firecracker_dir = paths::assets_dir().join("firecracker");
    let libc_tag = libc_version_tag();
    let libseccomp_identity = profile_libseccomp_identity(profile);
    let build = FirecrackerBuildEnvironment::host(&libc_tag, &libseccomp_identity);
    let step = plan_firecracker_setup(
        &firecracker_dir,
        profile_name,
        repo,
        branch,
        profile.firecracker_commit.as_deref(),
        &libseccomp_identity,
        || fetch_remote_firecracker_commit(repo, branch),
    )
    .await?;
    let (commit_hash, bin_path, source, record_resolution) = match step {
        FirecrackerSetupStep::Installed {
            commit,
            path,
            record_resolution,
        } => {
            info!(
                path = %path.display(),
                profile = %profile_name,
                commit = %commit,
                "firecracker binary exists"
            );
            if record_resolution {
                record_firecracker_resolution(profile_name, repo, branch, &commit, &path, build);
            }
            let source = if profile.firecracker_commit.is_some() {
                FirecrackerSource::Pin
            } else {
                FirecrackerSource::BranchTip
            };
            ensure_confined_seccomp_or_warn(
                &path,
                repo,
                branch,
                &commit,
                source,
                profile.firecracker_libseccomp.as_ref(),
            )
            .await;
            return Ok(Some(path));
        }
        FirecrackerSetupStep::ReuseCached { path, error } => {
            warn!(
                profile = %profile_name,
                %error,
                path = %path.display(),
                "could not query remote firecracker commit; keeping the cached binary"
            );
            // No filter work here: the commit this cached binary was built from is the
            // thing that could not be read, and the filter is only for the policy's commit.
            return Ok(Some(path));
        }
        FirecrackerSetupStep::Build {
            commit,
            path,
            source,
            record_resolution,
        } => (commit, path, source, record_resolution),
    };

    // A published build of exactly this binary (same name, so same pin, architecture,
    // libc and libseccomp), checked against its recorded digest, instead of the build.
    let libseccomp = profile.firecracker_libseccomp.as_ref();
    let bin_name = bin_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_string();
    if published && profile.vmm_artifacts.find(&bin_name).is_some() {
        let mut lock_path = bin_path.clone().into_os_string();
        lock_path.push(".lock");
        let flock = super::lock_store_dir(Path::new(&lock_path), "firecracker install").await?;
        let installed = if bin_path.exists() {
            Ok(true)
        } else {
            super::vmm_artifacts::install(
                &profile.vmm_artifacts,
                &bin_path,
                super::ARCHIVE_RETRY_DELAY,
                |_| Ok(()),
            )
            .await
        };
        flock.unlock().map_err(|(_, err)| err)?;
        match installed {
            Ok(true) => {
                println!(
                    "  ✓ Firecracker ready (published build, SHA-256 checked): {}",
                    bin_path.display()
                );
                if record_resolution {
                    record_firecracker_resolution(
                        profile_name,
                        repo,
                        branch,
                        &commit_hash,
                        &bin_path,
                        build,
                    );
                }
                ensure_confined_seccomp_or_warn(
                    &bin_path,
                    repo,
                    branch,
                    &commit_hash,
                    source,
                    libseccomp,
                )
                .await;
                return Ok(Some(bin_path));
            }
            Ok(false) => {}
            Err(error) => {
                warn!(name = %bin_name, error = %format!("{error:#}"), "the published firecracker build was not installed; building it");
                println!("  → The published build of {bin_name} was not installed ({error:#}); building it");
            }
        }
    }

    // Resolve the build toolchain before creating anything: a missing cargo
    // must not cost a network clone or leave a fresh dir/lock behind.
    let cargo = cargo_program()?;

    // The libseccomp the build links, built here when `fcvm setup` has not
    // already made it its own step. Before the lock and the clone: a host
    // without what the archive's build needs fails in seconds.
    super::libseccomp::ensure_libseccomp(libseccomp)
        .await
        .context("setting up libseccomp for the firecracker build")?;

    // Create directory and acquire lock
    let mut lock_path = bin_path.clone().into_os_string();
    lock_path.push(".lock");
    let flock = super::lock_store_dir(Path::new(&lock_path), "firecracker build").await?;

    // Double-check after lock (another process may have built it)
    if bin_path.exists() {
        debug!(path = %bin_path.display(), "firecracker exists (built by another process)");
        flock.unlock().map_err(|(_, err)| err)?;
        if record_resolution {
            record_firecracker_resolution(
                profile_name,
                repo,
                branch,
                &commit_hash,
                &bin_path,
                build,
            );
        }
        // The other process may not have reached the filters, or may be an fcvm from
        // before they existed.
        ensure_confined_seccomp_or_warn(&bin_path, repo, branch, &commit_hash, source, libseccomp)
            .await;
        return Ok(Some(bin_path));
    }

    println!(
        "  → Building firecracker from {} (branch: {}, commit: {})...",
        repo, branch, commit_hash
    );
    println!("    This may take 5-10 minutes...");

    // Build in a per-invocation temp directory. The flock above may live on a
    // fuse-pipe shared assets directory, where separate guest kernels do not
    // share flock state; unique paths keep those builders from deleting or
    // compiling inside one another's checkout.
    let build_dir = firecracker_build_dir(&bin_path, uuid::Uuid::new_v4());

    // Clean up old build
    if build_dir.exists() {
        tokio::fs::remove_dir_all(&build_dir)
            .await
            .context("removing old firecracker build directory")?;
    }

    let clone_url = format!("https://github.com/{}", repo);
    if let Err(error) =
        checkout_firecracker_source(&clone_url, branch, &commit_hash, source, &build_dir).await
    {
        flock.unlock().map_err(|(_, err)| err)?;
        return Err(error);
    }

    // Build firecracker
    let mut build_cmd = match firecracker_build_command(
        &cargo,
        &build_dir,
        libseccomp,
        &super::libseccomp::store_dir(),
        Path::new(SECCOMPILER_LINK_SEARCH),
    ) {
        Ok(cmd) => cmd,
        Err(error) => {
            flock.unlock().map_err(|(_, err)| err)?;
            return Err(error);
        }
    };
    super::run_build_as_sudo_invoker(&mut build_cmd);
    let built = match crate::cargo_layout::build(&mut build_cmd)
        .await
        .context("building firecracker")
    {
        Ok(built) => built,
        Err(error) => {
            flock.unlock().map_err(|(_, err)| err)?;
            return Err(error);
        }
    };
    let binary = match built.executable("firecracker", "firecracker") {
        Ok(binary) => binary.to_path_buf(),
        Err(error) => {
            flock.unlock().map_err(|(_, err)| err)?;
            return Err(error);
        }
    };

    if libseccomp.is_some() {
        if let Err(error) = verify_build_script_links_libseccomp_statically(&built) {
            flock.unlock().map_err(|(_, err)| err)?;
            return Err(error);
        }
    }

    // Copy to a temp name in the same directory, then atomically rename onto the
    // content-addressed path. An interrupted or failed copy (kill, ENOSPC) must
    // never leave a partial binary that later runs treat as valid.
    let temp_path = firecracker_install_temp_path(&bin_path, uuid::Uuid::new_v4());
    let _ = tokio::fs::remove_file(&temp_path).await;
    if let Err(e) = tokio::fs::copy(&binary, &temp_path).await {
        let _ = tokio::fs::remove_file(&temp_path).await;
        let _ = flock.unlock();
        return Err(e).context("installing firecracker binary");
    }
    if let Err(e) = super::publish_store_entry(&temp_path, &bin_path, "firecracker binary").await {
        let _ = tokio::fs::remove_file(&temp_path).await;
        let _ = flock.unlock();
        return Err(e);
    }

    // Clean up the build tree on success (failures keep it for debugging)
    let _ = tokio::fs::remove_dir_all(&build_dir).await;

    flock.unlock().map_err(|(_, err)| err)?;

    info!(
        path = %bin_path.display(),
        profile = %profile_name,
        commit = %commit_hash,
        "firecracker binary installed"
    );
    println!("  ✓ Firecracker ready: {}", bin_path.display());

    if record_resolution {
        record_firecracker_resolution(profile_name, repo, branch, &commit_hash, &bin_path, build);
    }
    ensure_confined_seccomp_or_warn(&bin_path, repo, branch, &commit_hash, source, libseccomp)
        .await;

    Ok(Some(bin_path))
}

// ============================================================================
// Cloud Hypervisor Setup (#632)
// ============================================================================
//
// Cloud Hypervisor is an OPTIONAL VMM backend (`--hypervisor cloud-hypervisor`).
// Unlike firecracker, which is per kernel profile, it is one global binary built
// from the `[cloud_hypervisor]` config (repo + commit) by
// `fcvm setup --cloud-hypervisor`. The binary's name is a hash of the repo, the
// commit, the architecture, the libc and the Rust toolchain, so `find_cloud_hypervisor()`
// computes the name of the configured build and runs that file or nothing.

/// Content-addressed name of the Cloud Hypervisor build of `commit` from `repo`.
///
/// Includes the target architecture and libc version: the built binary is an
/// arch-specific, dynamically-linked ELF, so an assets_dir copied or shared between
/// an x86_64 and an aarch64 builder must not resolve the same name (the second
/// arch would see a cache hit and run an `Exec format error` binary).
///
/// Includes the Rust toolchain the build uses (fcvm's own pin, [`pinned_rust_toolchain`]):
/// the Cloud Hypervisor tree pins none, so moving fcvm's toolchain changes the bytes of the
/// same commit. Without it, vmm.yml rebuilt a published name with another compiler, found
/// the release holding other bytes, and stopped before publishing anything after it.
fn cloud_hypervisor_file_name(
    repo: &str,
    commit: &str,
    arch: &str,
    libc_tag: &str,
    toolchain: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(repo.as_bytes());
    hasher.update(commit.as_bytes());
    hasher.update(arch.as_bytes());
    hasher.update(libc_tag.as_bytes());
    hasher.update(b"\0toolchain\0");
    hasher.update(toolchain.as_bytes());
    let result = hasher.finalize();
    format!("cloud-hypervisor-{}.bin", hex::encode(&result[..6]))
}

/// Where the build of the configured Cloud Hypervisor commit lives in the store
/// directory `store`, whether or not it has been built.
pub(crate) fn cloud_hypervisor_path_in(
    store: &Path,
    config: &super::rootfs::CloudHypervisorConfig,
) -> Result<PathBuf> {
    validate_full_git_commit(&config.commit, "configured cloud-hypervisor commit")?;
    Ok(store.join(cloud_hypervisor_file_name(
        &config.repo,
        &config.commit,
        std::env::consts::ARCH,
        &libc_version_tag(),
        &pinned_rust_toolchain()?,
    )))
}

/// The store directory `fcvm setup --cloud-hypervisor` installs into.
pub(crate) fn cloud_hypervisor_store_dir() -> PathBuf {
    paths::assets_dir().join("cloud-hypervisor")
}

/// The store directory of the config `plan`: where a setup run with that config installs,
/// whatever paths this process started with ([`paths::configured_assets_dir`]).
pub(crate) fn cloud_hypervisor_store_of(plan: &crate::setup::rootfs::Plan) -> PathBuf {
    paths::configured_assets_dir(plan).join("cloud-hypervisor")
}

/// The Rust toolchain this fcvm is built with: the `channel` of its `rust-toolchain.toml`.
fn pinned_rust_toolchain() -> Result<String> {
    let file: toml::Value = toml::from_str(include_str!("../../rust-toolchain.toml"))
        .context("parsing fcvm's rust-toolchain.toml")?;
    file.get("toolchain")
        .and_then(|toolchain| toolchain.get("channel"))
        .and_then(|channel| channel.as_str())
        .map(str::to_string)
        .context("fcvm's rust-toolchain.toml names no toolchain channel")
}

/// Check that what a Cloud Hypervisor build prints for `--version` names `commit`: the
/// `git describe` form `v55.0-117-g4969a51a3d3f`, with the twelve digits the build is given
/// (`core.abbrev`). A commit that is itself a release tag prints the bare tag and is refused
/// here: nothing pins one today, and its version string would say nothing about the commit.
fn cloud_hypervisor_version_names(version: &str, commit: &str) -> Result<()> {
    let wanted = format!("-g{}", &commit[..12]);
    if !version.trim().ends_with(&wanted) {
        bail!(
            "the cloud-hypervisor built from commit {commit} prints {:?} for --version, which \
             does not end in {wanted}: its build did not get the commit from git describe, so \
             the binary is not installed",
            version.trim()
        );
    }
    Ok(())
}

/// Put the source of `commit` in `build_dir`, which must not exist yet, and
/// check that the checkout's HEAD is `commit`.
///
/// The clone carries the history and tags without file contents
/// (`--filter=blob:none`), because Cloud Hypervisor's build names its version
/// with `git describe` (`v55.0-117-g4969a51a3d3f`), which needs both. A commit no
/// branch or tag of the clone reaches is fetched by its hash, which GitHub
/// serves while any of its refs reaches it.
async fn checkout_cloud_hypervisor_source(url: &str, commit: &str, build_dir: &Path) -> Result<()> {
    let dir = build_dir
        .to_str()
        .context("the cloud-hypervisor build directory is not UTF-8")?;
    git_as_invoker(
        &[
            "clone",
            "-q",
            "--filter=blob:none",
            "--no-checkout",
            url,
            dir,
        ],
        &format!("clone {url}"),
    )
    .await?;
    let have = Command::new("git")
        .args(["-C", dir, "cat-file", "-e", &format!("{commit}^{{commit}}")])
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .context("looking for the cloud-hypervisor commit in the clone")?;
    if !have.success() {
        git_as_invoker(
            &[
                "-C",
                dir,
                "fetch",
                "-q",
                "--filter=blob:none",
                "origin",
                commit,
            ],
            &format!("fetch cloud-hypervisor commit {commit} from {url}"),
        )
        .await?;
    }
    git_as_invoker(
        &["-C", dir, "checkout", "-q", "--detach", commit],
        &format!("check out cloud-hypervisor commit {commit}"),
    )
    .await?;

    let checkout = Command::new("git")
        .args(["-C", dir, "rev-parse", "HEAD"])
        .output()
        .await
        .context("reading cloned cloud-hypervisor HEAD")?;
    if !checkout.status.success() {
        bail!(
            "git rev-parse failed: {}",
            String::from_utf8_lossy(&checkout.stderr)
        );
    }
    let head = String::from_utf8_lossy(&checkout.stdout);
    let head = head.trim();
    if head != commit {
        bail!("cloned cloud-hypervisor commit {head} does not match configured commit {commit}");
    }
    Ok(())
}

/// Ensure the Cloud Hypervisor build of the configured commit exists, building
/// it if missing.
///
/// A binary already built for the commit is kept without contacting the remote.
/// Otherwise setup clones the repository, checks out the commit by its hash and
/// refuses a checkout whose HEAD is anything else, so the installed file is
/// always the build of the commit its name was computed from.
///
/// With `published`, a build recorded in `[vmm_artifacts]` is installed instead of built;
/// without it the binary is always built from source (`fcvm setup --vmm-artifacts`).
pub async fn ensure_cloud_hypervisor(
    config: &super::rootfs::CloudHypervisorConfig,
    published: bool,
) -> Result<PathBuf> {
    let ch_dir = cloud_hypervisor_store_dir();
    let bin_path = cloud_hypervisor_path_in(&ch_dir, config)?;
    let (repo, commit) = (config.repo.as_str(), config.commit.as_str());

    // Already exists — use it
    if bin_path.exists() {
        info!(
            path = %bin_path.display(),
            commit = %commit,
            "cloud-hypervisor binary exists"
        );
        return Ok(bin_path);
    }

    // Acquire per-filename lock so concurrent setups don't collide
    let mut lock_name = bin_path
        .file_name()
        .context("the cloud-hypervisor binary path has no file name")?
        .to_os_string();
    lock_name.push(".lock");
    let flock = super::lock_store_dir(&ch_dir.join(lock_name), "cloud-hypervisor build").await?;

    // Double-check after lock (another process may have built it)
    if bin_path.exists() {
        debug!(path = %bin_path.display(), "cloud-hypervisor exists (built by another process)");
        flock.unlock().map_err(|(_, err)| err)?;
        return Ok(bin_path);
    }

    // A published build of exactly this binary, checked against its recorded digest and,
    // as a local build is, against the commit its version names.
    if published {
        let installed = super::vmm_artifacts::install(
            &config.artifacts,
            &bin_path,
            super::ARCHIVE_RETRY_DELAY,
            |path| {
                crate::version_cache::version_output(path)
                    .context("running the published cloud-hypervisor --version")
                    .and_then(|version| cloud_hypervisor_version_names(&version, commit))
            },
        )
        .await;
        match installed {
            Ok(true) => {
                flock.unlock().map_err(|(_, err)| err)?;
                println!(
                    "  ✓ Cloud Hypervisor ready (published build, SHA-256 checked): {}",
                    bin_path.display()
                );
                return Ok(bin_path);
            }
            Ok(false) => {}
            Err(error) => {
                warn!(path = %bin_path.display(), error = %format!("{error:#}"), "the published cloud-hypervisor build was not installed; building it");
                println!("  → The published Cloud Hypervisor build was not installed ({error:#}); building it");
            }
        }
    }

    // Resolve the build toolchain before the clone, and after the published install: a host
    // without cargo installs a published build, and a missing cargo must not cost a network
    // clone. The build uses the toolchain this fcvm is built with: the Cloud Hypervisor tree
    // names none, so it would otherwise build with whichever default the host's rustup has
    // (and fail where it has none).
    let toolchain = cargo_program().and_then(|cargo| Ok((cargo, pinned_rust_toolchain()?)));
    let (cargo, toolchain) = match toolchain {
        Ok(found) => found,
        Err(error) => {
            flock.unlock().map_err(|(_, err)| err)?;
            return Err(error);
        }
    };

    println!("  → Building cloud-hypervisor from {repo} (commit: {commit})...");
    println!("    This may take 5-10 minutes...");

    // Build in a UNIQUE temp directory. The flock above is per assets_dir/<filename>,
    // so two setups with DIFFERENT assets_dirs (e.g. a custom --config) take different
    // locks for the same commit; a build dir keyed only on the commit would let one
    // delete the other's checkout mid-build. A per-invocation uuid removes that overlap
    // (uuid, not pid — separate PID namespaces reuse numbers; see the cross-VM cache
    // race lesson).
    let build_dir = PathBuf::from(format!(
        "/tmp/cloud-hypervisor-build-{}-{}",
        &commit[..12],
        uuid::Uuid::new_v4()
    ));

    let clone_url = format!("https://github.com/{repo}");
    if let Err(error) = checkout_cloud_hypervisor_source(&clone_url, commit, &build_dir).await {
        let _ = tokio::fs::remove_dir_all(&build_dir).await;
        flock.unlock().map_err(|(_, err)| err)?;
        return Err(error);
    }

    // Build cloud-hypervisor. `--locked` builds the dependency versions the commit's
    // Cargo.lock names or fails.
    // The build names its version with `git describe`, whose abbreviated hash grows with
    // the repository. A snapshot restores only on a build that prints the version it
    // recorded, so the length is fixed: two builds of one commit print the same.
    let mut build_cmd = Command::new(&cargo);
    build_cmd
        .args([
            "build",
            "--release",
            "--locked",
            "--bin",
            "cloud-hypervisor",
        ])
        .env("RUSTUP_TOOLCHAIN", &toolchain)
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "core.abbrev")
        .env("GIT_CONFIG_VALUE_0", "12")
        .current_dir(&build_dir);
    super::run_build_as_sudo_invoker(&mut build_cmd);
    let status = build_cmd
        .status()
        .await
        .context("building cloud-hypervisor")?;

    if !status.success() {
        flock.unlock().map_err(|(_, err)| err)?;
        bail!("cloud-hypervisor build failed");
    }

    let binary = build_dir.join("target/release/cloud-hypervisor");
    if !binary.exists() {
        flock.unlock().map_err(|(_, err)| err)?;
        bail!("cloud-hypervisor binary not found at {}", binary.display());
    }
    // A snapshot restores only on a build that prints the version it recorded, so a build
    // whose version does not name its commit is not installed: Cloud Hypervisor's build
    // falls back to the bare crate version when `git describe` fails, and every pin past
    // one release would then print the same string.
    // The probe every launch uses for this binary (`find_cloud_hypervisor`).
    let named = crate::version_cache::version_output(&binary)
        .context("running the built cloud-hypervisor --version")
        .and_then(|version| cloud_hypervisor_version_names(&version, commit));
    if let Err(error) = named {
        flock.unlock().map_err(|(_, err)| err)?;
        return Err(error);
    }

    // Copy to a temp name in the same directory, then atomically rename onto the
    // content-addressed path. An interrupted copy (kill, ENOSPC) must never leave
    // a partial binary that later runs treat as valid.
    let temp = super::StoreTemp::new(&bin_path)?;
    if let Err(e) = tokio::fs::copy(&binary, temp.path()).await {
        let _ = flock.unlock();
        return Err(e).context("installing cloud-hypervisor binary");
    }
    if let Err(e) = temp.publish(&bin_path, "cloud-hypervisor binary").await {
        let _ = flock.unlock();
        return Err(e);
    }

    // Clean up the build tree on success (failures keep it for debugging)
    let _ = tokio::fs::remove_dir_all(&build_dir).await;

    flock.unlock().map_err(|(_, err)| err)?;

    info!(
        path = %bin_path.display(),
        commit = %commit,
        "cloud-hypervisor binary installed"
    );
    println!("  ✓ Cloud Hypervisor ready: {}", bin_path.display());

    Ok(bin_path)
}

async fn update_grub_config(kernel_name: &str, boot_args: Option<&str>) -> Result<()> {
    update_grub_config_at(
        Path::new("/etc/default/grub"),
        Path::new("/etc/default/grub.d"),
        "update-grub",
        kernel_name,
        boot_args,
    )
    .await
}

/// Select `kernel_name` for the next boot: write GRUB_DEFAULT and the boot args, then
/// regenerate grub.cfg with `update_grub`. Without the last step the edit to
/// /etc/default/grub does nothing, and the next boot starts whichever kernel was
/// installed last.
async fn update_grub_config_at(
    grub_default: &Path,
    grub_d: &Path,
    update_grub: &str,
    kernel_name: &str,
    boot_args: Option<&str>,
) -> Result<()> {
    if !grub_default.exists() {
        bail!("/etc/default/grub not found");
    }

    // Cloud images have /etc/default/grub.d/50-cloudimg-settings.cfg that overrides
    // GRUB_CMDLINE_LINUX_DEFAULT. We need to use a higher-numbered file to override it.
    if grub_d.exists() {
        if let Some(args) = boot_args {
            let fcvm_cfg = grub_d.join("99-fcvm.cfg");
            let content = format!(
                "# fcvm kernel boot parameters\n\
                 # Overrides cloud-image defaults for nested virtualization\n\
                 GRUB_CMDLINE_LINUX_DEFAULT=\"$GRUB_CMDLINE_LINUX_DEFAULT {}\"\n",
                args
            );
            tokio::fs::write(&fcvm_cfg, &content)
                .await
                .context("writing /etc/default/grub.d/99-fcvm.cfg")?;
            println!("  → Created {} with boot args", fcvm_cfg.display());
        }
    }

    // Also update /etc/default/grub for GRUB_DEFAULT (kernel selection)
    let content = tokio::fs::read_to_string(grub_default)
        .await
        .context("reading /etc/default/grub")?;

    let mut modified = false;
    let mut new_lines = Vec::new();

    for line in content.lines() {
        if line.starts_with("GRUB_DEFAULT=") {
            let new_default = format!(
                "GRUB_DEFAULT=\"Advanced options for Ubuntu>Ubuntu, with Linux {}\"",
                kernel_name
            );
            new_lines.push(new_default);
            modified = true;
            println!("  → Set GRUB_DEFAULT to {}", kernel_name);
        } else {
            new_lines.push(line.to_string());
        }
    }

    if modified {
        let backup = grub_default.with_extension("grub.bak");
        tokio::fs::copy(grub_default, &backup).await?;

        let new_content = new_lines.join("\n") + "\n";
        tokio::fs::write(grub_default, new_content).await?;

        info!(backup = %backup.display(), "GRUB config updated");
    }

    println!("  → Running update-grub...");
    let output = Command::new(update_grub)
        .output()
        .await
        .context("running update-grub")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        warn!(stderr = %stderr, "update-grub had warnings");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    /// #2669: the tag must not depend on starting `ldd` (a bash script on glibc).
    #[cfg(target_env = "gnu")]
    #[test]
    fn libc_tag_on_glibc_is_read_in_process_not_from_ldd() {
        let from_ldd = probe_libc_version_tag_with_ldd("ldd");
        assert!(from_ldd.starts_with("libc-2."), "ldd tag: {from_ldd}");
        assert_eq!(
            probe_libc_version_tag_using("/nonexistent/ldd"),
            from_ldd,
            "tag with no runnable ldd must equal what `ldd --version` reports"
        );
    }

    #[test]
    fn libc_tag_falls_back_to_unknown_only_when_ldd_cannot_run() {
        assert_eq!(
            probe_libc_version_tag_with_ldd("/nonexistent/ldd"),
            "libc-unknown"
        );
        assert_eq!(glibc_version_tag("2.39").as_deref(), Some("libc-2.39"));
        assert_eq!(glibc_version_tag(""), None);
    }

    use super::*;

    /// A binary run from outside its checkout finds the checkout `make build` recorded beside
    /// it, also when `target/` is a symlink out of the checkout. The current directory's
    /// checkout comes first, and a record of a checkout that is gone names nothing.
    #[test]
    fn a_binary_finds_the_checkout_recorded_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let checkout = |name: &str| {
            let root = dir.path().join(name);
            std::fs::create_dir_all(root.join("src")).unwrap();
            std::fs::write(root.join("Cargo.toml"), "").unwrap();
            std::fs::write(root.join("rootfs-config.toml"), "").unwrap();
            root
        };
        let (built, current) = (checkout("built"), checkout("current"));
        let elsewhere = dir.path().join("elsewhere");
        let exe = dir.path().join("targets/release/fcvm");
        let record = crate::setup::rootfs::build_checkout_path_beside(&exe).unwrap();
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        assert_eq!(find_repo_root_from(&elsewhere, Some(&exe)), None);

        crate::setup::rootfs::record_checkout(&record, &built.join("src")).unwrap();
        assert_eq!(
            find_repo_root_from(&elsewhere, Some(&exe)),
            Some(built.clone())
        );
        assert_eq!(
            find_repo_root_from(&current.join("src"), Some(&exe)),
            Some(current)
        );

        std::fs::remove_file(built.join("Cargo.toml")).unwrap();
        assert_eq!(find_repo_root_from(&elsewhere, Some(&exe)), None);

        crate::setup::rootfs::record_checkout(&record, &elsewhere).unwrap();
        assert!(
            !record.exists(),
            "a build outside a checkout kept an old record"
        );
    }

    /// A Firecracker of another commit than the confined policy's gets no filter: nothing
    /// is built or written beside it, so a confined launch finds no filter and refuses it.
    /// Setup used to compile the default build's policy beside every profile's Firecracker,
    /// so `snapshot run --confine --firecracker-bin` could run the nested or a GPU build
    /// under a policy its syscalls were never checked against. On x86_64 the nested
    /// build's vCPU threads make an ioctl the policy does not list, which stops the VMM.
    /// `fcvm setup` records each compiled filter's digest and rebuilds a filter that is
    /// not the recorded bytes: a file that only exists under the filter's name is not
    /// skipped. A compile that fails leaves nothing staged behind.
    #[tokio::test]
    async fn setup_rebuilds_a_filter_that_is_not_the_recorded_bytes() {
        use crate::confine::{
            filter_digest_path, filter_path, seccompiler_path, verified_filter_bytes, SeccompMode,
        };
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        // The directory starts writable by its group, as a umask of 002 makes one, and
        // every file is created under that umask (nextest runs each test in a process of
        // its own, so the umask is this test's alone).
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o775)).unwrap();
        // SAFETY: umask takes a mode and cannot fail.
        unsafe { libc::umask(0o002) };
        let firecracker = dir.path().join("firecracker-default-0123456789ab.bin");
        std::fs::write(&firecracker, b"").unwrap();
        // A stand-in compiler: its output is its input, so each mode's filter differs.
        let compiler = seccompiler_path(&firecracker);
        let write_compiler = |body: &str| {
            std::fs::write(&compiler, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&compiler, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        write_compiler(
            "while [ $# -gt 0 ]; do case \"$1\" in --input-file) in=\"$2\";; \
             --output-file) out=\"$2\";; esac; shift; done; cat \"$in\" > \"$out\"",
        );
        let setup = || {
            ensure_confined_seccomp(
                &firecracker,
                "example/firecracker",
                "example-branch",
                crate::confine::CONFINED_FIRECRACKER_COMMIT,
                FirecrackerSource::Pin,
                None,
            )
        };
        let entries = || {
            let mut names: Vec<String> = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };

        setup().await.unwrap();
        let installed = entries();
        for mode in SeccompMode::ALL {
            assert_eq!(
                verified_filter_bytes(&firecracker, mode).unwrap(),
                crate::confine::seccomp_policy(mode).into_bytes()
            );
            // Written by its owner only, the record too, in a directory of the same kind:
            // what a confined launch accepts.
            let filter = filter_path(&firecracker, mode);
            for path in [filter_digest_path(&filter), filter] {
                let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
                assert_eq!(mode, 0o644, "{}: mode {mode:o}", path.display());
            }
        }
        assert_eq!(
            std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o7777,
            0o755,
            "the directory of the Firecracker is still writable by its group"
        );

        // Other bytes under the enforce filter's name; the log filter loses its record.
        let enforce = filter_path(&firecracker, SeccompMode::Enforce);
        std::fs::write(&enforce, b"three empty programs").unwrap();
        std::fs::remove_file(filter_digest_path(&filter_path(
            &firecracker,
            SeccompMode::Log,
        )))
        .unwrap();
        setup().await.unwrap();
        for mode in SeccompMode::ALL {
            assert_eq!(
                verified_filter_bytes(&firecracker, mode).unwrap(),
                crate::confine::seccomp_policy(mode).into_bytes(),
                "{mode:?} was not rebuilt"
            );
        }
        assert_eq!(entries(), installed);

        // A compiler that fails: an error, and no staging file left.
        std::fs::write(&enforce, b"three empty programs").unwrap();
        write_compiler("exit 1");
        let error = setup().await.unwrap_err().to_string();
        assert!(error.contains("seccompiler-bin rejected"), "{error}");
        assert_eq!(entries(), installed);
    }

    /// A build of `seccompiler-bin` that fails is recorded and not run again by the next
    /// setup, and its checkout is removed however the build ends. It left a checkout in
    /// /tmp and was rebuilt at every `fcvm setup`. A record a day old no longer stops the
    /// build, and a checkout that fails is not recorded.
    #[tokio::test]
    async fn a_failed_seccompiler_build_is_recorded_and_leaves_no_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let compiler = dir
            .path()
            .join("firecracker-default-0123456789ab.bin.seccompiler-bin");
        let build_dir = dir.path().join("build");
        let failure = seccompiler_failure_path(&compiler);
        let runs = std::sync::atomic::AtomicUsize::new(0);
        // A checkout that leaves files, then a compile that fails or succeeds.
        let install = |checkout_ok: bool, compile_ok: bool| {
            let (compiler, build_dir, runs) = (&compiler, &build_dir, &runs);
            async move {
                install_seccompiler(
                    compiler,
                    build_dir,
                    |dir| async move {
                        runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        std::fs::create_dir_all(dir.join("src")).unwrap();
                        std::fs::write(dir.join("src/lib.rs"), "source").unwrap();
                        anyhow::ensure!(checkout_ok, "the network is unreachable");
                        Ok(())
                    },
                    |dir| async move {
                        anyhow::ensure!(compile_ok, "cannot find -lseccomp");
                        let built = dir.join("seccompiler-bin");
                        std::fs::write(&built, "compiler").unwrap();
                        Ok(built)
                    },
                )
                .await
            }
        };
        let ran = || runs.load(std::sync::atomic::Ordering::SeqCst);

        let error = format!("{:#}", install(true, false).await.unwrap_err());
        assert!(error.contains("cannot find -lseccomp"), "{error}");
        assert!(!build_dir.exists(), "a failed build left its checkout");
        assert!(
            std::fs::read_to_string(&failure)
                .unwrap()
                .contains("cannot find -lseccomp"),
            "the failure is not recorded"
        );
        assert_eq!(ran(), 1);

        // The next setup does not build again, and says what to remove.
        let error = format!("{:#}", install(true, true).await.unwrap_err());
        assert!(
            error.contains("failed 0 minutes ago and is not tried again for 24 hours")
                && error.contains("(the seccompiler-bin build failed: cannot find -lseccomp)")
                && error.contains(&format!("remove {}", failure.display())),
            "{error}"
        );
        assert_eq!(ran(), 1, "a recorded failure was built again");
        assert!(!compiler.exists());

        // A record older than a day does not stop the build, and a checkout that fails
        // leaves nothing and no record.
        std::fs::File::options()
            .write(true)
            .open(&failure)
            .unwrap()
            .set_modified(
                std::time::SystemTime::now()
                    - SECCOMPILER_RETRY_AFTER
                    - std::time::Duration::from_secs(60),
            )
            .unwrap();
        let error = format!("{:#}", install(false, true).await.unwrap_err());
        assert!(error.contains("the network is unreachable"), "{error}");
        assert!(!build_dir.exists() && !failure.exists());

        // And a build that works installs the compiler and removes its checkout.
        install(true, true).await.unwrap();
        assert_eq!(std::fs::read_to_string(&compiler).unwrap(), "compiler");
        assert!(!build_dir.exists() && !failure.exists());
        let left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left.len(), 1, "{left:?}");
    }

    #[tokio::test]
    async fn a_firecracker_of_another_commit_gets_no_confined_filter() {
        let dir = tempfile::tempdir().unwrap();
        let firecracker = dir.path().join("firecracker-nested-0123456789ab.bin");
        std::fs::write(&firecracker, b"").unwrap();
        ensure_confined_seccomp(
            &firecracker,
            "example/firecracker",
            "example-branch",
            "0000000000000000000000000000000000000000",
            FirecrackerSource::Pin,
            None,
        )
        .await
        .unwrap();
        let entries: Vec<std::ffi::OsString> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            entries,
            [firecracker.file_name().unwrap().to_owned()],
            "something was written beside a Firecracker of another commit"
        );
    }

    fn amd64_host_kernel() -> HostKernelConfig {
        let plan: crate::setup::rootfs::Plan =
            toml::from_str(crate::setup::rootfs::EMBEDDED_CONFIG).unwrap();
        plan.kernel_profiles["nested"]["amd64"]
            .host_kernel
            .clone()
            .expect("amd64 host_kernel")
    }

    /// The Cloud Hypervisor build is one commit, its lock file's dependencies and one
    /// toolchain: the embedded config names a full commit of the upstream repository (a
    /// branch would build whatever it pointed at that day), the build passes `--locked`,
    /// and the toolchain is the one fcvm's own `rust-toolchain.toml` pins.
    #[test]
    fn the_cloud_hypervisor_build_is_one_commit_one_lock_file_and_one_toolchain() {
        let plan: crate::setup::rootfs::Plan =
            toml::from_str(crate::setup::rootfs::EMBEDDED_CONFIG).unwrap();
        let pin = plan
            .cloud_hypervisor
            .expect("the embedded config has a [cloud_hypervisor] section");
        assert_eq!(pin.repo, "ejc3/cloud-hypervisor");
        validate_full_git_commit(&pin.commit, "the embedded cloud-hypervisor commit").unwrap();
        // A branch in place of the commit does not parse.
        assert!(
            toml::from_str::<crate::setup::rootfs::CloudHypervisorConfig>(
                "repo = \"cloud-hypervisor/cloud-hypervisor\"\nbranch = \"main\"\n"
            )
            .is_err()
        );

        let toolchain = pinned_rust_toolchain().unwrap();
        assert!(
            toolchain.chars().next().is_some_and(|c| c.is_ascii_digit()),
            "the toolchain {toolchain:?} is a channel name, not a version"
        );
        let source = include_str!("kernel.rs");
        let body = &source[source
            .find("pub async fn ensure_cloud_hypervisor(")
            .expect("ensure_cloud_hypervisor is gone")..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(
            body.contains("\"--locked\""),
            "the build does not pass --locked"
        );
        // A host without cargo installs a published build: the toolchain is resolved after
        // the install, and before the clone it is needed for.
        let install = body
            .find("vmm_artifacts::install(")
            .expect("no published install");
        for needed in ["cargo_program()", "pinned_rust_toolchain()"] {
            let at = body.find(needed).expect(needed);
            assert!(
                install < at && at < body.find("checkout_cloud_hypervisor_source(").unwrap(),
                "{needed} is resolved before the published install, so a host without it \
                 cannot install the published Cloud Hypervisor"
            );
        }
        assert!(
            body.contains(".env(\"RUSTUP_TOOLCHAIN\", &toolchain)"),
            "the build does not name its toolchain"
        );
        assert!(
            body.contains(".env(\"GIT_CONFIG_KEY_0\", \"core.abbrev\")"),
            "the build's version string depends on the size of the clone"
        );
        // The version a snapshot records has to name the commit, or the binary is not
        // installed: checked between the build and the publish.
        let check = body
            .find("cloud_hypervisor_version_names(")
            .expect("setup does not check the built binary's version");
        assert!(check < body.find("temp.publish(").unwrap());
        let commit = "41e5ae726f0a4a97da12bdf7db4003b7327b9a83";
        cloud_hypervisor_version_names("cloud-hypervisor v55.0-751-g41e5ae726f0a\n", commit)
            .unwrap();
        for wrong in [
            "cloud-hypervisor v55.0.0",
            "cloud-hypervisor v55.0-751-g41e5ae726",
            "cloud-hypervisor v55.0-751-g41e5ae726f0a-dirty",
            "",
        ] {
            assert!(
                cloud_hypervisor_version_names(wrong, commit).is_err(),
                "{wrong:?}"
            );
        }
        assert!(
            body.contains("checkout_cloud_hypervisor_source(&clone_url, commit, &build_dir)"),
            "the build does not check out the configured commit"
        );
    }

    /// The name of a Cloud Hypervisor build covers everything that changes its bytes: the
    /// repository, the commit, the architecture, the libc and the Rust toolchain.
    #[test]
    fn a_cloud_hypervisor_build_is_named_for_its_repo_commit_arch_libc_and_toolchain() {
        let name = cloud_hypervisor_file_name;
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let base = name("o/r", &a, "aarch64", "libc-2.39", "1.100.1");
        assert_eq!(base, name("o/r", &a, "aarch64", "libc-2.39", "1.100.1"));
        assert!(
            base.starts_with("cloud-hypervisor-") && base.ends_with(".bin"),
            "{base}"
        );
        for other in [
            name("o/fork", &a, "aarch64", "libc-2.39", "1.100.1"),
            name("o/r", &b, "aarch64", "libc-2.39", "1.100.1"),
            name("o/r", &a, "x86_64", "libc-2.39", "1.100.1"),
            name("o/r", &a, "aarch64", "libc-2.41", "1.100.1"),
            name("o/r", &a, "aarch64", "libc-2.39", "1.96.0"),
        ] {
            assert_ne!(base, other);
        }
    }

    /// The `=y` lines both host fragments carry for BTF, as `run_fragment_block` prints them.
    const BTF_LINES: &str = "CONFIG_BPF_SYSCALL=y\\nCONFIG_DEBUG_KERNEL=y\\n\
                             CONFIG_DEBUG_INFO_DWARF_TOOLCHAIN_DEFAULT=y\\nCONFIG_DEBUG_INFO_BTF=y";

    /// Run a host config fragment block the way the build script does, in a directory whose
    /// `scripts/config` does nothing and whose `make` (the block's `olddefconfig`) leaves
    /// `after` as the whole .config. `after` is a `printf` format: `\n` separates lines.
    fn run_fragment_block(block: &str, after: &str) -> std::process::Output {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(dir.path().join("scripts")).unwrap();
        std::fs::write(dir.path().join(".config"), "").unwrap();
        std::fs::write(dir.path().join("scripts/config"), "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::write(
            bin.join("make"),
            format!("#!/bin/sh\nprintf '{after}\\n' > .config\n"),
        )
        .unwrap();
        for f in [dir.path().join("scripts/config"), bin.join("make")] {
            std::fs::set_permissions(&f, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
        }
        std::process::Command::new("bash")
            .args(["-euo", "pipefail", "-c", block])
            .current_dir(dir.path())
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("KERNEL_ARCH", "x86")
            .output()
            .unwrap()
    }

    /// `dpkg-deb` writes each package's compressed archive to a temporary file under `TMPDIR`
    /// before moving it beside the build tree. The build tree is placed on a filesystem with
    /// room (scripts/check-host-kernel-build.sh), but `TMPDIR` stayed `/tmp`: on a gpubox, whose
    /// root disk is 61 GB, the 7.3.3 build failed packaging its debug image with "zstd write
    /// error: No space left on device" while the build tree's disk had 1.6 TB free. The script
    /// keeps its temporary files in the build tree before it packages.
    #[test]
    fn the_host_kernel_packages_with_temporary_files_in_the_build_tree() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
        let script =
            generate_host_kernel_build_script(&amd64_host_kernel(), "0123456789ab", repo).unwrap();
        let export = script
            .find("export TMPDIR=\"$BUILD_DIR/tmp\"")
            .expect("the build script does not keep TMPDIR in the build tree");
        let mkdir = script
            .find("mkdir -p \"$TMPDIR\"")
            .expect("TMPDIR is not created");
        let package = script.find("bindeb-pkg").unwrap();
        assert!(
            export < mkdir && mkdir < package,
            "TMPDIR must be set before packaging"
        );
    }

    /// ejc3/aws#823: a factory builder from Ubuntu built the x86 host kernel from Ubuntu's
    /// running config, with ENA as a module; the host booted without an initramfs, ENA probed
    /// after cloud-init-local looked for a NIC, and the host came up without its user data.
    /// The x86 host kernel pins ENA built in, the pin rebuilds the kernel (it is a build
    /// input), and the build script sets it and stops if olddefconfig drops it.
    #[test]
    fn the_x86_host_kernel_builds_ena_in_and_the_build_stops_if_it_is_not() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
        let host = amd64_host_kernel();
        let fragment = host
            .config_fragment
            .clone()
            .expect("the amd64 host kernel names a config fragment");
        assert!(
            host.build_inputs.contains(&fragment),
            "{fragment} must be a build input"
        );
        let text = std::fs::read_to_string(repo.join(&fragment)).unwrap();
        assert!(
            text.lines().any(|l| l == "CONFIG_ENA_ETHERNET=y"),
            "{fragment}: ENA is not built in"
        );

        let block = host_config_fragment_block(&host, repo).unwrap();
        assert!(
            block.contains("scripts/config --enable ENA_ETHERNET"),
            "{block}"
        );
        let script = generate_host_kernel_build_script(&host, "0123456789ab", repo).unwrap();
        let (set, build) = (
            script.find("--enable ENA_ETHERNET").unwrap(),
            script.find("bindeb-pkg").unwrap(),
        );
        assert!(set < build, "the pin must be applied before the build");

        // the block, run against a .config: passes when olddefconfig keeps ENA=y, stops when not
        let kept = format!("{BTF_LINES}\\nCONFIG_ENA_ETHERNET=y");
        assert!(run_fragment_block(&block, &kept).status.success());
        let dropped = run_fragment_block(&block, &format!("{BTF_LINES}\\nCONFIG_ENA_ETHERNET=m"));
        assert!(!dropped.status.success());
        assert!(String::from_utf8_lossy(&dropped.stdout).contains("CONFIG_ENA_ETHERNET is not y"));
    }

    /// `scripts/config --disable X` does not keep X off: `olddefconfig` sets it again when
    /// another option selects it. IPW2100, IPW2200 and LIBIPW each select WIRELESS_EXT, so with
    /// those in the base config a fragment naming only CFG80211_WEXT, WIRELESS_EXT and WEXT_CORE
    /// leaves WEXT_CORE=y (#2037). The check after `olddefconfig` has to stop the build on a
    /// `=n` line that is still y or m, and pass when the option is absent or "is not set". Both
    /// host fragments are also run through it with each symbol of their five `=n` lines
    /// (CFG80211_WEXT, IPW2100, IPW2200, WIRELESS_EXT, WEXT_CORE) set back on, one at a time,
    /// so a fragment that loses any of those lines fails here (#2034): without
    /// `CFG80211_WEXT=n` and `WEXT_CORE=n` the build keeps WEXT_CORE=y and passes its check.
    #[test]
    fn a_fragment_line_at_n_stops_the_build_when_olddefconfig_leaves_the_option_set() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = amd64_host_kernel();
        host.config_fragment = Some("f.conf".into());
        std::fs::write(dir.path().join("f.conf"), "CONFIG_A=n\n").unwrap();
        let block = host_config_fragment_block(&host, dir.path()).unwrap();
        assert!(block.contains("scripts/config --disable A"), "{block}");
        for unset in ["# CONFIG_A is not set", "CONFIG_AB=y"] {
            let out = run_fragment_block(&block, unset);
            assert!(out.status.success(), "{unset}: {out:?}");
        }
        for set in ["CONFIG_A=y", "CONFIG_A=m"] {
            let out = run_fragment_block(&block, set);
            assert!(!out.status.success(), "{set} passed the check");
            assert!(
                String::from_utf8_lossy(&out.stdout)
                    .contains("ERROR: CONFIG_A is set, the fragment says n"),
                "{set}: {out:?}"
            );
        }

        let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
        let plan: crate::setup::rootfs::Plan =
            toml::from_str(crate::setup::rootfs::EMBEDDED_CONFIG).unwrap();
        for arch in ["amd64", "arm64"] {
            let host = plan.kernel_profiles["nested"][arch]
                .host_kernel
                .clone()
                .unwrap_or_else(|| panic!("{arch} host_kernel"));
            let block = host_config_fragment_block(&host, repo).unwrap();
            let off = format!(
                "{BTF_LINES}\\nCONFIG_ENA_ETHERNET=y\\n# CONFIG_CFG80211_WEXT is not set\\n\
                 # CONFIG_IPW2100 is not set\\n# CONFIG_IPW2200 is not set"
            );
            let out = run_fragment_block(&block, &off);
            assert!(out.status.success(), "{arch}: {out:?}");
            for symbol in [
                "CFG80211_WEXT",
                "IPW2100",
                "IPW2200",
                "WIRELESS_EXT",
                "WEXT_CORE",
            ] {
                let out = run_fragment_block(&block, &format!("{off}\\nCONFIG_{symbol}=y"));
                assert!(
                    !out.status.success(),
                    "{arch}: CONFIG_{symbol}=y passed the check"
                );
                assert!(
                    String::from_utf8_lossy(&out.stdout).contains(&format!(
                        "ERROR: CONFIG_{symbol} is set, the fragment says n"
                    )),
                    "{arch}: {out:?}"
                );
            }
        }
    }

    /// Run a generated kernel build script with a PATH holding only the tools it may use and
    /// stubs for everything that would download or compile. `pahole` says whether the stub
    /// exists, `config` is the .config `make olddefconfig` leaves. Returns the output and
    /// the commands the stubs saw.
    fn run_build_script(
        script: &str,
        version: &str,
        sha: &str,
        pahole: bool,
        config: &str,
    ) -> (std::process::Output, String) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let build = dir.path().join("build");
        let source = build.join(format!("linux-{version}"));
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(source.join("scripts")).unwrap();
        std::fs::write(source.join(".fcvm-patches-sha"), sha).unwrap();
        let log = dir.path().join("calls");
        std::fs::write(&log, "").unwrap();
        for tool in [
            "bash", "cat", "dirname", "du", "grep", "head", "ls", "mkdir", "rm",
        ] {
            let real = ["/usr/bin", "/bin"]
                .iter()
                .map(|d| Path::new(d).join(tool))
                .find(|p| p.exists())
                .unwrap_or_else(|| panic!("no {tool}"));
            std::os::unix::fs::symlink(real, bin.join(tool)).unwrap();
        }
        std::fs::write(dir.path().join("config"), config).unwrap();
        let after = dir.path().join("config");
        let stub = |path: PathBuf, body: String| {
            std::fs::write(&path, format!("#!/bin/bash\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let record = |name: &str| format!("echo \"{name} $*\" >> '{}'", log.display());
        let write_config = format!("cat '{}' > .config", after.display());
        stub(bin.join("nproc"), "echo 1".into());
        stub(
            bin.join("uname"),
            "[ \"$1\" = -m ] && echo x86_64 || echo stub".into(),
        );
        // The source archive is "complete" and the host's base config "exists".
        stub(bin.join("tar"), record("tar"));
        stub(bin.join("cp"), format!("{}\n: > .config", record("cp")));
        stub(bin.join("curl"), format!("{}\n: > .config", record("curl")));
        stub(bin.join("objcopy"), record("objcopy"));
        stub(
            bin.join("make"),
            format!(
                "{}\ncase \"$*\" in *olddefconfig*) {write_config} ;; esac",
                record("make")
            ),
        );
        stub(source.join("scripts/config"), record("config"));
        if pahole {
            stub(bin.join("pahole"), "echo v1.25".into());
        }
        // The host script's base config is the running kernel's; give it one of its own.
        let path = dir.path().join("build.sh");
        std::fs::write(dir.path().join("base-config"), "").unwrap();
        let base = dir.path().join("base-config").display().to_string();
        std::fs::write(
            &path,
            script.replace("/boot/config-${CURRENT_VERSION}", &base),
        )
        .unwrap();
        let out = std::process::Command::new(bin.join("bash"))
            .arg(&path)
            .env_clear()
            .env("PATH", &bin)
            .env("BUILD_DIR", &build)
            .output()
            .unwrap();
        (out, std::fs::read_to_string(&log).unwrap())
    }

    /// The `make` calls that compile, as opposed to configure.
    fn compiles(calls: &str) -> bool {
        calls
            .lines()
            .any(|l| l.starts_with("make ") && !l.ends_with("olddefconfig"))
    }

    /// Kconfig drops CONFIG_DEBUG_INFO_BTF without a word when pahole is missing or too old,
    /// or another option excludes it. Both generated build scripts, for every table in the
    /// config, stop before downloading anything when pahole is absent, and before compiling
    /// when the final .config lacks the option.
    #[test]
    fn every_kernel_build_fails_closed_without_btf() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
        let plan: crate::setup::rootfs::Plan =
            toml::from_str(crate::setup::rootfs::EMBEDDED_CONFIG).unwrap();
        let dest = tempfile::tempdir().unwrap();
        let mut scripts = Vec::new();
        for (name, arches) in &plan.kernel_profiles {
            for (arch, profile) in arches {
                // Only the check every table shares is under test, so no fragment.
                let mut guest = profile.clone();
                guest.kernel_config = None;
                guest.patches_dir = Some(String::new());
                let script = generate_vm_kernel_build_script(
                    &guest,
                    name,
                    "0123456789ab",
                    &dest.path().join("vmlinux"),
                    repo,
                    None,
                )
                .unwrap();
                scripts.push((format!("{name}.{arch}"), guest.kernel_version, script));
                if let Some(mut host) = profile.host_kernel.clone() {
                    host.config_fragment = None;
                    host.patches_dir = Some(String::new());
                    let script =
                        generate_host_kernel_build_script(&host, "0123456789ab", repo).unwrap();
                    scripts.push((
                        format!("{name}.{arch}.host_kernel"),
                        host.kernel_version,
                        script,
                    ));
                }
            }
        }
        assert!(scripts.len() > 2, "no kernel tables");
        for (table, version, script) in &scripts {
            let run =
                |pahole, config| run_build_script(script, version, "0123456789ab", pahole, config);

            let (out, calls) = run(false, "CONFIG_FUSE_FS=y\nCONFIG_DEBUG_INFO_BTF=y\n");
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{table}: built without pahole");
            assert!(
                err.contains("pahole") && err.contains("dwarves"),
                "{table}: {err}"
            );
            assert!(
                !calls.contains("curl ") && !calls.contains("make "),
                "{table}: {calls}"
            );

            let (out, calls) = run(
                true,
                "CONFIG_FUSE_FS=y\n# CONFIG_DEBUG_INFO_BTF is not set\n",
            );
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{table}: built without BTF");
            assert!(
                err.contains("CONFIG_DEBUG_INFO_BTF"),
                "{table}: {err}\n{calls}"
            );
            assert!(!compiles(&calls), "{table}: {calls}");

            let (_, calls) = run(true, "CONFIG_FUSE_FS=y\nCONFIG_DEBUG_INFO_BTF=y\n");
            assert!(compiles(&calls), "{table}: did not build: {calls}");
        }
    }

    /// pahole reads DWARF, and none of it may ship: the x86_64 guest vmlinux is stripped of
    /// debug sections (.BTF is not one), the host build makes no -dbg package, and the NVIDIA
    /// modules built against a tree with debug info are stripped too.
    #[test]
    fn dwarf_does_not_reach_what_a_kernel_build_ships() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
        let plan: crate::setup::rootfs::Plan =
            toml::from_str(crate::setup::rootfs::EMBEDDED_CONFIG).unwrap();
        let guest = generate_vm_kernel_build_script(
            &plan.kernel_profiles["default"]["amd64"],
            "default",
            "0123456789ab",
            Path::new("/nonexistent/vmlinux"),
            repo,
            None,
        )
        .unwrap();
        assert!(guest.contains("objcopy --strip-debug vmlinux \"$KERNEL_PATH\""));
        let host =
            generate_host_kernel_build_script(&amd64_host_kernel(), "0123456789ab", repo).unwrap();
        let skip = host
            .find("export DEB_BUILD_PROFILES=\"pkg.linux-upstream.nokerneldbg\"")
            .expect("the host build makes a -dbg package");
        assert!(skip < host.find("\"$LOCALVERSION\" bindeb-pkg").unwrap());
        assert!(crate::setup::nvidia::DRIVER_IMAGE_STAGE
            .contains("strip --strip-debug \"$MODDIR/$module.ko\""));
    }

    #[test]
    fn a_host_config_fragment_takes_only_config_lines() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = amd64_host_kernel();
        host.config_fragment = Some("f.conf".into());
        for bad in [
            "ENA_ETHERNET=y",
            "CONFIG_X=\"s\"",
            "CONFIG_x=y",
            "# only a comment",
        ] {
            std::fs::write(dir.path().join("f.conf"), format!("{bad}\n")).unwrap();
            assert!(
                host_config_fragment_block(&host, dir.path()).is_err(),
                "{bad} was accepted"
            );
        }
        std::fs::write(dir.path().join("f.conf"), "CONFIG_A=n\nCONFIG_B=m\n").unwrap();
        let block = host_config_fragment_block(&host, dir.path()).unwrap();
        assert!(
            block.contains("scripts/config --disable A")
                && block.contains("scripts/config --module B"),
            "{block}"
        );
    }

    /// Two setups building the same profile and SHA into different stores hold different
    /// store locks, so each needs a tree of its own: a shared one would let the first to
    /// finish remove the other's source and objects mid-compile. A tree the caller names in
    /// $BUILD_DIR stays the caller's.
    #[tokio::test]
    async fn two_builds_of_one_kernel_never_share_a_tree_and_a_callers_tree_stays() {
        let temp = tempfile::tempdir().unwrap();
        let a = BuildTree::for_build_in(temp.path(), None, "nested", "0123456789ab").unwrap();
        let b = BuildTree::for_build_in(temp.path(), None, "nested", "0123456789ab").unwrap();
        assert!(matches!(a, BuildTree::Owned { .. }) && matches!(b, BuildTree::Owned { .. }));
        assert_ne!(
            a.path(),
            b.path(),
            "two builds of one kernel share {}",
            a.path().display()
        );

        let dir = tempfile::tempdir().unwrap();
        let caller = dir.path().join("pre-seeded");
        std::fs::create_dir(&caller).unwrap();
        std::fs::write(caller.join("linux-x.tar.xz"), b"archive").unwrap();
        let script = dir.path().join("build.sh");
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        run_kernel_build(
            Command::new(&script),
            &BuildTree::Caller(caller.clone()),
            "test_build",
        )
        .await
        .unwrap();
        assert!(
            caller.join("linux-x.tar.xz").exists(),
            "the caller's tree was removed"
        );
    }

    /// A setup killed mid-compile skips its own cleanup. The next build reclaims that tree
    /// once nobody holds its owner lock, and leaves a tree whose build is still running.
    #[test]
    fn an_abandoned_build_tree_is_reclaimed_and_a_live_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let stale = dir
            .path()
            .join("kernel-build-nested-0123456789ab-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let live = dir
            .path()
            .join("kernel-build-nested-0123456789ab-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        for tree in [&stale, &live] {
            std::fs::create_dir_all(tree.join("linux-x")).unwrap();
            std::fs::write(tree.join("linux-x/vmlinux.o"), b"o").unwrap();
        }
        drop(lock_build_tree_owner(&stale).unwrap());
        let _held = lock_build_tree_owner(&live).unwrap();

        reclaim_abandoned_build_trees(dir.path());

        assert!(
            !stale.exists() && !build_tree_owner(&stale).exists(),
            "the abandoned tree was not reclaimed"
        );
        assert!(
            live.join("linux-x/vmlinux.o").exists() && build_tree_owner(&live).exists(),
            "a tree whose owner lock is held was reclaimed"
        );
    }

    /// The reclaim pass scans a shared temp dir. A FIFO with an owner file's name must not
    /// stall it, and a name it did not create must not lead it to another tree.
    #[test]
    fn the_reclaim_pass_ignores_what_it_did_not_create() {
        let dir = tempfile::tempdir().unwrap();
        let fifo_tree = dir
            .path()
            .join("kernel-build-nested-0123456789ab-cccccccccccccccccccccccccccccccc");
        std::fs::create_dir(&fifo_tree).unwrap();
        nix::unistd::mkfifo(
            &build_tree_owner(&fifo_tree),
            nix::sys::stat::Mode::from_bits_truncate(0o600),
        )
        .unwrap();
        let foreign = dir.path().join("kernel-build-host");
        std::fs::create_dir(&foreign).unwrap();
        std::fs::write(build_tree_owner(&foreign), b"").unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let scan = dir.path().to_path_buf();
        std::thread::spawn(move || {
            reclaim_abandoned_build_trees(&scan);
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(5)).is_ok(),
            "the reclaim pass blocked on a FIFO"
        );
        assert!(
            fifo_tree.exists(),
            "a FIFO owner file led to its tree being removed"
        );
        assert!(
            foreign.exists(),
            "a tree the pass did not create was removed"
        );
    }

    /// A tree the cleanup could not remove keeps its owner file, so a later build's reclaim
    /// pass still finds it. A regular file at the tree's path makes the removal fail as any
    /// user, root included.
    #[tokio::test]
    async fn a_tree_that_could_not_be_removed_keeps_its_owner_file() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("kernel-build-nested-0123456789ab-cccc");
        std::fs::write(&tree, b"not a directory").unwrap();
        let script = dir.path().join("build.sh");
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        run_kernel_build(
            Command::new(&script),
            &BuildTree::Owned {
                path: tree.clone(),
                _owner: lock_build_tree_owner(&tree).unwrap(),
            },
            "test_build",
        )
        .await
        .unwrap();

        assert!(tree.exists(), "the test needs the removal to fail");
        assert!(
            build_tree_owner(&tree).exists(),
            "a tree that is still there lost its owner file"
        );
    }

    /// A guest kernel build left /tmp/kernel-build-<profile>-<sha> (several GiB each) behind
    /// after it finished, and a run of campaign builds filled a box's root disk with them.
    /// The tree must be gone after the build, whether it succeeded or failed.
    #[tokio::test]
    async fn a_kernel_build_removes_its_build_tree_whatever_the_outcome() {
        let dir = tempfile::tempdir().unwrap();
        for (exit, name) in [(0, "ok"), (1, "failed")] {
            let build_dir = dir.path().join(format!("kernel-build-{name}"));
            let script = dir.path().join(format!("build-{name}.sh"));
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\nmkdir -p \"$BUILD_DIR/linux-x\"\n\
                     head -c 4096 /dev/zero > \"$BUILD_DIR/linux-x/vmlinux.o\"\nexit {exit}\n"
                ),
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

            let status = run_kernel_build(
                Command::new(&script),
                &BuildTree::Owned {
                    path: build_dir.clone(),
                    _owner: lock_build_tree_owner(&build_dir).unwrap(),
                },
                "test_build",
            )
            .await
            .unwrap();
            assert_eq!(status.code(), Some(exit), "the stub build ran");
            assert!(
                !build_dir.exists() && !build_tree_owner(&build_dir).exists(),
                "the {name} build left its tree or owner file at {}",
                build_dir.display()
            );
        }
    }

    /// `install-host-kernel` left its build tree (the kernel source, every object and the
    /// debs, about 20 GiB) in one fixed directory after every build. Each install now builds
    /// in a tree of its own and removes it whether the build, the install or neither failed,
    /// and an install killed part way leaves a tree the next one reclaims.
    #[tokio::test]
    async fn a_host_kernel_install_removes_its_build_tree_whatever_the_outcome() {
        let base = tempfile::tempdir().unwrap();
        let sha = "0123456789ab";
        for (exit, install_ok, name) in [
            (0, true, "installed"),
            (0, false, "install failed"),
            (1, true, "build failed"),
        ] {
            let script = base.path().join("build.sh");
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh
mkdir -p \"$BUILD_DIR/linux-x\"\n\
                     head -c 4096 /dev/zero > \"$BUILD_DIR/linux-x/vmlinux.o\"\n\
                     : > \"$BUILD_DIR/linux-image-x_1_arm64.deb\"\nexit {exit}\n"
                ),
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let tree = BuildTree::for_build_in(base.path(), None, "host", sha).unwrap();
            let path = tree.path().to_path_buf();
            let result = run_host_kernel_install(Command::new(&script), &tree, |dir| async move {
                assert!(
                    dir.join("linux-image-x_1_arm64.deb").exists(),
                    "the install did not get the build's tree"
                );
                if install_ok {
                    Ok(())
                } else {
                    bail!("dpkg -i failed")
                }
            })
            .await;
            assert_eq!(
                result.is_ok(),
                exit == 0 && install_ok,
                "{name}: wrong outcome {result:?}"
            );
            assert!(
                !path.exists() && !build_tree_owner(&path).exists(),
                "the {name} install left its tree or owner file at {}",
                path.display()
            );
        }

        // An install killed part way: its tree stays, and nothing holds the owner lock.
        let killed = match BuildTree::for_build_in(base.path(), None, "host", sha).unwrap() {
            BuildTree::Owned { path, .. } => path,
            BuildTree::Caller(_) => unreachable!("no caller directory was given"),
        };
        std::fs::create_dir_all(killed.join("linux-x")).unwrap();
        let next = BuildTree::for_build_in(base.path(), None, "host", sha).unwrap();
        assert!(
            !killed.exists() && !build_tree_owner(&killed).exists(),
            "the next install did not reclaim the tree of one killed part way"
        );
        assert!(next.path().starts_with(base.path()));
    }

    /// `--install-host-kernel` initialises its paths to a temporary directory, so the package
    /// store must come from the config's assets directory and not from `paths::kernel_dir()`,
    /// or a later install on this host, with another temporary directory, never finds the
    /// package. A host that did not store the package finds it and refuses it: it has no
    /// record of its digest (`check_stored_package`).
    #[test]
    fn the_host_kernel_store_is_in_the_configured_assets_directory() {
        let mut plan = repo_plan();
        plan.paths.assets_dir = "/example-assets".to_string();
        assert_eq!(
            host_kernel_store_dir(&plan),
            PathBuf::from("/example-assets/kernels/host")
        );
    }

    /// A rename is a directory entry, which syncing the renamed file does not persist: the
    /// publish syncs the directory after the rename and before it records the digest and
    /// reports success. No runtime test can lose a directory entry on demand, so the order is
    /// pinned in the source.
    #[test]
    fn publishing_a_host_kernel_package_syncs_the_directory_after_the_rename() {
        let src = include_str!("kernel.rs");
        let start = src.find("async fn publish_host_kernel_package(").unwrap();
        let body = &src[start..start + src[start..].find("\nasync fn dpkg_install").unwrap()];
        let rename = body.find("temp.publish(final_path").unwrap();
        let dir_sync = rename + body[rename..].find(".sync_all()").unwrap();
        let record = body
            .find("record_digest(digests, &owners, final_path")
            .unwrap();
        assert!(
            rename < dir_sync && dir_sync < record,
            "the directory must be synced after the rename and before the digest is recorded"
        );
    }

    /// Fails the test at once, naming what to install, on a host without `dpkg-deb`: the
    /// tests of stored packages build them with it, and [`check_stored_package`] reads them
    /// with it. A CentOS Stream 10 host has none (#2605).
    fn require_dpkg_deb() {
        let found = std::process::Command::new("dpkg-deb")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        assert!(
            found.as_ref().is_ok_and(|status| status.success()),
            "this test runs dpkg-deb, which this host does not have ({found:?}): install \
             the dpkg package (apt-get install dpkg on Debian and Ubuntu, dnf install dpkg \
             on Fedora, or from EPEL on CentOS Stream and RHEL)"
        );
    }

    /// A small package built by `dpkg-deb --build`, its one file of `payload` random bytes
    /// (so its compressed payload is as long as the payload). It needs no root.
    fn build_test_deb(dir: &Path, name: &str, payload: usize) -> PathBuf {
        require_dpkg_deb();
        let root = dir.join(format!("{name}-root"));
        std::fs::create_dir_all(root.join("DEBIAN")).unwrap();
        std::fs::create_dir_all(root.join("usr/share/fcvm-test")).unwrap();
        std::fs::write(
            root.join("DEBIAN/control"),
            format!(
                "Package: {name}\nVersion: 1\nArchitecture: all\n\
                 Maintainer: fcvm test <test@example.invalid>\nDescription: test package\n"
            ),
        )
        .unwrap();
        let mut bytes = vec![0u8; payload];
        for (i, b) in bytes.iter_mut().enumerate() {
            // xorshift: incompressible, deterministic.
            let mut x = (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = x as u8;
        }
        std::fs::write(root.join("usr/share/fcvm-test/blob"), &bytes).unwrap();
        let deb = dir.join(format!("{name}.deb"));
        let status = std::process::Command::new("dpkg-deb")
            .arg("--root-owner-group")
            .arg("--build")
            .arg(&root)
            .arg(&deb)
            .stdout(std::process::Stdio::null())
            .status()
            .expect("dpkg-deb is needed to build a test package");
        assert!(status.success(), "dpkg-deb --build failed");
        deb
    }

    /// A store laid out as a set-up assets directory has it: `<assets>/kernels` exists.
    struct TestStore {
        _dir: tempfile::TempDir,
        root: PathBuf,
        stored: PathBuf,
        data: PathBuf,
        digests: PathBuf,
    }

    fn test_store() -> TestStore {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(root.join("assets/kernels")).unwrap();
        TestStore {
            stored: root.join("assets/kernels/host/linux-image-x_base-a_recipe-b.deb"),
            data: root.join("data"),
            digests: root.join("digests"),
            root,
            _dir: dir,
        }
    }

    fn assert_unusable(result: Result<CheckedPackage>, want: &str) {
        let err = match result {
            Ok(_) => panic!("the stored package was accepted, expected it refused for {want}"),
            Err(e) => e,
        };
        assert!(
            err.downcast_ref::<UnusableStoredPackage>().is_some() && err.to_string().contains(want),
            "{err:#}"
        );
    }

    /// #2400, 1: the store is the invoking user's and can be mapped into guests, so a stored
    /// package is installed as root only when it matches the digest root recorded when this
    /// host stored it. A package swapped in afterwards, and one this host never stored, are
    /// refused, and the install builds instead.
    #[tokio::test]
    async fn a_stored_package_that_differs_from_this_hosts_record_is_not_installed() {
        let t = test_store();
        let ours = build_test_deb(&t.root, "fcvm-test-ours", 4096);
        let theirs = build_test_deb(&t.root, "fcvm-test-theirs", 4096);
        publish_host_kernel_package(&ours, &t.stored, &t.data, &t.digests)
            .await
            .unwrap();
        let checked = check_stored_package(&t.stored, &t.digests).await.unwrap();
        assert_eq!(
            std::fs::read(checked.path()).unwrap(),
            std::fs::read(&ours).unwrap()
        );
        // The copy is sealed: nothing can change it between the check and dpkg.
        assert!(std::fs::OpenOptions::new()
            .append(true)
            .open(checked.path())
            .and_then(|mut f| std::io::Write::write_all(&mut f, b"x"))
            .is_err());
        drop(checked);

        // Its bytes changed in place, its length kept: only the digest tells.
        let mut bytes = std::fs::read(&t.stored).unwrap();
        let at = bytes.len() - 100;
        bytes[at] ^= 0xff;
        std::fs::write(&t.stored, &bytes).unwrap();
        assert_unusable(check_stored_package(&t.stored, &t.digests).await, "SHA-256");

        // Another valid package in its place, written in place as its owner could.
        std::fs::write(&t.stored, std::fs::read(&theirs).unwrap()).unwrap();
        assert_unusable(
            check_stored_package(&t.stored, &t.digests).await,
            "this host recorded",
        );

        // A host with no record of the package, such as one sharing the store.
        assert_unusable(
            check_stored_package(&t.stored, &t.root.join("other-host")).await,
            "no record",
        );
    }

    /// The store's writer can put a symlink, a FIFO or a file of any size at the stored name.
    /// The check follows no symlink at that name, does not wait on a FIFO, and reads no file
    /// whose length differs from the recorded one, so it is not sent into a read that never
    /// ends or a file the name links to.
    #[tokio::test]
    async fn a_stored_package_is_read_only_as_the_file_of_its_recorded_length() {
        let t = test_store();
        let deb = build_test_deb(&t.root, "fcvm-test-link", 4096);
        publish_host_kernel_package(&deb, &t.stored, &t.data, &t.digests)
            .await
            .unwrap();

        // The same bytes behind a symlink: the digest would match.
        let elsewhere = t.root.join("elsewhere.deb");
        std::fs::copy(&t.stored, &elsewhere).unwrap();
        std::fs::remove_file(&t.stored).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &t.stored).unwrap();
        assert_unusable(
            check_stored_package(&t.stored, &t.digests).await,
            "opening it",
        );

        // A file longer than the record is refused before it is read.
        std::fs::remove_file(&t.stored).unwrap();
        std::fs::copy(&elsewhere, &t.stored).unwrap();
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&t.stored)
            .unwrap();
        file.set_len(1 << 40).unwrap();
        drop(file);
        assert_unusable(
            check_stored_package(&t.stored, &t.digests).await,
            "not a file of the",
        );

        // A FIFO with no writer: a blocking open would wait for ever.
        std::fs::remove_file(&t.stored).unwrap();
        nix::unistd::mkfifo(&t.stored, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let (stored, digests) = (t.stored.clone(), t.digests.clone());
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let result = rt.block_on(check_stored_package(&stored, &digests));
            let _ = tx.send(result.map(|_| ()).map_err(|e| {
                (
                    e.downcast_ref::<UnusableStoredPackage>().is_some(),
                    e.to_string(),
                )
            }));
        });
        match rx.recv_timeout(std::time::Duration::from_secs(120)) {
            Ok(Err((true, msg))) if msg.contains("not a file of the") => {}
            Ok(other) => panic!("a FIFO at the stored name gave {other:?}"),
            Err(_) => panic!("the check of a FIFO at the stored name did not return in 120 s"),
        }
    }

    /// The record directory's parents are made 0755, so making `/var/lib/fcvm/host-kernel-
    /// packages` on a host without `/var/lib/fcvm` leaves `/var/lib/fcvm/gpu` reachable by
    /// the users whose GPU runs read it. Looking a record up makes nothing.
    #[test]
    fn the_digest_directory_leaves_its_parents_open_and_a_lookup_makes_nothing() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let looked_up = dir.path().join("lookup/fcvm/host-kernel-packages");
        assert_eq!(
            read_recorded_digest(&looked_up, Path::new("x.deb")).unwrap(),
            None
        );
        assert!(
            !dir.path().join("lookup").exists(),
            "looking a record up made its directory"
        );

        let digests = dir.path().join("var/lib/fcvm/host-kernel-packages");
        ensure_private_dir(&digests).unwrap();
        for parent in ["var", "var/lib", "var/lib/fcvm"] {
            let mode = std::fs::metadata(dir.path().join(parent)).unwrap().mode() & 0o777;
            assert_eq!(mode, 0o755, "{parent} was made with mode {mode:o}");
        }
        let mode = std::fs::metadata(&digests).unwrap().mode() & 0o777;
        assert_eq!(
            mode, 0o700,
            "the record directory was made with mode {mode:o}"
        );
    }

    /// Root's record of a digest is staged in a [`super::super::StoreTemp`] recorded in the
    /// data directory's owner directory, as the package is, so a record write killed between
    /// creating its temp and the rename leaves nothing that no reclaim pass removes. The write
    /// takes microseconds and has no point a test can stop it at, so this is pinned in the
    /// source.
    #[test]
    fn the_digest_record_is_staged_in_a_recorded_temp() {
        let src = include_str!("kernel.rs");
        let start = src.find("\nfn record_digest(").unwrap();
        let body = &src[start..start + src[start..].find("\n}\n").unwrap()];
        assert!(
            body.contains("StoreTemp::new_in(owners") && body.contains("rename_into("),
            "record_digest must stage its file in a StoreTemp recorded in the owner directory"
        );
    }

    /// #2400, 3: `dpkg-deb --info` reads only the control member, so a package whose
    /// payload is damaged passed it and failed inside `dpkg -i`, which left the bad file in
    /// the store and the install failed. The payload is read before installing, and a damaged
    /// one is refused like an unreadable archive, so the install builds instead.
    #[tokio::test]
    async fn a_stored_package_with_a_damaged_payload_is_reported_as_unreadable() {
        let t = test_store();
        let deb = build_test_deb(&t.root, "fcvm-test-damaged", 200_000);
        // The payload is the archive's last member: damage it, not the control member.
        let mut bytes = std::fs::read(&deb).unwrap();
        let at = bytes.len() - 5000;
        bytes[at..at + 8].copy_from_slice(&[0; 8]);
        std::fs::write(&deb, &bytes).unwrap();
        let info = std::process::Command::new("dpkg-deb")
            .arg("--info")
            .arg(&deb)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(info.success(), "the damage reached the control member");
        // Recorded as this host stored it: the damage is in what was built, not a swap.
        publish_host_kernel_package(&deb, &t.stored, &t.data, &t.digests)
            .await
            .unwrap();
        assert_unusable(check_stored_package(&t.stored, &t.digests).await, "payload");
    }

    /// A stored file that is not an archive is [`UnusableStoredPackage`], which is what lets
    /// the install fall back to a build. It needs no root: the check fails before `dpkg -i`.
    #[tokio::test]
    async fn a_stored_file_that_is_not_an_archive_is_reported_as_unreadable() {
        require_dpkg_deb();
        let t = test_store();
        let deb = t.root.join("built.deb");
        std::fs::write(&deb, b"not a deb").unwrap();
        publish_host_kernel_package(&deb, &t.stored, &t.data, &t.digests)
            .await
            .unwrap();
        assert_unusable(check_stored_package(&t.stored, &t.digests).await, "control");
    }

    /// A host kernel build starts from the running kernel's config, which the build-input SHA
    /// does not cover (#2235). The stored package's name has to, or a package built on one
    /// base image would be installed on a host whose config differs.
    #[test]
    fn the_stored_host_kernel_package_is_keyed_by_the_base_config() {
        let dir = Path::new("/store/kernels/host");
        let pkg = "linux-image-7.3.6-fcvm-0123456789ab";
        let a = host_kernel_store_path(dir, pkg, b"CONFIG_A=y\n", "recipe");
        assert_eq!(
            a,
            host_kernel_store_path(dir, pkg, b"CONFIG_A=y\n", "recipe")
        );
        assert_ne!(
            a,
            host_kernel_store_path(dir, pkg, b"CONFIG_B=y\n", "recipe")
        );
        assert_ne!(
            a,
            host_kernel_store_path(
                dir,
                "linux-image-7.3.6-fcvm-ba9876543210",
                b"CONFIG_A=y\n",
                "recipe"
            )
        );
        assert!(a.starts_with(dir));
    }

    /// #2400, 2: the build script is generated by fcvm, and the build-input SHA in the
    /// package name does not cover it, so a change to how the package is built (a config
    /// step, a packaging option) left the old package in the store under the same name.
    /// The name carries a digest of the script, taken without the checkout's path so two
    /// checkouts of one tree share the package.
    /// #2409, 2: a checkout path that also appears elsewhere in the script (here as the
    /// prefix of another path) is part of the recipe; only the patches directory's value
    /// loses it.
    #[test]
    fn the_recipe_replaces_the_checkout_path_only_in_the_patches_directory_line() {
        let script = "PATCHES_DIR=\"/a/kernel/patches\"\nmkdir /a-work /a/b\n";
        assert_eq!(
            host_kernel_recipe(script, Path::new("/a")),
            "PATCHES_DIR=\"<repo>/kernel/patches\"\nmkdir /a-work /a/b\n"
        );
    }

    /// A patches directory outside the checkout whose path starts with the checkout's text is
    /// not under the checkout and keeps its path.
    #[test]
    fn the_recipe_keeps_a_patches_directory_that_only_shares_the_checkouts_prefix() {
        let script = "PATCHES_DIR=\"/a-other/p\"\n";
        assert_eq!(host_kernel_recipe(script, Path::new("/a")), script);
    }

    #[test]
    fn the_stored_host_kernel_package_is_keyed_by_the_build_recipe() {
        let host = amd64_host_kernel();
        let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
        let other = tempfile::tempdir().unwrap();
        if let Some(fragment) = &host.config_fragment {
            let to = other.path().join(fragment);
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::copy(repo.join(fragment), to).unwrap();
        }
        let script = generate_host_kernel_build_script(&host, "0123456789ab", repo).unwrap();
        let elsewhere =
            generate_host_kernel_build_script(&host, "0123456789ab", other.path()).unwrap();
        assert_ne!(script, elsewhere, "the script names its checkout");

        let dir = Path::new("/store/kernels/host");
        let pkg = "linux-image-7.3.6-fcvm-0123456789ab";
        let key = |script: &str, root: &Path| {
            host_kernel_store_path(dir, pkg, b"CONFIG_A=y\n", &host_kernel_recipe(script, root))
        };
        assert_eq!(
            key(&script, repo),
            key(&elsewhere, other.path()),
            "two checkouts of one tree must name the same package"
        );
        let changed = script.replace("olddefconfig", "olddefconfig V=1");
        assert_ne!(changed, script);
        assert_ne!(
            key(&script, repo),
            key(&changed, repo),
            "a change to the build script kept the stored package's name"
        );
    }

    /// A stored package is installed and nothing is built; with none stored, the build runs;
    /// an unreadable stored archive falls back to the build, and a dpkg failure does not.
    #[tokio::test]
    async fn a_stored_host_kernel_package_is_installed_instead_of_building() {
        let dir = tempfile::tempdir().unwrap();
        let stored = dir.path().join("pkg.deb");
        let built = std::sync::atomic::AtomicBool::new(false);
        let installed = std::sync::Mutex::new(Vec::new());

        let source = install_stored_or_build(
            &stored,
            |p| async {
                installed.lock().unwrap().push(p);
                Ok(())
            },
            || async {
                built.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            },
        )
        .await
        .unwrap();
        assert_eq!(
            source,
            HostKernelSource::Built,
            "nothing stored, so it builds"
        );
        assert!(built.swap(false, std::sync::atomic::Ordering::SeqCst));
        assert!(installed.lock().unwrap().is_empty());

        std::fs::write(&stored, b"deb").unwrap();
        let source = install_stored_or_build(
            &stored,
            |p| async {
                installed.lock().unwrap().push(p);
                Ok(())
            },
            || async {
                built.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            },
        )
        .await
        .unwrap();
        assert_eq!(source, HostKernelSource::Store);
        assert!(
            !built.load(std::sync::atomic::Ordering::SeqCst),
            "a stored package was present and the kernel was built anyway"
        );
        assert_eq!(*installed.lock().unwrap(), vec![stored.clone()]);

        // dpkg failed on a package it unpacked: a build would meet the same state.
        let err = install_stored_or_build(
            &stored,
            |_| async { bail!("dpkg -i failed") },
            || async {
                built.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("dpkg -i failed"), "{err}");
        assert!(
            !built.load(std::sync::atomic::Ordering::SeqCst),
            "a failed dpkg install of the stored package started a build"
        );

        // An archive that cannot be read unpacked nothing, so the build installs instead.
        let source = install_stored_or_build(
            &stored,
            |_| async { Err(UnusableStoredPackage("not an archive".into()).into()) },
            || async {
                built.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            },
        )
        .await
        .unwrap();
        assert_eq!(source, HostKernelSource::Built);
        assert!(built.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// Publishing stages a temporary name of its own and renames it into place: racing
    /// publishers of the same package leave one complete file, no temporary file and no
    /// reclaim record, and a failed copy leaves neither.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn publishing_a_host_kernel_package_renames_a_private_temporary_file_into_place() {
        let t = test_store();
        let deb = t.root.join("built.deb");
        let payload = vec![7u8; 1 << 20];
        std::fs::write(&deb, &payload).unwrap();
        let store = t.stored.parent().unwrap().to_path_buf();

        let mut set = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let (deb, stored, data, digests) = (
                deb.clone(),
                t.stored.clone(),
                t.data.clone(),
                t.digests.clone(),
            );
            set.spawn(
                async move { publish_host_kernel_package(&deb, &stored, &data, &digests).await },
            );
        }
        while let Some(result) = set.join_next().await {
            result.unwrap().unwrap();
        }
        assert_eq!(std::fs::read(&t.stored).unwrap(), payload);
        let names: Vec<_> = std::fs::read_dir(&store)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec![t.stored.file_name().unwrap().to_string_lossy().into_owned()]
        );
        let owners = crate::reclaim::owner_dir_in(&t.data).unwrap();
        assert_eq!(crate::reclaim::record_files(&owners).len(), 0);

        // A rename gives the name a new inode. A writer that wrote the final name in place
        // would change the bytes of everything else linked to the old file, such as a
        // reader that has it open.
        let witness = t.root.join("witness");
        std::fs::write(&witness, b"old").unwrap();
        std::fs::remove_file(&t.stored).unwrap();
        std::fs::hard_link(&witness, &t.stored).unwrap();
        publish_host_kernel_package(&deb, &t.stored, &t.data, &t.digests)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&t.stored).unwrap(), payload);
        assert_eq!(
            std::fs::read(&witness).unwrap(),
            b"old",
            "the package was written in place, not renamed over the old file"
        );

        let other = store.join("other.deb");
        assert!(publish_host_kernel_package(
            &t.root.join("missing.deb"),
            &other,
            &t.data,
            &t.digests
        )
        .await
        .is_err());
        assert!(!other.exists());
        assert_eq!(std::fs::read_dir(&store).unwrap().count(), 1);
        assert_eq!(crate::reclaim::record_files(&owners).len(), 0);
    }

    /// One publisher stopped while it makes the data directory, and a second publisher that
    /// runs its whole publish meanwhile: the second never sees a data directory that is made
    /// but empty, which it would refuse as a mount point with nothing mounted. Both store the
    /// package. The stop is the `paths.dir_holding.pre_rename` failpoint, parked, so the
    /// interleaving is the same every run.
    #[test]
    fn publishing_a_host_kernel_package_never_sees_a_data_directory_another_publish_is_making() {
        let t = test_store();
        let deb = t.root.join("built.deb");
        std::fs::write(&deb, b"deb").unwrap();
        let park = t.root.join("park");
        std::fs::create_dir(&park).unwrap();
        failpoint::arm_from_str(&format!(
            "paths.dir_holding.pre_rename:park:{}",
            park.display()
        ));

        let publish = |deb: PathBuf, stored: PathBuf, data: PathBuf, digests: PathBuf| {
            let (done, result) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap();
                let published = runtime
                    .block_on(publish_host_kernel_package(&deb, &stored, &data, &digests))
                    .map_err(|e| format!("{e:#}"));
                let _ = done.send(published);
            });
            result
        };
        // The park directory this process announces its stops in, and a stop's files in it.
        let actor = || {
            std::fs::read_dir(&park)
                .unwrap()
                .next()
                .map(|entry| entry.unwrap().path())
        };
        let stop = |seq: u32, kind: &str| actor().map(|dir| dir.join(format!("{seq:06}.{kind}")));
        let guard = std::time::Instant::now() + std::time::Duration::from_secs(120);

        let first = publish(
            deb.clone(),
            t.stored.clone(),
            t.data.clone(),
            t.digests.clone(),
        );
        while !stop(0, "reached").is_some_and(|path| path.exists()) {
            assert!(
                first.try_recv().is_err(),
                "the first publish ended without stopping while it made the data directory"
            );
            assert!(
                std::time::Instant::now() < guard,
                "the first publish never stopped while it made the data directory"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        // The second publish runs to its end. If it makes the data directory itself, it stops
        // at the same point and is let through at once.
        let second = publish(
            deb.clone(),
            t.stored.clone(),
            t.data.clone(),
            t.digests.clone(),
        );
        let second = loop {
            match second.recv_timeout(std::time::Duration::from_millis(5)) {
                Ok(published) => break published,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(e) => panic!("the second publish's thread ended without a result: {e}"),
            }
            if let Some(reached) = stop(1, "reached").filter(|path| path.exists()) {
                let go = reached.with_extension("go");
                if !go.exists() {
                    std::fs::write(go, b"").unwrap();
                }
            }
            assert!(
                std::time::Instant::now() < guard,
                "the second publish did not finish"
            );
        };
        std::fs::write(stop(0, "go").unwrap(), b"").unwrap();
        let first = first
            .recv_timeout(std::time::Duration::from_secs(120))
            .expect("the first publish did not finish once let go");

        assert_eq!(second, Ok(()), "the second publish failed");
        assert_eq!(first, Ok(()), "the first publish failed");
        assert_eq!(std::fs::read(&t.stored).unwrap(), b"deb");
        let owners = crate::reclaim::owner_dir_in(&t.data).unwrap();
        assert_eq!(crate::reclaim::record_files(&owners).len(), 0);
        // Nothing staged is left beside the data directory.
        let mut beside: Vec<_> = std::fs::read_dir(&t.root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        beside.sort();
        assert_eq!(beside, ["assets", "built.deb", "data", "digests", "park"]);
    }

    /// #2400, 5: the store is in the configured assets directory, which can be a mount point
    /// that is not mounted yet. Publishing then made `<assets>/kernels/host` in the empty
    /// mount point, on the disk under it. Nothing is created unless `<assets>/kernels`
    /// exists, and the error says what to do.
    #[tokio::test]
    async fn publishing_into_an_assets_directory_that_is_not_there_creates_nothing() {
        let t = test_store();
        let deb = t.root.join("built.deb");
        std::fs::write(&deb, b"deb").unwrap();
        let assets = t.root.join("unmounted");
        std::fs::create_dir(&assets).unwrap();
        let stored = assets.join("kernels/host/linux-image-x.deb");
        let err = publish_host_kernel_package(&deb, &stored, &t.data, &t.digests)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not mounted"), "{err:#}");
        assert_eq!(
            std::fs::read_dir(&assets).unwrap().count(),
            0,
            "publishing created directories in an assets directory that is not set up"
        );
    }

    #[test]
    fn an_empty_directory_is_an_unmounted_mount_point_only_on_its_parents_device() {
        assert!(is_unmounted_mount_point(true, Some(7), Some(7)));
        assert!(
            !is_unmounted_mount_point(true, Some(8), Some(7)),
            "a fresh volume is mounted"
        );
        assert!(!is_unmounted_mount_point(false, Some(7), Some(7)));
        assert!(!is_unmounted_mount_point(true, None, Some(7)));
    }

    #[test]
    fn the_recipe_replaces_a_checkout_path_written_with_a_trailing_slash() {
        let script = "PATCHES_DIR=\"/a/kernel/p\"\n";
        assert_eq!(
            host_kernel_recipe(script, Path::new("/a/")),
            "PATCHES_DIR=\"<repo>/kernel/p\"\n"
        );
    }

    /// #2409, 3: a data directory that exists and is empty is an unmounted mount point. The
    /// publish refuses and makes no `reclaim/` in it.
    #[tokio::test]
    async fn a_publish_makes_no_records_in_an_unmounted_data_directory() {
        let t = test_store();
        let deb = t.root.join("built.deb");
        std::fs::write(&deb, b"deb").unwrap();
        std::fs::create_dir(&t.data).unwrap();
        let err = publish_host_kernel_package(&deb, &t.stored, &t.data, &t.digests)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("is empty and on its parent"),
            "{err:#}"
        );
        assert_eq!(
            std::fs::read_dir(&t.data).unwrap().count(),
            0,
            "the publish wrote records into an unmounted data directory"
        );
        assert!(
            !t.stored.parent().unwrap().exists(),
            "the refused publish made the store directory"
        );
    }

    const PUBLISH_CHILD_DIR: &str = "FCVM_HOST_KERNEL_PUBLISH_CHILD_DIR";

    /// #2400, 4: a publish killed part way runs no teardown. Its temporary file is recorded
    /// before it exists (a `StoreTemp` with its record in the data directory's owner
    /// directory), so the next publish, which sweeps that directory, removes it once the
    /// publisher is dead. The child publishes from a FIFO the test keeps open, so it is
    /// killed in the middle of the copy.
    async fn kill_a_publish_part_way(
        test_name: &str,
    ) -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let child_layout = |root: &Path| {
            (
                root.join("built.deb"),
                root.join("assets/kernels/host/linux-image-x.deb"),
                root.join("data"),
                root.join("digests"),
            )
        };
        if let Some(root) = std::env::var_os(PUBLISH_CHILD_DIR) {
            let (fifo, stored, data, digests) = child_layout(Path::new(&root));
            let writer = fifo.clone();
            std::thread::spawn(move || {
                let mut w = std::fs::OpenOptions::new()
                    .write(true)
                    .open(&writer)
                    .unwrap();
                std::io::Write::write_all(&mut w, &[7u8; 65536]).unwrap();
                // Hold the FIFO open: the copy waits for more until the test kills us.
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(60));
                }
            });
            let _ = publish_host_kernel_package(&fifo, &stored, &data, &digests).await;
            panic!("the publish finished: the FIFO was closed");
        }

        let dir = tempfile::tempdir().unwrap();
        let (fifo, stored, data, _) = child_layout(dir.path());
        std::fs::create_dir_all(dir.path().join("assets/kernels")).unwrap();
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                &format!("setup::kernel::tests::{test_name}"),
                "--nocapture",
                "--test-threads=1",
            ])
            .env(PUBLISH_CHILD_DIR, dir.path())
            .stdout(std::process::Stdio::null());
        // The child dies with this test, so a failed assertion cannot leave it running.
        unsafe {
            use std::os::unix::process::CommandExt;
            command.pre_exec(|| {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        let store = stored.parent().unwrap().to_path_buf();
        let temp_with_data = || {
            std::fs::read_dir(&store).ok()?.flatten().find_map(|e| {
                let len = e.metadata().ok()?.len();
                (len == 65536).then(|| e.path())
            })
        };
        // Wait for the state itself: the child has copied what the FIFO holds into its temp.
        let guard = std::time::Instant::now() + std::time::Duration::from_secs(120);
        let temp = loop {
            if let Some(temp) = temp_with_data() {
                break temp;
            }
            if let Some(status) = child.try_wait().unwrap() {
                panic!("the publishing child exited ({status}) before its temp held the data");
            }
            assert!(
                std::time::Instant::now() < guard,
                "no temp holding the FIFO's 64 KiB appeared in {} within 120 s",
                store.display()
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(temp.exists(), "the killed publish removed its own temp");

        (dir, temp, stored, data)
    }

    /// The publish sweeps the owner records of its own data directory first.
    #[tokio::test]
    async fn a_publish_killed_part_way_leaves_a_temp_that_the_next_publish_removes() {
        let (dir, _temp, stored, data) = kill_a_publish_part_way(
            "a_publish_killed_part_way_leaves_a_temp_that_the_next_publish_removes",
        )
        .await;
        let store = stored.parent().unwrap().to_path_buf();
        let deb = build_test_deb(dir.path(), "fcvm-test-next", 4096);
        publish_host_kernel_package(&deb, &stored, &data, &dir.path().join("digests"))
            .await
            .unwrap();
        let left: Vec<_> = std::fs::read_dir(&store)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|name| Path::new(name) != stored.file_name().map(Path::new).unwrap())
            .collect();
        assert!(
            left.is_empty(),
            "a killed publish left {left:?} that the next publish did not remove"
        );
    }

    /// #2400, 4: every install sweeps the configured data directory's records, so a publish
    /// killed after its package was installed is cleaned by an install that returns at
    /// "already installed" without publishing.
    #[tokio::test]
    async fn the_install_sweep_removes_the_temp_of_a_killed_publish() {
        let (_dir, temp, _stored, data) =
            kill_a_publish_part_way("the_install_sweep_removes_the_temp_of_a_killed_publish").await;
        sweep_killed_publishes_in(&data).await;
        assert!(
            !temp.exists(),
            "the sweep an install runs left the killed publish's temp {}",
            temp.display()
        );
    }

    /// The sweep makes nothing in a data directory with no records (an unmounted mount point).
    #[tokio::test]
    async fn the_install_sweep_makes_nothing_without_records() {
        let dir = tempfile::tempdir().unwrap();
        sweep_killed_publishes_in(dir.path()).await;
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    /// The sweep runs before `install_host_kernel` can return at "already installed".
    #[test]
    fn the_install_sweeps_before_it_can_return_installed() {
        let source = include_str!("kernel.rs");
        let f = source.find("pub async fn install_host_kernel").unwrap();
        let body = &source[f..];
        let sweep = body
            .find("sweep_killed_publishes().await")
            .expect("no sweep");
        let installed = body.find("Host kernel already installed").unwrap();
        assert!(
            sweep < installed,
            "the sweep runs after the installed return"
        );
    }

    /// `install-host-kernel` on a box where the package is already installed (a host
    /// kernel built earlier, then another one installed over it) only selected the
    /// kernel in /etc/default/grub and never regenerated grub.cfg, so the reboot it
    /// asked for started the kernel installed last. Selecting a kernel must run
    /// update-grub, whichever path selects it.
    #[tokio::test]
    async fn selecting_a_host_kernel_regenerates_the_grub_config() {
        let dir = tempfile::tempdir().unwrap();
        let grub_default = dir.path().join("grub");
        let grub_d = dir.path().join("grub.d");
        std::fs::create_dir(&grub_d).unwrap();
        std::fs::write(&grub_default, "GRUB_DEFAULT=0\nGRUB_TIMEOUT=0\n").unwrap();
        let ran = dir.path().join("update-grub-ran");
        let update_grub = dir.path().join("update-grub");
        std::fs::write(
            &update_grub,
            format!(
                "#!/bin/sh\ncat {} > {}\n",
                grub_default.display(),
                ran.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(
            &update_grub,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();

        update_grub_config_at(
            &grub_default,
            &grub_d,
            update_grub.to_str().unwrap(),
            "6.18.60-fcvm-example",
            Some("kvm-arm.mode=nested"),
        )
        .await
        .unwrap();

        let seen = std::fs::read_to_string(&ran).expect(
            "selecting a kernel did not run update-grub, so grub.cfg keeps the old default",
        );
        assert!(
            seen.contains("with Linux 6.18.60-fcvm-example"),
            "update-grub ran before GRUB_DEFAULT named the kernel: {seen}"
        );
    }

    /// scripts/check-runner-kernel.py fails a CI job whose runner does not run the host kernel
    /// the checkout builds, and computes that kernel's release itself. It has to be the release
    /// `install_host_kernel` gives the kernel it builds into the runner image, on both
    /// architectures: with another, every job would fail on a correct runner.
    #[test]
    fn the_runner_kernel_check_names_the_host_kernel_setup_installs() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
        let plan: crate::setup::rootfs::Plan =
            toml::from_str(crate::setup::rootfs::EMBEDDED_CONFIG).unwrap();
        for (config_arch, machine) in [("amd64", "x86_64"), ("arm64", "aarch64")] {
            let host = plan.kernel_profiles["nested"][config_arch]
                .host_kernel
                .clone()
                .expect("host_kernel");
            let installed = format!(
                "{}-fcvm-{}",
                host.kernel_version,
                compute_host_kernel_sha(&host, repo).unwrap()
            );
            let output = std::process::Command::new("python3")
                .arg(repo.join("scripts/check-runner-kernel.py"))
                .args(["--print-expected", "--machine", machine])
                .output()
                .expect("run check-runner-kernel.py");
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&output.stdout).trim(),
                installed,
                "{config_arch}"
            );
        }
    }

    /// `make install-host-kernel` points the build at the scratch disk through
    /// FCVM_HOST_KERNEL_BUILD_DIR; the build script and the search for its debs
    /// must use that one directory.
    #[test]
    fn the_host_kernel_build_dir_is_the_one_the_environment_names() {
        assert_eq!(
            host_kernel_build_dir_from(Some("/scratch/kernel-build-host".into())),
            PathBuf::from("/scratch/kernel-build-host")
        );
        assert_eq!(
            host_kernel_build_dir_from(None),
            PathBuf::from("/tmp/kernel-build-host")
        );
        assert_eq!(
            host_kernel_build_dir_from(Some("".into())),
            PathBuf::from("/tmp/kernel-build-host")
        );
        assert_eq!(
            host_kernel_build_dir_from(Some("relative-build".into())),
            std::env::current_dir().unwrap().join("relative-build")
        );
    }

    fn write_executable(path: &Path, contents: &str) {
        std::fs::write(path, contents).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Whether a finished child failed only because a fixture executable was
    /// still open for writing somewhere.
    ///
    /// The outer script execs fixtures of its own (the fake `curl`, `make`,
    /// `cargo` on its PATH), and a shell reports that as exit 126 with "Text
    /// file busy" on stderr. Retrying only the direct spawn error misses
    /// every one of those, which is the shape that actually flakes.
    fn child_hit_text_file_busy(output: &std::process::Output) -> bool {
        output.status.code() == Some(126)
            && String::from_utf8_lossy(&output.stderr).contains("Text file busy")
    }

    /// Run a freshly written script, retrying "Text file busy" briefly.
    ///
    /// A sibling test thread can fork while `write_executable`'s descriptor is
    /// open; until that child execs (closing its CLOEXEC copy), execve of the
    /// script fails with ETXTBSY. The window cannot be closed from here: the
    /// libtest harness runs tests as threads in one process, so an unrelated
    /// test's `Command::spawn` can fork at any instant, and neither writing
    /// through a temp file nor renaming helps (an inherited descriptor names
    /// the same inode). Retrying both shapes — the direct spawn error and a
    /// child's 126 — covers what is observable; a still-busy fixture after
    /// the deadline fails loudly with the child's own output rather than an
    /// unwrap panic that names neither.
    fn output_retrying_etxtbsy(command: &mut std::process::Command) -> std::process::Output {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let retryable = match command.output() {
                Err(error) if error.raw_os_error() == Some(libc::ETXTBSY) => None,
                Err(error) => panic!("running the generated kernel build script: {error}"),
                Ok(output) if child_hit_text_file_busy(&output) => Some(output),
                Ok(output) => return output,
            };
            if std::time::Instant::now() >= deadline {
                match retryable {
                    Some(output) => panic!(
                        "a fixture executable stayed busy for the whole retry budget\n\
                         stdout:\n{}\nstderr:\n{}",
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    ),
                    None => panic!(
                        "the generated kernel build script stayed busy for the whole \
                         retry budget"
                    ),
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn a_busy_fixture_is_recognised_from_the_childs_own_report() {
        use std::os::unix::process::ExitStatusExt;
        let busy = std::process::Output {
            status: std::process::ExitStatus::from_raw(126 << 8),
            stdout: Vec::new(),
            stderr: b"/tmp/bin/curl: Text file busy\n".to_vec(),
        };
        assert!(child_hit_text_file_busy(&busy));

        // A genuine 126 (not executable) must NOT be retried away.
        let not_executable = std::process::Output {
            status: std::process::ExitStatus::from_raw(126 << 8),
            stdout: Vec::new(),
            stderr: b"/tmp/bin/curl: Permission denied\n".to_vec(),
        };
        assert!(!child_hit_text_file_busy(&not_executable));

        // Nor may an ordinary failure be mistaken for it.
        let ordinary = std::process::Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: Vec::new(),
            stderr: b"Text file busy\n".to_vec(),
        };
        assert!(!child_hit_text_file_busy(&ordinary));
    }

    #[test]
    fn vm_kernel_build_replaces_interrupted_cached_source_archive() {
        let tmp = tempfile::tempdir().unwrap();
        let build_dir = tmp.path().join("build");
        let fixture_dir = tmp.path().join("fixture");
        let fixture_source = fixture_dir.join("linux-1.2.3");
        let fake_bin = tmp.path().join("bin");
        let output = tmp.path().join("output/vmlinux.bin");
        std::fs::create_dir_all(&build_dir).unwrap();
        std::fs::create_dir_all(&fixture_source).unwrap();
        std::fs::create_dir_all(&fake_bin).unwrap();

        // Model a setup process killed while curl was still writing the old
        // final-name cache entry. The old implementation saw this file,
        // skipped the download, and handed truncated bytes directly to tar.
        let cached_tarball = build_dir.join("linux-1.2.3.tar.xz");
        std::fs::write(&cached_tarball, b"interrupted kernel download").unwrap();

        std::fs::write(fixture_source.join("README"), b"kernel source fixture\n").unwrap();
        let valid_tarball = tmp.path().join("valid-linux-1.2.3.tar.xz");
        let tar_status = std::process::Command::new("tar")
            .args(["-cJf"])
            .arg(&valid_tarball)
            .arg("-C")
            .arg(&fixture_dir)
            .arg("linux-1.2.3")
            .status()
            .unwrap();
        assert!(
            tar_status.success(),
            "creating kernel source fixture failed"
        );

        write_executable(
            &fake_bin.join("curl"),
            r#"#!/bin/bash
set -euo pipefail
url=""
output=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        -o) output="$2"; shift 2 ;;
        -*) shift ;;
        *) url="$1"; shift ;;
    esac
done
if [[ "$url" == *.tar.xz ]]; then
    # The invalid final-name entry remains the cache's old commit marker until
    # the complete staging archive atomically replaces it. Removing it first
    # could race another builder that has just published a valid archive.
    grep -Fq 'interrupted kernel download' "$FCVM_TEST_CACHED_TARBALL"
    cp "$FCVM_TEST_KERNEL_TARBALL" "$output"
else
    printf 'CONFIG_FUSE_FS=y\nCONFIG_DEBUG_INFO_BTF=y\n' >"$output"
fi
"#,
        );
        write_executable(
            &fake_bin.join("make"),
            r#"#!/bin/bash
set -euo pipefail
mkdir -p arch/arm64/boot
printf 'complete kernel image\n' >vmlinux
cp vmlinux arch/arm64/boot/Image
"#,
        );
        write_executable(&fake_bin.join("pahole"), "#!/bin/sh\n");
        // The x86 build strips the kernel with objcopy, which refuses this one: it is text.
        write_executable(
            &fake_bin.join("objcopy"),
            "#!/bin/sh\n[ \"$1\" = --strip-debug ] && cp \"$2\" \"$3\"\n",
        );

        let profile = KernelProfile {
            kernel_version: "1.2.3".to_string(),
            base_config_url: Some("https://fixture.invalid/base.config".to_string()),
            patches_dir: Some(String::new()),
            ..Default::default()
        };
        let script = generate_vm_kernel_build_script(
            &profile,
            "fixture",
            "0123456789ab",
            &output,
            tmp.path(),
            None,
        )
        .unwrap();
        let script_path = tmp.path().join("kernel-build.sh");
        write_executable(&script_path, &script);

        let path = std::env::var_os("PATH").unwrap_or_default();
        let status = output_retrying_etxtbsy(
            std::process::Command::new(&script_path)
                .env("BUILD_DIR", &build_dir)
                .env("FCVM_TEST_CACHED_TARBALL", &cached_tarball)
                .env("FCVM_TEST_KERNEL_TARBALL", &valid_tarball)
                .env(
                    "PATH",
                    format!("{}:{}", fake_bin.display(), path.to_string_lossy()),
                ),
        );

        assert!(
            status.status.success(),
            "generated kernel build did not recover from the interrupted archive\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&status.stdout),
            String::from_utf8_lossy(&status.stderr)
        );
        assert_eq!(std::fs::read(&output).unwrap(), b"complete kernel image\n");
        assert!(
            std::process::Command::new("xz")
                .arg("-t")
                .arg(&cached_tarball)
                .status()
                .unwrap()
                .success(),
            "the final cache entry must be a complete xz stream"
        );
    }

    /// A table with `published = false` never reaches the release download: without
    /// --build-kernels setup fails before asking GitHub for a release no job builds
    /// (#957), and says how to build it.
    #[tokio::test]
    async fn an_unpublished_profile_is_never_downloaded() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("kernel.conf");
        std::fs::write(&input, "CONFIG_KVM=y\n").unwrap();
        let profile = KernelProfile {
            kernel_version: "6.18.60".into(),
            // Nothing answers here: a download attempt fails with a connection error,
            // not with the message below.
            kernel_repo: "invalid.example/none".into(),
            build_inputs: vec![input.display().to_string()],
            published: Some(false),
            ..Default::default()
        };
        let err = ensure_custom_kernel(&profile, "experiment", true, false)
            .await
            .expect_err("an unpublished profile without --build-kernels has no kernel");
        assert_eq!(err.to_string(), unpublished_kernel_message("experiment"));
    }

    fn profile_with_inputs(build_inputs: Vec<String>) -> KernelProfile {
        KernelProfile {
            build_inputs,
            ..Default::default()
        }
    }

    #[test]
    fn profile_kernel_sha_hashes_resolved_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("kernel.conf");
        std::fs::write(&input, "CONFIG_KVM=y\n").unwrap();

        let profile = profile_with_inputs(vec![input.display().to_string()]);
        let sha = compute_profile_kernel_sha(&profile).unwrap();
        assert_eq!(sha.len(), 12);
        assert_ne!(sha, "000000000000");

        // Changing an input changes the cache key
        std::fs::write(&input, "CONFIG_KVM=y\nCONFIG_BTRFS_FS=y\n").unwrap();
        let sha2 = compute_profile_kernel_sha(&profile).unwrap();
        assert_ne!(sha, sha2);
    }

    #[test]
    fn profile_kernel_sha_errors_when_inputs_unresolvable() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist-*.patch");

        let profile = profile_with_inputs(vec![missing.display().to_string()]);
        let err = compute_profile_kernel_sha(&profile).unwrap_err();
        assert!(
            err.to_string().contains("matched no files"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn profile_kernel_sha_without_inputs_uses_constant() {
        let profile = profile_with_inputs(vec![]);
        assert_eq!(
            compute_profile_kernel_sha(&profile).unwrap(),
            "000000000000"
        );
    }

    #[test]
    fn published_profile_uses_manifest_without_source_checkout() {
        let profile = KernelProfile {
            build_inputs: vec!["kernel/not-installed.conf".to_string()],
            kernel_sha: Some("0123456789ab".to_string()),
            ..Default::default()
        };

        assert_eq!(
            compute_profile_kernel_sha_at_root(&profile, None).unwrap(),
            "0123456789ab"
        );
    }

    #[test]
    fn published_profile_rejects_manifest_that_disagrees_with_source() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("kernel.conf");
        std::fs::write(&input, "CONFIG_FUSE_FS=y\n").unwrap();

        let profile = KernelProfile {
            build_inputs: vec![input.display().to_string()],
            kernel_sha: Some("000000000000".to_string()),
            ..Default::default()
        };
        let err = compute_profile_kernel_sha_at_root(&profile, Some(dir.path())).unwrap_err();
        assert!(
            err.to_string().contains("does not match build_inputs hash"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn published_profile_rejects_malformed_manifest_sha() {
        let profile = KernelProfile {
            kernel_sha: Some("NOT-A-SHA".to_string()),
            ..Default::default()
        };
        let err = compute_profile_kernel_sha_at_root(&profile, None).unwrap_err();
        assert!(
            err.to_string().contains("12 lowercase hexadecimal"),
            "unexpected error: {err:#}"
        );
    }

    // ---------------------------------------------------------------------
    // Firecracker resolution cache (kills the git ls-remote on the hot path)
    // ---------------------------------------------------------------------

    const REPO: &str = "ejc3/firecracker";
    const BRANCH: &str = "bump-vsock-max-connections";
    const TTL: u64 = 3600;
    const PINNED_COMMIT: &str = "27305f49ab3a5d862dc56b5108713b6536d2baa7";
    const MOVED_COMMIT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    #[test]
    fn firecracker_remote_resolution_preserves_full_commit() {
        let output = format!("{PINNED_COMMIT}\trefs/heads/agent/nv2\n");
        assert_eq!(
            parse_firecracker_remote_commit(&output).unwrap(),
            PINNED_COMMIT,
            "the resolution manifest and checkout verifier need the full object id"
        );
    }

    #[test]
    fn firecracker_remote_resolution_rejects_ambiguous_or_malformed_refs() {
        let ambiguous =
            format!("{PINNED_COMMIT}\trefs/heads/release\n{MOVED_COMMIT}\trefs/tags/release\n");
        assert!(parse_firecracker_remote_commit(&ambiguous).is_err());
        assert!(parse_firecracker_remote_commit("1234\trefs/heads/main\n").is_err());
    }

    #[test]
    fn firecracker_checkout_mismatch_is_rejected() {
        let err = verify_firecracker_checkout_commit(PINNED_COMMIT, MOVED_COMMIT).unwrap_err();
        assert!(
            err.to_string().contains(PINNED_COMMIT) && err.to_string().contains(MOVED_COMMIT),
            "the mismatch error must name both identities: {err:#}"
        );
    }

    fn compute_profile_firecracker_sha_for(
        profile: &KernelProfile,
        commit_hash: &str,
        arch: &str,
        libc_tag: &str,
    ) -> String {
        let repo = profile.firecracker_repo.as_deref().unwrap_or("");
        let branch = profile.firecracker_branch.as_deref().unwrap_or("main");
        compute_firecracker_sha_for_fields(repo, branch, commit_hash, build_env(arch, libc_tag))
    }

    /// A build environment with no libseccomp pin.
    fn build_env<'a>(arch: &'a str, libc_tag: &'a str) -> FirecrackerBuildEnvironment<'a> {
        FirecrackerBuildEnvironment {
            arch,
            libc_tag,
            libseccomp: "",
        }
    }

    #[test]
    fn firecracker_cache_key_includes_target_architecture() {
        let profile = KernelProfile {
            firecracker_repo: Some(REPO.to_string()),
            firecracker_branch: Some(BRANCH.to_string()),
            ..Default::default()
        };
        let arm =
            compute_profile_firecracker_sha_for(&profile, PINNED_COMMIT, "aarch64", "glibc-2.39");
        let x86 =
            compute_profile_firecracker_sha_for(&profile, PINNED_COMMIT, "x86_64", "glibc-2.39");
        assert_ne!(
            arm, x86,
            "shared assets must not alias Firecracker binaries for different architectures"
        );
    }

    #[test]
    fn firecracker_cache_key_separates_field_boundaries() {
        let first = KernelProfile {
            firecracker_repo: Some("ejc3/fire".to_string()),
            firecracker_branch: Some("cracker".to_string()),
            ..Default::default()
        };
        let second = KernelProfile {
            firecracker_repo: Some("ejc3/firec".to_string()),
            firecracker_branch: Some("racker".to_string()),
            ..Default::default()
        };
        assert_ne!(
            compute_profile_firecracker_sha_for(&first, PINNED_COMMIT, "aarch64", "glibc-2.39"),
            compute_profile_firecracker_sha_for(&second, PINNED_COMMIT, "aarch64", "glibc-2.39"),
            "adjacent cache-key fields must not admit boundary-shifting collisions"
        );
    }

    #[test]
    fn firecracker_cache_key_includes_the_commit() {
        let profile = KernelProfile {
            firecracker_repo: Some(REPO.to_string()),
            firecracker_branch: Some(BRANCH.to_string()),
            ..Default::default()
        };
        assert_ne!(
            compute_profile_firecracker_sha_for(&profile, PINNED_COMMIT, "aarch64", "glibc-2.39"),
            compute_profile_firecracker_sha_for(&profile, MOVED_COMMIT, "aarch64", "glibc-2.39"),
            "a new commit pin on the same repository and branch must name a new binary, \
             so setup builds it instead of finding the old one"
        );
    }

    /// A libseccomp pin for tests; nothing downloads it.
    fn libseccomp_pin(version: &str) -> crate::setup::libseccomp::LibseccompConfig {
        crate::setup::libseccomp::LibseccompConfig {
            version: version.to_string(),
            archive_sha256: "ab".repeat(32),
            archives: vec!["https://example.invalid/libseccomp.tar.gz".to_string()],
        }
    }

    /// The build script links libseccomp and compiles the binary's seccomp
    /// policy with it. A binary built against one libseccomp must not be found
    /// under the name of a build against another, or against the host's own.
    #[test]
    fn firecracker_cache_key_includes_the_libseccomp_identity() {
        let name = |libc_tag: &str, libseccomp: &str| {
            compute_firecracker_sha_for_fields(
                REPO,
                BRANCH,
                PINNED_COMMIT,
                FirecrackerBuildEnvironment {
                    arch: "aarch64",
                    libc_tag,
                    libseccomp,
                },
            )
        };
        assert_eq!(
            name("libc-2.39", "0123456789ab"),
            name("libc-2.39", "0123456789ab"),
            "one build named two binaries"
        );
        assert_ne!(
            name("libc-2.39", ""),
            name("libc-2.39", "0123456789ab"),
            "a build against the host's libseccomp and one against the pin share a name"
        );
        assert_ne!(
            name("libc-2.39", "0123456789ab"),
            name("libc-2.39", "ba9876543210"),
            "builds against two libseccomp archives share a name"
        );
        assert_ne!(
            name("libc-2.3", "90123456789ab"),
            name("libc-2.39", "0123456789ab"),
            "a byte moved between the libc and libseccomp fields names the same binary"
        );
    }

    /// bench/chromium/reqbench.py computes the same name from the same fields
    /// (`firecracker_build_name`), to tie the binary a golden ran on to a commit.
    /// Its test `test_the_name_fcvm_gives_these_fields` holds this literal too.
    #[test]
    fn the_firecracker_binary_name_is_the_one_the_bench_harness_computes() {
        let eights = "8".repeat(40);
        let name = |libseccomp: &str| {
            profile_firecracker_path_for_build(
                Path::new("/store"),
                "default",
                "ejc3/firecracker",
                "agent/uffd-minor",
                &eights,
                FirecrackerBuildEnvironment {
                    arch: "aarch64",
                    libc_tag: "libc-2.39",
                    libseccomp,
                },
            )
        };
        assert_eq!(
            name("22445fa649f2"),
            Path::new("/store/firecracker-default-bfa6c545b763.bin")
        );
        assert_eq!(
            name(""),
            Path::new("/store/firecracker-default-dc3c73e0fee4.bin")
        );
    }

    /// Setup names the binary it builds from the profile's libseccomp pin, and
    /// a launch resolves the pinned commit to that name without the network. A
    /// profile without the pin names another binary: the one built against the
    /// host's library.
    #[tokio::test]
    async fn setup_and_launch_name_one_binary_for_a_libseccomp_pin() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let pin = libseccomp_pin("2.6.1");
        let profile = KernelProfile {
            firecracker_repo: Some(REPO.to_string()),
            firecracker_branch: Some(BRANCH.to_string()),
            firecracker_commit: Some(PINNED_COMMIT.to_string()),
            firecracker_libseccomp: Some(pin.clone()),
            ..Default::default()
        };
        let identity = profile_libseccomp_identity(&profile);
        assert_eq!(identity, crate::setup::libseccomp::content_hash(&pin));

        let calls = std::cell::Cell::new(0);
        let step = plan_firecracker_setup(
            dir,
            "default",
            REPO,
            BRANCH,
            Some(PINNED_COMMIT),
            &identity,
            moved_branch_remote(&calls),
        )
        .await
        .unwrap();
        let FirecrackerSetupStep::Build { path: built, .. } = step else {
            panic!("nothing is built yet, got {step:?}");
        };
        let launched = |profile: KernelProfile| async move {
            get_profile_firecracker_path_in(&profile, "default", dir)
                .await
                .unwrap()
                .expect("the profile configures a Firecracker")
        };
        assert_eq!(launched(profile.clone()).await, built);
        assert_eq!(calls.get(), 0);

        let moved_pin = KernelProfile {
            firecracker_libseccomp: Some(libseccomp_pin("2.6.2")),
            ..profile.clone()
        };
        let unpinned = KernelProfile {
            firecracker_libseccomp: None,
            ..profile
        };
        assert_eq!(profile_libseccomp_identity(&unpinned), "");
        assert_ne!(launched(moved_pin).await, built);
        assert_ne!(launched(unpinned).await, built);
    }

    /// A Firecracker build with a libseccomp pin gives rustc the archive's
    /// directory as a library search path through `--config build.rustflags`,
    /// takes cargo's flag and target variables out of the build's environment,
    /// and is refused before cargo runs when it would link another library: the
    /// archive is missing (the error names the setup step), a libseccomp sits
    /// where Firecracker's build looks first, or the checkout's configuration
    /// keeps `build.rustflags` from the link.
    #[test]
    fn the_firecracker_build_links_the_pinned_libseccomp_or_names_fcvm_setup() {
        let store = tempfile::tempdir().unwrap();
        let search = tempfile::tempdir().unwrap();
        let tree = tempfile::tempdir().unwrap();
        let (search, tree) = (search.path(), tree.path());
        let pin = libseccomp_pin("2.6.1");
        let cargo = Path::new("/usr/bin/cargo");
        let build = |pin: Option<&crate::setup::libseccomp::LibseccompConfig>| {
            firecracker_build_command(cargo, tree, pin, store.path(), search)
        };
        let args = |command: &Command| {
            command
                .as_std()
                .get_args()
                .map(|arg| arg.to_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        let removed = |command: &Command| {
            let mut names: Vec<_> = command
                .as_std()
                .get_envs()
                .map(|(name, value)| {
                    assert_eq!(value, None, "{name:?} is set");
                    name.to_str().unwrap().to_string()
                })
                .collect();
            names.sort();
            names
        };

        let error = build(Some(&pin)).expect_err("the archive is not built");
        let text = format!("{error:#}");
        assert!(
            text.contains("fcvm setup") && text.contains("libseccomp"),
            "{text}"
        );

        let archive_dir = store
            .path()
            .join(crate::setup::libseccomp::content_hash(&pin));
        std::fs::create_dir(&archive_dir).unwrap();
        std::fs::write(archive_dir.join("libseccomp.a"), b"!<arch>\n").unwrap();

        let command = build(Some(&pin)).unwrap();
        let args_with_pin = args(&command);
        assert_eq!(
            args_with_pin[..5],
            ["build", "--release", "-p", "firecracker", "--config"]
        );
        // The value is TOML that cargo reads as build.rustflags and joins with
        // the checkout's own.
        assert_eq!(args_with_pin.len(), 6);
        let config: toml::Value = toml::from_str(&args_with_pin[5]).unwrap();
        assert_eq!(
            config["build"]["rustflags"],
            toml::Value::Array(vec![
                toml::Value::String("-L".into()),
                toml::Value::String(format!("native={}", archive_dir.display())),
            ])
        );
        assert_eq!(
            removed(&command),
            [
                "CARGO_BUILD_RUSTFLAGS",
                "CARGO_BUILD_TARGET",
                "CARGO_ENCODED_RUSTFLAGS",
                "RUSTFLAGS"
            ]
        );
        assert_eq!(command.as_std().get_current_dir(), Some(tree));

        // The seccompiler-bin build of the same checkout links libseccomp too, and gets the
        // same search path and environment. The confined filter build is what runs it.
        let compiler =
            seccompiler_build_command(cargo, tree, Some(&pin), store.path(), search).unwrap();
        let compiler_args = args(&compiler);
        assert_eq!(
            compiler_args[..7],
            [
                "build",
                "--release",
                "-p",
                "seccompiler",
                "--bin",
                "seccompiler-bin",
                "--config"
            ]
        );
        assert_eq!(compiler_args[7..], args_with_pin[5..]);
        assert_eq!(removed(&compiler), removed(&command));
        let source = include_str!("kernel.rs");
        let filters = &source[source
            .find(concat!("async fn ensure_confined", "_seccomp("))
            .unwrap()..];
        let filters = &filters[..filters.find("\n}\n").unwrap()];
        assert!(
            filters.contains("seccompiler_build_command(")
                && filters.contains("ensure_libseccomp(libseccomp)"),
            "the confined filter build does not build its compiler against the pinned \
             libseccomp"
        );

        // No pin: the build links the host's library, with the command and the
        // environment as they were.
        let command = build(None).unwrap();
        assert_eq!(args(&command), ["build", "--release", "-p", "firecracker"]);
        assert!(removed(&command).is_empty());

        // A libseccomp where Firecracker's build looks first would be linked in
        // place of the pinned one.
        for shadow in ["libseccomp.so", "libseccomp.a"] {
            let shadow = search.join(shadow);
            std::fs::write(&shadow, b"").unwrap();
            let error = build(Some(&pin)).expect_err("another libseccomp would be linked");
            let text = format!("{error:#}");
            assert!(
                text.contains(shadow.to_str().unwrap()) && text.contains("2.6.1"),
                "{text}"
            );
            // Without a pin that library is the one the build is meant to link.
            build(None).unwrap();
            std::fs::remove_file(&shadow).unwrap();
        }

        // build.rustflags of the checkout's own is joined with the search path:
        // the v1.17.0-based pins set it.
        std::fs::create_dir(tree.join(".cargo")).unwrap();
        let config = tree.join(".cargo/config.toml");
        std::fs::write(
            &config,
            "[build]\ntarget-dir = \"build/cargo_target\"\nrustflags = [\"-Ccodegen-units=1\"]\n",
        )
        .unwrap();
        assert_eq!(args(&build(Some(&pin)).unwrap()), args_with_pin);
        // Flags for a target take the place of build.rustflags, and with a build
        // target cargo keeps build.rustflags from build scripts.
        for (conflict, says) in [
            (
                "[target.'cfg(target_env = \"musl\")']\nrustflags = [\"-C\", \"target-feature=+crt-static\"]\n",
                "for a target",
            ),
            (
                "[build]\ntarget = \"aarch64-unknown-linux-musl\"\n",
                "names a build target",
            ),
        ] {
            std::fs::write(&config, conflict).unwrap();
            let error = build(Some(&pin)).expect_err("the search path would not reach the link");
            assert!(format!("{error:#}").contains(says), "{error:#}");
            build(None).unwrap();
        }
    }

    /// After a build with a libseccomp pin, a build script that names a shared
    /// libseccomp fails the build, and so does cargo reporting no build script to check:
    /// the pinned archive is linked statically, so either means the search path did not
    /// reach the link. The scripts are the ones cargo's messages name, in either of its
    /// build directory layouts.
    #[test]
    fn a_build_script_linked_against_a_shared_libseccomp_fails_the_build() {
        let dir = tempfile::tempdir().unwrap();
        let artifact = |package: &str, kind: &str, path: &Path| {
            serde_json::json!({
                "reason": "compiler-artifact",
                "package_id": format!("path+file:///fc/src/{package}#1.13.0"),
                "target": {"kind": [kind], "name": "build-script-build"},
                "filenames": [path],
                "executable": null,
            })
            .to_string()
        };
        let other = dir.path().join("aws-lc-sys-build-script-build");
        std::fs::write(&other, b"\x7fELF libseccomp.so.2").unwrap();
        let verify = |messages: &[String]| {
            let built =
                crate::cargo_layout::Artifacts::parse(messages.join("\n").as_bytes()).unwrap();
            verify_build_script_links_libseccomp_statically(&built)
        };

        let error = verify(&[artifact("aws-lc-sys", "custom-build", &other)])
            .expect_err("no firecracker build script");
        assert!(
            format!("{error:#}").contains("cannot be checked"),
            "{error:#}"
        );

        for script in [
            "release/build/firecracker-0123456789abcdef/build-script-build",
            "release/build/firecracker/0123456789abcdef/out/build_script_build",
        ] {
            let script = dir.path().join(script);
            std::fs::create_dir_all(script.parent().unwrap()).unwrap();
            let messages = [
                artifact("aws-lc-sys", "custom-build", &other),
                artifact("firecracker", "custom-build", &script),
            ];
            std::fs::write(
                &script,
                b"\x7fELF libc.so.6 seccomp_export_bpf_mem libgcc_s.so.1",
            )
            .unwrap();
            verify(&messages).expect("a statically linked libseccomp");

            std::fs::write(&script, b"\x7fELF libc.so.6 libseccomp.so.2 libgcc_s.so.1").unwrap();
            let error = verify(&messages).expect_err("a shared libseccomp");
            let text = format!("{error:#}");
            assert!(
                text.contains(script.to_str().unwrap()) && text.contains("shared libseccomp"),
                "{text}"
            );
        }
    }

    /// Both builds of a Firecracker checkout find what they built through the cargo
    /// running this test, whatever its build directory layout: the firecracker binary and
    /// its build script, and seccompiler-bin. A Cargo that moves its outputs again fails
    /// here.
    #[tokio::test]
    async fn firecracker_builds_find_their_outputs_with_the_running_cargo() {
        let tree = tempfile::tempdir().unwrap();
        let tree = tree.path();
        let write = |path: &str, text: &str| {
            let path = tree.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"src/firecracker\", \"src/seccompiler\"]\nresolver = \"2\"\n",
        );
        write(
            "src/firecracker/Cargo.toml",
            "[package]\nname = \"firecracker\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write("src/firecracker/build.rs", "fn main() {}\n");
        write("src/firecracker/src/main.rs", "fn main() {}\n");
        write(
            "src/seccompiler/Cargo.toml",
            "[package]\nname = \"seccompiler\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [[bin]]\nname = \"seccompiler-bin\"\npath = \"src/main.rs\"\n",
        );
        write("src/seccompiler/src/main.rs", "fn main() {}\n");

        let cargo = cargo_program().unwrap();
        let search = tree.join("no-libseccomp-here");
        let store = tree.join("store");
        let run = |mut command: Command| async move {
            command
                .arg("--offline")
                .env("CARGO_TARGET_DIR", tree.join("build/cargo_target"));
            crate::cargo_layout::build(&mut command).await.unwrap()
        };

        let built =
            run(firecracker_build_command(&cargo, tree, None, &store, &search).unwrap()).await;
        let binary = built.executable("firecracker", "firecracker").unwrap();
        assert!(binary.is_file(), "{}", binary.display());
        verify_build_script_links_libseccomp_statically(&built).unwrap();

        let built =
            run(seccompiler_build_command(&cargo, tree, None, &store, &search).unwrap()).await;
        let compiler = built.executable("seccompiler", "seccompiler-bin").unwrap();
        assert!(compiler.is_file(), "{}", compiler.display());
    }

    /// A remote lookup that counts its calls and answers that the branch has
    /// moved past the pin, the way a force-push leaves it.
    fn moved_branch_remote(
        calls: &std::cell::Cell<u32>,
    ) -> impl FnOnce() -> std::future::Ready<Result<String>> + '_ {
        move || {
            calls.set(calls.get() + 1);
            std::future::ready(Ok(MOVED_COMMIT.to_string()))
        }
    }

    /// A built pin is kept without contacting the remote, so a branch that
    /// moves cannot fail setup on a host that already has the binary.
    #[tokio::test]
    async fn setup_keeps_a_built_pin_without_asking_the_remote() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let pinned = resolution_fixture(dir, PINNED_COMMIT);
        let calls = std::cell::Cell::new(0);

        let step = plan_firecracker_setup(
            dir,
            "default",
            REPO,
            BRANCH,
            Some(PINNED_COMMIT),
            "",
            moved_branch_remote(&calls),
        )
        .await
        .expect("a pinned binary that is built must be kept");
        assert_eq!(calls.get(), 0, "setup asked the remote about a built pin");
        match step {
            FirecrackerSetupStep::Installed {
                commit,
                path,
                record_resolution,
            } => {
                assert_eq!((commit.as_str(), path), (PINNED_COMMIT, pinned));
                assert!(
                    !record_resolution,
                    "setup would record a pin as where the branch points"
                );
            }
            other => panic!("a built pin must be kept, got {other:?}"),
        }
    }

    /// A pin that is not built yet is built from the pinned commit, whatever the
    /// branch points at, and the binary another commit of the branch left behind
    /// is not taken for it.
    #[tokio::test]
    async fn setup_builds_a_pin_the_branch_has_moved_past() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let moved = resolution_fixture(dir, MOVED_COMMIT);
        record_firecracker_resolution_in(dir, "default", REPO, BRANCH, MOVED_COMMIT, &moved);
        let calls = std::cell::Cell::new(0);

        let step = plan_firecracker_setup(
            dir,
            "default",
            REPO,
            BRANCH,
            Some(PINNED_COMMIT),
            "",
            moved_branch_remote(&calls),
        )
        .await
        .expect("a pin the branch has moved past must still build");
        assert_eq!(calls.get(), 0, "setup asked the remote about a pin");
        match step {
            FirecrackerSetupStep::Build {
                commit,
                path,
                source,
                record_resolution,
            } => {
                assert_eq!(
                    (commit.as_str(), path, source),
                    (
                        PINNED_COMMIT,
                        current_build_path(dir, PINNED_COMMIT),
                        FirecrackerSource::Pin
                    )
                );
                assert!(
                    !record_resolution,
                    "setup would record a pin as where the branch points"
                );
            }
            other => panic!("a pin that is not built must be built, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_short_pin_fails_before_the_remote_is_asked() {
        let tmp = tempfile::tempdir().unwrap();
        let calls = std::cell::Cell::new(0);
        let error = plan_firecracker_setup(
            tmp.path(),
            "default",
            REPO,
            BRANCH,
            Some("ABCDEF"),
            "",
            moved_branch_remote(&calls),
        )
        .await
        .expect_err("a short or non-canonical pin must fail before any build");
        assert!(format!("{error:#}").contains("ABCDEF"), "{error:#}");
        assert_eq!(calls.get(), 0, "setup asked the remote about a bad pin");
    }

    /// Without a pin, setup keeps or builds what the branch resolves to and
    /// records it, and keeps the branch's recorded binary when the remote cannot
    /// be reached.
    #[tokio::test]
    async fn unpinned_setup_follows_the_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let moved = resolution_fixture(dir, MOVED_COMMIT);
        record_firecracker_resolution_in(dir, "default", REPO, BRANCH, MOVED_COMMIT, &moved);

        let calls = std::cell::Cell::new(0);
        let step = plan_firecracker_setup(
            dir,
            "default",
            REPO,
            BRANCH,
            None,
            "",
            moved_branch_remote(&calls),
        )
        .await
        .unwrap();
        assert_eq!(calls.get(), 1);
        match step {
            FirecrackerSetupStep::Installed {
                commit,
                path,
                record_resolution,
            } => {
                assert_eq!((commit.as_str(), &path), (MOVED_COMMIT, &moved));
                assert!(
                    record_resolution,
                    "setup must record where the branch points"
                );
            }
            other => panic!("the branch's built commit must be kept, got {other:?}"),
        }

        let step = plan_firecracker_setup(dir, "default", REPO, BRANCH, None, "", || {
            std::future::ready(Ok(PINNED_COMMIT.to_string()))
        })
        .await
        .unwrap();
        match step {
            FirecrackerSetupStep::Build {
                commit,
                path,
                source,
                record_resolution,
            } => {
                assert_eq!(
                    (commit.as_str(), path, source),
                    (
                        PINNED_COMMIT,
                        current_build_path(dir, PINNED_COMMIT),
                        FirecrackerSource::BranchTip
                    )
                );
                assert!(
                    record_resolution,
                    "setup must record where the branch points"
                );
            }
            other => panic!("a branch commit that is not built must be built, got {other:?}"),
        }

        let step = plan_firecracker_setup(dir, "default", REPO, BRANCH, None, "", || {
            std::future::ready(Err(anyhow::anyhow!(
                "git ls-remote failed: could not resolve host"
            )))
        })
        .await
        .unwrap();
        assert!(
            matches!(&step, FirecrackerSetupStep::ReuseCached { path, .. } if *path == moved),
            "{step:?}"
        );
    }

    /// A local repository whose branch `br` holds two commits. Returns the
    /// first commit and the tip.
    fn two_commit_repo(dir: &Path) -> (String, String) {
        std::fs::create_dir_all(dir).unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args([
                    "-c",
                    "user.name=fcvm",
                    "-c",
                    "user.email=fcvm@localhost",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q", "-b", "br"]);
        for version in ["first", "second"] {
            std::fs::write(dir.join("version"), version).unwrap();
            git(&["add", "version"]);
            git(&["commit", "-q", "-m", version]);
        }
        (git(&["rev-parse", "HEAD~1"]), git(&["rev-parse", "HEAD"]))
    }

    #[tokio::test]
    async fn a_pinned_commit_behind_the_branch_tip_is_checked_out() {
        let tmp = tempfile::tempdir().unwrap();
        let remote = tmp.path().join("remote");
        let (first, _tip) = two_commit_repo(&remote);
        let build_dir = tmp.path().join("build");

        checkout_firecracker_source(
            &format!("file://{}", remote.display()),
            "br",
            &first,
            FirecrackerSource::Pin,
            &build_dir,
        )
        .await
        .expect("a pin behind the branch tip must be fetched by its hash");
        assert_eq!(
            std::fs::read_to_string(build_dir.join("version")).unwrap(),
            "first"
        );
    }

    #[tokio::test]
    async fn a_branch_checkout_must_be_the_commit_the_branch_resolved_to() {
        let tmp = tempfile::tempdir().unwrap();
        let remote = tmp.path().join("remote");
        let (first, tip) = two_commit_repo(&remote);
        let url = format!("file://{}", remote.display());

        let at_tip = tmp.path().join("tip");
        checkout_firecracker_source(&url, "br", &tip, FirecrackerSource::BranchTip, &at_tip)
            .await
            .expect("a clone of the branch checks out its tip");
        assert_eq!(
            std::fs::read_to_string(at_tip.join("version")).unwrap(),
            "second"
        );

        // The branch moved after ls-remote resolved it to `first`.
        let error = checkout_firecracker_source(
            &url,
            "br",
            &first,
            FirecrackerSource::BranchTip,
            &tmp.path().join("behind"),
        )
        .await
        .expect_err("a clone whose HEAD is not the resolved commit must not build");
        let error = format!("{error:#}");
        assert!(error.contains(&first) && error.contains(&tip), "{error}");
    }

    #[tokio::test]
    async fn a_pin_the_remote_does_not_have_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let remote = tmp.path().join("remote");
        two_commit_repo(&remote);

        let error = checkout_firecracker_source(
            &format!("file://{}", remote.display()),
            "br",
            MOVED_COMMIT,
            FirecrackerSource::Pin,
            &tmp.path().join("build"),
        )
        .await
        .expect_err("a pin the remote does not have must not build");
        assert!(format!("{error:#}").contains(MOVED_COMMIT), "{error:#}");
    }

    #[tokio::test]
    async fn configured_firecracker_pin_without_repo_is_rejected() {
        let profile = KernelProfile {
            firecracker_commit: Some(PINNED_COMMIT.to_string()),
            ..Default::default()
        };
        let error = get_configured_firecracker_for_profile(&profile, "pin-without-repo")
            .await
            .unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("firecracker_repo"), "{error}");
    }

    #[tokio::test]
    async fn missing_pinned_firecracker_never_falls_back_to_system_binary() {
        let profile = KernelProfile {
            firecracker_repo: Some(REPO.to_string()),
            firecracker_branch: Some(BRANCH.to_string()),
            firecracker_commit: Some(MOVED_COMMIT.to_string()),
            ..Default::default()
        };
        let profile_name = format!("missing-pin-{}", uuid::Uuid::new_v4());
        let error = get_configured_firecracker_for_profile(&profile, &profile_name)
            .await
            .unwrap_err();
        let error = format!("{error:#}");
        assert!(
            error.contains("Run: fcvm setup"),
            "the missing exact artifact must fail before PATH fallback: {error}"
        );
    }

    #[test]
    fn concurrent_firecracker_installs_use_unique_temp_paths() {
        let final_path = Path::new("/assets/firecracker/firecracker-nested-deadbeef.bin");
        let first = firecracker_install_temp_path(
            final_path,
            uuid::Uuid::from_u128(0x11111111111111111111111111111111),
        );
        let second = firecracker_install_temp_path(
            final_path,
            uuid::Uuid::from_u128(0x22222222222222222222222222222222),
        );
        assert_ne!(
            first, second,
            "concurrent builders must not share a temp file"
        );
        assert_eq!(first.parent(), final_path.parent());
        assert_eq!(second.parent(), final_path.parent());
    }

    #[test]
    fn concurrent_firecracker_builds_use_unique_checkout_paths() {
        let bin = Path::new("/assets/firecracker/firecracker-nested-deadbeef0000.bin");
        let first = firecracker_build_dir(
            bin,
            uuid::Uuid::from_u128(0x11111111111111111111111111111111),
        );
        let second = firecracker_build_dir(
            bin,
            uuid::Uuid::from_u128(0x22222222222222222222222222222222),
        );
        assert_ne!(
            first, second,
            "builders with different assets-dir locks must not share a checkout"
        );
    }

    /// The current build's cache path for `commit` of the fixtures' branch.
    fn current_build_path(dir: &Path, commit: &str) -> PathBuf {
        profile_firecracker_path_for_build(
            dir,
            "default",
            REPO,
            BRANCH,
            commit,
            FirecrackerBuildEnvironment::host(&libc_version_tag(), ""),
        )
    }

    /// Create a stand-in binary at the exact current-build cache path.
    fn resolution_fixture(dir: &Path, commit: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let bin = current_build_path(dir, commit);
        std::fs::write(&bin, b"fake firecracker").unwrap();
        bin
    }

    #[test]
    fn resolution_cache_hit_returns_recorded_path() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let bin = resolution_fixture(dir, PINNED_COMMIT);

        // Nothing recorded yet -> miss (caller pays the ls-remote).
        assert!(
            fresh_cached_firecracker_resolution_in(dir, "default", REPO, BRANCH, TTL).is_none()
        );

        record_firecracker_resolution_in(dir, "default", REPO, BRANCH, PINNED_COMMIT, &bin);
        assert_eq!(
            fresh_cached_firecracker_resolution_in(dir, "default", REPO, BRANCH, TTL),
            Some(bin)
        );
    }

    #[test]
    fn resolution_cache_rejects_truncated_commit_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let bin = resolution_fixture(dir, "27305f49ab3a");
        record_firecracker_resolution_in(dir, "default", REPO, BRANCH, "27305f49ab3a", &bin);

        assert!(
            fresh_cached_firecracker_resolution_in(dir, "default", REPO, BRANCH, TTL).is_none(),
            "a cache entry without the full source identity must be refreshed"
        );
    }

    #[test]
    fn resolution_cache_rejects_other_build_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let arm_path = profile_firecracker_path_for_build(
            dir,
            "default",
            REPO,
            BRANCH,
            PINNED_COMMIT,
            build_env("aarch64", "glibc-2.39"),
        );
        std::fs::write(&arm_path, b"arm firecracker").unwrap();
        record_firecracker_resolution_in(dir, "default", REPO, BRANCH, PINNED_COMMIT, &arm_path);

        assert!(
            fresh_cached_firecracker_resolution_in_for_build(
                dir,
                "default",
                REPO,
                BRANCH,
                TTL,
                build_env("x86_64", "glibc-2.39"),
            )
            .is_none(),
            "a manifest path for another architecture must not bypass the cache key"
        );
        assert!(
            fresh_cached_firecracker_resolution_in_for_build(
                dir,
                "default",
                REPO,
                BRANCH,
                TTL,
                build_env("aarch64", "musl-1.2.5"),
            )
            .is_none(),
            "a manifest path for another libc must not bypass the cache key"
        );
    }

    #[test]
    fn resolution_cache_keeps_independent_build_identities() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let arm_path = profile_firecracker_path_for_build(
            dir,
            "default",
            REPO,
            BRANCH,
            PINNED_COMMIT,
            build_env("aarch64", "glibc-2.39"),
        );
        let x86_path = profile_firecracker_path_for_build(
            dir,
            "default",
            REPO,
            BRANCH,
            PINNED_COMMIT,
            build_env("x86_64", "glibc-2.39"),
        );
        std::fs::write(&arm_path, b"arm firecracker").unwrap();
        std::fs::write(&x86_path, b"x86 firecracker").unwrap();

        record_firecracker_resolution_in_for_build(
            dir,
            "default",
            REPO,
            BRANCH,
            PINNED_COMMIT,
            &arm_path,
            build_env("aarch64", "glibc-2.39"),
        );
        record_firecracker_resolution_in_for_build(
            dir,
            "default",
            REPO,
            BRANCH,
            PINNED_COMMIT,
            &x86_path,
            build_env("x86_64", "glibc-2.39"),
        );

        assert_eq!(
            fresh_cached_firecracker_resolution_in_for_build(
                dir,
                "default",
                REPO,
                BRANCH,
                TTL,
                build_env("aarch64", "glibc-2.39"),
            ),
            Some(arm_path),
            "publishing x86 must not evict the ARM resolution manifest"
        );
        assert_eq!(
            fresh_cached_firecracker_resolution_in_for_build(
                dir,
                "default",
                REPO,
                BRANCH,
                TTL,
                build_env("x86_64", "glibc-2.39"),
            ),
            Some(x86_path),
            "both exact binaries must remain available to offline launches"
        );
    }

    #[test]
    fn offline_fallback_rejects_unidentified_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let unidentified = dir.join("firecracker-default-unidentified.bin");
        std::fs::write(&unidentified, b"unidentified firecracker").unwrap();

        assert!(
            offline_cached_firecracker_resolution_in(
                dir,
                "default",
                REPO,
                BRANCH,
                build_env("aarch64", "glibc-2.39"),
            )
            .unwrap()
            .is_none(),
            "offline launch must not select an arbitrary same-profile binary: {}",
            unidentified.display()
        );
    }

    #[test]
    fn an_unreachable_remote_keeps_the_binary_this_machine_already_built() {
        // The CI shape: every asset present, `git ls-remote` momentarily
        // unable to reach GitHub. Setup exists to make the assets present,
        // and they are, so it must not fail the job.
        let cached = PathBuf::from("/assets/firecracker/firecracker-default-abc.bin");
        let outcome = resolve_or_reuse_cached(
            Err(anyhow::anyhow!(
                "git ls-remote failed: could not resolve host"
            )),
            || Ok(Some(cached.clone())),
        )
        .expect("a cached binary must satisfy setup when the remote is unreachable");
        match outcome {
            RemoteResolutionOutcome::ReuseCached { path, error } => {
                assert_eq!(path, cached);
                assert!(
                    format!("{error:#}").contains("ls-remote"),
                    "the degrade must carry why the remote failed: {error:#}"
                );
            }
            RemoteResolutionOutcome::Resolved(commit) => {
                panic!("an unreachable remote must not yield a commit: {commit}")
            }
        }
    }

    #[test]
    fn an_unreachable_remote_with_nothing_cached_still_fails() {
        // No binary to fall back to: degrading here would report success and
        // leave the caller without firecracker.
        let error = resolve_or_reuse_cached(
            Err(anyhow::anyhow!(
                "git ls-remote failed: could not resolve host"
            )),
            || Ok(None),
        )
        .expect_err("an unreachable remote with no cached binary must fail setup");
        assert!(format!("{error:#}").contains("ls-remote"), "{error:#}");
    }

    #[test]
    fn a_reachable_remote_always_wins_over_the_cache() {
        let outcome = resolve_or_reuse_cached(Ok("deadbeef".to_string()), || {
            panic!("the cache must not be consulted when the remote answered")
        })
        .unwrap();
        assert!(matches!(
            outcome,
            RemoteResolutionOutcome::Resolved(commit) if commit == "deadbeef"
        ));
    }

    #[test]
    fn offline_fallback_reuses_only_exact_stale_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let binary = resolution_fixture(dir, PINNED_COMMIT);
        record_firecracker_resolution_in(dir, "default", REPO, BRANCH, PINNED_COMMIT, &binary);
        let manifest = firecracker_resolution_path(dir, "default", REPO, BRANCH);
        let mut entry: FirecrackerResolution =
            serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
        entry.resolved_at_secs = 1;
        std::fs::write(&manifest, serde_json::to_vec_pretty(&entry).unwrap()).unwrap();

        assert_eq!(
            offline_cached_firecracker_resolution_in(
                dir,
                "default",
                REPO,
                BRANCH,
                FirecrackerBuildEnvironment::host(&libc_version_tag(), ""),
            )
            .unwrap(),
            Some(binary)
        );
    }

    #[tokio::test]
    async fn pinned_lookup_does_not_refresh_remote_resolution_timestamp() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let profile = KernelProfile {
            firecracker_repo: Some(REPO.to_string()),
            firecracker_branch: Some(BRANCH.to_string()),
            firecracker_commit: Some(PINNED_COMMIT.to_string()),
            ..Default::default()
        };
        let binary = profile_firecracker_path_for_build(
            dir,
            "default",
            REPO,
            BRANCH,
            PINNED_COMMIT,
            FirecrackerBuildEnvironment::host(&libc_version_tag(), ""),
        );
        std::fs::write(&binary, b"pinned firecracker").unwrap();
        record_firecracker_resolution_in(dir, "default", REPO, BRANCH, PINNED_COMMIT, &binary);
        let manifest = firecracker_resolution_path(dir, "default", REPO, BRANCH);
        let mut entry: FirecrackerResolution =
            serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
        entry.resolved_at_secs = 1;
        std::fs::write(&manifest, serde_json::to_vec_pretty(&entry).unwrap()).unwrap();

        assert_eq!(
            get_profile_firecracker_path_in(&profile, "default", dir)
                .await
                .unwrap(),
            Some(binary)
        );
        let after: FirecrackerResolution =
            serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
        assert_eq!(
            after.resolved_at_secs, 1,
            "offline pinned lookup must not impersonate a new remote resolution"
        );
    }

    #[test]
    fn resolution_cache_expires_with_ttl() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let bin = resolution_fixture(dir, PINNED_COMMIT);
        record_firecracker_resolution_in(dir, "default", REPO, BRANCH, PINNED_COMMIT, &bin);

        // Age the entry past any plausible TTL by rewriting its timestamp.
        let path = firecracker_resolution_path(dir, "default", REPO, BRANCH);
        let mut entry: FirecrackerResolution =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        entry.resolved_at_secs -= 7200;
        std::fs::write(&path, serde_json::to_vec(&entry).unwrap()).unwrap();

        assert!(
            fresh_cached_firecracker_resolution_in(dir, "default", REPO, BRANCH, TTL).is_none(),
            "an entry older than the TTL must not be reused"
        );
        // A longer TTL still accepts it.
        assert!(
            fresh_cached_firecracker_resolution_in(dir, "default", REPO, BRANCH, 86_400).is_some()
        );
    }

    #[test]
    fn resolution_cache_ttl_zero_forces_refresh() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let bin = resolution_fixture(dir, PINNED_COMMIT);
        record_firecracker_resolution_in(dir, "default", REPO, BRANCH, PINNED_COMMIT, &bin);

        assert!(
            fresh_cached_firecracker_resolution_in(dir, "default", REPO, BRANCH, 0).is_none(),
            "FCVM_FIRECRACKER_RESOLVE_TTL_SECS=0 must always re-query the remote"
        );
    }

    #[test]
    fn resolution_cache_invalidated_by_repo_or_branch_change() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let bin = resolution_fixture(dir, PINNED_COMMIT);
        record_firecracker_resolution_in(dir, "default", REPO, BRANCH, PINNED_COMMIT, &bin);

        assert!(
            fresh_cached_firecracker_resolution_in(dir, "default", "other/fork", BRANCH, TTL)
                .is_none()
        );
        assert!(
            fresh_cached_firecracker_resolution_in(dir, "default", REPO, "main", TTL).is_none()
        );
        // Different profile name = different cache file.
        assert!(fresh_cached_firecracker_resolution_in(dir, "nested", REPO, BRANCH, TTL).is_none());
    }

    #[test]
    fn resolution_cache_ignores_missing_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let bin = resolution_fixture(dir, PINNED_COMMIT);
        record_firecracker_resolution_in(dir, "default", REPO, BRANCH, PINNED_COMMIT, &bin);

        std::fs::remove_file(&bin).unwrap();
        assert!(
            fresh_cached_firecracker_resolution_in(dir, "default", REPO, BRANCH, TTL).is_none(),
            "a resolution pointing at a deleted binary must not be reused"
        );
    }

    #[test]
    fn resolution_cache_ignores_corrupt_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            firecracker_resolution_path(dir, "default", REPO, BRANCH),
            b"{not json",
        )
        .unwrap();

        assert!(
            fresh_cached_firecracker_resolution_in(dir, "default", REPO, BRANCH, TTL).is_none(),
            "a corrupt cache must degrade to a remote resolution, not fail the launch"
        );
    }

    #[test]
    fn setup_style_rebuild_overwrites_the_resolution() {
        // Models `fcvm setup` after a fork rebuild: ensure_profile_firecracker
        // always re-resolves and rewrites the cache, so a launcher picks up the
        // NEW binary immediately instead of waiting out the TTL.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let old = resolution_fixture(dir, PINNED_COMMIT);
        record_firecracker_resolution_in(dir, "default", REPO, BRANCH, PINNED_COMMIT, &old);
        assert_eq!(
            fresh_cached_firecracker_resolution_in(dir, "default", REPO, BRANCH, TTL),
            Some(old.clone())
        );

        let new = resolution_fixture(dir, MOVED_COMMIT);
        record_firecracker_resolution_in(dir, "default", REPO, BRANCH, MOVED_COMMIT, &new);
        assert_eq!(
            fresh_cached_firecracker_resolution_in(dir, "default", REPO, BRANCH, TTL),
            Some(new),
            "setup must not leave launches pinned to the pre-rebuild binary"
        );
    }

    #[test]
    fn resolve_ttl_env_parsing() {
        // Pure parser (no std::env mutation — that would race the other tests in
        // this process, and env writes are not thread-safe).
        assert_eq!(
            parse_resolve_ttl(None),
            FIRECRACKER_RESOLVE_TTL_DEFAULT_SECS
        );
        assert_eq!(parse_resolve_ttl(Some("0")), 0);
        assert_eq!(parse_resolve_ttl(Some("42")), 42);
        assert_eq!(parse_resolve_ttl(Some(" 90 ")), 90);
        assert_eq!(
            parse_resolve_ttl(Some("not-a-number")),
            FIRECRACKER_RESOLVE_TTL_DEFAULT_SECS
        );
        assert_eq!(
            parse_resolve_ttl(Some("")),
            FIRECRACKER_RESOLVE_TTL_DEFAULT_SECS
        );
    }

    // resolve_cargo: `sudo fcvm setup` gets root's PATH, which has no cargo,
    // and the old bare Command::new("cargo") died with ENOENT there (the
    // Build Btrfs Kernel job). These pin the fallback ladder.

    fn fake_cargo_in(dir: &Path) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let cargo = dir.join("cargo");
        write_executable(&cargo, "#!/bin/sh\nexit 0\n");
        cargo
    }

    #[test]
    fn resolve_cargo_prefers_cargo_env() {
        let tmp = tempfile::tempdir().unwrap();
        let env_cargo = fake_cargo_in(&tmp.path().join("env-bin"));
        let path_cargo_dir = tmp.path().join("path-bin");
        fake_cargo_in(&path_cargo_dir);
        let found = resolve_cargo(
            Some(env_cargo.clone().into_os_string()),
            Some(path_cargo_dir.into_os_string()),
            &[],
        );
        assert_eq!(found, Some(env_cargo));
    }

    #[test]
    fn resolve_cargo_ignores_dangling_cargo_env() {
        let tmp = tempfile::tempdir().unwrap();
        let path_dir = tmp.path().join("path-bin");
        let path_cargo = fake_cargo_in(&path_dir);
        let found = resolve_cargo(
            Some(tmp.path().join("missing/cargo").into_os_string()),
            Some(path_dir.into_os_string()),
            &[],
        );
        assert_eq!(found, Some(path_cargo));
    }

    #[test]
    fn resolve_cargo_scans_path_entries_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        let without = tmp.path().join("without-cargo");
        std::fs::create_dir_all(&without).unwrap();
        let with = tmp.path().join("with-cargo");
        let path_cargo = fake_cargo_in(&with);
        let joined = std::env::join_paths([without, with]).unwrap();
        let found = resolve_cargo(None, Some(joined), &[]);
        assert_eq!(found, Some(path_cargo));
    }

    #[test]
    fn resolve_cargo_falls_back_to_home_rustup_install() {
        // The sudo case: PATH carries no cargo, but the invoking user's home
        // has the standard rustup layout. The old code had no fallback at all.
        let tmp = tempfile::tempdir().unwrap();
        let empty_path_dir = tmp.path().join("no-cargo-here");
        std::fs::create_dir_all(&empty_path_dir).unwrap();
        let home = tmp.path().join("home");
        let home_cargo = fake_cargo_in(&home.join(".cargo/bin"));
        let found = resolve_cargo(None, Some(empty_path_dir.into_os_string()), &[home]);
        assert_eq!(found, Some(home_cargo));
    }

    #[test]
    fn resolve_cargo_skips_non_executable_candidates() {
        // execvp skips a PATH entry it cannot execute and keeps searching;
        // resolution must do the same or a stray non-executable "cargo"
        // file turns into a hard EACCES at spawn time.
        let tmp = tempfile::tempdir().unwrap();
        let broken_dir = tmp.path().join("broken");
        std::fs::create_dir_all(&broken_dir).unwrap();
        std::fs::write(broken_dir.join("cargo"), "not a program").unwrap();
        let good_dir = tmp.path().join("good");
        let good = fake_cargo_in(&good_dir);
        let joined = std::env::join_paths([broken_dir, good_dir]).unwrap();
        let found = resolve_cargo(None, Some(joined), &[]);
        assert_eq!(found, Some(good));
    }

    #[test]
    fn resolve_cargo_returns_absolute_paths_for_relative_candidates() {
        // The build command sets current_dir(build_dir), so a relative
        // candidate validated against the caller's cwd would be re-resolved
        // by the child inside the cloned repo — a different file entirely.
        let tmp = tempfile::tempdir().unwrap();
        fake_cargo_in(&tmp.path().join("bin"));
        let prev = std::env::current_dir().unwrap();
        std::env::set_current_dir(tmp.path()).unwrap();
        let found = resolve_cargo(None, Some(std::ffi::OsString::from("bin")), &[]);
        std::env::set_current_dir(prev).unwrap();
        let found = found.expect("relative PATH entry with a real cargo resolves");
        assert!(
            found.is_absolute(),
            "resolved cargo must be absolute, got {}",
            found.display()
        );
    }

    #[test]
    fn fallback_homes_prefer_the_identity_that_executes() {
        // With a sudo invoker the child drops to that user, who typically
        // cannot traverse root's 0700 $HOME — root's cargo would spawn-fail
        // EACCES for the child, so it must not even be a candidate.
        let invoker = PathBuf::from("/home/operator");
        let root_home = PathBuf::from("/root");
        assert_eq!(
            fallback_homes_for(Some(invoker.clone()), Some(root_home.clone())),
            vec![invoker]
        );
        assert_eq!(
            fallback_homes_for(None, Some(root_home.clone())),
            vec![root_home]
        );
        assert!(fallback_homes_for(None, None).is_empty());
    }

    #[test]
    fn resolve_cargo_reports_nothing_when_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let empty = tmp.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let bare_home = tmp.path().join("bare-home");
        std::fs::create_dir_all(&bare_home).unwrap();
        let found = resolve_cargo(None, Some(empty.into_os_string()), &[bare_home]);
        assert_eq!(found, None);
    }

    /// A release kernel is installed only as the bytes its table records: an asset
    /// replaced under the same release name is refused and nothing is published.
    #[tokio::test]
    async fn a_release_kernel_whose_bytes_are_not_the_recorded_ones_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let records = tempfile::tempdir().unwrap();
        let owners = crate::reclaim::owner_dir_in(records.path()).unwrap();
        let mut kernel = b"\x7fELF\x02\x01\x01\x00".to_vec();
        kernel.resize(64, 0);
        let recorded = hex::encode(Sha256::digest(&kernel));
        let asset = dir
            .path()
            .join("vmlinux-default-1.0-x86_64-0123456789ab.bin");
        let url = format!("file://{}", asset.display());
        let dest = dir.path().join("store-vmlinux.bin");
        let no_wait = std::time::Duration::ZERO;

        let mut replaced = kernel.clone();
        replaced[63] = 1;
        std::fs::write(&asset, &replaced).unwrap();
        let err = download_kernel_into(
            crate::setup::StoreTemp::new_in(&owners, &dest).unwrap(),
            &url,
            &recorded,
            &dest,
            no_wait,
        )
        .await
        .expect_err("an asset whose bytes are not the recorded ones was accepted");
        let text = format!("{err:#}");
        assert!(
            text.contains(&recorded) && text.contains("kernel_artifact_sha256"),
            "{text}"
        );
        assert!(
            !dest.exists(),
            "a refused kernel was published at {}",
            dest.display()
        );

        std::fs::write(&asset, &kernel).unwrap();
        download_kernel_into(
            crate::setup::StoreTemp::new_in(&owners, &dest).unwrap(),
            &url,
            &recorded,
            &dest,
            no_wait,
        )
        .await
        .expect("the recorded bytes are the release");
        assert_eq!(std::fs::read(&dest).unwrap(), kernel);
    }

    /// The builds of the publishing matrix (every architecture and libc `vmm.yml` publishes,
    /// [`PUBLISHED_ARCHES`] × [`PUBLISHED_LIBCS`]) of each VMM pin of `plan` that has any build
    /// recorded, which are missing from the records or recorded with other fields. A pin with no
    /// build recorded yet is skipped: its pull request lands before `vmm.yml` publishes it.
    ///
    /// [`PUBLISHED_ARCHES`]: crate::setup::vmm_artifacts::PUBLISHED_ARCHES
    /// [`PUBLISHED_LIBCS`]: crate::setup::vmm_artifacts::PUBLISHED_LIBCS
    fn matrix_builds_missing_from_records(plan: &crate::setup::rootfs::Plan) -> Vec<String> {
        use crate::setup::vmm_artifacts::{PUBLISHED_ARCHES, PUBLISHED_LIBCS};
        let records = &plan.vmm_artifacts;
        let mut problems = Vec::new();
        let mut check = |kind: &str, commit: &str, arch: &str, libc: &str, name: String| {
            if !records.files.iter().any(|f| f.commit == commit) {
                return;
            }
            match records.find(&name) {
                None => problems.push(format!(
                    "{kind} at {commit}: {name} ({arch}, {libc}) is in vmm.yml's matrix but \
                     not recorded"
                )),
                Some(f) if f.commit != commit || f.arch != arch || f.libc != libc => {
                    problems.push(format!("{kind}: {name} is recorded as {f:?}"))
                }
                Some(_) => {}
            }
        };
        for arch in PUBLISHED_ARCHES {
            let key = match *arch {
                "x86_64" => "amd64",
                "aarch64" => "arm64",
                other => panic!("no config architecture for {other}"),
            };
            for (_, libc) in PUBLISHED_LIBCS {
                for (name, by_arch) in &plan.kernel_profiles {
                    let Some(profile) = by_arch.get(key) else {
                        continue;
                    };
                    let (Some(_), Some(commit)) = (
                        profile.firecracker_repo.as_deref(),
                        profile.firecracker_commit.as_deref(),
                    ) else {
                        continue;
                    };
                    if !profile.is_published() {
                        continue;
                    }
                    check(
                        &format!("Firecracker for profile {name}"),
                        commit,
                        arch,
                        libc,
                        firecracker_name_for(name, profile, libc, arch),
                    );
                }
                if let Some(ch) = plan.cloud_hypervisor.as_ref() {
                    let name = cloud_hypervisor_file_name(
                        &ch.repo,
                        &ch.commit,
                        arch,
                        libc,
                        &pinned_rust_toolchain().unwrap(),
                    );
                    check("Cloud Hypervisor", &ch.commit, arch, libc, name);
                }
            }
        }
        problems
    }

    /// The published kernel profiles of this architecture that build a pinned Firecracker.
    fn vmm_profiles(plan: &crate::setup::rootfs::Plan) -> Vec<(&String, &KernelProfile)> {
        plan.kernel_profiles
            .iter()
            .filter_map(|(name, by_arch)| {
                by_arch
                    .get(crate::setup::rootfs::config_arch())
                    .map(|p| (name, p))
            })
            .filter(|(_, p)| {
                p.is_published() && p.firecracker_repo.is_some() && p.firecracker_commit.is_some()
            })
            .collect()
    }

    /// The store name a host on `arch` with `libc` gives `profile`'s Firecracker. The libseccomp
    /// the build links is named for that architecture and libc too, not this host's.
    fn firecracker_name_for(name: &str, profile: &KernelProfile, libc: &str, arch: &str) -> String {
        let libseccomp = profile
            .firecracker_libseccomp
            .as_ref()
            .map(|config| crate::setup::libseccomp::content_hash_for(config, arch, libc))
            .unwrap_or_default();
        let build = FirecrackerBuildEnvironment {
            arch,
            libc_tag: libc,
            libseccomp: &libseccomp,
        };
        profile_firecracker_path_for_build(
            Path::new(""),
            name,
            profile.firecracker_repo.as_deref().unwrap(),
            profile.firecracker_branch.as_deref().unwrap_or("main"),
            profile.firecracker_commit.as_deref().unwrap(),
            build,
        )
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned()
    }

    fn repo_plan() -> crate::setup::rootfs::Plan {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/rootfs-config.toml");
        crate::setup::rootfs::load_config(Some(path)).unwrap().0
    }

    /// Every build of vmm.yml's matrix is recorded for each pin that has builds recorded, so the
    /// self-hosted lanes, which run on the matrix's libcs, install instead of build. It does not
    /// depend on this host's libc: a host outside the matrix builds locally (the next test).
    #[test]
    fn every_build_of_the_publishing_matrix_is_recorded_wherever_its_pins_are() {
        let problems = matrix_builds_missing_from_records(&repo_plan());
        assert!(problems.is_empty(), "{problems:#?}");
    }

    /// A host whose libc vmm.yml does not publish for finds no recorded build named as it names
    /// its own, so the install reports none and setup builds the VMM locally; nothing is
    /// downloaded and nothing fails.
    #[tokio::test]
    async fn a_host_libc_outside_the_publishing_matrix_builds_locally() {
        let plan = repo_plan();
        let dir = tempfile::tempdir().unwrap();
        let arch = std::env::consts::ARCH;
        let mut names: Vec<String> = vmm_profiles(&plan)
            .into_iter()
            .map(|(name, profile)| firecracker_name_for(name, profile, "libc-9.99", arch))
            .collect();
        if let Some(ch) = plan.cloud_hypervisor.as_ref() {
            names.push(cloud_hypervisor_file_name(
                &ch.repo,
                &ch.commit,
                arch,
                "libc-9.99",
                &pinned_rust_toolchain().unwrap(),
            ));
        }
        assert!(!names.is_empty());
        for name in names {
            let dest = dir.path().join(&name);
            let installed = crate::setup::vmm_artifacts::install(
                &plan.vmm_artifacts,
                &dest,
                std::time::Duration::ZERO,
                |_| bail!("no build should reach the check"),
            )
            .await
            .unwrap_or_else(|e| panic!("{name}: an unrecorded build is an error: {e:#}"));
            assert!(!installed, "{name} was installed");
            assert!(!dest.exists());
        }
    }

    /// The check above on records written for it: the full matrix is clean, and one build of
    /// it missing is a finding, whichever libc this host has.
    #[test]
    fn a_matrix_build_missing_from_the_records_is_a_finding() {
        use crate::setup::vmm_artifacts::{VmmArtifact, PUBLISHED_ARCHES, PUBLISHED_LIBCS};
        let mut plan = repo_plan();
        let mut files = Vec::new();
        for arch in PUBLISHED_ARCHES {
            let key = if *arch == "x86_64" { "amd64" } else { "arm64" };
            for (_, libc) in PUBLISHED_LIBCS {
                for (name, by_arch) in &plan.kernel_profiles {
                    let Some(profile) = by_arch.get(key) else {
                        continue;
                    };
                    if !profile.is_published() || profile.firecracker_commit.is_none() {
                        continue;
                    }
                    files.push(VmmArtifact {
                        name: firecracker_name_for(name, profile, libc, arch),
                        commit: profile.firecracker_commit.clone().unwrap(),
                        arch: arch.to_string(),
                        libc: libc.to_string(),
                        sha256: "a".repeat(64),
                    });
                }
            }
        }
        assert!(!files.is_empty());
        plan.vmm_artifacts.files = files;
        assert_eq!(
            matrix_builds_missing_from_records(&plan),
            Vec::<String>::new()
        );
        let gone = plan.vmm_artifacts.files.remove(0);
        let found = matrix_builds_missing_from_records(&plan);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains(&gone.name), "{found:?}");
    }

    /// PUBLISHED_LIBCS names what decides each libc tag; vmm.yml's legs are those: a host leg
    /// on the Ubuntu 24.04 runners and a container leg in the bookworm test image, per
    /// architecture.
    #[test]
    fn the_publishing_matrix_is_the_one_vmm_yml_builds() {
        use crate::setup::vmm_artifacts::{PUBLISHED_ARCHES, PUBLISHED_LIBCS};
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let workflow: serde_norway::Value = serde_norway::from_str(
            &std::fs::read_to_string(root.join(".github/workflows/vmm.yml")).unwrap(),
        )
        .unwrap();
        for arch in PUBLISHED_ARCHES {
            let job = &workflow["jobs"][format!("build-{arch}").as_str()];
            let runner = job["runs-on"]
                .as_str()
                .unwrap_or_else(|| panic!("build-{arch} has no runner"));
            assert!(
                runner.starts_with(PUBLISHED_LIBCS[0].0),
                "build-{arch} runs on {runner}"
            );
            let legs: Vec<&str> = job["strategy"]["matrix"]["libc"]
                .as_sequence()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            assert_eq!(legs, ["host", "container"], "build-{arch}");
        }
        let containerfile = std::fs::read_to_string(root.join("Containerfile")).unwrap();
        let from = containerfile
            .lines()
            .find(|l| l.starts_with("FROM "))
            .unwrap();
        assert!(
            from.contains(PUBLISHED_LIBCS[1].0),
            "the test image is {from}"
        );
    }
}
