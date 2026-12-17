//! The build recipes must record which FUSE dependency code they compiled
//! against, and that record must stay honest.
//!
//! Both FUSE forks use their Cargo.lock Git revision by default.
//!
//! * An explicit `FUSE_BACKEND_RS_OVERRIDE` compiles the selected local
//!   checkout, including uncommitted changes. Its provenance line is
//!   `git describe --always --dirty` of the checkout, `MISSING` when there is
//!   no checkout, and when the tree is dirty a `+<12 hex>` digest of
//!   `git diff HEAD`, because every possible local edit against one commit
//!   otherwise prints the same `-dirty` value.
//! * `fuser` is a git dependency (`fuse-pipe/Cargo.toml` declares the URL,
//!   `Cargo.lock` pins the revision). Cargo compiles the locked revision from
//!   its git cache, never the sibling `/workspace/fuser` mount, so its
//!   provenance line is the lock's resolved `source` string, which carries
//!   the exact commit after `#`.
//!
//! Issue #807 is the bill for not recording this: two local fuse-backend-rs
//! checkouts drifted 19 commits apart, CI's pinned master had neither, and
//! `test_rootless_map_nonroot_reader` failed deterministically on one box
//! against a main that was green in CI. A green suite was a claim about an
//! unrecorded FUSE tree.
//!
//! `make build` and `make build-host-tools` (the target the kernel workflows
//! call) both run `dep-provenance`, and both re-derive the provenance after
//! their cargo recipes finish, failing the build if it changed mid-compile.
//! These tests pin the hooks structurally (same convention as
//! tests/test_ci_workflow_coverage.rs and MakefileBenchGraph in
//! bench/chromium/test_reqbench.py) and prove every recipe branch against a
//! scratch tree, so none of them can be dropped silently.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn repo_makefile() -> String {
    let path = repo_root().join("Makefile");
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

/// Prerequisites and recipe lines of every rule for `target`.
///
/// Make accumulates prerequisites across rule lines, so this does too. A line
/// whose text after the colon starts with `=` is a variable assignment
/// (`FOO := bar`), not a rule.
fn rule(makefile: &str, target: &str) -> Option<(Vec<String>, Vec<String>)> {
    let mut prereqs = Vec::new();
    let mut recipe = Vec::new();
    let mut found = false;
    let mut in_rule = false;
    for line in makefile.lines() {
        if line.starts_with('\t') {
            if in_rule {
                recipe.push(line.trim().to_string());
            }
            continue;
        }
        in_rule = false;
        let Some((names, rest)) = line.split_once(':') else {
            continue;
        };
        if rest.starts_with('=') || names.starts_with(['#', ' ', '.']) {
            continue;
        }
        if names.split_whitespace().any(|n| n == target) {
            found = true;
            in_rule = true;
            let deps = rest.split('#').next().unwrap_or("");
            prereqs.extend(deps.split_whitespace().map(str::to_owned));
        }
    }
    found.then_some((prereqs, recipe))
}

