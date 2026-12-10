//! The pinned libseccomp, the one every Firecracker build links, generates the
//! filters it is asked for. libseccomp 2.6.1 does not: its four 2.6.2 advisories
//! each reproduce against it (`tests/fixtures/libseccomp/advisories.c`).
//!
//! Needs the store entry `fcvm setup` builds (`make test-fast` runs setup first)
//! and a C compiler.

#![cfg(feature = "integration-fast")]

use anyhow::{bail, Context, Result};
use std::path::Path;
use std::process::Command;

const ADVISORIES: [&str; 4] = [
    "GHSA-35x7-vh54-jvqf",
    "GHSA-q75f-27j4-2h7j",
    "GHSA-qxh5-4cq9-6mjx",
    "GHSA-84vx-jqqr-h4f2",
];

#[test]
fn the_pinned_libseccomp_has_none_of_the_2_6_2_advisories() -> Result<()> {
    let (plan, _, _) = fcvm::setup::rootfs::load_config(None)?;
    let pin = plan
        .libseccomp
        .as_ref()
        .context("rootfs-config.toml has no [libseccomp] pin")?;
    let dir = fcvm::setup::libseccomp_dir_for_config(Some(pin))?
        .context("no libseccomp directory for a configured pin")?;

    let out = tempfile::tempdir()?;
    let probe = out.path().join("advisories");
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/libseccomp/advisories.c");
    let cc = Command::new("cc")
        .args(["-O2", "-Wall", "-Werror", "-o"])
        .arg(&probe)
        .arg(&source)
        .arg(dir.join("libseccomp.a"))
        .output()
        .context("running cc: the probe needs a C compiler")?;
    if !cc.status.success() {
        bail!(
            "compiling {} against libseccomp {}: {}",
            source.display(),
            pin.version,
            String::from_utf8_lossy(&cc.stderr)
        );
    }

    let run = Command::new(&probe).args(ADVISORIES).output()?;
    let stdout = String::from_utf8_lossy(&run.stdout);
    for advisory in ADVISORIES {
        assert!(
            stdout.lines().any(|line| line == format!("{advisory} ok")),
            "libseccomp {} still has {advisory}:\n{stdout}{}",
            pin.version,
            String::from_utf8_lossy(&run.stderr)
        );
    }
    assert!(
        run.status.success(),
        "probe exited {}:\n{stdout}",
        run.status
    );
    Ok(())
}
