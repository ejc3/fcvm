//! The guest's container runtime: upstream podman, crun, conmon and netavark, built by
//! `scripts/container-runtime-build.sh` from the pins in `scripts/container-runtime/`.
//!
//! The archive is named `container-runtime-<key>-<arch>.tar.xz`, where `<key>` is the first
//! 12 hex digits of the SHA-256 over every file of `scripts/container-runtime/` (its name, a
//! NUL, its bytes, a NUL, in name order). vmm.yml publishes it and records it in
//! `[vmm_artifacts]`; setup installs the recorded archive whose name it computes, checked
//! against its digest, and otherwise builds it with the embedded copy of the script.

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// Every file of `scripts/container-runtime/`, in name order. A test checks the list against
/// the directory.
const INPUTS: &[(&str, &[u8])] = &[
    (
        "build-in-container.sh",
        include_bytes!("../../scripts/container-runtime/build-in-container.sh"),
    ),
    (
        "conmon-exec-console-race.patch",
        include_bytes!("../../scripts/container-runtime/conmon-exec-console-race.patch"),
    ),
    (
        "pins.env",
        include_bytes!("../../scripts/container-runtime/pins.env"),
    ),
    (
        "policy.json",
        include_bytes!("../../scripts/container-runtime/policy.json"),
    ),
];

/// The build driver, run from a copy of the tree layout it expects.
const BUILD_SCRIPT: &[u8] = include_bytes!("../../scripts/container-runtime-build.sh");

/// The first 12 hex digits of the SHA-256 over the build's inputs.
pub fn input_key() -> String {
    let mut hasher = Sha256::new();
    for (name, bytes) in INPUTS {
        hasher.update(name.as_bytes());
        hasher.update([0u8]);
        hasher.update(bytes);
        hasher.update([0u8]);
    }
    hex::encode(hasher.finalize())[..12].to_string()
}

/// The archive's file name for `arch` (`std::env::consts::ARCH`).
pub fn archive_name(arch: &str) -> String {
    format!("container-runtime-{}-{arch}.tar.xz", input_key())
}

/// The archive for this host's architecture under `<assets_dir>/container-runtime/`: the
/// recorded build when `[vmm_artifacts]` has one by this name, else a local build.
pub async fn ensure(
    assets_dir: &Path,
    artifacts: &super::vmm_artifacts::VmmArtifacts,
) -> Result<PathBuf> {
    let dir = assets_dir.join("container-runtime");
    let dest = dir.join(archive_name(std::env::consts::ARCH));
    if dest.is_file() {
        return Ok(dest);
    }
    crate::paths::ensure_dir(&dir).with_context(|| format!("creating {}", dir.display()))?;
    match super::vmm_artifacts::install(artifacts, &dest, std::time::Duration::from_secs(2), |_| {
        Ok(())
    })
    .await
    {
        Ok(true) => return Ok(dest),
        Ok(false) => {}
        Err(e) => tracing::warn!(
            error = %format!("{e:#}"),
            "the recorded container runtime did not install; building it locally"
        ),
    }
    build_locally(&dir, &dest).await?;
    Ok(dest)
}

/// Run the embedded build script into a temporary directory and publish its archive at
/// `dest` by rename.
async fn build_locally(dir: &Path, dest: &Path) -> Result<()> {
    let tree = tempfile::Builder::new()
        .prefix(".container-runtime-build-")
        .tempdir_in(dir)
        .context("creating the container runtime build directory")?;
    let scripts = tree.path().join("scripts");
    let inputs = scripts.join("container-runtime");
    crate::paths::ensure_dir(&inputs)?;
    for (name, bytes) in INPUTS {
        std::fs::write(inputs.join(name), bytes)?;
    }
    use std::os::unix::fs::PermissionsExt;
    let script = scripts.join("container-runtime-build.sh");
    std::fs::write(&script, BUILD_SCRIPT)?;
    for path in [&script, &inputs.join("build-in-container.sh")] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    }
    let out = tree.path().join("out");
    println!("  → Building the guest container runtime (podman, crun, conmon, netavark)...");
    let status = tokio::process::Command::new("bash")
        .arg(&script)
        .arg(&out)
        .status()
        .await
        .context("running the container runtime build")?;
    if !status.success() {
        bail!("the container runtime build failed ({status})");
    }
    let name = dest.file_name().context("archive path has no file name")?;
    let built = out.join(name);
    if !built.is_file() {
        bail!(
            "the container runtime build did not produce {}",
            built.display()
        );
    }
    std::fs::rename(&built, dest).with_context(|| format!("publishing {}", dest.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }

    /// The embedded inputs are exactly the directory's files, in name order, so the key
    /// covers every input the build reads.
    #[test]
    fn the_embedded_inputs_are_the_whole_input_directory() {
        let mut on_disk: Vec<String> = std::fs::read_dir(repo().join("scripts/container-runtime"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        on_disk.sort();
        let embedded: Vec<&str> = INPUTS.iter().map(|(n, _)| *n).collect();
        assert_eq!(embedded, on_disk);
        for (name, bytes) in INPUTS {
            assert_eq!(
                *bytes,
                std::fs::read(repo().join("scripts/container-runtime").join(name)).unwrap(),
                "{name}"
            );
        }
    }

    /// fcvm and the build script name the archive the same way, so setup finds the archive
    /// vmm.yml published.
    #[test]
    fn fcvm_names_the_archive_as_the_build_script_does() {
        let out = std::process::Command::new("bash")
            .arg(repo().join("scripts/container-runtime-build.sh"))
            .arg("--name")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8(out.stdout).unwrap().trim(),
            archive_name(std::env::consts::ARCH)
        );
    }
}
