//! What a host answers the director, with a stand-in for fcvm.

use std::fs::File;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use serde_json::{json, Value};

struct Host(tempfile::TempDir);

impl Host {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        for name in ["data/snapshots", "work"] {
            std::fs::create_dir_all(at(name)).unwrap();
        }
        let config = json!({"host": {
            "fcvm": at("fcvm"), "data": at("data"), "proxy": [], "base": "base",
            "held": at("held"), "peer": ["false"], "work": at("work"),
        }});
        std::fs::write(at("config"), config.to_string()).unwrap();
        std::fs::write(at("held"), json!({"memory_base": dir.path()}).to_string()).unwrap();
        // It lists what is in `vms`, and can restore nothing.
        let fcvm =
            "#!/bin/sh\n[ \"$1\" = ls ] && exec cat \"${0%/*}/vms\"\necho refused >&2; exit 1\n";
        std::fs::write(at("fcvm"), fcvm).unwrap();
        std::fs::set_permissions(at("fcvm"), PermissionsExt::from_mode(0o755)).unwrap();
        std::fs::write(at("vms"), "[]").unwrap();
        Self(dir)
    }

    fn at(&self, name: &str) -> std::path::PathBuf {
        self.0.path().join(name)
    }

    /// None if the program failed.
    fn ask(&self, words: &[&str]) -> Option<Value> {
        let program = Path::new(env!("CARGO_BIN_EXE_moves-host"));
        let done = Command::new(program)
            .arg(self.at("config"))
            .args(words)
            .env_remove("SSH_ORIGINAL_COMMAND")
            .output()
            .unwrap();
        done.status
            .success()
            .then(|| serde_json::from_slice(&done.stdout).unwrap())
    }
}

#[test]
fn a_vm_runs_for_as_long_as_its_process_however_old_its_record_is() {
    let host = Host::new();
    let runs = File::create(host.at("work/runs")).unwrap();
    runs.lock().unwrap();
    for (status, vm) in [
        ("running", json!({"address": "100.64.0.9"})),
        ("stopped", Value::Null),
    ] {
        // `stale` is a record that nothing changed for five minutes.
        let record = json!([{"name": "moves", "stale": true, "status": status, "lifecycle_ready": true,
            "config": {"network": {"proxy": {"address": "100.64.0.9"}}}}]);
        std::fs::write(host.at("vms"), record.to_string()).unwrap();
        let look = if vm.is_null() { "2" } else { "1" };
        let found = host.ask(&["status", look]).unwrap();
        assert_eq!((&found["vm"], &found["busy"]), (&vm, &json!(vm.is_null())));
    }
}

#[test]
fn a_look_is_answered_once_and_an_old_number_gets_the_last_one() {
    let host = Host::new();
    assert_eq!(
        host.ask(&["status", "1700000000000"]).unwrap()["base"],
        true
    );
    for old in ["1700000000000", "9"] {
        let after = json!({"after": 1_700_000_000_000_u64});
        assert_eq!(host.ask(&["status", old]), Some(after));
    }
    assert!(host.ask(&["start", "9"]).is_none());
    // Not taken for "never asked".
    std::fs::write(host.at("work/look"), "17?").unwrap();
    assert!(host.ask(&["status", "1700000000001"]).is_none());
}

#[test]
fn only_a_restore_that_fcvm_began_has_failed() {
    let host = Host::new();
    host.ask(&["status", "5"]).unwrap();
    let said = host.ask(&["run", "5", "3"]).unwrap();
    assert!(said["failed"].as_str().unwrap().contains("refused"));
    std::fs::remove_file(host.at("held")).unwrap();
    assert!(host.ask(&["run", "5", "3"]).is_none());
}

#[test]
fn what_old_moves_left_goes() {
    let host = Host::new();
    let at = |name: &str| host.at("data/snapshots").join(name);
    for name in ["base", "m-7", "m-8", "m-9"] {
        std::fs::create_dir(at(name)).unwrap();
        for suffix in ["lock", "stage-lock"] {
            File::create(at(&format!("{name}.{suffix}"))).unwrap();
        }
    }
    host.ask(&["drop-before", "9"]).unwrap();
    let left = std::fs::read_dir(at("")).unwrap();
    let mut left: Vec<_> = left.map(|entry| entry.unwrap().file_name()).collect();
    left.sort();
    let all = [
        "base",
        "base.lock",
        "base.stage-lock",
        "m-9",
        "m-9.lock",
        "m-9.stage-lock",
    ];
    assert_eq!(left, all);
}
