//! Verifies that an image's HEALTHCHECK, which fc-agent runs, decides a VM's health in
//! rootless networking mode and in a clone restored from a snapshot.

#![cfg(feature = "integration-fast")]

mod common;

use anyhow::{Context, Result};

#[tokio::test]
async fn test_rootless_podman_healthcheck_becomes_healthy() -> Result<()> {
    println!("\nTest: rootless healthcheck");
    println!("==========================================");

    // Build a container image with a HEALTHCHECK defined.
    // The healthcheck passes immediately (exit 0).
    // Use --format=docker to preserve HEALTHCHECK instruction.
    let image_name = format!("localhost/test-rootless-hc-{}", std::process::id() % 10000);

    println!("  Building image with HEALTHCHECK: {}", image_name);
    let tmpdir = tempfile::tempdir()?;
    let containerfile = tmpdir.path().join("Containerfile");
    std::fs::write(
        &containerfile,
        format!(
            "FROM {}\nHEALTHCHECK --interval=2s --timeout=2s --retries=1 CMD exit 0\nCMD [\"sleep\", \"120\"]\n",
            common::ALPINE_IMAGE
        ),
    )?;

    let build = tokio::process::Command::new("podman")
        .args([
            "build",
            "--format=docker",
            "-t",
            &image_name,
            "-f",
            &containerfile.to_string_lossy(),
            &tmpdir.path().to_string_lossy(),
        ])
        .output()
        .await
        .context("building test image")?;

    if !build.status.success() {
        let stderr = String::from_utf8_lossy(&build.stderr);
        anyhow::bail!("Image build failed: {}", stderr);
    }
    println!("  Image built");

    // Run the container in rootless mode (no --network bridged, no sudo).
    let (vm_name, _, _, _) = common::unique_names("rootless-hc");
    println!("  Starting rootless VM: {}", vm_name);

    let (mut child, fcvm_pid) =
        common::spawn_fcvm(&["podman", "run", "--name", &vm_name, &image_name])
            .await
            .context("spawning fcvm")?;

    println!("  fcvm PID: {}", fcvm_pid);
    println!("  Waiting for Healthy (fc-agent runs the HEALTHCHECK)...");

    let health_result = common::poll_health_by_pid(fcvm_pid, 180).await;

    // Cleanup
    println!("  Stopping VM...");
    common::kill_process(fcvm_pid).await;
    let _ = child.wait().await;

    match health_result {
        Ok(()) => {
            println!("  PASSED: rootless container became Healthy");
            Ok(())
        }
        Err(e) => {
            anyhow::bail!("Container never became Healthy in rootless mode: {}", e);
        }
    }
}

/// Run in the guest (not the container): for six seconds, note every `podman` process that
/// was not there when the script began, and how many lines the container's HEALTHCHECK
/// appended to its counter file in that time.
const WATCH_CHECKS_AND_PODMAN: &str = r#"
count() {
    for f in /proc/[0-9]*/root/tmp/hc-count; do
        if [ -f "$f" ]; then wc -l < "$f"; return; fi
    done
    echo 0
}
podmans() { grep -lx podman /proc/[0-9]*/comm 2>/dev/null; }
base=" $(podmans | tr '\n' ' ') "
before=$(count)
new=""
end=$(( $(date +%s) + 6 ))
while [ "$(date +%s)" -lt "$end" ]; do
    for p in $(podmans); do
        case "$base" in
            *" $p "*) ;;
            *) base="$base$p "; new="$new [$(tr '\0' ' ' < "${p%comm}cmdline" 2>/dev/null)]" ;;
        esac
    done
    sleep 0.02
done
echo "before=$before after=$(count)"
echo "new-podman:$new"
"#;

/// Run in the guest: what `podman ps` says about the container.
const PODMANS_STATUS: &str = "podman ps --format '{{.Status}}'";

