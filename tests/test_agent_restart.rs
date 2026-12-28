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
    wait_for_vm_log_within(log, vm, marker, times, Duration::from_secs(120)).await
}

/// [`wait_for_vm_log`], failing after `limit`.
async fn wait_for_vm_log_within(
    log: &std::path::Path,
    vm: u32,
    marker: &str,
    times: usize,
    limit: Duration,
) -> Result<()> {
    let deadline = Instant::now() + limit;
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

/// The rules of the guest's gateway chain, `FCVM-GATEWAY`, in both families.
async fn gateway_chain(vm: u32) -> Result<String> {
    common::exec_in_vm(
        vm,
        &["/usr/sbin/iptables -w -t nat -S FCVM-GATEWAY && /usr/sbin/ip6tables -w -t nat -S FCVM-GATEWAY"],
    )
    .await
    .context("reading the guest's gateway chain")
}

/// A snapshot made under pasta, restored under the TUN stack, redirects no guest TCP, as its
/// restore document says: the gateway chain accepts all of it. An agent killed
/// after the restore is replaced by one that reads the boot's plan, which said pasta; it
/// keeps the chain the restore set rather than putting pasta's rule back.
#[tokio::test]
async fn a_restored_clones_restarted_agent_keeps_the_restores_gateway_route() -> Result<()> {
    let (base_name, clone_name, snapshot_name, _) = common::unique_names("agent-death-gw");
    let mut running: Vec<(tokio::process::Child, u32)> = Vec::new();
    let checked: Result<()> = async {
        let (base, base_vm, _) = common::spawn_fcvm_with_env_and_log_path(
            &[
                "podman",
                "run",
                "--name",
                &base_name,
                "--network",
                "rootless",
                "--rootless-stack",
                "pasta",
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
        let pasta_chain = gateway_chain(base_vm).await?;
        anyhow::ensure!(
            pasta_chain.contains("-A FCVM-GATEWAY -d 10.0.2.0/24 -p tcp -j ACCEPT"),
            "under pasta the gateway chain should accept the guest subnet:\n{pasta_chain}"
        );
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
                "--rootless-stack",
                "tun",
            ],
            &[],
        )
        .await
        .context("spawning the clone")?;
        running.push((clone, clone_vm));
        common::poll_health_by_pid(clone_vm, 180).await?;
        let restored = gateway_chain(clone_vm).await?;
        anyhow::ensure!(
            restored.contains("-A FCVM-GATEWAY -p tcp -j ACCEPT")
                && !restored.contains("10.0.2.0/24"),
            "under the TUN stack the gateway chain should accept all TCP:\n{restored}"
        );

        kill_and_require_take_over(clone_vm, &clone_log, 1).await?;
        let taken_over = gateway_chain(clone_vm).await?;
        anyhow::ensure!(
            taken_over == restored,
            "the agent that took over put back the boot's gateway route:\n{taken_over}"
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

/// An address outside the guest's local ranges (127.0.0.0/8, 10.0.2.0/24), so the guest's
/// REDIRECT rule sends a connection to it through the egress proxy. The test adds it to the
/// host's loopback, where the proxy's host relay connects to it. RFC 5737 TEST-NET-2, used
/// by no other test.
const PROXIED_ADDRESS: &str = "198.51.100.23";

/// Removes [`PROXIED_ADDRESS`] from the host's loopback when the test ends.
struct ProxiedAddress;

impl ProxiedAddress {
    fn add() -> Result<Self> {
        let _ = std::process::Command::new("ip")
            .args(["addr", "del", &format!("{PROXIED_ADDRESS}/32"), "dev", "lo"])
            .output();
        let added = std::process::Command::new("ip")
            .args(["addr", "add", &format!("{PROXIED_ADDRESS}/32"), "dev", "lo"])
            .output()
            .context("running ip addr add")?;
        anyhow::ensure!(
            added.status.success(),
            "adding {PROXIED_ADDRESS} to the host's loopback: {}",
            String::from_utf8_lossy(&added.stderr)
        );
        Ok(Self)
    }
}

impl Drop for ProxiedAddress {
    fn drop(&mut self) {
        let _ = std::process::Command::new("ip")
            .args(["addr", "del", &format!("{PROXIED_ADDRESS}/32"), "dev", "lo"])
            .output();
    }
}

/// A connection the guest opens while no agent runs, after one died and before systemd's
/// next one starts, goes out through the next agent's egress proxy (#2305, case 3). The
/// REDIRECT rules stay in the kernel across the restart, and the proxy's listener used to
/// go with the dead agent, so the kernel reset that connection.
#[tokio::test]
async fn a_connection_made_while_no_agent_runs_goes_out_through_the_next_one() -> Result<()> {
    const PROBE: &str = "/run/agent-restart-egress-probe";
    let _address = ProxiedAddress::add()?;
    let server = common::LocalTestServer::start_on_available_port(PROXIED_ADDRESS)
        .await
        .context("starting the host's test server")?;
    let url = format!("http://{PROXIED_ADDRESS}:{}/", server.port);
    // Double quotes: the probe below runs it inside a single-quoted `sh -c`.
    let curl = format!("curl -s --noproxy \"*\" --max-time 30 {url}");
    let (mut child, vm, log) = spawn_nginx_vm("agent-death-egress", &[]).await?;
    let checked: Result<()> = async {
        common::poll_health_by_pid(vm, 180).await?;
        // The path works with an agent running, so a failure below is the gap's.
        let before = common::exec_in_vm(vm, &[&guest(&curl)])
            .await
            .context("connecting out through the egress proxy before the agent dies")?;
        anyhow::ensure!(
            before.contains("TEST_SUCCESS"),
            "the egress proxy did not carry a connection before the agent died: {before}"
        );

        // In a session of its own, so the next agent's end of the dead one's exec commands
        // does not reach it: kill the agent, wait until it is gone, read that systemd has no
        // agent running (its main PID is 0 until the restart a second later), connect.
        let killed = agent_pid(vm).await?;
        let probe = guest(&format!(
            "nohup setsid sh -c 'export PATH=/usr/sbin:/usr/bin:/sbin:/bin; \
             p=$(systemctl show -p MainPID --value fc-agent); sleep 1; kill -KILL $p; \
             while [ -d /proc/$p ]; do :; done; \
             n=$(systemctl show -p MainPID --value fc-agent); \
             {curl} > {PROBE}.tmp 2>&1; echo \" rc=$? agent_at_connect=$n\" >> {PROBE}.tmp; \
             mv {PROBE}.tmp {PROBE}' >/dev/null 2>&1 &"
        ));
        common::exec_in_vm(vm, &[&probe])
            .await
            .context("starting the probe in the guest")?;
        wait_for_new_agent(vm, &killed).await?;
        wait_for_vm_log(&log, vm, TAKE_OVER, 1)
            .await
            .context("no agent took the container over after the agent was killed")?;

        let deadline = Instant::now() + Duration::from_secs(60);
        let result = loop {
            if let Ok(result) = common::exec_in_vm(vm, &[&format!("cat {PROBE}")]).await {
                break result;
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "the probe wrote no result within 60 s of the new agent"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        };
        // The probe connected while no agent ran, or it tested nothing.
        anyhow::ensure!(
            result.contains("agent_at_connect=0"),
            "the probe connected while an agent ran, so it did not test the gap: {result}"
        );
        anyhow::ensure!(
            result.contains("TEST_SUCCESS") && result.contains(" rc=0 "),
            "a connection made while no agent ran did not go out: {result}"
        );
        Ok(())
    }
    .await;
    common::kill_process(vm).await;
    let _ = child.wait().await;
    server.stop().await;
    checked
}

/// A clone restored from a snapshot taken before the container's launch, whose agent dies
/// after the restore and before the launch, ends at once (#2305, case 5). The next agent
/// finds no launch record and used to repeat the boot: it put the source's IPv6 address
/// from the boot command line back and waited for a boot plan, which a restored clone is
/// not served, for as long as the VM ran.
#[tokio::test]
async fn a_restored_clones_agent_that_dies_before_the_launch_ends_the_vm() -> Result<()> {
    const HELD: &str = "FAILPOINT launch.pre_container_start reached";
    const MISS: &str = "Snapshot miss, will create snapshot after image load";
    const HIT: &str = "Pre-start snapshot hit! Restoring from cached snapshot";
    const WARM: &str = "warm start (snapshot restore detected)";
    const REFUSED: &str = "a restored clone cannot repeat the boot";
    // Snapshots on whatever the lane (the SnapshotDisabled lane sets FCVM_NO_SNAPSHOT, which
    // the spawn removes): the pre-start snapshot is keyed by the failpoint. A run that
    // misses makes it and goes on in the VM it snapshotted, which is a source and not a
    // restore, so that run only makes the snapshot; the run after it restores it. The
    // host logs which of the two a run is before the VM starts.
    let spawn = || async {
        let (name, _, _, _) = common::unique_names("agent-death-prestart");
        common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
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
            &[(
                "FCVM_GUEST_FAILPOINT",
                "launch.pre_container_start:sleep:30000",
            )],
        )
        .await
        .context("spawning the VM")
    };
    let mut runs = 0;
    loop {
        runs += 1;
        let (mut child, vm, log) = spawn().await?;
        let checked: Result<bool> = async {
            wait_for_vm_log_within(&log, vm, HELD, 1, Duration::from_secs(300))
                .await
                .context("the agent did not reach the container's launch")?;
            let logged = std::fs::read_to_string(&log).unwrap_or_default();
            if logged.contains(MISS) {
                // This run made the snapshot; the next one restores it.
                anyhow::ensure!(runs == 1, "run {runs} missed the pre-start snapshot again");
                return Ok(false);
            }
            anyhow::ensure!(
                logged.contains(HIT),
                "the run neither missed nor hit the pre-start snapshot"
            );
            wait_for_vm_log_within(&log, vm, WARM, 1, Duration::from_secs(30))
                .await
                .context("the VM that reached the launch did not report its restore")?;
            kill_agent(vm).await?;
            let status = tokio::time::timeout(Duration::from_secs(90), child.wait())
                .await
                .context(
                    "the restored clone still runs 90 s after its agent died before the launch",
                )??;
            let logged = std::fs::read_to_string(&log).unwrap_or_default();
            anyhow::ensure!(
                !status.success() && logged.contains(REFUSED),
                "the VM ended {status} without the next agent refusing to repeat the boot"
            );
            Ok(true)
        }
        .await;
        common::kill_process(vm).await;
        let _ = child.wait().await;
        if checked? {
            return Ok(());
        }
    }
}

/// An agent that dies while the image's HEALTHCHECK runs leaves the check's process behind,
/// with nothing to end it at its timeout. The next agent ends it before it runs its own, and
/// takes back the health the dead agent had reported, which it cannot vouch for.
#[tokio::test]
async fn the_next_agent_ends_the_health_check_the_dead_one_left() -> Result<()> {
    let (name, _, _, _) = common::unique_names("agent-hc-death");
    let image = format!("localhost/test-agent-hc-death-{}", std::process::id());
    let context = tempfile::tempdir()?;
    let containerfile = context.path().join("Containerfile");
    // Healthy until /hang exists, and from then on a check that does not end.
    std::fs::write(
        &containerfile,
        format!(
            "FROM {}\nHEALTHCHECK --interval=1s --timeout=1h --retries=1 \
             CMD echo x >> /runs; [ ! -e /hang ] || exec sleep 987654\nCMD [\"sleep\", \"3600\"]\n",
            common::ALPINE_IMAGE
        ),
    )?;
    let build = tokio::process::Command::new("podman")
        .args(["build", "--format=docker", "-t", &image, "-f"])
        .arg(&containerfile)
        .arg(context.path())
        .output()
        .await
        .context("building the test image")?;
    anyhow::ensure!(
        build.status.success(),
        "image build failed: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    let (mut child, vm) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &name,
        "--network",
        "rootless",
        &image,
    ])
    .await
    .context("spawning fcvm")?;
    let result = async {
        common::poll_health_by_pid(vm, 300).await?;
        common::exec_in_container(vm, &["touch /hang"]).await?;
        // The checks that hang, by PID, once there is one other than `not`.
        let hanging = |not: String| async move {
            let deadline = Instant::now() + Duration::from_secs(120);
            loop {
                let pids = common::exec_in_vm(vm, &[&guest("pgrep -f '^sleep 987654' || true")])
                    .await
                    .unwrap_or_default();
                if pids.split_whitespace().any(|pid| pid != not) {
                    return Ok(pids
                        .split_whitespace()
                        .map(String::from)
                        .collect::<Vec<_>>());
                }
                anyhow::ensure!(
                    Instant::now() < deadline,
                    "no check hung within 120 s; hanging: {pids:?}"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        };
        let left = hanging(String::new()).await?;
        anyhow::ensure!(left.len() == 1, "one check runs at a time, not {left:?}");
        let killed = agent_pid(vm).await?;
        kill_agent(vm).await?;
        wait_for_new_agent(vm, &killed).await?;
        let now = hanging(left[0].clone()).await?;
        anyhow::ensure!(
            !now.contains(&left[0]),
            "the dead agent's check {left:?} still runs beside the next one's: {now:?}"
        );
        // The new agent's first check has not ended, so it has no result to report.
        common::poll_health_status_by_pid(vm, fcvm::state::HealthStatus::Unhealthy, 60)
            .await
            .context("the host still has the dead agent's healthy")
    }
    .await;
    common::kill_process(vm).await;
    let _ = child.wait().await;
    result
}
