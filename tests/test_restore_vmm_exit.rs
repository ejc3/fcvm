//! A clone whose VMM ends while the MMDS request of its restore is still to be made says
//! what its memory server recorded, also when the record is written after the failure (#3243).
//!
//! The server's record is written by the test here. On a host it comes from a server that
//! placed a poison marker and has not yet written the reason, which needs an empty huge page
//! pool to happen.

#![cfg(feature = "integration-slow")]

mod common;

use anyhow::{Context, Result};
use std::time::Duration;

/// A hang guard for each wait, not a time the event should take.
const WAIT: Duration = Duration::from_secs(120);

async fn wait_for(what: &str, mut happened: impl FnMut() -> bool) -> Result<()> {
    tokio::time::timeout(WAIT, async {
        while !happened() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .with_context(|| format!("waiting for {what}"))
}

fn contains(log: &std::path::Path, marker: &str) -> bool {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .contains(marker)
}

/// The clone's Firecracker, its own child.
fn vmm_of(clone_pid: u32) -> Option<u32> {
    common::children_of(clone_pid).into_iter().find(|pid| {
        std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .is_ok_and(|comm| comm.starts_with("firecracker"))
    })
}

/// Whether `pid` has exited and is not reaped yet.
fn is_a_zombie(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| stat.rsplit_once(')').map(|(_, rest)| rest.to_string()))
        .is_some_and(|rest| rest.trim_start().starts_with('Z'))
}

#[tokio::test]
async fn test_a_vmm_that_ends_before_the_mmds_request_leaves_the_servers_reason() -> Result<()> {
    let (baseline_name, clone_name, snapshot_name, serve_name) =
        common::unique_names("vmm-exit-mmds");
    let go = tempfile::tempdir()?;
    let go_file = go.path().join("go");

    let (_baseline, baseline_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &baseline_name,
            common::TEST_IMAGE,
        ],
        &baseline_name,
    )
    .await
    .context("spawning baseline VM")?;
    common::poll_health_by_pid(baseline_pid, 300).await?;
    common::create_snapshot_by_pid(baseline_pid, &snapshot_name).await?;
    common::kill_process(baseline_pid).await;

    let (_serve, serve_pid) =
        common::spawn_fcvm_with_logs(&["snapshot", "serve", &snapshot_name], &serve_name)
            .await
            .context("spawning memory server")?;
    common::poll_serve_ready(&snapshot_name, serve_pid, 30).await?;

    let failpoint = format!(
        "restore.post_resume_pre_mmds:block_until_file:{}",
        go_file.display()
    );
    let (mut clone, clone_pid, log) = common::spawn_fcvm_with_env_and_log_path(
        &[
            "snapshot",
            "run",
            "--pid",
            &serve_pid.to_string(),
            "--name",
            &clone_name,
        ],
        &[("FCVM_FAILPOINT", &failpoint)],
    )
    .await
    .context("spawning the clone held before its MMDS request")?;

    let result: Result<()> = async {
        wait_for("the clone to be held", || {
            contains(&log, "FAILPOINT restore.post_resume_pre_mmds reached")
        })
        .await?;
        let runtime_dir = fcvm::state::StateManager::new(fcvm::paths::state_dir())
            .load_state_by_pid(clone_pid)
            .await?
            .vm_runtime_dir();
        let vmm = vmm_of(clone_pid).context("the clone has no Firecracker child")?;
        // Firecracker catches SIGBUS and exits with 149, as it does on a poisoned page.
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(vmm as i32),
            nix::sys::signal::Signal::SIGBUS,
        )?;
        wait_for("the VMM to exit", || is_a_zombie(vmm)).await?;
        std::fs::write(&go_file, b"go").context("releasing the held clone")?;

        wait_for("the restore to fail", || {
            contains(&log, "restore failed after Firecracker start")
        })
        .await?;
        // Renamed into place, as the server writes it: the clone takes the first read of the
        // file, an empty one included.
        let staged = runtime_dir.join("server-record.tmp");
        std::fs::write(&staged, "test: the pool is used up")
            .and_then(|()| {
                std::fs::rename(&staged, runtime_dir.join(fcvm::uffd::failure::FAILURE_FILE))
            })
            .context("writing the server's record")?;

        let status = tokio::time::timeout(WAIT, clone.wait())
            .await
            .context("waiting for the clone to exit")??;
        anyhow::ensure!(!status.success(), "the clone reported success");
        wait_for("the clone to name the server's reason", || {
            contains(
                &log,
                "the memory server killed this clone: test: the pool is used up",
            )
        })
        .await
    }
    .await;

    let _ = std::fs::write(&go_file, b"go");
    if result.is_err() {
        common::kill_process(clone_pid).await;
    }
    common::kill_process(serve_pid).await;
    result
}
