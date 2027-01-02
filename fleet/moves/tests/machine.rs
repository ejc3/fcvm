//! What the machines' scripts do to files that are in use.

use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;

/// A host's setup runs again while its VM runs from the Firecracker that is there.
#[test]
fn setup_replaces_the_assets_of_a_running_vm() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("machine/setup");
    let script = std::fs::read_to_string(script).unwrap();
    let copy: Vec<_> = script
        .lines()
        .filter(|line| line.contains(" assets/. "))
        .collect();
    let [copy] = copy[..] else { panic!("{copy:?}") };
    let dir = tempfile::tempdir().unwrap();
    let new = dir.path().join("assets/firecracker");
    std::fs::create_dir_all(&new).unwrap();
    std::fs::copy("/bin/sleep", new.join("vmm")).unwrap();
    let copies = || {
        Command::new("bash")
            .args(["-ec", &format!("data=data; mkdir -p $data; {copy}")])
            .current_dir(&dir)
            .status()
            .unwrap()
            .success()
    };
    assert!(copies());
    let there = dir.path().join("data/firecracker/vmm");
    let mut vmm = Command::new(&there).arg("60").spawn().unwrap();
    let before = there.metadata().unwrap().ino();
    let copied = copies();
    vmm.kill().unwrap();
    vmm.wait().unwrap();
    assert!(copied);
    assert_ne!(there.metadata().unwrap().ino(), before);
}
