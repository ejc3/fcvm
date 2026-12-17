//! The data directory is never seen empty while fcvm makes it.
//!
//! An empty data directory on its parent's device is what a mount point with nothing
//! mounted looks like, and the host kernel publish refuses one. A data directory made with
//! a mkdir is empty until its first entry is made, so every maker goes through
//! `fcvm::paths::ensure_data_dir`, which publishes it already holding an entry:
//!
//! * `paths::ensure_dir` calls it when the configured data directory is the directory it
//!   makes or one of that directory's missing parents;
//! * the callers that are handed a data directory call it (or `paths::make_dir_holding`)
//!   themselves: `reclaim::owner_dir_under`, `runtime_dir::bind`, `PmemStore::open`.
//!
//! `paths::data_dir_creation_tests` checks each of those. What these tests pin is that no
//! other code makes directories recursively (`create_dir_all`, a `DirBuilder` with
//! `recursive(true)`), which would make a missing data directory with a plain mkdir, and
//! that no code hands a data directory to `ensure_dir` instead of `ensure_data_dir`.

use std::path::{Path, PathBuf};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("reading {}: {e}", dir.display()))
    {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// A source file without its top-level `#[cfg(test)]` modules, each of which runs from the
/// attribute to the closing brace in column 0 (rustfmt's layout for a top-level item).
fn production_part(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("\n#[cfg(test)]\nmod ") {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        match rest.find("\n}\n") {
            Some(end) => rest = &rest[end + 2..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// `(file, line)` of each production line under `src/` that `found` matches, skipping
/// comment lines and the files `allowed`.
fn production_lines(allowed: &[&str], found: impl Fn(&str) -> bool) -> Vec<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rust_files(&root.join("src"), &mut files);
    assert!(
        files.len() > 100,
        "found {} source files: the scan is broken",
        files.len()
    );
    let mut hits = Vec::new();
    for file in files {
        let rel = file
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        if allowed.contains(&rel.as_str()) {
            continue;
        }
        let text = production_part(&std::fs::read_to_string(&file).unwrap());
        for (n, line) in text.lines().enumerate() {
            let code = line.trim_start();
            if !code.starts_with("//") && found(code) {
                hits.push(format!("{rel}:{}: {code}", n + 1));
            }
        }
    }
    hits
}

/// `paths::ensure_dir` is the one recursive maker of directories, because it is the one
/// that makes the configured data directory through `ensure_data_dir`.
#[test]
fn nothing_but_ensure_dir_makes_directories_recursively() {
    let hits = production_lines(&["src/paths.rs", "src/test_child.rs"], |code| {
        code.contains("create_dir_all(") || code.contains("recursive(true)")
    });
    assert!(
        hits.is_empty(),
        "these make directories recursively, so a missing data directory would be made \
         empty; use crate::paths::ensure_dir or ensure_dir_async:\n{}",
        hits.join("\n")
    );
}

/// A data directory handed to a caller is made with `ensure_data_dir`: `ensure_dir`
/// recognizes only the configured one.
#[test]
fn no_data_directory_is_handed_to_ensure_dir() {
    let hits = production_lines(&["src/paths.rs"], |code| {
        ["ensure_dir(", "ensure_dir_async("].iter().any(|call| {
            code.match_indices(call).any(|(at, _)| {
                let args = &code[at + call.len()..];
                let args = &args[..args.find(')').unwrap_or(args.len())];
                args.contains("data_dir")
            })
        })
    });
    assert!(
        hits.is_empty(),
        "these hand a data directory to ensure_dir; use crate::paths::ensure_data_dir:\n{}",
        hits.join("\n")
    );
}

/// The scan reads the production source: it finds the primitive the other tests route to.
#[test]
fn the_scan_reads_the_production_source() {
    let text = production_part(
        &std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/paths.rs"))
            .unwrap(),
    );
    assert!(text.contains("pub fn ensure_dir("));
    assert!(text.contains("fn make_dir_holding("));
    let in_paths = production_lines(&[], |code| code.contains("fn ensure_data_dir("));
    assert_eq!(in_paths.len(), 1, "{in_paths:?}");
}

/// `fcvm setup` knows its data directory before the store setup makes the assets directory,
/// which by default is the data directory: `paths::ensure_dir` makes the data directory
/// holding an entry only when it knows which directory that is.
#[test]
fn setup_knows_the_data_directory_before_the_store_setup() {
    let source = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/commands/setup.rs"),
    )
    .unwrap();
    let storage = source
        .find("crate::setup::ensure_storage(")
        .expect("setup calls ensure_storage");
    let from = source[..storage]
        .rfind("return write_runner_bundle(")
        .expect("the runner bundle branch comes first");
    assert!(
        source[from..storage].contains("paths::init_from_loaded_config(&config);"),
        "fcvm setup makes the store before it initializes its paths"
    );
}
