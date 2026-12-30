//! The walk of the repository's own sources, for the tests that read them.

use std::path::{Path, PathBuf};

/// Every `.rs` file under `dir`. It skips `node_modules` and follows no symlink:
/// `make test-serve-sdk` installs packages in `tests/node_modules`, which hold other
/// projects' files and can link to one another in a loop (#3158).
pub fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let entries =
            std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("reading {}: {e}", dir.display()));
        for entry in entries {
            let entry = entry.unwrap_or_else(|e| panic!("reading {}: {e}", dir.display()));
            // The entry's own type: a symlink is neither a directory nor a file here.
            let kind = entry
                .file_type()
                .unwrap_or_else(|e| panic!("{}: {e}", entry.path().display()));
            let path = entry.path();
            if kind.is_dir() {
                if entry.file_name() != "node_modules" {
                    pending.push(path);
                }
            } else if kind.is_file() && path.extension().is_some_and(|e| e == "rs") {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}
