//! Tests find a process's children through `common::children_of` and
//! `common::descendants_of`, which read the parent PID in each process's `/proc/<pid>/stat`.
//! A kernel built without `CONFIG_PROC_CHILDREN` has no `/proc/<pid>/task/<tid>/children`,
//! and a test that read that file took its absence for "no children" (#2605).

mod common;
#[path = "common/source_walk.rs"]
mod source_walk;

use std::path::Path;

/// The ways a test names the children file: the file name joined onto a task directory, and
/// a path that ends in it. Built from pieces so this file does not match itself.
fn children_file_patterns() -> [String; 2] {
    let name = ["child", "ren"].concat();
    [format!("\"{name}\""), format!("/{name}\"")]
}

#[test]
fn no_test_reads_the_proc_children_file() {
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let files = source_walk::rust_files(&tests);
    assert!(
        files.len() > 100,
        "found only {} Rust files under {tests:?}",
        files.len()
    );
    let patterns = children_file_patterns();
    let mut readers = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file).unwrap();
        for (n, line) in text.lines().enumerate() {
            if patterns.iter().any(|p| line.contains(p.as_str())) {
                readers.push(format!("{}:{}: {}", file.display(), n + 1, line.trim()));
            }
        }
    }
    assert!(
        readers.is_empty(),
        "these lines read /proc/<pid>/task/<tid>/children, which a kernel without \
         CONFIG_PROC_CHILDREN does not have; use common::children_of or \
         common::descendants_of:\n{}",
        readers.join("\n")
    );
}

#[test]
fn children_of_finds_a_child_and_descendants_of_its_grandchild() {
    let mut child = std::process::Command::new("sh")
        .args(["-c", "sleep 60 & echo $!; wait"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(child.stdout.take().unwrap()),
        &mut line,
    )
    .unwrap();
    let grandchild: u32 = line.trim().parse().unwrap();
    let me = std::process::id();
    let children = common::children_of(me);
    let descendants = common::descendants_of(me);
    child.kill().unwrap();
    child.wait().unwrap();
    // SAFETY: kill takes no pointers; the grandchild is this test's own sleep.
    unsafe { libc::kill(grandchild as i32, libc::SIGKILL) };
    assert!(
        children.contains(&child.id()),
        "{children:?} lacks the child {}",
        child.id()
    );
    assert!(
        !children.contains(&grandchild),
        "{children:?} holds the grandchild"
    );
    assert!(
        descendants.contains(&child.id()) && descendants.contains(&grandchild),
        "{descendants:?} lacks the child {} or the grandchild {grandchild}",
        child.id()
    );
}

/// An install under `tests/` can hold `.rs` files and links that lead in a loop.
#[test]
fn the_source_walk_skips_node_modules_and_follows_no_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let at = |path: &str| dir.path().join(path);
    std::fs::create_dir_all(at("common")).unwrap();
    std::fs::create_dir_all(at("node_modules/package")).unwrap();
    for file in [
        "test_a.rs",
        "common/mod.rs",
        "node_modules/package/build.rs",
    ] {
        std::fs::write(at(file), "").unwrap();
    }
    std::os::unix::fs::symlink(dir.path(), at("common/loop")).unwrap();
    std::os::unix::fs::symlink(at("test_a.rs"), at("linked.rs")).unwrap();
    assert_eq!(
        source_walk::rust_files(dir.path()),
        [at("common/mod.rs"), at("test_a.rs")]
    );
}
