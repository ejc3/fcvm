//! Every path fcvm takes from Cargo's build output, in one place.
//!
//! Cargo puts what it builds in two places. The artifact directory (`<target>/<profile>`)
//! holds the final binaries (`fcvm`, and the `fc-agent` that `make build` copies there);
//! its layout is Cargo's documented output and did not change in 1.100. The build
//! directory holds everything else (test binaries, build scripts, fingerprints), and
//! Cargo 1.100 moved it (cargo#17354):
//!
//! | what | before 1.100 | from 1.100 |
//! |---|---|---|
//! | a test binary | `<profile>/deps/<test>-<hash>` | `<profile>/build/<package>/<hash>/out/<test>-<hash>` |
//! | a build script | `<profile>/build/<package>-<hash>/build-script-build` | `<profile>/build/<package>/<hash>/out/build_script_build` |
//!
//! Nothing outside this module derives a path from the build directory's layout:
//! - a process that needs a binary of its own build calls [`find_build_binary`], which
//!   knows the two places Cargo has put a test binary and fails, naming what it tried,
//!   when the running binary is in neither;
//! - a build that needs to know what Cargo produced runs Cargo with
//!   `--message-format=json-render-diagnostics` and reads the paths from Cargo's own
//!   messages ([`Artifacts`]) instead of looking for them on disk.
//!
//! `scripts/prune-cargo-target.sh` reclaims space inside the build directory itself and
//! knows both layouts on its own.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

/// The profile directory (`<target>/<profile>`) that the test binary at `exe` was built
/// in, or `None` when `exe` is not where Cargo puts a test binary. The binaries of the
/// same build are in that directory.
pub fn test_binary_profile_dir(exe: &Path) -> Option<&Path> {
    let dir = exe.parent()?;
    match dir.file_name()?.to_str()? {
        // <profile>/deps/<test>-<hash>, before Cargo 1.100.
        "deps" => dir.parent(),
        // <profile>/build/<package>/<hash>/out/<test>-<hash>, from Cargo 1.100 on.
        "out" => {
            let unit = dir.parent()?;
            if !is_unit_hash(unit.file_name()?.to_str()?) {
                return None;
            }
            let build = unit.parent()?.parent()?;
            (build.file_name()? == "build").then_some(())?;
            build.parent()
        }
        _ => None,
    }
}

