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
    (
        "seccomp-allow-vsock.sh",
        include_bytes!("../../scripts/container-runtime/seccomp-allow-vsock.sh"),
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
    store_dir(&dir, super::sudo_invoker())?;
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

/// Make the archive store `dir` and hand it to `invoker`, the user who ran `sudo fcvm setup`,
/// on every call. A root setup that failed before publishing an archive, or a later one for a
/// new runtime version, must leave a directory the next rootless setup can write its download
/// temporary and build directory into.
fn store_dir(dir: &Path, invoker: Option<&nix::unistd::User>) -> Result<()> {
    crate::paths::ensure_dir(dir).with_context(|| format!("creating {}", dir.display()))?;
    super::give_store_entry_to(dir, invoker);
    Ok(())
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

    /// Runs seccomp-allow-vsock.sh on `input`, returning the profile it wrote, or None when it
    /// failed (and then it must have written nothing).
    fn allow_vsock(input: &Path) -> Option<serde_json::Value> {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("seccomp.json");
        let status = std::process::Command::new("bash")
            .arg(repo().join("scripts/container-runtime/seccomp-allow-vsock.sh"))
            .arg(input)
            .arg(&out)
            .status()
            .unwrap();
        if !status.success() {
            let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
            assert!(left.is_empty(), "a failed transform left files: {left:?}");
            return None;
        }
        Some(serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap())
    }

    /// Given podman v6.2.1's vendored default profile, the transform removes the socket rule
    /// that answers AF_VSOCK with EPERM and the AF_VSOCK exclusion on the CAP_AUDIT_WRITE
    /// socket rule, and changes nothing else. Given its own output, which has neither rule, it
    /// fails, so the build stops when a podman bump moves either rule.
    #[test]
    fn the_seccomp_transform_removes_exactly_the_two_af_vsock_rules() {
        let fixture = repo().join("tests/fixtures/podman-seccomp/v6.2.1-seccomp.json");
        let upstream: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&fixture).unwrap()).unwrap();
        let out = allow_vsock(&fixture).expect("the transform failed on upstream's profile");

        let mut expected = upstream.clone();
        let rules = expected["syscalls"].as_array_mut().unwrap();
        let socket = |rule: &serde_json::Value| {
            rule["names"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| n == "socket")
        };
        let eperm = rules
            .iter()
            .position(|r| socket(r) && r["action"] == "SCMP_ACT_ERRNO" && r["errnoRet"] == 1)
            .unwrap();
        rules.remove(eperm);
        let allow = rules
            .iter()
            .position(|r| socket(r) && r["includes"]["caps"][0] == "CAP_AUDIT_WRITE")
            .unwrap();
        rules[allow]["args"] = serde_json::json!([]);
        assert_eq!(out, expected);
        assert_eq!(
            out["syscalls"].as_array().unwrap().len() + 1,
            upstream["syscalls"].as_array().unwrap().len()
        );

        let dir = tempfile::tempdir().unwrap();
        let transformed = dir.path().join("transformed.json");
        std::fs::write(&transformed, serde_json::to_vec(&out).unwrap()).unwrap();
        assert!(
            allow_vsock(&transformed).is_none(),
            "the transform accepted a profile without the AF_VSOCK rules"
        );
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

#[cfg(all(test, feature = "privileged-tests"))]
mod root_handback_tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    /// `sudo fcvm setup` makes the archive store as root. Left root-owned, a rootless setup
    /// could not create its download temporary or build directory there after a root setup
    /// failed before publishing an archive, or when a new runtime version needs building.
    /// The second call covers a store an earlier root run left root-owned.
    #[test]
    fn a_root_setup_hands_the_container_runtime_store_to_the_sudo_user() {
        assert!(
            nix::unistd::Uid::effective().is_root(),
            "this test needs root: run it with make test-root"
        );
        let nobody = nix::unistd::User::from_name("nobody")
            .expect("passwd lookup")
            .expect("user nobody exists");
        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().join("container-runtime");
        let owner = || std::fs::metadata(&dir).unwrap().uid();

        store_dir(&dir, Some(&nobody)).unwrap();
        assert_eq!(
            owner(),
            nobody.uid.as_raw(),
            "a new store is not the sudo user's"
        );

        std::os::unix::fs::chown(&dir, Some(0), Some(0)).unwrap();
        store_dir(&dir, Some(&nobody)).unwrap();
        assert_eq!(
            owner(),
            nobody.uid.as_raw(),
            "a store an earlier root run left root-owned is not the sudo user's"
        );
    }
}