/// The pin: both cargo-compiling build targets must depend on
/// `dep-provenance`, the target must report both dependencies with a MISSING
/// fallback, and both build recipes must re-check the provenance after their
/// cargo commands.
#[test]
fn build_recipes_carry_the_dep_provenance_hook() {
    let makefile = repo_makefile();

    // `build-host-tools` compiles the same FUSE-dependent packages and is
    // what .github/workflows/kernels.yml invokes, so it needs the identical
    // record; a hook on `build` alone leaves the kernel-builder logs blind.
    let mut recipes = Vec::new();
    for target in ["build", "build-host-tools"] {
        let (prereqs, recipe) =
            rule(&makefile, target).unwrap_or_else(|| panic!("Makefile has no `{target}` rule"));
        // Positive control: cargo-target-link predates this test and every
        // cargo entry point depends on it. If the parser cannot see it, the
        // parser is not reading the rule it thinks it is and cannot fail for
        // the right reason.
        assert!(
            prereqs.iter().any(|p| p == "cargo-target-link"),
            "the parser found a `{target}` rule without the cargo-target-link prerequisite \
             that is known to be there; it is misreading the Makefile. prereqs: {prereqs:?}"
        );
        assert!(
            prereqs.iter().any(|p| p == "dep-provenance"),
            "`{target}` no longer runs dep-provenance, so nothing records which FUSE code \
             the build compiled against. That record is what issue #807 was missing when two \
             fuse-backend-rs checkouts silently diverged by 19 commits. prereqs: {prereqs:?}"
        );
        recipes.push((target, recipe.join("\n")));
    }

    // The provenance printed before cargo runs only describes the sources
    // cargo read if nothing changed the sibling tree mid-build. Each build
    // recipe must capture the provenance before its cargo commands, re-derive
    // it after, and fail on a difference.
    for (target, recipe) in &recipes {
        for marker in [
            r#"before="$$($(MAKE) --no-print-directory dep-provenance)""#,
            r#"after="$$($(MAKE) --no-print-directory dep-provenance)""#,
            r#"if [ "$$before" != "$$after" ]"#,
        ] {
            assert!(
                recipe.contains(marker),
                "`{target}` lost the mid-build provenance guard (`{marker}`); a sibling \
                 checkout updated during compilation would then be logged as whatever it was \
                 before cargo ran. recipe:\n{recipe}"
            );
        }
    }

    let (_, recipe) =
        rule(&makefile, "dep-provenance").expect("Makefile has no `dep-provenance` rule");
    let recipe = recipe.join("\n");
    for needed in [
        "fuse-backend-rs",
        "fuser",
        "describe --always --dirty",
        "MISSING",
        // The dirty digest: two different local edits against one commit must
        // not print the same line.
        "sha256sum",
        // fuser provenance comes from the lock's resolved source, not from
        // describing the unused sibling checkout.
        "Cargo.lock",
    ] {
        assert!(
            recipe.contains(needed),
            "the dep-provenance recipe lost `{needed}`; it must print the sibling \
             fuse-backend-rs describe (with a dirty-content digest) and the Cargo.lock \
             resolved fuser source, or MISSING for either. recipe:\n{recipe}"
        );
    }

    assert!(
        makefile
            .lines()
            .filter(|l| l.starts_with(".PHONY"))
            .any(|l| l.split_whitespace().any(|w| w == "dep-provenance")),
        "dep-provenance is not declared .PHONY, so a file named `dep-provenance` in the \
         repository root would silence the provenance log"
    );
}

// ---------------------------------------------------------------------------
// Functional proof against a scratch tree: every recipe branch, every box.
// ---------------------------------------------------------------------------

/// The identity `make` and `git` must run as, when the harness itself is root.
///
/// Same constraint as tests/test_documented_make_targets.rs: the Host-Root CI
/// legs run this binary as root and the Makefile refuses root on the host, so
/// hand the child to the user sudo recorded. Every child of this test runs as
/// that one identity, which also keeps the scratch git repo single-owner:
/// mixing owners trips git's dubious-ownership refusal, and safe.directory
/// cannot be granted from the command line. Inside containers the guard
/// already permits root.
fn harness_user() -> Option<(u32, u32)> {
    if unsafe { libc::geteuid() } != 0
        || Path::new("/.dockerenv").exists()
        || Path::new("/run/.containerenv").exists()
    {
        return None;
    }
    let parse = |key: &str| -> Option<u32> { std::env::var(key).ok()?.parse().ok() };
    match (parse("SUDO_UID"), parse("SUDO_GID")) {
        (Some(uid), Some(gid)) => Some((uid, gid)),
        _ => panic!(
            "BLOCKED: running as root on a host with no SUDO_UID/SUDO_GID; the Makefile \
             refuses root and the harness has no user to hand make to"
        ),
    }
}

fn drop_priv(cmd: &mut Command) {
    if let Some((uid, gid)) = harness_user() {
        use std::os::unix::process::CommandExt;
        cmd.uid(uid).gid(gid);
    }
}

