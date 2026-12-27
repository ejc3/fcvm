//! The CPU features a guest gets.

#![cfg(feature = "integration-fast")]

mod common;

use anyhow::Result;

fn has_sve(cpuinfo: &str) -> bool {
    let features = cpuinfo.lines().find(|line| line.starts_with("Features"));
    features.is_some_and(|line| line.split_whitespace().any(|feature| feature == "sve"))
}

async fn assert_sve_as_on_the_host(pid: u32, which: &str) -> Result<()> {
    common::poll_health_by_pid(pid, 180).await?;
    let host = has_sve(&std::fs::read_to_string("/proc/cpuinfo")?);
    let guest = has_sve(&common::exec_in_vm(pid, &["cat", "/proc/cpuinfo"]).await?);
    assert_eq!(guest, host, "SVE in the {which} guest and on the host");
    Ok(())
}

/// Software that compiles for the CPU's model uses SVE where the model has it: LLVM does, and so
/// Mesa's shader compiler, with which WebKit ended on an illegal instruction in a guest without.
#[tokio::test]
async fn test_a_guest_has_sve_where_its_host_does() -> Result<()> {
    let (vm, clone, snapshot, _) = common::unique_names("guest-cpu");
    let boot = [
        "podman",
        "run",
        "--name",
        &vm,
        "--no-snapshot",
        common::TEST_IMAGE,
    ];
    let (_vm, pid) = common::spawn_fcvm(&boot).await?;
    assert_sve_as_on_the_host(pid, "booted").await?;
    common::create_snapshot_by_pid(pid, &snapshot).await?;
    common::kill_process(pid).await;

    let restore = ["snapshot", "run", "--snapshot", &snapshot, "--name", &clone];
    let (_clone, pid) = common::spawn_fcvm(&restore).await?;
    assert_sve_as_on_the_host(pid, "restored").await?;
    common::kill_process(pid).await;
    common::delete_snapshot(&snapshot).await
}
