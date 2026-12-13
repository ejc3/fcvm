//! The guest's container runtime: upstream podman, crun, conmon and netavark, built by
//! `scripts/container-runtime-build.sh` from the pins in `scripts/container-runtime/`.
//!
//! The archive is named `container-runtime-<key>-<arch>.tar.xz`, where `<key>` is the first
//! 12 hex digits of the SHA-256 over every file of `scripts/container-runtime/` and then the
//! driver `container-runtime-build.sh` (each its name, a NUL, its bytes, a NUL; the directory's
//! files in name order). vmm.yml publishes it and records it in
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

/// The first 12 hex digits of the SHA-256 over the build's inputs: the input directory's
/// files, then the driver, which packs the archive.
pub fn input_key() -> String {
    let mut hasher = Sha256::new();
    for (name, bytes) in INPUTS
        .iter()
        .copied()
        .chain([("container-runtime-build.sh", BUILD_SCRIPT)])
    {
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
    build_locally(&dest).await?;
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

/// Run the embedded build script into a staging directory beside `dest` and publish its
/// archive at `dest` by rename.
async fn build_locally(dest: &Path) -> Result<()> {
    build_with(&crate::reclaim::owner_dir()?, dest, BUILD_SCRIPT).await
}

/// [`build_locally`] with the reclaim owner directory `owners` and the build script
/// `script_bytes`, for tests.
///
/// The staging directory is a [`super::StoreTemp`]: it is recorded with an owner before it is
/// made, so a SIGKILLed setup leaves it to the next reclaim sweep rather than in the store for
/// good, and the build script inherits the owner's lock, so no sweep removes the directory
/// while a build that outlived setup still writes it. Dropping it removes it, archive
/// published or not.
async fn build_with(owners: &Path, dest: &Path, script_bytes: &[u8]) -> Result<()> {
    let tree = super::StoreTemp::new_in(owners, dest)?;
    let scripts = tree.path().join("scripts");
    let inputs = scripts.join("container-runtime");
    crate::paths::ensure_dir(&inputs).context("creating the container runtime build directory")?;
    for (name, bytes) in INPUTS {
        std::fs::write(inputs.join(name), bytes)?;
    }
    use std::os::unix::fs::PermissionsExt;
    let script = scripts.join("container-runtime-build.sh");
    std::fs::write(&script, script_bytes)?;
    for path in [&script, &inputs.join("build-in-container.sh")] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    }
    let out = tree.path().join("out");
    println!("  → Building the guest container runtime (podman, crun, conmon, netavark)...");
    let status = tree
        .command("bash")?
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
    // The build may run under any umask; a rootless setup after a root one reads the archive.
    std::fs::set_permissions(&built, std::fs::Permissions::from_mode(0o644))
        .with_context(|| format!("making {} readable", built.display()))?;
    std::fs::rename(&built, dest).with_context(|| format!("publishing {}", dest.display()))?;
    super::give_store_entry_to_invoker(dest);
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
        assert!(
            std::process::Command::new("jq")
                .arg("--version")
                .output()
                .is_ok_and(|out| out.status.success()),
            "jq is not installed: the seccomp transform's tests run it on the host"
        );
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

    /// Anything but exactly one JSON document fails the transform and writes nothing: jq
    /// evaluates its guard once per input, so an empty file passed with no output at all and
    /// two profiles passed as two.
    #[test]
    fn the_seccomp_transform_refuses_input_that_is_not_one_profile() {
        let fixture =
            std::fs::read(repo().join("tests/fixtures/podman-seccomp/v6.2.1-seccomp.json"))
                .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty.json");
        std::fs::write(&empty, b"").unwrap();
        let two = dir.path().join("two.json");
        std::fs::write(&two, [fixture.as_slice(), fixture.as_slice()].concat()).unwrap();
        for input in [&empty, &two] {
            assert!(
                allow_vsock(input).is_none(),
                "the transform accepted {}",
                input.display()
            );
        }
    }

    /// An OUT that is a directory fails the transform rather than receiving the profile under
    /// another name inside it.
    #[test]
    fn the_seccomp_transform_refuses_a_directory_as_out() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("seccomp.json");
        std::fs::create_dir(&out).unwrap();
        let status = std::process::Command::new("bash")
            .arg(repo().join("scripts/container-runtime/seccomp-allow-vsock.sh"))
            .arg(repo().join("tests/fixtures/podman-seccomp/v6.2.1-seccomp.json"))
            .arg(&out)
            .status()
            .unwrap();
        assert!(
            !status.success(),
            "the transform wrote into the directory {}",
            out.display()
        );
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0);
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            1,
            "a temporary was left"
        );
    }

    /// The key covers the build driver as well as the input directory: the driver packs the
    /// archive (tar and xz options), so a change to it changes the archive's bytes.
    #[test]
    fn the_archive_key_covers_the_build_driver() {
        let mut hasher = Sha256::new();
        for (name, bytes) in INPUTS
            .iter()
            .copied()
            .chain([("container-runtime-build.sh", BUILD_SCRIPT)])
        {
            hasher.update(name.as_bytes());
            hasher.update([0u8]);
            hasher.update(bytes);
            hasher.update([0u8]);
        }
        assert_eq!(input_key(), hex::encode(hasher.finalize())[..12]);
    }

    /// With a host proxy set, the driver hands the builder the proxy and the host's CA bundle,
    /// and the builder points apt at the archive over HTTPS through it before its first
    /// `apt-get update`, as fcvm setup's package download does: a proxy that only tunnels
    /// refuses apt's plain-HTTP requests. The engine here records its arguments and its
    /// environment and fails. The proxy reaches the engine by name only: a proxy URL can carry
    /// credentials, and an argument is readable by every local user and printed by anything
    /// that shows the command line.
    #[test]
    fn the_build_driver_hands_the_host_proxy_to_the_builder() {
        let dir = tempfile::tempdir().unwrap();
        let args = dir.path().join("args");
        let engine = dir.path().join("engine");
        std::fs::write(
            &engine,
            format!(
                "#!/bin/sh\n[ \"$1\" = run ] && printf '%s\\n' \"$@\" > {args} && \\\n\
                 printf '%s\\n' \"$https_proxy\" > {args}.env\nexit 1\n",
                args = args.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&engine, std::fs::Permissions::from_mode(0o755)).unwrap();
        let status = std::process::Command::new("bash")
            .arg(repo().join("scripts/container-runtime-build.sh"))
            .arg(dir.path().join("out"))
            .env("CONTAINER_ENGINE", &engine)
            .env_remove("http_proxy")
            .env_remove("HTTP_PROXY")
            .env_remove("HTTPS_PROXY")
            .env("https_proxy", "http://agent:s3cret@tunnel.example:3128")
            .status()
            .unwrap();
        assert!(!status.success());
        let args = std::fs::read_to_string(&args).unwrap();
        let args: Vec<&str> = args.lines().collect();
        let passed = |flag: &str, value: &str| args.windows(2).any(|w| w == [flag, value]);
        assert!(
            !args.iter().any(|arg| arg.contains("s3cret")),
            "the proxy's credentials are on the engine's command line"
        );
        assert!(passed("-e", "https_proxy"), "{args:?}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("args.env"))
                .unwrap()
                .trim(),
            "http://agent:s3cret@tunnel.example:3128",
            "the engine did not get the proxy in its environment"
        );
        let ca = [
            "/etc/ssl/certs/ca-certificates.crt",
            "/etc/pki/tls/certs/ca-bundle.crt",
        ]
        .into_iter()
        .find(|path| Path::new(path).is_file())
        .expect("this host has a CA bundle");
        assert!(
            passed("-v", &format!("{ca}:/run/fcvm-host-ca.crt:ro")),
            "{args:?}"
        );

        let builder = std::str::from_utf8(
            INPUTS
                .iter()
                .find(|(n, _)| *n == "build-in-container.sh")
                .unwrap()
                .1,
        )
        .unwrap();
        let update = builder.find("apt-get update").unwrap();
        for step in [
            "sed -i 's#http://#https://#g' /etc/apt/sources.list.d/*.sources",
            "Acquire::https::CaInfo \"/run/fcvm-host-ca.crt\"",
        ] {
            let at = builder
                .find(step)
                .unwrap_or_else(|| panic!("the builder has no {step}"));
            assert!(at < update, "the builder runs {step} after apt-get update");
        }
    }

    /// With the host's CA bundle mounted, every downloader in the builder trusts it, not apt
    /// alone: behind a proxy that intercepts TLS with a CA only the host trusts, the Go and
    /// Rust downloads, git fetches and cargo would otherwise fail verification. Each variable
    /// is set before the builder's first download.
    #[test]
    fn the_builder_trusts_the_mounted_host_ca_for_every_download() {
        let builder = std::str::from_utf8(
            INPUTS
                .iter()
                .find(|(n, _)| *n == "build-in-container.sh")
                .unwrap()
                .1,
        )
        .unwrap();
        let first_download = builder.find("apt-get update").unwrap();
        for var in [
            "SSL_CERT_FILE",
            "CURL_CA_BUNDLE",
            "GIT_SSL_CAINFO",
            "CARGO_HTTP_CAINFO",
        ] {
            let set = format!("export {var}=/run/fcvm-host-ca.crt");
            let at = builder
                .find(&set)
                .unwrap_or_else(|| panic!("the builder never runs `{set}`"));
            assert!(
                at < first_download,
                "the builder sets {var} after its first download"
            );
        }
    }

    /// The driver stops a build that outlives its deadline and removes the build container,
    /// so a stalled fetch cannot hold setup, and the rootfs lock setup holds around it, for
    /// good. The engine here records each call; its `run` never returns.
    #[test]
    fn the_build_driver_stops_a_build_past_its_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let calls = dir.path().join("calls");
        let engine = dir.path().join("engine");
        std::fs::write(
            &engine,
            format!(
                "#!/bin/sh\necho \"$*\" >> {calls}\n[ \"$1\" = run ] || exit 0\n\
                 for a; do case \"$a\" in *:/out) out=${{a%:/out}};; esac; done\n\
                 mkdir -p \"$out/locked\" && touch \"$out/locked/f\" && chmod 555 \"$out/locked\"\n\
                 echo \"$out\" > {calls}.out\nexec sleep 600\n",
                calls = calls.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&engine, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut child = std::process::Command::new("bash")
            .arg(repo().join("scripts/container-runtime-build.sh"))
            .arg(dir.path().join("out"))
            .env("CONTAINER_ENGINE", &engine)
            .env("FCVM_CONTAINER_RUNTIME_BUILD_SECS", "1")
            .env_remove("http_proxy")
            .env_remove("HTTP_PROXY")
            .env_remove("https_proxy")
            .env_remove("HTTPS_PROXY")
            .env_remove("no_proxy")
            .env_remove("NO_PROXY")
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // The driver's exit is the event; this only guards against a hang.
        let guard = std::time::Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if guard.elapsed() > std::time::Duration::from_secs(60) {
                child.kill().unwrap();
                panic!("the driver was still waiting on the build after 60 s with a 1 s deadline");
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        };
        assert!(!status.success());
        let mut stderr = String::new();
        use std::io::Read;
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        assert!(
            stderr.contains("FCVM_CONTAINER_RUNTIME_BUILD_SECS"),
            "{stderr}"
        );
        // The engine left a directory in the build's work tree the driver cannot remove, as a
        // builder running as another user can; the container must still be removed.
        let out = std::fs::read_to_string(calls.with_extension("out")).unwrap();
        let work = Path::new(out.trim()).parent().unwrap().to_path_buf();
        let _ = std::process::Command::new("chmod")
            .arg("-R")
            .arg("u+w")
            .arg(&work)
            .status();
        let _ = std::fs::remove_dir_all(&work);
        let calls = std::fs::read_to_string(&calls).unwrap();
        let name = calls
            .lines()
            .find(|l| l.starts_with("run "))
            .and_then(|l| l.split_whitespace().skip_while(|w| *w != "--name").nth(1))
            .unwrap_or_else(|| panic!("the build container has no name: {calls}"));
        assert!(
            calls.lines().any(|l| l == format!("rm -f {name}")),
            "the driver did not remove the build container {name}: {calls}"
        );
    }

    /// A local build publishes an archive every user can read, whatever umask the build ran
    /// under: a rootless setup after `sudo fcvm setup` reads it into the setup VM.
    #[tokio::test]
    async fn a_local_build_publishes_a_readable_archive() {
        let tmp = tempfile::tempdir().unwrap();
        let owners = crate::reclaim::owner_dir_in(&tmp.path().join("data")).unwrap();
        let dest = tmp.path().join(archive_name("test"));
        let script = format!(
            "umask 077\nmkdir -p \"$1\"\necho archive > \"$1/{}\"\n",
            archive_name("test")
        );
        build_with(&owners, &dest, script.as_bytes()).await.unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644, "the archive was published with mode {mode:o}");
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

    /// The local build stages in a directory recorded with a reclaim owner before it is
    /// made, and the build script holds that owner's lock, so a setup SIGKILLed mid-build
    /// leaves the directory to the next sweep instead of in the store for good. The script
    /// below reports what it sees and fails; the directory and its record are gone after.
    #[tokio::test]
    async fn the_local_build_stages_in_a_recorded_directory_its_script_holds() {
        let tmp = tempfile::tempdir().unwrap();
        let owners = crate::reclaim::owner_dir_in(&tmp.path().join("data")).unwrap();
        let store = tmp.path().join("store");
        crate::paths::ensure_dir(&store).unwrap();
        let dest = store.join(archive_name("test"));
        let report = tmp.path().join("report");
        let script = format!(
            r#"tree=$(dirname "$1")
echo "tree $tree" > {report}
for fd in /proc/$$/fd/*; do
  l=$(readlink "$fd")
  case "$l" in *.lock) echo "lock $l" >> {report}; cat "${{l%.lock}}.json" >> {report}; echo >> {report};; esac
done
exit 1
"#,
            report = report.display()
        );
        let err = build_with(&owners, &dest, script.as_bytes())
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("build failed"), "{err:#}");
        let report = std::fs::read_to_string(&report).unwrap();
        let tree = report
            .lines()
            .find_map(|l| l.strip_prefix("tree "))
            .expect("the script ran");
        assert!(
            tree.starts_with(&format!("{}.", dest.display())) && tree.ends_with(".tmp"),
            "the build staged in {tree}, not a store temp beside {}",
            dest.display()
        );
        let locks: Vec<&str> = report.lines().filter(|l| l.starts_with("lock ")).collect();
        assert!(
            locks.len() == 1 && locks[0].contains(&*owners.to_string_lossy()),
            "the build script held {locks:?}, not one owner lock in {}",
            owners.display()
        );
        assert!(
            report.contains(tree),
            "the held owner's record does not name the staging directory:\n{report}"
        );
        assert!(!Path::new(tree).exists(), "{tree} was left behind");
        assert_eq!(crate::reclaim::record_files(&owners), Vec::<PathBuf>::new());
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