fn chown_tree(root: &Path) {
    if let Some((uid, gid)) = harness_user() {
        let mut stack = vec![root.to_path_buf()];
        while let Some(path) = stack.pop() {
            std::os::unix::fs::chown(&path, Some(uid), Some(gid))
                .unwrap_or_else(|e| panic!("chown {}: {e}", path.display()));
            if path.is_dir() {
                for entry in fs::read_dir(&path).unwrap() {
                    stack.push(entry.unwrap().path());
                }
            }
        }
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        // The scratch repo must not inherit an identity requirement from the
        // box: commit fails without one on a fresh CI runner.
        .args(["-c", "user.name=fcvm-test", "-c", "user.email=fcvm@test"])
        .args(args);
    drop_priv(&mut cmd);
    let out = cmd
        .output()
        .unwrap_or_else(|e| panic!("git {args:?} in {}: {e}", dir.display()));
    assert!(
        out.status.success(),
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn run_make(fcvm_dir: &Path, target: &str) -> std::process::Output {
    let mut cmd = Command::new("make");
    cmd.arg("-C")
        .arg(fcvm_dir)
        .arg(target)
        // A -j inherited from the make that started the test suite would
        // interleave other goals' output into the lines under assertion.
        .env_remove("MAKEFLAGS")
        .env_remove("MFLAGS")
        .env_remove("FUSE_BACKEND_RS_OVERRIDE")
        // The fixtures' only dependencies are path crates and git repositories in the
        // scratch directory (file://), which Cargo's offline mode refuses to fetch: a suite
        // started with CARGO_NET_OFFLINE=true failed the fixture build here (#2605).
        .env_remove("CARGO_NET_OFFLINE");
    drop_priv(&mut cmd);
    // The test process may have written into the scratch since the last
    // chown; hand the whole tree back to the identity the children run as.
    chown_tree(fcvm_dir.parent().unwrap());
    cmd.output()
        .unwrap_or_else(|e| panic!("run make {target}: {e}"))
}

fn run_dep_provenance(fcvm_dir: &Path) -> String {
    let out = run_make(fcvm_dir, "dep-provenance");
    assert!(
        out.status.success(),
        "make dep-provenance failed (exit {:?}):\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The `<dep>: ` line from a dep-provenance run, exactly, so a spurious
/// prefix or suffix cannot hide behind a substring match.
fn line_for(stdout: &str, dep: &str) -> String {
    let prefix = format!("{dep}: ");
    stdout
        .lines()
        .find_map(|l| l.strip_prefix(&prefix))
        .unwrap_or_else(|| panic!("no `{prefix}` line in dep-provenance output:\n{stdout}"))
        .to_string()
}

/// Run the real recipe against a scratch layout and check every branch:
/// MISSING for an absent checkout and an absent lockfile, the clean describe,
/// the Cargo.lock-resolved fuser source (including the path-dep shape, where
/// the fuser entry has no source and the parser must not borrow the next
/// package's), and the dirty-content digest, where two different local edits
/// against the same commit must produce two different lines. Without that
/// digest a provenance line cannot distinguish WHICH dirty FUSE code was
/// compiled, which re-opens exactly the two-checkouts-disagree hole.
#[test]
fn dep_provenance_reports_describe_lock_source_and_missing() {
    assert!(
        Command::new("make").arg("--version").output().is_ok(),
        "BLOCKED: `make` is not runnable, so this test cannot evaluate the recipe it guards"
    );

    let scratch = std::env::temp_dir().join(format!(
        "fcvm-dep-provenance-{}-{:?}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&scratch);
    let fcvm_dir = scratch.join("fcvm");
    let dep_dir = scratch.join("fuse-backend-rs");
    fs::create_dir_all(&fcvm_dir).unwrap();
    fs::create_dir_all(&dep_dir).unwrap();
    fs::write(
        fcvm_dir.join("Makefile"),
        format!(
            "FUSE_BACKEND_RS_OVERRIDE := ../fuse-backend-rs\n{}",
            repo_makefile()
        ),
    )
    .unwrap();
    fs::write(dep_dir.join("lib.rs"), "// scratch\n").unwrap();
    chown_tree(&scratch);

    // No git repo in the sibling dir, no Cargo.lock: both lines fall back.
    let stdout = run_dep_provenance(&fcvm_dir);
    assert_eq!(
        line_for(&stdout, "fuse-backend-rs"),
        "MISSING",
        "a sibling directory that is not a git checkout must report MISSING:\n{stdout}"
    );
    assert_eq!(
        line_for(&stdout, "fuser"),
        "MISSING",
        "with no Cargo.lock there is no resolved fuser revision to report:\n{stdout}"
    );

    git(&dep_dir, &["init", "-q"]);
    git(&dep_dir, &["add", "lib.rs"]);
    git(&dep_dir, &["commit", "-q", "-m", "scratch commit"]);

    let fuser_source =
        "git+https://github.com/example/fuser.git?branch=scratch#cafef00dcafef00dcafef00dcafef00dcafef00d";
    fs::write(
        fcvm_dir.join("Cargo.lock"),
        format!(
            "version = 4\n\n\
             [[package]]\nname = \"fuse-pipe\"\nversion = \"0.1.0\"\ndependencies = [\n \"fuser\",\n]\n\n\
             [[package]]\nname = \"fuser\"\nversion = \"0.16.0\"\nsource = \"{fuser_source}\"\n\n\
             [[package]]\nname = \"libc\"\nversion = \"0.2.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
        ),
    )
    .unwrap();
    chown_tree(&scratch);

    let expected = git(&dep_dir, &["describe", "--always", "--dirty"]);
    let stdout = run_dep_provenance(&fcvm_dir);
    assert_eq!(
        line_for(&stdout, "fuse-backend-rs"),
        expected,
        "a clean checkout must report exactly its describe output:\n{stdout}"
    );
    // Cargo compiles the revision Cargo.lock resolved, never the sibling
    // fuser checkout (fuse-pipe/Cargo.toml declares fuser as a git
    // dependency), so the provenance must come from the lock.
    assert_eq!(
        line_for(&stdout, "fuser"),
        fuser_source,
        "fuser provenance must be Cargo.lock's resolved source, which pins the exact \
         revision cargo compiles:\n{stdout}"
    );

    // A fuser entry with no source (the path-dependency shape): the parser
    // must report MISSING, not the next package's source.
    fs::write(
        fcvm_dir.join("Cargo.lock"),
        "version = 4\n\n\
         [[package]]\nname = \"fuser\"\nversion = \"0.16.0\"\n\n\
         [[package]]\nname = \"libc\"\nversion = \"0.2.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
    )
    .unwrap();
    chown_tree(&scratch);
    let stdout = run_dep_provenance(&fcvm_dir);
    assert_eq!(
        line_for(&stdout, "fuser"),
        "MISSING",
        "a sourceless fuser lock entry must not inherit the next package's source:\n{stdout}"
    );

    // Dirty content A. The digest is computed over `git diff HEAD` (tracked
    // modifications), matching what describe's -dirty marker flags: an
    // untracked file cannot reach the build unless a tracked file references
    // it, which dirties the tree.
    fs::write(dep_dir.join("lib.rs"), "// scratch, dirty A\n").unwrap();
    chown_tree(&scratch);
    let dirty = git(&dep_dir, &["describe", "--always", "--dirty"]);
    assert!(
        dirty.ends_with("-dirty"),
        "control failed: the mutation did not dirty the scratch checkout ({dirty})"
    );
    let prefix = format!("{dirty}+");
    let line_a = line_for(&run_dep_provenance(&fcvm_dir), "fuse-backend-rs");
    let digest_a = line_a.strip_prefix(&prefix).unwrap_or_else(|| {
        panic!(
            "a dirty checkout must report `{prefix}<digest>`; without the digest every \
             possible local edit against this commit prints the same line: {line_a}"
        )
    });
    assert!(
        digest_a.len() == 12 && digest_a.chars().all(|c| c.is_ascii_hexdigit()),
        "the dirty digest must be 12 hex characters, got `{digest_a}` in `{line_a}`"
    );

    // Dirty content B, same commit: the line must change.
    fs::write(dep_dir.join("lib.rs"), "// scratch, dirty B\n").unwrap();
    chown_tree(&scratch);
    let line_b = line_for(&run_dep_provenance(&fcvm_dir), "fuse-backend-rs");
    let digest_b = line_b
        .strip_prefix(&prefix)
        .unwrap_or_else(|| panic!("the second dirty state lost the digest suffix: {line_b}"));
    assert_ne!(
        digest_a, digest_b,
        "two different dirty contents produced the same provenance line ({line_a}); the \
         digest is not reading the diff"
    );

    let _ = fs::remove_dir_all(&scratch);
}

fn write_executable(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, body).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Exercise the Makefile's Cargo command with a local Git remote, without
/// network access or a sibling checkout. The dependency declaration comes
/// from fuse-pipe's real manifest; only its remote URL and pinned commit change
/// for the fixture.
#[test]
fn fuse_backend_dependency_resolves_without_a_sibling_checkout() {
    let scratch = tempfile::tempdir().unwrap();
    let remote = scratch.path().join("remote");
    let checkout = scratch.path().join("fcvm");
    fs::create_dir_all(&remote).unwrap();
    fs::create_dir_all(checkout.join("scripts")).unwrap();
    fs::create_dir_all(checkout.join("target")).unwrap();
    fs::write(
        remote.join("Cargo.toml"),
        "[package]\nname = \"fuse-backend-rs\"\nversion = \"0.14.0\"\nedition = \"2021\"\n\
         [lib]\npath = \"lib.rs\"\n[features]\nfusedev = []\n",
    )
    .unwrap();
    fs::write(remote.join("lib.rs"), "pub fn value() -> u32 { 1 }\n").unwrap();
    chown_tree(scratch.path());
    git(&remote, &["init", "-q", "--initial-branch=master"]);
    git(&remote, &["add", "."]);
    git(&remote, &["commit", "-q", "-m", "fixture"]);

    let url = format!("file://{}", remote.display());
    let manifest = fs::read_to_string(repo_root().join("fuse-pipe/Cargo.toml")).unwrap();
    let dependency = manifest
        .lines()
        .find(|line| line.starts_with("fuse-backend-rs = "))
        .unwrap();
    // The real manifest pins a commit of the fork; the fixture remote has its own.
    let pinned = dependency
        .split("rev = \"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("fuse-pipe/Cargo.toml pins fuse-backend-rs by rev");
    let dependency = dependency
        .replace("https://github.com/ejc3/fuse-backend-rs.git", &url)
        .replace(pinned, &git(&remote, &["rev-parse", "HEAD"]));
    fs::write(
        checkout.join("Cargo.toml"),
        format!(
            "[package]\nname = \"fcvm\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [[bin]]\nname = \"fcvm\"\npath = \"main.rs\"\n[dependencies]\n{dependency}\n"
        ),
    )
    .unwrap();
    fs::write(
        checkout.join("main.rs"),
        "fn main() { println!(\"VALUE={}\", fuse_backend_rs::value()); }\n",
    )
    .unwrap();
    fs::write(
        checkout.join("Makefile"),
        format!(
            "{}\nfixture-run:\n\t@$(CARGO) run --quiet\n\
             fixture-nextest:\n\t@$(NEXTEST)\n\
             fixture-clippy:\n\t{}\n",
            repo_makefile().replace("https://github.com/ejc3/fuse-backend-rs.git", &url),
            rule(&repo_makefile(), "clippy")
                .or_else(|| rule(&repo_makefile(), "lint"))
                .unwrap()
                .1
                .into_iter()
                .find(|line| line.contains("$(CARGO) clippy"))
                .unwrap()
        ),
    )
    .unwrap();
    for name in [
        "cargo-target-run.sh",
        "cargo-target-lib.sh",
        "ci-trust-class.sh",
    ] {
        fs::copy(
            repo_root().join("scripts").join(name),
            checkout.join("scripts").join(name),
        )
        .unwrap();
    }

    let run = |expected: u32| {
        let out = run_make(&checkout, "fixture-run");
        assert!(
            out.status.success(),
            "Make Cargo dependency resolution failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains(&format!("VALUE={expected}")));
    };
    run(1);
    assert!(line_for(&run_dep_provenance(&checkout), "fuse-backend-rs").starts_with("git+file://"));
    let locked = fs::read_to_string(checkout.join("Cargo.lock")).unwrap();
    run(1);
    assert_eq!(
        fs::read_to_string(checkout.join("Cargo.lock")).unwrap(),
        locked
    );

    // An opt-in override compiles uncommitted source and manifest changes.
    let local = scratch.path().join("local");
    git(
        scratch.path(),
        &[
            "clone",
            "-q",
            remote.to_str().unwrap(),
            local.to_str().unwrap(),
        ],
    );
    let makefile = fs::read_to_string(checkout.join("Makefile")).unwrap();
    fs::write(
        checkout.join("Makefile"),
        format!(
            "FUSE_BACKEND_RS_OVERRIDE := {}\n{makefile}",
            local.display()
        ),
    )
    .unwrap();
    fs::write(local.join("lib.rs"), "pub fn value() -> u32 { 2 }\n").unwrap();
    run(2);
    assert!(line_for(&run_dep_provenance(&checkout), "fuse-backend-rs").contains("-dirty+"));

    fs::create_dir(local.join("helper")).unwrap();
    fs::write(
        local.join("helper/Cargo.toml"),
        "[package]\nname = \"fixture-helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n",
    )
    .unwrap();
    fs::write(local.join("helper/lib.rs"), "pub fn value() -> u32 { 3 }\n").unwrap();
    let manifest = fs::read_to_string(local.join("Cargo.toml")).unwrap();
    fs::write(
        local.join("Cargo.toml"),
        format!("{manifest}\n[dependencies]\nfixture-helper = {{ path = \"helper\" }}\n"),
    )
    .unwrap();
    fs::write(
        local.join("lib.rs"),
        "pub fn value() -> u32 { fixture_helper::value() }\n",
    )
    .unwrap();
    run(3);

    // External Cargo subcommands do not inherit Cargo's global --config.
    // Require a symbol that exists only in the uncommitted local override.
    fs::write(
        local.join("lib.rs"),
        "pub fn local_only() -> u32 { fixture_helper::value() }\n",
    )
    .unwrap();
    fs::write(
        checkout.join("main.rs"),
        "fn main() { println!(\"{}\", fuse_backend_rs::local_only()); }\n\
         #[test] fn selected_override() { assert_eq!(fuse_backend_rs::local_only(), 3); }\n",
    )
    .unwrap();
    for target in ["fixture-nextest", "fixture-clippy"] {
        let out = run_make(&checkout, target);
        assert!(
            out.status.success(),
            "{target} must compile the local override:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn container_dependency_override_mounts_and_rewrites_the_selected_path() {
    let scratch = tempfile::tempdir().unwrap();
    let checkout = scratch.path().join("fcvm");
    let local = scratch.path().join("selected-backend");
    fs::create_dir_all(checkout.join("scripts")).unwrap();
    fs::create_dir_all(&local).unwrap();
    // Run the actual mock-container caller without its host setup prerequisites.
    // The fake launcher records argv rather than starting Podman.
    write_executable(
        &checkout.join("scripts/cargo-target-run.sh"),
        "#!/bin/bash\nprintf 'ARGV\\0'; printf '%s\\0' \"$@\"; printf 'ENDARGV\\0'\n",
    );
    let caller = rule(&repo_makefile(), "container-test-fc-mock")
        .unwrap()
        .1
        .join("\n\t");
    fs::write(
        checkout.join("Makefile"),
        format!(
            "FUSE_BACKEND_RS_OVERRIDE := {}\nSTREAM := 1\nLIST := 1\nFILTER := --test selected_mock\nTEST_LOG := trace\n{}\nFC_MOCK_CONTAINER_FILTER := package(fcvm) & test(=selected_mock)\nfixture-container:\n\t{caller}\n",
            local.display(),
            repo_makefile()
        ),
    )
    .unwrap();
    let out = run_make(&checkout, "fixture-container");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let argv = stdout
        .split_once("ARGV\0")
        .unwrap()
        .1
        .split_once("ENDARGV\0")
        .unwrap()
        .0
        .split_terminator('\0')
        .collect::<Vec<_>>();
    assert!(
        argv.contains(&format!("{}:/workspace/fuse-backend-rs", local.display()).as_str()),
        "the selected override must be mounted: {stdout}"
    );
    assert!(
        argv.contains(&"FUSE_BACKEND_RS_OVERRIDE=/workspace/fuse-backend-rs"),
        "the inner Make must receive the container-visible override: {stdout}"
    );
    let image = argv
        .iter()
        .position(|arg| *arg == "fcvm-test:latest")
        .unwrap();
    let command = &argv[image + 1..];
    assert!(
        !command
            .iter()
            .any(|arg| arg.contains(local.to_str().unwrap())),
        "host-expanded Cargo arguments leaked into the container command: {command:?}"
    );

    // Execute that command as the container would, with its own override path.
    // Stub only setup/build work and Cargo execution; inner Make must construct
    // the nextest command and preserve the caller's flags and build ordering.
    fs::write(
        checkout.join("Makefile"),
        format!(
            "FUSE_BACKEND_RS_OVERRIDE := /workspace/fuse-backend-rs\n{}\n\
             build build-fc-mock:\n\t@echo BUILD-$@\n",
            repo_makefile()
        ),
    )
    .unwrap();
    write_executable(
        &checkout.join("scripts/cargo-target-link.sh"),
        "#!/bin/bash\nexit 0\n",
    );
    write_executable(
        &checkout.join("scripts/cargo-target-run.sh"),
        "#!/bin/bash\nif [[ $1 == -c ]]; then exec /bin/bash \"$@\"; fi\n\
         printf 'MOCK=%s LOG=%s\\n' \"$FCVM_FIRECRACKER_BIN\" \"$RUST_LOG\"\n\
         printf 'CARGO-ARGV\\n'; printf '%s\\n' \"$@\"\n",
    );
    chown_tree(scratch.path());
    let mut inner = Command::new(command[0]);
    inner
        .args(&command[1..])
        .current_dir(&checkout)
        .env_remove("MAKEFLAGS")
        .env_remove("MFLAGS");
    drop_priv(&mut inner);
    let out = inner.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let cargo = stdout.find("CARGO-ARGV\n").unwrap();
    assert!(stdout.find("BUILD-build\n").unwrap() < stdout.find("BUILD-build-fc-mock\n").unwrap());
    assert!(stdout.find("BUILD-build-fc-mock\n").unwrap() < cargo);
    assert!(stdout.contains("MOCK=/usr/local/bin/fc-mock LOG=trace"));
    let args = &stdout[cargo..];
    for expected in [
        "patch.\"https://github.com/ejc3/fuse-backend-rs.git\".fuse-backend-rs.path=\"/workspace/fuse-backend-rs\"",
        "nextest\nlist\n", "--no-capture", "--profile\nfc-mock", "--features\nprivileged-tests",
        "-E\npackage(fcvm) & test(=selected_mock)", "--test\nselected_mock",
    ] {
        assert!(args.contains(expected), "missing {expected:?} from inner Cargo argv: {args}");
    }
    assert!(!args.contains(local.to_str().unwrap()));
}

#[test]
fn fuse_backend_provenance_reports_the_locked_source_without_an_override() {
    let scratch = tempfile::tempdir().unwrap();
    let checkout = scratch.path().join("fcvm");
    fs::create_dir(&checkout).unwrap();
    fs::write(checkout.join("Makefile"), repo_makefile()).unwrap();
    let source = "git+https://github.com/ejc3/fuse-backend-rs.git?branch=master#cafef00d";
    fs::write(
        checkout.join("Cargo.lock"),
        format!("version = 4\n[[package]]\nname = \"fuse-backend-rs\"\nversion = \"0.13.1\"\nsource = \"{source}\"\n"),
    )
    .unwrap();
    assert_eq!(
        line_for(&run_dep_provenance(&checkout), "fuse-backend-rs"),
        source
    );
}

#[test]
fn dependency_auditing_rejects_a_local_override_before_running_tools() {
    let scratch = tempfile::tempdir().unwrap();
    let checkout = scratch.path().join("fcvm");
    fs::create_dir(&checkout).unwrap();
    fs::write(
        checkout.join("Makefile"),
        format!(
            "FUSE_BACKEND_RS_OVERRIDE := ../local\n{}\n\
             setup-lint-tools:\n\t@echo UNEXPECTED-TOOL-SETUP; exit 1\n",
            repo_makefile()
        ),
    )
    .unwrap();
    let out = run_make(&checkout, "lint");
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("use make clippy for local code"),
        "lint must reject an override before auditing a different graph:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!String::from_utf8_lossy(&out.stdout).contains("UNEXPECTED-TOOL-SETUP"));
}

#[test]
fn standalone_fuse_sweep_rejects_a_local_override_before_setup() {
    let scratch = tempfile::tempdir().unwrap();
    let bin = scratch.path().join("bin");
    let probe = scratch.path().join("setup-ran");
    let logs = scratch.path().join("logs");
    fs::create_dir(&bin).unwrap();
    write_executable(
        &bin.join("make"),
        "#!/bin/bash\nprintf 'setup ran\\n' > \"$FCVM_SWEEP_PROBE\"\nexit 97\n",
    );
    chown_tree(scratch.path());
    let mut command = Command::new(repo_root().join("scripts/run_fuse_pipe_tests.sh"));
    command
        .env("FUSE_BACKEND_RS_OVERRIDE", scratch.path().join("local"))
        .env("LOG_DIR", &logs)
        .env("FCVM_SWEEP_PROBE", &probe)
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
        );
    drop_priv(&mut command);
    let out = command.output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("FUSE_BACKEND_RS_OVERRIDE is Make-only"),
        "{stderr}"
    );
    assert!(
        stderr.contains("make test-root FILTER='-p fuse-pipe'"),
        "{stderr}"
    );
    assert!(
        !probe.exists(),
        "the script reached setup before rejecting the override"
    );
    assert!(
        !logs.exists(),
        "the rejected invocation created a log directory"
    );
}

/// Execute the real `build-host-tools` recipe with a stub cargo wrapper and
/// prove the mid-build guard behaviorally: a sibling checkout mutated while
/// "cargo" runs must fail the build with the provenance error, and an
/// unchanged one must build cleanly, so the guard cannot false-positive.
///
/// `build-host-tools` is the cheaper of the two guarded targets (identical
/// guard text, no musl leg); the structural test above pins the same guard on
/// `build`. The stub replaces scripts/cargo-target-run.sh, which is the one
/// seam every cargo command in the Makefile already routes through, so the
/// recipe under test is the real one, expanded by make itself.
#[test]
fn mid_build_dependency_change_fails_the_build() {
    assert!(
        Command::new("make").arg("--version").output().is_ok(),
        "BLOCKED: `make` is not runnable, so this test cannot evaluate the recipe it guards"
    );

    let scratch = std::env::temp_dir().join(format!(
        "fcvm-prov-guard-{}-{:?}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&scratch);
    let fcvm_dir = scratch.join("fcvm");
    let dep_dir = scratch.join("fuse-backend-rs");
    fs::create_dir_all(fcvm_dir.join("scripts")).unwrap();
    fs::create_dir_all(&dep_dir).unwrap();
    fs::write(
        fcvm_dir.join("Makefile"),
        format!(
            "FUSE_BACKEND_RS_OVERRIDE := ../fuse-backend-rs\n{}",
            repo_makefile()
        ),
    )
    .unwrap();
    // The cargo-target-link prerequisite manages btrfs target routing, which
    // a scratch tree has no business touching.
    write_executable(
        &fcvm_dir.join("scripts/cargo-target-link.sh"),
        "#!/usr/bin/env bash\nexit 0\n",
    );
    fs::write(dep_dir.join("lib.rs"), "// scratch\n").unwrap();
    chown_tree(&scratch);
    git(&dep_dir, &["init", "-q"]);
    git(&dep_dir, &["add", "lib.rs"]);
    git(&dep_dir, &["commit", "-q", "-m", "scratch commit"]);

    // "cargo" that edits the sibling FUSE tree mid-build: exactly the race
    // the guard exists for, compressed into the build step itself.
    write_executable(
        &fcvm_dir.join("scripts/cargo-target-run.sh"),
        "#!/usr/bin/env bash\n\
         echo \"stub cargo: $*\"\n\
         echo '// mutated mid-build' >> \"$(dirname \"$0\")/../../fuse-backend-rs/lib.rs\"\n",
    );
    let out = run_make(&fcvm_dir, "build-host-tools");
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !out.status.success(),
        "build-host-tools succeeded although the sibling checkout changed mid-build; the \
         logged provenance describes a tree cargo never saw:\n{all}"
    );
    assert!(
        all.contains("dependency provenance changed during the build"),
        "the build failed for some reason other than the provenance guard:\n{all}"
    );

    // Control: same recipe, nothing mutates, the build must pass and the
    // guard must stay silent.
    git(&dep_dir, &["checkout", "--", "lib.rs"]);
    write_executable(
        &fcvm_dir.join("scripts/cargo-target-run.sh"),
        "#!/usr/bin/env bash\necho \"stub cargo: $*\"\n",
    );
    let out = run_make(&fcvm_dir, "build-host-tools");
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success() && !all.contains("dependency provenance changed"),
        "the guard fired on an unchanged tree, which would fail every honest build:\n{all}"
    );

    let _ = fs::remove_dir_all(&scratch);
}
