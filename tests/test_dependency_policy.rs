//! Dependency policies that must remain true when Cargo resolves a new lockfile.

#[test]
fn unix_api_clients_need_no_legacy_hyper() {
    let lock: toml::Value = toml::from_str(include_str!("../Cargo.lock")).unwrap();
    let policy: toml::Value = toml::from_str(include_str!("../deny.toml")).unwrap();
    let mut findings = Vec::new();
    for (name, minimum, requirement) in [("hyper", (1, 0), "<1.0"), ("hyperlocal", (0, 9), "<0.9")]
    {
        for package in lock["package"].as_array().unwrap() {
            if package["name"].as_str() != Some(name) {
                continue;
            }
            let version = package["version"].as_str().unwrap();
            let mut parts = version.split('.');
            let major: u64 = parts.next().unwrap().parse().unwrap();
            let minor: u64 = parts.next().unwrap().parse().unwrap();
            if (major, minor) < minimum {
                findings.push(format!("Cargo.lock contains {name} {version}"));
            }
        }
        assert!(
            policy["bans"]["deny"]
                .as_array()
                .unwrap()
                .iter()
                .any(|ban| {
                    ban["name"].as_str() == Some(name)
                        && ban["version"].as_str() == Some(requirement)
                }),
            "deny.toml must forbid {name} {requirement}"
        );
    }
    assert!(
        findings.is_empty(),
        "legacy Unix HTTP dependencies: {findings:?}"
    );
}

#[test]
fn mmds_client_needs_no_legacy_h2_or_advisory_exemption() {
    let lock: toml::Value = toml::from_str(include_str!("../Cargo.lock")).unwrap();
    let mut findings = Vec::new();
    if lock["package"].as_array().unwrap().iter().any(|package| {
        package["name"].as_str() == Some("h2")
            && package["version"].as_str().unwrap().starts_with("0.3.")
    }) {
        findings.push("Cargo.lock contains h2 0.3, which has no fix for RUSTSEC-2026-0258");
    }
    for (path, source) in [
        (".cargo/audit.toml", include_str!("../.cargo/audit.toml")),
        ("deny.toml", include_str!("../deny.toml")),
    ] {
        let config: toml::Value = toml::from_str(source).unwrap();
        if config["advisories"]["ignore"]
            .as_array()
            .unwrap()
            .iter()
            .any(|advisory| advisory.as_str() == Some("RUSTSEC-2026-0258"))
        {
            findings.push(path);
        }
    }
    assert!(
        findings.is_empty(),
        "legacy h2 or its retired advisory exception returned: {findings:?}"
    );
}

/// fbsource vendors each pinned fork beside the crates.io release it forks, and refuses two
/// packages with one name and version ("multiple packages resolve to vendored directory"). So
/// every fork fcvm pins carries a version of its own, `<release>-fcvm.N`.
///
/// `make ... FUSE_BACKEND_RS_OVERRIDE=<checkout>` patches the fork with a path, and Cargo then
/// rewrites the working tree's Cargo.lock with no source on the fork's packages (that lock is
/// never committed: `make lint` refuses the override). A package with no source stands for
/// the fork it patches, and its version is checked the same way.
fn assert_forks_versioned_apart(names: &[&str]) {
    let lock: toml::Value = toml::from_str(include_str!("../Cargo.lock")).unwrap();
    let mut seen = Vec::new();
    let mut findings = Vec::new();
    for package in lock["package"].as_array().unwrap() {
        let name = package["name"].as_str().unwrap();
        let from_fork = match package.get("source").and_then(|source| source.as_str()) {
            Some(source) => source.starts_with("git+https://github.com/ejc3/"),
            None => true,
        };
        if !from_fork || !names.contains(&name) {
            continue;
        }
        seen.push(name);
        let version = package["version"].as_str().unwrap();
        if !version.contains("-fcvm.") {
            findings.push(format!("{name} {version}"));
        }
    }
    seen.sort_unstable();
    let mut expected = names.to_vec();
    expected.sort_unstable();
    assert_eq!(
        seen, expected,
        "each package must come from its ejc3 fork in Cargo.lock"
    );
    assert!(
        findings.is_empty(),
        "forks without a <release>-fcvm.N version: {findings:?}"
    );
}

#[test]
fn the_fuser_fork_is_versioned_apart_from_crates_io() {
    assert_forks_versioned_apart(&["fuser"]);
}

#[test]
fn the_fuse_backend_rs_fork_is_versioned_apart_from_crates_io() {
    assert_forks_versioned_apart(&[
        "fuse-backend-core",
        "fuse-backend-fusedev",
        "fuse-backend-overlayfs",
        "fuse-backend-passthrough",
        "fuse-backend-rs",
        "fuse-backend-vfs",
    ]);
}
