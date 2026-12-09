//! An fc-agent that dies is restarted by systemd, and the new agent takes over the
//! container the dead one launched (#2158): the VM, the container and its process stay up,
//! the container's output reaches the host again, and its exit still ends the VM with its
//! code. In a restored clone the new agent keeps the clone's own IPv6 address, where it
//! used to put back the snapshot source's from the boot command line (#2139). A snapshot of
//! a guest whose agent took over is refused.

#![cfg(feature = "integration-slow")]
#![cfg(feature = "privileged-tests")]

mod common;

use anyhow::{Context, Result};
use std::time::{Duration, Instant};

/// A guest command with the PATH `fcvm exec` does not give it.
fn guest(command: &str) -> String {
    format!("PATH=/usr/sbin:/usr/bin:/sbin:/bin {command}")
}

/// What the agent that takes over logs once it has started.
const TAKE_OVER: &str = "taking the container over";

/// The PID of the guest's fc-agent, as systemd has it.
async fn agent_pid(vm: u32) -> Result<String> {
    let pid = common::exec_in_vm(vm, &[&guest("systemctl show -p MainPID --value fc-agent")])
        .await
        .context("asking systemd for fc-agent's PID")?;
    Ok(pid.trim().to_string())
}

/// SIGKILL the guest's fc-agent, a second after the exec that asks for it has returned, so
/// the exec is not one of the connections the agent takes with it.
async fn kill_agent(vm: u32) -> Result<()> {
    common::exec_in_vm(
        vm,
        &[&guest(
            "nohup setsid sh -c 'sleep 1; kill -KILL $(systemctl show -p MainPID --value \
             fc-agent)' >/dev/null 2>&1 &",
        )],
    )
    .await
    .context("asking the guest to kill its agent")?;
    Ok(())
}

