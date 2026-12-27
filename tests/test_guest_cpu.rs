//! The CPU features a guest gets.

#![cfg(feature = "integration-fast")]

mod common;

use anyhow::Result;

fn has_sve(cpuinfo: &str) -> bool {
    let features = cpuinfo.lines().find(|line| line.starts_with("Features"));
    features.is_some_and(|line| line.split_whitespace().any(|feature| feature == "sve"))
}

/// Software that compiles for the CPU's model uses SVE where the model has it: LLVM does, and so
/// Mesa's shader compiler, with which WebKit ended on an illegal instruction in a guest without.
/// The second VM is restored from the first one's snapshot.
#[tokio::test]
async fn test_a_guest_has_sve_where_its_host_does() -> Result<()> {
    let host = has_sve(&std::fs::read_to_string("/proc/cpuinfo")?);
    let (vm, clone, _, _) = common::unique_names("guest-cpu");
    for name in [&vm, &clone] {
        let args = ["podman", "run", "--name", name, common::TEST_IMAGE];
        let (_child, pid) = common::spawn_fcvm_with_logs(&args, name).await?;
        common::poll_health_by_pid(pid, 180).await?;
        let guest = has_sve(&common::exec_in_vm(pid, &["cat", "/proc/cpuinfo"]).await?);
        common::kill_process(pid).await;
        assert_eq!(guest, host, "SVE in the guest and on the host");
    }
    Ok(())
}
