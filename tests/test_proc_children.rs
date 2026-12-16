//! Tests find a process's children through `common::children_of` and
//! `common::descendants_of`, which read the parent PID in each process's `/proc/<pid>/stat`.
//! A kernel built without `CONFIG_PROC_CHILDREN` has no `/proc/<pid>/task/<tid>/children`,
//! and a test that read that file took its absence for "no children" (#2605).

mod common;

use std::path::Path;

/// The ways a test names the children file: the file name joined onto a task directory, and
/// a path that ends in it. Built from pieces so this file does not match itself.
fn children_file_patterns() -> [String; 2] {
    let name = ["child", "ren"].concat();
    [format!("\"{name}\""), format!("/{name}\"")]
}

fn rust_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("reading {dir:?}: {e}")) {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn no_test_reads_the_proc_children_file() {
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut files = Vec::new();
    rust_files(&tests, &mut files);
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
