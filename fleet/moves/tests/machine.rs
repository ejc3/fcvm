//! What the machines' scripts do to files that are in use.

use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

/// A host's setup runs again while a VM runs from the Firecracker that is there, and others start.
#[test]
fn setup_replaces_the_assets_of_a_running_vm() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("machine/assets");
    let dir = tempfile::tempdir().unwrap();
    let (new, data) = (dir.path().join("assets"), dir.path().join("data"));
    for made in [new.join("firecracker"), data.clone()] {
        std::fs::create_dir_all(made).unwrap();
    }
    std::fs::copy("/bin/sleep", new.join("firecracker/vmm")).unwrap();
    let user = Command::new("id").arg("-un").output().unwrap();
    let user = String::from_utf8(user.stdout).unwrap();
    let copies = || {
        let mut copy = Command::new(&script);
        copy.args([&new, &data]).arg(user.trim());
        copy.status().unwrap().success()
    };
    assert!(copies());
    let there = data.join("firecracker/vmm");
    let mut vmm = Command::new(&there).arg("60").spawn().unwrap();
    let before = there.metadata().unwrap();
    let over = AtomicBool::new(false);
    let (copied, missed) = std::thread::scope(|scope| {
        let looks = scope.spawn(|| {
            let mut missed = 0;
            while !over.load(Ordering::Relaxed) {
                let size = there.metadata().map(|now| now.len());
                missed += usize::from(size.ok() != Some(before.len()));
            }
            missed
        });
        let copied = (0..50).all(|_| copies());
        over.store(true, Ordering::Relaxed);
        (copied, looks.join().unwrap())
    });
    vmm.kill().unwrap();
    vmm.wait().unwrap();
    assert!(copied);
    assert_eq!(missed, 0, "looks that found no whole file");
    assert_ne!(there.metadata().unwrap().ino(), before.ino());
}