/// Cargo names a unit's build directory by a 16-digit lowercase hex hash.
fn is_unit_hash(name: &str) -> bool {
    name.len() == 16
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The binary `name` of the build the executable `exe` belongs to: beside `exe` (an
/// installed fcvm, or one in its build's profile directory), or, when `exe` is a test
/// binary, in the profile directory it was built in. Fails naming every path it tried.
pub fn find_build_binary(exe: &Path, name: &str) -> Result<PathBuf> {
    let mut tried = Vec::new();
    let beside = exe.parent().map(|dir| dir.join(name));
    let profile = test_binary_profile_dir(exe).map(|dir| dir.join(name));
    for candidate in [beside, profile].into_iter().flatten() {
        if candidate.is_file() {
            return Ok(candidate);
        }
        tried.push(candidate.display().to_string());
    }
    let layouts = if test_binary_profile_dir(exe).is_some() {
        ""
    } else {
        " (it is not beside it, and the executable is not a test binary in a build \
         directory layout fcvm knows: <profile>/deps/ or <profile>/build/<package>/<hash>/out/)"
    };
    bail!(
        "no {name} for {}: none of {} exists{layouts}",
        exe.display(),
        tried.join(", ")
    )
}

/// What a `cargo build --message-format=json-render-diagnostics` produced, read from
/// Cargo's `compiler-artifact` messages, so a caller never looks for an output on disk.
#[derive(Debug, Default)]
pub struct Artifacts(Vec<Artifact>);

#[derive(Debug)]
struct Artifact {
    package: String,
    target: String,
    kinds: Vec<String>,
    filenames: Vec<PathBuf>,
    executable: Option<PathBuf>,
}

#[derive(serde::Deserialize)]
struct Message {
    reason: String,
    package_id: Option<String>,
    target: Option<MessageTarget>,
    #[serde(default)]
    filenames: Vec<PathBuf>,
    executable: Option<PathBuf>,
}

#[derive(serde::Deserialize)]
struct MessageTarget {
    name: String,
    kind: Vec<String>,
}

/// The argument that makes Cargo print one JSON message per line on stdout, with its
/// diagnostics rendered on stderr as usual.
pub const MESSAGE_FORMAT: &str = "--message-format=json-render-diagnostics";

/// Run the `cargo build` in `command` and read what it built from its messages. Cargo's
/// diagnostics and progress still reach this process's stderr.
pub async fn build(command: &mut tokio::process::Command) -> Result<Artifacts> {
    let output = command
        .arg(MESSAGE_FORMAT)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .output()
        .await
        .context("running cargo")?;
    if !output.status.success() {
        bail!("cargo build exited with {}", output.status);
    }
    Artifacts::parse(&output.stdout)
}

impl Artifacts {
    /// Read Cargo's stdout under [`MESSAGE_FORMAT`]. A line that is not one of Cargo's
    /// messages is an error: something else wrote to the stream this is read from.
    pub fn parse(stdout: &[u8]) -> Result<Self> {
        let mut artifacts = Vec::new();
        for line in stdout.split(|&b| b == b'\n') {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let message: Message = serde_json::from_slice(line).with_context(|| {
                format!(
                    "reading a cargo message: {}",
                    String::from_utf8_lossy(line)
                        .chars()
                        .take(200)
                        .collect::<String>()
                )
            })?;
            if message.reason != "compiler-artifact" {
                continue;
            }
            let (Some(id), Some(target)) = (message.package_id, message.target) else {
                bail!("a cargo compiler-artifact message without a package or a target");
            };
            artifacts.push(Artifact {
                package: package_name(&id)
                    .with_context(|| format!("reading the package id {id}"))?,
                target: target.name,
                kinds: target.kind,
                filenames: message.filenames,
                executable: message.executable,
            });
        }
        Ok(Self(artifacts))
    }

    /// The executable Cargo built for the binary target `target` of `package`.
    pub fn executable(&self, package: &str, target: &str) -> Result<&Path> {
        self.0
            .iter()
            .filter(|a| a.package == package && a.target == target)
            .find_map(|a| a.executable.as_deref())
            .with_context(|| {
                format!("cargo reported no executable for the {target} binary of {package}")
            })
    }

    /// The build script executables Cargo compiled for `package`.
    pub fn build_scripts(&self, package: &str) -> Vec<&Path> {
        self.0
            .iter()
            .filter(|a| a.package == package && a.kinds.iter().any(|k| k == "custom-build"))
            .flat_map(|a| a.filenames.iter().map(PathBuf::as_path))
            .collect()
    }
}

/// The package name in a Cargo package id: `<name> <version> (<source>)` before Cargo
/// 1.77, a package id spec (`<source url>#[<name>@]<version>`, the name being the URL's
/// last path segment when the fragment does not carry one) from 1.77 on.
fn package_name(id: &str) -> Option<String> {
    if let Some((name, _)) = id.split_once(' ') {
        return Some(name.to_string());
    }
    let (url, fragment) = id.rsplit_once('#')?;
    if let Some((name, _)) = fragment.split_once('@') {
        return Some(name.to_string());
    }
    let path = url.split('?').next()?.trim_end_matches('/');
    let name = path.rsplit('/').next()?;
    (!name.is_empty()).then(|| name.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where a test binary sits, in each layout Cargo has used, and the profile directory
    /// it was built in.
    #[test]
    fn a_test_binary_is_placed_in_its_profile_in_both_cargo_layouts() {
        let cases: [(&str, Option<&str>); 7] = [
            (
                "/t/release/deps/test_x-0123456789abcdef",
                Some("/t/release"),
            ),
            (
                "/t/release/build/fcvm/0123456789abcdef/out/test_x-0123456789abcdef",
                Some("/t/release"),
            ),
            (
                "/t/debug/build/fuse-pipe/fedcba9876543210/out/integration-fedcba9876543210",
                Some("/t/debug"),
            ),
            // A build script's OUT_DIR before 1.100 is not where a test binary goes.
            ("/t/release/build/fcvm-0123456789abcdef/out/x", None),
            // Nor a directory whose hash is not one of Cargo's.
            ("/t/release/build/fcvm/notahash00000000/out/x", None),
            ("/t/release/fcvm", None),
            ("/usr/local/bin/fcvm", None),
        ];
        for (exe, profile) in cases {
            assert_eq!(
                test_binary_profile_dir(Path::new(exe)),
                profile.map(Path::new),
                "{exe}"
            );
        }
    }

    /// The test binary running this test is in a layout this module knows, and its
    /// profile directory holds the fcvm of its build. A Cargo that moves test binaries
    /// again fails here, not in whatever test next needs a binary of its build.
    #[test]
    fn this_test_binary_is_in_a_layout_fcvm_knows() {
        let exe = std::env::current_exe().unwrap();
        let profile = test_binary_profile_dir(&exe).unwrap_or_else(|| {
            panic!(
                "{} is in no Cargo build directory layout cargo_layout knows",
                exe.display()
            )
        });
        assert!(
            profile.join("fcvm").is_file(),
            "no fcvm in {} (make build first)",
            profile.display()
        );
    }

    /// Every caller that looks for a binary of its own build, in every place that binary's
    /// caller can run from: installed beside it, a test binary in either of Cargo's
    /// layouts, and a test binary in neither.
    #[test]
    fn every_caller_finds_its_builds_binary_from_every_layout() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("target/release");
        let installed = root.path().join("bin");
        let old = profile.join("deps");
        let new = profile.join("build/fcvm/0123456789abcdef/out");
        let unknown = profile.join("elsewhere");
        for dir in [&installed, &old, &new, &unknown] {
            std::fs::create_dir_all(dir).unwrap();
        }
        for dir in [&installed, &profile] {
            std::fs::write(dir.join("fcvm"), b"").unwrap();
            std::fs::write(dir.join("fc-agent"), b"").unwrap();
        }

        type Caller = fn(&Path) -> Result<PathBuf>;
        let callers: [(&str, &str, Caller); 2] = [
            ("fc-agent", "the initrd's fc-agent", |exe| {
                crate::setup::rootfs::find_fc_agent_binary_for(exe, None)
            }),
            ("fcvm", "the namespace agent", |exe| {
                crate::network::netns_agent::executable_for(false, || Ok(exe.to_path_buf()))
            }),
        ];
        for (binary, caller, find) in callers {
            for (from, expected) in [
                (installed.join("fcvm"), Some(installed.join(binary))),
                (
                    old.join("test-0123456789abcdef"),
                    Some(profile.join(binary)),
                ),
                (
                    new.join("test-0123456789abcdef"),
                    Some(profile.join(binary)),
                ),
                (unknown.join("test-0123456789abcdef"), None),
            ] {
                let found = find(&from);
                match expected {
                    Some(expected) => assert_eq!(
                        found.as_deref().map_err(|e| format!("{e:#}")),
                        Ok(expected.as_path()),
                        "{caller} from {}",
                        from.display()
                    ),
                    None => {
                        let error = format!("{:#}", found.unwrap_err());
                        assert!(
                            error.contains(&unknown.join(binary).display().to_string()),
                            "{caller} from {}: {error}",
                            from.display()
                        );
                    }
                }
            }
        }
    }

    /// The paths of a build come from Cargo's messages, in the form each Cargo writes them.
    #[test]
    fn artifacts_are_read_from_cargo_messages() {
        let stdout = br#"{"reason":"compiler-artifact","package_id":"path+file:///src/fc/src/firecracker#1.13.0","manifest_path":"/src/fc/src/firecracker/Cargo.toml","target":{"kind":["custom-build"],"crate_types":["bin"],"name":"build-script-build","src_path":"/src/fc/src/firecracker/build.rs"},"profile":{},"features":[],"filenames":["/src/fc/build/cargo_target/release/build/firecracker/0123456789abcdef/out/build_script_build"],"executable":null,"fresh":false}
{"reason":"build-script-executed","package_id":"path+file:///src/fc/src/firecracker#1.13.0","linked_libs":[],"linked_paths":[],"cfgs":[],"env":[],"out_dir":"/x"}
{"reason":"compiler-artifact","package_id":"seccompiler 1.13.0 (path+file:///src/fc/src/seccompiler)","target":{"kind":["custom-build"],"name":"build-script-build"},"filenames":["/src/fc/build/cargo_target/release/build/seccompiler-fedcba9876543210/build-script-build"],"executable":null}
{"reason":"compiler-artifact","package_id":"path+file:///src/fc/src/vmm#vmm-renamed@1.13.0","target":{"kind":["lib"],"name":"vmm"},"filenames":[],"executable":null}
{"reason":"compiler-artifact","package_id":"path+file:///src/fc/src/firecracker#1.13.0","target":{"kind":["bin"],"name":"firecracker"},"filenames":["/src/fc/build/cargo_target/release/firecracker"],"executable":"/src/fc/build/cargo_target/release/firecracker"}
{"reason":"build-finished","success":true}
"#;
        let artifacts = Artifacts::parse(stdout).unwrap();
        assert_eq!(
            artifacts.build_scripts("firecracker"),
            [Path::new(
                "/src/fc/build/cargo_target/release/build/firecracker/0123456789abcdef/out/build_script_build"
            )]
        );
        assert_eq!(
            artifacts.build_scripts("seccompiler"),
            [Path::new(
                "/src/fc/build/cargo_target/release/build/seccompiler-fedcba9876543210/build-script-build"
            )]
        );
        assert_eq!(
            artifacts.executable("firecracker", "firecracker").unwrap(),
            Path::new("/src/fc/build/cargo_target/release/firecracker")
        );
        assert!(artifacts.build_scripts("vmm-renamed").is_empty());
        assert!(artifacts.executable("vmm", "vmm").is_err());
        let error = Artifacts::parse(b"Compiling firecracker\n").unwrap_err();
        assert!(
            format!("{error:#}").contains("Compiling firecracker"),
            "{error:#}"
        );
    }
}