/// Run in the guest: the health `podman inspect` records for the container, as JSON.
const PODMANS_HEALTH: &str = "podman inspect fcvm-container --format '{{json .State.Health}}'";

/// A clone of a snapshot of a healthy container becomes healthy, its HEALTHCHECK keeps
/// running, and no podman process is started in it to run or read the check.
#[tokio::test]
async fn a_restored_clone_runs_its_healthcheck_without_podman() -> Result<()> {
    let (base_name, clone_name, tag, _) = common::unique_names("agent-hc");
    let image_name = format!("localhost/test-agent-hc-{}", std::process::id());

    let tmpdir = tempfile::tempdir()?;
    let containerfile = tmpdir.path().join("Containerfile");
    std::fs::write(
        &containerfile,
        format!(
            "FROM {}\nHEALTHCHECK --interval=1s --timeout=10s --retries=3 \
             CMD echo x >> /tmp/hc-count\nCMD [\"sleep\", \"3600\"]\n",
            common::ALPINE_IMAGE
        ),
    )?;
    let build = tokio::process::Command::new("podman")
        .args(["build", "--format=docker", "-t", &image_name, "-f"])
        .arg(&containerfile)
        .arg(tmpdir.path())
        .output()
        .await
        .context("building test image")?;
    anyhow::ensure!(
        build.status.success(),
        "image build failed: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    let (mut base, base_pid) =
        common::spawn_fcvm(&["podman", "run", "--name", &base_name, &image_name])
            .await
            .context("spawning fcvm")?;
    let snapshotted = async {
        common::poll_health_by_pid(base_pid, 300).await?;
        common::create_snapshot_by_pid(base_pid, &tag).await
    }
    .await;
    common::kill_process(base_pid).await;
    let _ = base.wait().await;
    snapshotted?;

    let result = async {
        let (mut clone, clone_pid) =
            common::spawn_fcvm(&["snapshot", "run", "--snapshot", &tag, "--name", &clone_name])
                .await
                .context("spawning the clone")?;
        let watched = async {
            common::poll_health_by_pid(clone_pid, 120).await?;
            let watched = common::exec_in_vm(clone_pid, &[WATCH_CHECKS_AND_PODMAN]).await?;
            let status = common::exec_in_vm(clone_pid, &[PODMANS_STATUS]).await?;
            let health = common::exec_in_vm(clone_pid, &[PODMANS_HEALTH]).await?;
            anyhow::Ok((watched, status, health))
        }
        .await;
        common::kill_process(clone_pid).await;
        let _ = clone.wait().await;
        watched
    }
    .await;
    common::delete_snapshot(&tag).await?;
    let (watched, status, health) = result?;
    println!("{watched}");
    println!("{status}{health}");

    // fcvm has the clone healthy, so podman must not say its health is still unknown
    // (#3087): it runs no check, and would say `starting` for ever.
    anyhow::ensure!(
        status.contains("Up ") && !status.contains("starting"),
        "podman ps does not show a running container with no health: {status}"
    );
    let health: serde_json::Value =
        serde_json::from_str(health.trim()).context("parsing podman's health")?;
    anyhow::ensure!(
        health.is_null(),
        "podman in the guest records a health it never updates: {health}"
    );

    let new_podman = watched
        .lines()
        .find_map(|line| line.strip_prefix("new-podman:"))
        .context("the watch printed no podman line")?;
    anyhow::ensure!(
        new_podman.trim().is_empty(),
        "podman processes were started in the clone:{new_podman}"
    );
    let (before, after) = watched
        .lines()
        .find_map(|line| line.strip_prefix("before=")?.split_once(" after="))
        .context("the watch printed no counts")?;
    let (before, after): (u32, u32) = (before.trim().parse()?, after.trim().parse()?);
    anyhow::ensure!(
        after >= before + 2,
        "the HEALTHCHECK did not keep running in the clone: {before} lines, then {after}"
    );
    Ok(())
}
