//! No test builds an image in, or removes one from, the shared podman store except through
//! `tests/common/podman_store.rs`, which holds the store's lock (#3235).

use std::path::{Path, PathBuf};

/// The files whose podman calls this looks at: every Rust file under `tests/` except the
/// helpers and this file.
fn test_sources() -> Vec<PathBuf> {
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut pending = vec![tests.clone()];
    let mut found = Vec::new();
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).expect("reading tests/") {
            let path = entry.expect("a directory entry").path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|e| e == "rs")
                && path != tests.join("common/podman_store.rs")
                && path != tests.join("test_podman_store_lock.rs")
            {
                found.push(path);
            }
        }
    }
    found
}

/// The statements of `source` that run podman with a verb that builds or removes: those that
/// name the program, or call a local `podman` helper, and hold the verb before their `;`.
fn unlocked_store_writes(source: &str) -> Vec<String> {
    let code: String = source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
        .split_whitespace()
        .collect();
    let mut found = Vec::new();
    // The second also matches a file's own `podman` and `host_podman` helpers.
    for program in ["\"podman\"", "podman(&["] {
        for (at, _) in code.match_indices(program) {
            let statement = code[at..].split(';').next().unwrap_or_default();
            if ["\"build\"", "\"rmi\"", "\"untag\"", "\"prune\""]
                .iter()
                .any(|verb| statement.contains(verb))
            {
                found.push(statement.chars().take(80).collect());
            }
        }
    }
    found.sort();
    found.dedup();
    found
}

#[test]
fn test_every_test_build_and_removal_takes_the_store_lock() {
    let mut unlocked = Vec::new();
    for path in test_sources() {
        let source = std::fs::read_to_string(&path).expect("reading a test file");
        for statement in unlocked_store_writes(&source) {
            unlocked.push(format!("{}: {statement}", path.display()));
        }
    }
    assert!(
        unlocked.is_empty(),
        "these run podman on the shared store without its lock; use common::podman_build or \
         common::podman_remove:\n{}",
        unlocked.join("\n")
    );
}

#[test]
fn test_the_scan_finds_each_way_a_test_runs_podman() {
    for source in [
        "Command::new(\"podman\").args([\"build\", \"-t\", name]).output()?;",
        "Command::new(\"sudo\").args([\"podman\",\n \"build\"]).output()?;",
        "Command::new(\"podman\")\n    .args([\"system\", \"prune\", \"-f\"])\n    .output();",
        "checked(\"podman\", &[\"rmi\", &name]).await?;",
        "host_podman(&[\"untag\", &name]).await.ok();",
    ] {
        assert!(
            !unlocked_store_writes(source).is_empty(),
            "missed: {source}"
        );
    }
    for source in [
        "common::podman_build(&[\"-t\", name]).await?;",
        "common::podman_remove(&[\"rmi\", \"-f\", name]).await?;",
        "Command::new(\"podman\").args([\"image\", \"exists\", name]).output()?;",
        "common::run_vm(&[\"podman\", \"run\", name]).await?;",
        "// Command::new(\"podman\").args([\"rmi\"]);",
    ] {
        assert_eq!(
            unlocked_store_writes(source),
            Vec::<String>::new(),
            "{source}"
        );
    }
}
