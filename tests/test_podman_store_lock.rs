//! No test builds an image in, or removes one from, the shared podman store except through
//! `tests/common/podman_store.rs`, which holds the store's lock (#3235).

use std::fs::{File, TryLockError};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

#[path = "common/podman_store.rs"]
#[allow(dead_code)]
mod podman_store;
use podman_store::Store;

const HANG_GUARD: Duration = Duration::from_secs(120);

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

/// A podman that says it has started and then stays until the test lets it go. Both are
/// FIFOs named for its last argument.
struct FakeStore {
    dir: tempfile::TempDir,
}

impl FakeStore {
    fn new(names: &[&str]) -> Self {
        let dir = tempfile::tempdir().expect("a directory");
        let podman = dir.path().join("podman");
        std::fs::write(
            &podman,
            "#!/bin/sh\nfor last; do :; done\nhere=${0%/*}\necho >\"$here/$last.started\"\n\
             exec timeout 120 head -n1 \"$here/$last.go\"\n",
        )
        .expect("writing the fake podman");
        std::fs::set_permissions(&podman, std::fs::Permissions::from_mode(0o755))
            .expect("making it executable");
        for name in names {
            for end in ["started", "go"] {
                nix::unistd::mkfifo(
                    &dir.path().join(format!("{name}.{end}")),
                    nix::sys::stat::Mode::S_IRWXU,
                )
                .expect("mkfifo");
            }
        }
        Self { dir }
    }

    /// Runs one command of the store on a thread and returns once its podman has started.
    fn start(&self, name: &str, removal: bool) -> JoinHandle<()> {
        let lock = self.dir.path().join("lock");
        let podman = self.dir.path().join("podman");
        let owned = name.to_string();
        let running = std::thread::spawn(move || {
            let store = Store {
                lock: &lock,
                podman: &podman,
            };
            let output = if removal {
                store.remove(&["rmi", &owned])
            } else {
                store.build(&[&owned])
            };
            assert!(output.expect("the fake podman").status.success());
        });
        let started = self.dir.path().join(format!("{name}.started"));
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || tx.send(std::fs::read(started).map(drop)));
        rx.recv_timeout(HANG_GUARD)
            .unwrap_or_else(|_| panic!("podman for {name} never started"))
            .expect("reading its FIFO");
        running
    }

    fn finish(&self, name: &str, running: JoinHandle<()>) {
        File::options()
            .write(true)
            .open(self.dir.path().join(format!("{name}.go")))
            .and_then(|mut go| go.write_all(b"go\n"))
            .expect("letting podman go");
        running.join().expect("the command's thread");
    }

    /// Whether the lock can be taken now: (shared, as a second build would; alone, as a
    /// removal would).
    fn free(&self) -> (bool, bool) {
        let can = |shared: bool| {
            let lock = File::open(self.dir.path().join("lock")).expect("the lock file");
            let taken = if shared {
                lock.try_lock_shared()
            } else {
                lock.try_lock()
            };
            match taken {
                Ok(()) => true,
                Err(TryLockError::WouldBlock) => false,
                Err(TryLockError::Error(error)) => panic!("locking: {error}"),
            }
        };
        (can(true), can(false))
    }
}

#[test]
fn test_builds_share_the_store_and_a_removal_has_it_alone() {
    let store = FakeStore::new(&["first", "second", "removal"]);

    let first = store.start("first", false);
    assert_eq!(
        store.free(),
        (true, false),
        "while a build runs, another build may start and a removal must wait"
    );
    let second = store.start("second", false);
    store.finish("first", first);
    store.finish("second", second);
    assert_eq!(store.free(), (true, true), "after the builds");

    let removal = store.start("removal", true);
    assert_eq!(
        store.free(),
        (false, false),
        "while a removal runs, builds and removals must wait"
    );
    store.finish("removal", removal);
    assert_eq!(store.free(), (true, true), "after the removal");
}
