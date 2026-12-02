//! An fc-agent that dies in a running VM is started again by systemd, and the workload
//! goes on (#2158).
//!
//! The agent's unit has `KillMode=process`, so the container, its conmon and whatever
//! else the agent started outlive it. The next agent knows it is a restart (a mark under
//! `/run`), leaves the machine's identity alone, and attaches to the container if it
//! still runs. A container whose FUSE volumes were served by the dead agent cannot be
//! kept: it is removed and the workload is run again from its image.
//!
//! Before: systemd killed the whole unit cgroup with the agent, podman still called the
//! container running, the next agent's `podman start --attach` was refused on the dead
//! conmon's attach socket (exit 125), and the agent reported that as the container's exit
//! and powered the VM off.

#![cfg(feature = "integration-slow")]
#![cfg(feature = "privileged-tests")]

mod common;

use anyhow::{Context, Result};
use std::time::{Duration, Instant};

const CONTAINER_PID: &str = "podman inspect -f '{{.State.Pid}}' fcvm-container";
const KILL_AGENT: &str = "kill -KILL $(systemctl show -p MainPID --value fc-agent)";

/// Every descriptor of the agent's that is a socket, and every file under `/run/fcvm`
/// (the boundary lock, the freeze lock), must be closed in what the agent starts: a
/// listener conmon inherits stays bound when the agent dies, and a lock an orphan holds
/// makes a snapshot boundary look in progress for ever. Prints `LEAK ...` for each one
/// found in conmon or in a process of the container, and how many sockets the agent has.
const DESCRIPTOR_AUDIT: &str = r#"
A=$(systemctl show -p MainPID --value fc-agent)
agent=$(ls -l /proc/$A/fd | grep -oE 'socket:\[[0-9]+\]' | sort -u)
for p in $(pgrep -x conmon) $(cat /sys/fs/cgroup/system.slice/fc-agent.service/libpod-payload-*/cgroup.procs); do
  for l in $(ls -l /proc/$p/fd 2>/dev/null | grep -oE 'socket:\[[0-9]+\]|/run/fcvm/[^ ]*'); do
    case "$l" in
      /run/fcvm/*) echo "LEAK pid=$p $(cat /proc/$p/comm) $l" ;;
      *) echo "$agent" | grep -qxF "$l" && echo "LEAK pid=$p $(cat /proc/$p/comm) $l" ;;
    esac
  done
done
echo "agent_sockets=$(echo "$agent" | grep -c socket) audited=$(pgrep -x conmon | wc -l)"
"#;

/// Wait until the agent systemd started next answers an exec. Fails at once when the VM
/// is gone: that is the defect, not a slow restart.
async fn wait_for_the_next_agent(vm_pid: u32, log: &std::path::Path) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let restarted = std::fs::read_to_string(log)
            .unwrap_or_default()
            .contains("an agent already ran in this boot");
        if restarted && common::exec_in_vm(vm_pid, &["true"]).await.is_ok() {
            return Ok(());
        }
        anyhow::ensure!(
            std::path::Path::new(&format!("/proc/{vm_pid}")).exists(),
            "the VM is gone after its agent was killed"
        );
        anyhow::ensure!(
            Instant::now() < deadline,
            "no restarted agent answered an exec within 90 s (restart logged: {restarted})"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn log_holds(log: &std::path::Path, marker: &str, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    loop {
        if std::fs::read_to_string(log)
            .unwrap_or_default()
            .contains(marker)
        {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// A plain VM whose agent is killed keeps its container: the same process, serving,
/// with exec, output, health and the exit status working through the next agent.
///
/// RED BEFORE THE FIX: the VM is gone about three seconds after the kill, with
/// `container exited with code 125`. With the unit fixed alone, the next agent cannot
/// bind its exec port: the first agent's listener was inherited by conmon.
#[tokio::test]
async fn a_restarted_agent_keeps_the_container_and_serves_it_again() -> Result<()> {
    let (name, _, _, _) = common::unique_names("agentkept");
    let (mut child, pid, log) = common::spawn_fcvm_with_env_and_log_path(
        &[
            "podman",
            "run",
            "--name",
            &name,
            "--network",
            "rootless",
            "--health-check",
            "http://localhost:80",
            common::TEST_IMAGE,
        ],
        &[("FCVM_NO_SNAPSHOT", "1")],
    )
    .await
    .context("spawning the VM")?;
    let checked: Result<()> = async {
        common::poll_health_by_pid(pid, 180).await?;
        let audit = common::exec_in_vm(pid, &[DESCRIPTOR_AUDIT]).await?;
        anyhow::ensure!(
            !audit.contains("LEAK")
                && !audit.contains("agent_sockets=0")
                && audit.contains("audited=1"),
            "the container or its conmon holds descriptors of the agent's:\n{audit}"
        );
        let container = common::exec_in_vm(pid, &[CONTAINER_PID]).await?;
        let machine = common::exec_in_vm(pid, &["cat /etc/machine-id"]).await?;

        // The exec's own shell loses its agent, so its result says nothing.
        let _ = common::exec_in_vm(pid, &[KILL_AGENT]).await;
        wait_for_the_next_agent(pid, &log).await?;

        anyhow::ensure!(
            log_holds(
                &log,
                "attaching to the running fcvm-container (agent restart)",
                Duration::from_secs(60)
            )
            .await,
            "the restarted agent did not attach to the container"
        );
        let after = common::exec_in_vm(pid, &[CONTAINER_PID]).await?;
        let alive =
            common::exec_in_vm(pid, &[&format!("cat /proc/{}/comm", container.trim())]).await?;
        anyhow::ensure!(
            after.trim() == container.trim() && alive.trim() == "nginx",
            "the container is not the process it was: {} before, {} after ({alive:?})",
            container.trim(),
            after.trim()
        );
        anyhow::ensure!(
            common::exec_in_vm(pid, &["cat /etc/machine-id"]).await? == machine,
            "the restart gave the running machine a new machine-id"
        );
        // exec in the container, and its output through the new agent to the host
        let said = common::exec_in_container(pid, &["echo in-the-container"]).await?;
        anyhow::ensure!(
            said.trim() == "in-the-container",
            "exec in the container: {said:?}"
        );
        let marker = format!("after-the-restart-{pid}");
        common::exec_in_container(pid, &[&format!("echo {marker} > /proc/1/fd/1")]).await?;
        anyhow::ensure!(
            log_holds(&log, &marker, Duration::from_secs(30)).await,
            "the container's output after the restart did not reach the host"
        );
        // health, read anew by the host's monitor
        common::poll_health_by_pid(pid, 60).await?;
        // nothing the new agent started holds its descriptors either
        let audit = common::exec_in_vm(pid, &[DESCRIPTOR_AUDIT]).await?;
        anyhow::ensure!(!audit.contains("LEAK"), "after the restart:\n{audit}");

        // The container's exit reaches the host through the agent that attached to it.
        let _ = common::exec_in_vm(pid, &["podman stop -t 5 fcvm-container"]).await;
        let status = tokio::time::timeout(Duration::from_secs(90), child.wait())
            .await
            .context("the VM did not exit after its container was stopped")??;
        anyhow::ensure!(
            status.success(),
            "the container's exit status did not reach the host as nginx's 0: {status}"
        );
        Ok(())
    }
    .await;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    checked
}

/// A container whose FUSE volumes were served by the agent that died is run again, with
/// its volumes mounted anew, and the VM goes on.
///
/// What the workload sees: it is killed with its container (`podman rm -f`), and started
/// once more from its image by `podman run`. Its writable layer is lost. The exit status
/// of the run that was removed is not reported to the host, and nothing counts restarts.
///
/// RED BEFORE THE FIX: the VM is gone, as in the test above.
#[tokio::test]
async fn a_restarted_agent_reruns_a_container_whose_volumes_died_with_it() -> Result<()> {
    let (name, _, _, _) = common::unique_names("agentvol");
    let shared = tempfile::tempdir()?;
    std::fs::write(shared.path().join("kept"), "on the host\n")?;
    let map = format!("{}:/data", shared.path().display());
    let (mut child, pid, log) = common::spawn_fcvm_with_env_and_log_path(
        &[
            "podman",
            "run",
            "--name",
            &name,
            "--network",
            "rootless",
            "--map",
            &map,
            "--health-check",
            "http://localhost:80",
            common::TEST_IMAGE,
        ],
        &[("FCVM_NO_SNAPSHOT", "1")],
    )
    .await
    .context("spawning the VM")?;
    let checked: Result<()> = async {
        common::poll_health_by_pid(pid, 180).await?;
        let read = common::exec_in_container(pid, &["cat /data/kept"]).await?;
        anyhow::ensure!(
            read.trim() == "on the host",
            "the volume before the kill: {read:?}"
        );
        let audit = common::exec_in_vm(pid, &[DESCRIPTOR_AUDIT]).await?;
        anyhow::ensure!(
            !audit.contains("LEAK") && audit.contains("audited=1"),
            "the container or its conmon holds descriptors of the agent's:\n{audit}"
        );
        let container = common::exec_in_vm(pid, &[CONTAINER_PID]).await?;
        common::exec_in_container(pid, &["echo scratch > /tmp/first-run"]).await?;

        let _ = common::exec_in_vm(pid, &[KILL_AGENT]).await;
        wait_for_the_next_agent(pid, &log).await?;
        anyhow::ensure!(
            log_holds(
                &log,
                "its FUSE volumes died with that agent",
                Duration::from_secs(60)
            )
            .await,
            "the restarted agent did not run the workload again"
        );
        // The agent removes the old container and then runs the workload again: between
        // the two podman has no `fcvm-container`, and the host's health record still holds
        // the old run's "healthy". Wait for a container that is another process.
        let deadline = Instant::now() + Duration::from_secs(120);
        let after = loop {
            let now = common::exec_in_vm(pid, &[CONTAINER_PID]).await;
            match &now {
                Ok(now) if now.trim() != container.trim() && now.trim() != "0" => {
                    break now.trim().to_string()
                }
                _ => {}
            }
            anyhow::ensure!(
                std::path::Path::new(&format!("/proc/{pid}")).exists(),
                "the VM is gone while its workload was being run again: {now:?}"
            );
            anyhow::ensure!(
                Instant::now() < deadline,
                "the container was not run again within 120 s: pid {} before, {now:?} now",
                container.trim()
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        };
        anyhow::ensure!(!after.is_empty(), "the new container has no process");
        common::wait_for_nginx(pid, Duration::from_secs(60)).await?;
        common::poll_health_by_pid(pid, 120).await?;
        std::fs::write(shared.path().join("kept"), "written after the restart\n")?;
        let read = common::exec_in_container(pid, &["cat /data/kept"]).await?;
        anyhow::ensure!(
            read.trim() == "written after the restart",
            "the volume after the restart: {read:?}"
        );
        let first_run =
            common::exec_in_container(pid, &["ls /tmp/first-run 2>/dev/null || true"]).await?;
        anyhow::ensure!(
            first_run.trim().is_empty(),
            "the first run's writable layer was kept"
        );
        Ok(())
    }
    .await;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    checked
}