/// Wait for `log` to hold `marker` `times` times. A VM that is gone logs nothing more: fail
/// two seconds after it went, with what it logged last.
async fn wait_for_vm_log(log: &std::path::Path, vm: u32, marker: &str, times: usize) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut gone_since: Option<Instant> = None;
    loop {
        let logged = std::fs::read_to_string(log).unwrap_or_default();
        if logged.matches(marker).count() >= times {
            return Ok(());
        }
        if gone_since.is_none() && !std::path::Path::new(&format!("/proc/{vm}")).exists() {
            gone_since = Some(Instant::now());
        }
        let tail = || {
            let lines: Vec<&str> = logged.lines().collect();
            lines[lines.len().saturating_sub(40)..].join("\n")
        };
        anyhow::ensure!(
            gone_since.is_none_or(|gone| gone.elapsed() < Duration::from_secs(2)),
            "the VM exited before {} held {marker:?}; it ended with:\n{}",
            log.display(),
            tail()
        );
        anyhow::ensure!(
            Instant::now() < deadline,
            "{} never held {marker:?}; it ends with:\n{}",
            log.display(),
            tail()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Wait for systemd's next fc-agent: a main PID other than `killed`, answering exec. Fails
/// when the VM exits, or after 60 s.
async fn wait_for_new_agent(vm: u32, killed: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        anyhow::ensure!(
            std::path::Path::new(&format!("/proc/{vm}")).exists(),
            "the VM exited after its agent was killed"
        );
        let last = match agent_pid(vm).await {
            Ok(pid) if pid != killed && pid != "0" && !pid.is_empty() => return Ok(()),
            Ok(pid) => format!("main PID {pid}"),
            Err(error) => format!("{error:#}"),
        };
        anyhow::ensure!(
            Instant::now() < deadline,
            "no new fc-agent answered within 60 s of the kill of {killed}; last: {last}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// A guest command that prints the container's process as `<pid> <start time>` (field 22 of
/// its `/proc/<pid>/stat`), and fails when podman reports it not running or the process is
/// gone: podman's state can say running for a process conmon never saw die.
fn container_identity_command() -> String {
    guest(
        "set -e; s=$(podman inspect --format '{{.State.Running}} {{.State.Pid}}' \
         fcvm-container); [ \"${s%% *}\" = true ]; p=${s#* }; \
         t=$(awk '{print $22}' /proc/$p/stat); echo \"$p $t\"",
    )
}

/// The container's process as [`container_identity_command`] prints it.
async fn container_identity(vm: u32) -> Result<String> {
    let identity = common::exec_in_vm(vm, &[&container_identity_command()])
        .await
        .context("reading the container's process")?;
    Ok(identity.trim().to_string())
}

/// Wait until the container's process can be read again after the agent was killed, and
/// return it. Fails when the VM exits, or after 60 s.
async fn wait_for_running_container(vm: u32) -> Result<String> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        anyhow::ensure!(
            std::path::Path::new(&format!("/proc/{vm}")).exists(),
            "the VM exited after its agent was killed"
        );
        let last = match container_identity(vm).await {
            Ok(identity) => return Ok(identity),
            Err(error) => format!("{error:#}"),
        };
        anyhow::ensure!(
            Instant::now() < deadline,
            "the container is not running 60 s after its agent was killed; last: {last}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Kill the agent of a running VM and require the next one to take the container over, for
/// the `nth` time in this VM: a new agent, the same container process, nginx answering and
/// the VM healthy.
async fn kill_and_require_take_over(vm: u32, log: &std::path::Path, nth: usize) -> Result<()> {
    let container = container_identity(vm).await?;
    let nat_rules = guest("iptables -w -t nat -S OUTPUT; ip6tables -w -t nat -S OUTPUT");
    let nat_rules = [nat_rules.as_str()];
    let nat = || common::exec_in_vm(vm, &nat_rules);
    let nat_before = nat().await.context("reading the guest's nat rules")?;
    let killed = agent_pid(vm).await?;
    kill_agent(vm).await?;
    wait_for_new_agent(vm, &killed).await?;
    // Once the container runs again, it is the process that ran before the agent died.
    let after = wait_for_running_container(vm).await?;
    anyhow::ensure!(
        after == container,
        "the container's process (pid, start time) was {container} before the agent died and \
         is {after} after: it was not kept"
    );
    wait_for_vm_log(log, vm, TAKE_OVER, nth)
        .await
        .context("no agent took the container over after the agent was killed")?;
    // The rules the boot added are still in the kernel, and the new agent adds none again
    // (the egress proxy's redirect).
    let nat_after = nat()
        .await
        .context("reading the guest's nat rules after the restart")?;
    anyhow::ensure!(
        nat_after == nat_before,
        "the restart changed the guest's nat rules:\nbefore:\n{nat_before}\nafter:\n{nat_after}"
    );
    common::wait_for_nginx(vm, Duration::from_secs(60))
        .await
        .context("nginx does not answer after the restart")?;
    common::poll_health_by_pid(vm, 60)
        .await
        .context("the VM is not healthy after its agent was restarted")?;
    // And still the same process once the take-over has settled.
    let settled = container_identity(vm).await?;
    anyhow::ensure!(
        settled == container,
        "the container's process (pid, start time) was {container} before the agent died and \
         is {settled} once the new agent settled: it was not kept"
    );
    Ok(())
}

/// A booted VM whose agent is SIGKILLed keeps its container, whose output reaches the host
/// again through the new agent, and whose exit still ends the VM with its exit code.
#[tokio::test]
async fn a_killed_agent_leaves_the_vm_and_its_container_running() -> Result<()> {
    let (name, _, _, _) = common::unique_names("agent-death");
    let (mut child, vm, log) = common::spawn_fcvm_with_env_and_log_path(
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
        common::poll_health_by_pid(vm, 180).await?;
        kill_and_require_take_over(vm, &log, 1).await?;
        // The agent that took over leaves its own death to the same path: nothing it ran
        // (podman attach) took its cgroup over.
        kill_and_require_take_over(vm, &log, 2).await?;

        // A guest whose agent took over is not snapshotted: the agent did not run the boot,
        // and a restore would lack what the boot left in its memory. The refused create
        // leaves the VM running and reachable.
        let refused = common::create_snapshot_by_pid(vm, &format!("{name}-refused")).await;
        let _ = common::delete_snapshot(&format!("{name}-refused")).await;
        anyhow::ensure!(
            refused.is_err(),
            "a snapshot of a guest whose agent took its container over was taken"
        );
        // The guest's reason reaches the create's error or the VM's log.
        const REASON: &str = "this guest's agent took its container over";
        let logged = std::fs::read_to_string(&log).unwrap_or_default();
        anyhow::ensure!(
            format!("{refused:?}").contains(REASON) || logged.contains(REASON),
            "the snapshot failed for another reason than the take-over: {refused:?}"
        );
        common::wait_for_nginx(vm, Duration::from_secs(60))
            .await
            .context("nginx does not answer after the refused snapshot")?;

        // What the container writes now reaches the host through the new agent.
        // The shell computes the marker, so the command's own text does not hold it.
        let marker = format!("written-after-the-agent-restart-42-{vm}");
        let echo = format!("echo written-after-the-agent-restart-$((40 + 2))-{vm} > /proc/1/fd/1");
        common::exec_in_container(vm, &[&echo])
            .await
            .context("writing to the container's stdout")?;
        wait_for_vm_log(&log, vm, &marker, 1)
            .await
            .context("the container's output does not reach the host after the restart")?;

        // The container's exit ends the VM with the container's code, as it would have
        // with the agent that launched it.
        common::exec_in_vm(vm, &[&guest("podman stop -t 10 fcvm-container")])
            .await
            .context("stopping the container")?;
        let status = tokio::time::timeout(Duration::from_secs(120), child.wait())
            .await
            .context("the VM did not end within 120 s of its container's stop")??;
        let logged = std::fs::read_to_string(&log).unwrap_or_default();
        anyhow::ensure!(
            status.success() && logged.contains("the container taken over exited with code 0"),
            "the VM ended {status} after its container stopped with 0"
        );
        Ok(())
    }
    .await;
    common::kill_process(vm).await;
    let _ = child.wait().await;
    checked
}

/// The VM's global IPv6 address, as fcvm recorded it, without its prefix length.
async fn guest_ipv6(vm: u32) -> Result<String> {
    let recorded = common::get_network_field(vm, "guest_ipv6").await?;
    Ok(recorded
        .split('/')
        .next()
        .context("an empty guest_ipv6")?
        .to_string())
}

/// A routed clone whose agent is SIGKILLed after its restore keeps its container and its
/// own IPv6 address: the new agent does not put back the snapshot source's address from the
/// boot command line (#2139).
#[tokio::test]
async fn a_restored_clones_restarted_agent_keeps_the_clones_ipv6_address() -> Result<()> {
    let (base_name, clone_name, snapshot_name, _) = common::unique_names("agent-death-clone");
    let mut running: Vec<(tokio::process::Child, u32)> = Vec::new();
    let checked: Result<()> = async {
        let (base, base_vm, _) = common::spawn_fcvm_with_env_and_log_path(
            &[
                "podman",
                "run",
                "--name",
                &base_name,
                "--network",
                "routed",
                "--health-check",
                "http://localhost:80",
                common::TEST_IMAGE,
            ],
            &[("FCVM_NO_SNAPSHOT", "1")],
        )
        .await
        .context("spawning the source VM")?;
        running.push((base, base_vm));
        common::poll_health_by_pid(base_vm, 300).await?;
        let base_address = guest_ipv6(base_vm).await?;
        common::create_snapshot_by_pid(base_vm, &snapshot_name).await?;
        common::kill_process(base_vm).await;

        let (clone, clone_vm, clone_log) = common::spawn_fcvm_with_env_and_log_path(
            &[
                "snapshot",
                "run",
                "--snapshot",
                &snapshot_name,
                "--name",
                &clone_name,
            ],
            &[],
        )
        .await
        .context("spawning the clone")?;
        running.push((clone, clone_vm));
        common::poll_health_by_pid(clone_vm, 180).await?;
        let clone_address = guest_ipv6(clone_vm).await?;
        anyhow::ensure!(
            clone_address != base_address,
            "the clone kept the snapshot's address {base_address}"
        );

        kill_and_require_take_over(clone_vm, &clone_log, 1).await?;
        let eth0 = common::exec_in_vm(
            clone_vm,
            &["PATH=/usr/sbin:/usr/bin:/sbin:/bin ip -6 addr show dev eth0 scope global"],
        )
        .await
        .context("reading the clone's eth0 addresses")?;
        anyhow::ensure!(
            eth0.contains(&format!("inet6 {clone_address}/"))
                && !eth0.contains(&format!("inet6 {base_address}/")),
            "after its agent's restart the clone's eth0 should hold its own {clone_address} \
             and not the source's {base_address}:\n{eth0}"
        );
        Ok(())
    }
    .await;
    for (mut child, vm) in running.into_iter().rev() {
        common::kill_process(vm).await;
        let _ = child.wait().await;
    }
    let deleted = common::delete_snapshot(&snapshot_name).await;
    checked?;
    deleted
}

/// A container user's container (rootless podman, `--user`) is taken over too: its process
/// is kept across the agent's death, and an exec in it works through the new agent. Such a
/// container is not in the unit's `container/` cgroup with its podman client but in a
/// cgroup beside it that crun makes as the root of podman's user namespace (#2313).
#[tokio::test]
async fn a_killed_agent_leaves_a_users_container_running() -> Result<()> {
    let (name, _, _, _) = common::unique_names("agent-death-user");
    // A command no other process in the guest runs, so the guest can name the container's.
    const WORKLOAD: &str = "sleep 6000";
    let identity = guest(&format!(
        "set -e; p=$(pgrep -xf '{WORKLOAD}'); [ $(echo \"$p\" | wc -w) = 1 ]; \
         echo \"$p $(awk '{{print $22}}' /proc/$p/stat) $(awk '/^Uid:/ {{print $2}}' /proc/$p/status)\""
    ));
    let identity = [identity.as_str()];
    let (mut child, vm, log) = common::spawn_fcvm_with_env_and_log_path(
        &[
            "podman",
            "run",
            "--name",
            &name,
            "--network",
            "rootless",
            "--user",
            "1000:1000",
            common::ALPINE_IMAGE,
            "sleep",
            "6000",
        ],
        &[("FCVM_NO_SNAPSHOT", "1")],
    )
    .await
    .context("spawning the VM")?;
    let checked: Result<()> = async {
        common::poll_health_by_pid(vm, 180).await?;
        let before = common::exec_in_vm(vm, &identity)
            .await
            .context("reading the container's process")?;
        anyhow::ensure!(
            before.trim().ends_with(" 1000"),
            "the container's process does not run as uid 1000: {before}"
        );
        let killed = agent_pid(vm).await?;
        kill_agent(vm).await?;
        wait_for_new_agent(vm, &killed).await?;
        wait_for_vm_log(&log, vm, TAKE_OVER, 1)
            .await
            .context("no agent took the user's container over")?;
        let after = common::exec_in_vm(vm, &identity)
            .await
            .context("reading the container's process after the restart")?;
        anyhow::ensure!(
            after == before,
            "the container's process (pid, start time, uid) was {} before the agent died and \
             is {} after: it was not kept",
            before.trim(),
            after.trim()
        );
        let uid = common::exec_in_container(vm, &["id", "-u"])
            .await
            .context("exec in the container after the take-over")?;
        anyhow::ensure!(uid.trim() == "1000", "exec in the container ran as {uid}");
        common::poll_health_by_pid(vm, 60)
            .await
            .context("the VM is not healthy after its agent was restarted")?;
        Ok(())
    }
    .await;
    common::kill_process(vm).await;
    let _ = child.wait().await;
    checked
}

/// Spawn a booted VM of nginx with `env`, for the tests below.
async fn spawn_nginx_vm(
    prefix: &str,
    env: &[(&str, &str)],
) -> Result<(tokio::process::Child, u32, std::path::PathBuf)> {
    let (name, _, _, _) = common::unique_names(prefix);
    let mut env = env.to_vec();
    env.push(("FCVM_NO_SNAPSHOT", "1"));
    common::spawn_fcvm_with_env_and_log_path(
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
        &env,
    )
    .await
    .context("spawning the VM")
}

/// An `fcvm exec` command whose agent dies ends with it, as it would have ended when its
/// host connection closed with that agent alive (#2305, case 1). With `KillMode=process`
/// nothing killed it: a silent command ran until the VM ended. The next agent ends it
/// before it serves exec.
#[tokio::test]
async fn an_exec_command_ends_with_the_agent_that_ran_it() -> Result<()> {
    const PID_FILE: &str = "/run/agent-restart-exec-session.pid";
    let (mut child, vm, log) = spawn_nginx_vm("agent-death-exec", &[]).await?;
    let checked: Result<()> = async {
        common::poll_health_by_pid(vm, 180).await?;
        // A silent command that runs until it is killed, and reports its PID first.
        let mut session = tokio::process::Command::new(common::find_fcvm_binary()?)
            .args([
                "exec",
                "--pid",
                &vm.to_string(),
                "--vm",
                "--",
                "sh",
                "-c",
                &format!(
                    "export PATH=/usr/sbin:/usr/bin:/sbin:/bin; echo $$ > {PID_FILE}.tmp && \
                     mv {PID_FILE}.tmp {PID_FILE} && exec sleep 6000"
                ),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("spawning the exec session")?;
        let deadline = Instant::now() + Duration::from_secs(60);
        let command = loop {
            if let Ok(pid) = common::exec_in_vm(vm, &[&format!("cat {PID_FILE}")]).await {
                break pid.trim().to_string();
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "the exec session's command did not start within 60 s"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        };
        anyhow::ensure!(
            common::exec_in_vm(vm, &[&format!("kill -0 {command}")])
                .await
                .is_ok(),
            "the exec session's command {command} is not running before the agent dies"
        );

        kill_and_require_take_over(vm, &log, 1).await?;
        // The host's end saw its connection close with the agent.
        tokio::time::timeout(Duration::from_secs(30), session.wait())
            .await
            .context("the host's exec did not end within 30 s of its agent's death")??;
        // The new agent has served exec, so it has signalled the command: wait for the
        // process to exit, with a hang guard.
        let ended = common::exec_in_vm(
            vm,
            &[&guest(&format!(
                "timeout 30 tail --pid={command} -f /dev/null"
            ))],
        )
        .await;
        anyhow::ensure!(
            ended.is_ok(),
            "the exec session's command {command} still runs 30 s after the agent that ran \
             it died: {ended:?}"
        );
        Ok(())
    }
    .await;
    common::kill_process(vm).await;
    let _ = child.wait().await;
    checked
}

/// An agent killed after its container exited and was removed, before the VM powered off,
/// leaves the container's exit code to the agent that takes over, which reports it to the
/// host (#2305, case 2). It used to find no container for `podman wait` and fail.
#[tokio::test]
async fn an_agent_killed_after_its_containers_exit_leaves_the_exit_code() -> Result<()> {
    const HELD: &str = "FAILPOINT finish.pre_exit_notify reached";
    let (mut child, vm, log) = spawn_nginx_vm(
        "agent-death-finish",
        &[("FCVM_GUEST_FAILPOINT", "finish.pre_exit_notify:sleep:15000")],
    )
    .await?;
    let checked: Result<()> = async {
        common::poll_health_by_pid(vm, 180).await?;
        common::exec_in_vm(vm, &[&guest("podman stop -t 10 fcvm-container")])
            .await
            .context("stopping the container")?;
        wait_for_vm_log(&log, vm, HELD, 1)
            .await
            .context("the agent did not reach its finish after the container exited")?;
        // The next agent's finish is held as long, so the VM ends 15 s after it starts.
        kill_agent(vm).await?;
        let status = tokio::time::timeout(Duration::from_secs(90), child.wait())
            .await
            .context("the VM did not end within 90 s of its agent's death")??;
        let logged = std::fs::read_to_string(&log).unwrap_or_default();
        anyhow::ensure!(
            status.success()
                && logged.contains("the container taken over had already exited with code 0"),
            "the VM ended {status} after its container stopped with 0 and its agent was killed \
             before the power-off"
        );
        Ok(())
    }
    .await;
    common::kill_process(vm).await;
    let _ = child.wait().await;
    checked
}
