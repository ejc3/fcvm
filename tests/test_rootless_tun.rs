//! Integration tests for `--rootless-stack tun`: a rootless VM with no pasta.
//!
//! Guest TCP leaves through the egress proxy over vsock, and every other packet the guest
//! sends beyond its namespace reaches fcvm's TUN forwarder (`src/network/tun_forward.rs`).
//! Each test also checks that no pasta process ran for the VM.

#![cfg(feature = "integration-fast")]

mod common;

use anyhow::{Context, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The namespace's view of the guest, for a failure message: its neighbour table, the
/// bridge's multicast database and routes, read through the VM's namespace holder.
async fn namespace_state(fcvm_pid: u32) -> String {
    let script = "ip -6 neigh show; ip neigh show; bridge mdb show; ip -6 addr show; ip -6 route show; \
                  grep -E 'Icmp6(In|Out)Neighbor|Ip6(InDiscards|InNoRoutes|OutNoRoutes)' /proc/net/snmp6";
    in_namespace(fcvm_pid, script)
        .await
        .unwrap_or_else(|e| format!("({e:#})"))
}

/// Runs `script` under `sh -c` in the network namespace of the VM run by `fcvm_pid`, and
/// returns its output.
async fn in_namespace(fcvm_pid: u32, script: &str) -> Result<String> {
    let holder = children_named(fcvm_pid, "fcvm-netns")
        .into_iter()
        .next()
        .context("no namespace holder found")?;
    let out = tokio::process::Command::new("nsenter")
        .args([
            "-t",
            &holder.to_string(),
            "-U",
            "-n",
            "--preserve-credentials",
            "sh",
            "-c",
            script,
        ])
        .output()
        .await
        .context("running nsenter")?;
    let output = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    anyhow::ensure!(
        out.status.success(),
        "`{script}` in the namespace exited with {}: {output}",
        out.status
    );
    Ok(output)
}

/// A UDP service on a host loopback address that answers each datagram with
/// `reply:<datagram>`.
async fn udp_echo(bind: &str) -> Result<(u16, tokio::task::JoinHandle<()>)> {
    let socket = tokio::net::UdpSocket::bind(bind)
        .await
        .with_context(|| format!("binding a UDP echo service on {bind}"))?;
    let port = socket.local_addr()?.port();
    let task = tokio::spawn(async move {
        let mut buf = vec![0u8; 2048];
        while let Ok((n, from)) = socket.recv_from(&mut buf).await {
            let mut reply = b"reply:".to_vec();
            reply.extend_from_slice(&buf[..n]);
            let _ = socket.send_to(&reply, from).await;
        }
    });
    Ok((port, task))
}

/// A TCP service on host 127.0.0.1 that answers any request with a fixed HTTP response.
async fn tcp_answer(body: &'static str) -> Result<(u16, tokio::task::JoinHandle<()>)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .context("binding a TCP service on 127.0.0.1")?;
    let port = listener.local_addr()?.port();
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    Ok((port, task))
}

/// The pids of the processes whose parent is `parent` and whose command name is `comm`.
fn children_named(parent: u32, comm: &str) -> Vec<u32> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return found;
    };
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        // comm is in parentheses and may hold spaces; the fields after it are plain.
        let (Some(open), Some(close)) = (stat.find('('), stat.rfind(')')) else {
            continue;
        };
        let name = &stat[open + 1..close];
        let ppid = stat[close + 2..]
            .split_whitespace()
            .nth(1)
            .and_then(|field| field.parse::<u32>().ok());
        if name == comm && ppid == Some(parent) {
            found.push(pid);
        }
    }
    found
}

/// The guest reaches services on the host's loopback through its gateway with no pasta:
/// UDP over IPv4 (10.0.2.2) and IPv6 (fd00::2) through the TUN forwarder, TCP through the
/// egress proxy, and ICMP echo to the gateway. Runs with the snapshot cache and a variable
/// unique to the run, so every run is a cold boot that makes its pre-start snapshot and is
/// then restored from it: the VM it checks has a namespace and a forwarder built for the
/// restore.
#[tokio::test]
async fn test_tun_stack_reaches_host_loopback_through_the_gateway() -> Result<()> {
    let (vm_name, _, _, _) = common::unique_names("tun-gw");
    let (udp4_port, udp4) = udp_echo("127.0.0.1:0").await?;
    let (udp6_port, udp6) = udp_echo("[::1]:0").await?;
    let (tcp_port, tcp) = tcp_answer("tun-tcp-ok").await?;

    let unique = format!("TUN_TEST_RUN={vm_name}");
    let (mut child, pid, _log) = common::spawn_fcvm_with_log_path(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--network",
            "rootless",
            "--rootless-stack",
            "tun",
            "--env",
            &unique,
            common::ALPINE_IMAGE,
            "sleep",
            "infinity",
        ],
        &vm_name,
    )
    .await
    .context("spawn fcvm")?;

    let result = async {
        common::poll_health_by_pid(pid, 180)
            .await
            .context("VM never became healthy")?;
        let pastas = children_named(pid, "pasta");
        anyhow::ensure!(pastas.is_empty(), "pasta ran for a tun VM: {pastas:?}");

        let udp = |address: &str, port: u16| {
            // /dev/udp is bash's; the helper runs the line under sh.
            format!(
                "bash -c \"exec 3<>/dev/udp/{address}/{port}; printf hello >&3; \
                 timeout 5 head -c 11 <&3; echo\""
            )
        };
        let udp4_reply = common::exec_in_vm(pid, &[&udp("10.0.2.2", udp4_port)]).await?;
        anyhow::ensure!(
            udp4_reply.trim() == "reply:hello",
            "UDP to 10.0.2.2:{udp4_port}: {udp4_reply:?}"
        );
        let udp6_reply = common::exec_in_vm(pid, &[&udp("fd00::2", udp6_port)]).await?;
        if udp6_reply.trim() != "reply:hello" {
            let state = common::exec_in_vm(
                pid,
                &["ip -6 neigh show; ip -6 route show; ip -6 addr show dev eth0; \
                   /usr/sbin/ip6tables -S; /usr/sbin/ip6tables -t nat -S; \
                   grep -E 'Icmp6(In|Out)Neighbor|Ip6(InDiscards|InAddrErrors|InNoRoutes)' /proc/net/snmp6"],
            )
            .await
            .unwrap_or_else(|e| format!("(reading the guest's IPv6 state failed: {e:#})"));
            let ns = namespace_state(pid).await;
            anyhow::bail!(
                "UDP to [fd00::2]:{udp6_port}: {udp6_reply:?}\nguest IPv6 state:\n{state}\nnamespace:\n{ns}"
            );
        }

        let tcp_reply = common::exec_in_vm(
            pid,
            &[&format!(
                "curl -s --max-time 10 --noproxy '*' http://10.0.2.2:{tcp_port}/"
            )],
        )
        .await?;
        anyhow::ensure!(
            tcp_reply.trim() == "tun-tcp-ok",
            "TCP to 10.0.2.2:{tcp_port}: {tcp_reply:?}"
        );

        let ping = common::exec_in_vm(
            pid,
            &["ping -c 1 -W 5 10.0.2.2 >/dev/null && echo PING-OK || echo PING-FAILED"],
        )
        .await?;
        anyhow::ensure!(ping.trim() == "PING-OK", "ping 10.0.2.2: {ping:?}");
        Ok(())
    }
    .await;

    common::kill_process(pid).await;
    let _ = child.wait().await;
    udp4.abort();
    udp6.abort();
    tcp.abort();
    result
}

/// A reply the TUN forwarder injects comes from an address the namespace does not have
/// (fd00::2 here, a host resolver for DNS), so the namespace's solicitation for the guest
/// cannot take its source from it and needs a link-local address on the bridge. Without one
/// the kernel sends no solicitation at all, and the namespace learned the guest's MAC only
/// when the guest happened to solicit its gateway first. Here the guest's gateway entry is
/// pinned so it never solicits, and the namespace's neighbours are flushed, so the reply is
/// delivered only if the namespace resolves the guest itself.
#[tokio::test]
async fn test_tun_stack_resolves_the_guest_for_a_forwarded_reply() -> Result<()> {
    let (vm_name, _, _, _) = common::unique_names("tun-nd");
    let (udp6_port, udp6) = udp_echo("[::1]:0").await?;
    let (mut child, pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "rootless",
        "--rootless-stack",
        "tun",
        "--no-snapshot",
        common::ALPINE_IMAGE,
        "sleep",
        "infinity",
    ])
    .await
    .context("spawn fcvm")?;

    let result = async {
        common::poll_health_by_pid(pid, 180)
            .await
            .context("VM never became healthy")?;
        common::exec_in_vm(
            pid,
            &[&format!(
                "ip -6 neigh replace fd00::2 lladdr {} nud permanent dev eth0",
                fcvm::network::pasta::NAMESPACE_MAC
            )],
        )
        .await?;
        // The namespace answers for the gateways without the kernel's proxy delay.
        let delays = in_namespace(
            pid,
            "cat /proc/sys/net/ipv4/neigh/br0/proxy_delay /proc/sys/net/ipv6/neigh/br0/proxy_delay",
        )
        .await?;
        anyhow::ensure!(
            delays.split_whitespace().collect::<Vec<_>>() == ["0", "0"],
            "br0's proxy_delay (IPv4, IPv6): {delays:?}"
        );
        in_namespace(pid, "ip -6 neigh flush dev br0").await?;
        let reply = common::exec_in_vm(
            pid,
            &[&format!(
                "bash -c \"exec 3<>/dev/udp/fd00::2/{udp6_port}; printf hello >&3; \
                 timeout 5 head -c 11 <&3; echo\""
            )],
        )
        .await?;
        if reply.trim() != "reply:hello" {
            let ns = namespace_state(pid).await;
            anyhow::bail!("UDP to [fd00::2]:{udp6_port}: {reply:?}\nnamespace:\n{ns}");
        }
        Ok(())
    }
    .await;

    common::kill_process(pid).await;
    let _ = child.wait().await;
    udp6.abort();
    result
}

/// With no `--dns`, the guest is given the host's resolvers and reaches them over UDP
/// through the TUN forwarder. The name looked up is a public one, as `test_host_dns`
/// looks up: a host's own name can be a short one its resolvers do not know (a CI
/// container's is its ID), or one only its /etc/hosts holds, which the guest does not
/// share.
#[tokio::test]
async fn test_tun_stack_resolves_through_the_host_resolvers() -> Result<()> {
    let (vm_name, _, _, _) = common::unique_names("tun-dns");
    let (mut child, pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "rootless",
        "--rootless-stack",
        "tun",
        "--no-snapshot",
        common::ALPINE_IMAGE,
        "sleep",
        "infinity",
    ])
    .await
    .context("spawn fcvm")?;

    let result = async {
        common::poll_health_by_pid(pid, 180)
            .await
            .context("VM never became healthy")?;
        anyhow::ensure!(
            children_named(pid, "pasta").is_empty(),
            "pasta ran for a tun VM"
        );
        let name = "facebook.com";
        // getent goes through the guest's resolv.conf, whose servers are the host's.
        let lookup = match common::exec_in_vm(pid, &[&format!("getent ahosts {name}")]).await {
            Ok(lookup) => lookup,
            Err(e) => {
                let guest =
                    common::exec_in_vm(pid, &["ip -6 neigh show; ip -6 maddr show dev eth0"])
                        .await
                        .unwrap_or_else(|e| format!("({e:#})"));
                let ns = namespace_state(pid).await;
                anyhow::bail!(
                    "getent ahosts {name} failed: {e:#}\nguest:\n{guest}\nnamespace:\n{ns}"
                );
            }
        };
        let address = lookup.split_whitespace().next().unwrap_or("");
        anyhow::ensure!(
            address.parse::<std::net::IpAddr>().is_ok(),
            "{name} did not resolve in the guest: {lookup:?}"
        );
        Ok(())
    }
    .await;

    common::kill_process(pid).await;
    let _ = child.wait().await;
    result
}

/// A pre-start snapshot made under pasta restores under the TUN stack: the stack is not
/// part of the snapshot key, and the restored guest reaches the host through the TUN. Its
/// fc-agent booted under pasta, where gateway TCP leaves through the TAP; the restore
/// document tells it to send gateway TCP through the egress proxy instead, which the TCP
/// request checks (without that, the TUN forwarder answers it with a reset).
#[tokio::test]
async fn test_a_pasta_snapshot_restores_under_the_tun_stack() -> Result<()> {
    let (vm_name, _, _, _) = common::unique_names("tun-cross");
    let unique = format!("TUN_TEST_RUN={vm_name}");
    let (udp_port, udp) = udp_echo("127.0.0.1:0").await?;
    let (tcp_port, tcp) = tcp_answer("cross-tcp-ok").await?;

    let run = |stack: &'static str, name: String| {
        let unique = unique.clone();
        async move {
            // The test's subject is the startup snapshot cache, so it turns snapshots
            // on even in the CI lane that sets FCVM_NO_SNAPSHOT=1.
            let (child, pid, log) = common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
                &[
                    "podman",
                    "run",
                    "--name",
                    &name,
                    "--network",
                    "rootless",
                    "--rootless-stack",
                    stack,
                    "--env",
                    &unique,
                    common::ALPINE_IMAGE,
                    "sleep",
                    "infinity",
                ],
                &[],
            )
            .await?;
            anyhow::Ok((child, pid, log))
        }
    };

    // Under pasta: a cold boot that makes the pre-start snapshot.
    let (mut child, pid, log) = run("pasta", format!("{vm_name}-pasta")).await?;
    let made = common::poll_health_by_pid(pid, 180).await;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    made.context("the pasta VM never became healthy")?;
    let pasta_key = match common::cache_choice(&log) {
        Some(("cold boot", key)) => key,
        choice => anyhow::bail!("the pasta run was not a cold boot: {choice:?}"),
    };

    // Under the TUN stack, with the same key: a restore of that snapshot.
    let (mut child, pid, log) = run("tun", format!("{vm_name}-tun")).await?;
    let result = async {
        common::poll_health_by_pid(pid, 180)
            .await
            .context("the tun VM never became healthy")?;
        // Every decision the run logged: a restore that failed after the hit would fall back
        // to a cold boot under tun, which logs a second one.
        let choices = common::cache_choices(&log);
        anyhow::ensure!(
            choices == [("pre-start snapshot", pasta_key.clone())],
            "the tun run did not restore the pasta run's snapshot, and only that: {choices:?}"
        );
        anyhow::ensure!(
            children_named(pid, "pasta").is_empty(),
            "pasta ran for a tun VM"
        );
        let reply = common::exec_in_vm(
            pid,
            &[&format!(
                "bash -c \"exec 3<>/dev/udp/10.0.2.2/{udp_port}; printf hello >&3; \
                 timeout 5 head -c 11 <&3; echo\""
            )],
        )
        .await?;
        anyhow::ensure!(
            reply.trim() == "reply:hello",
            "UDP to 10.0.2.2:{udp_port}: {reply:?}"
        );
        let tcp_reply = common::exec_in_vm(
            pid,
            &[&format!(
                "curl -s --max-time 10 --noproxy '*' http://10.0.2.2:{tcp_port}/"
            )],
        )
        .await?;
        anyhow::ensure!(
            tcp_reply.trim() == "cross-tcp-ok",
            "TCP to 10.0.2.2:{tcp_port}: {tcp_reply:?}"
        );
        Ok(())
    }
    .await;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    udp.abort();
    tcp.abort();
    result
}

/// Under pasta, guest TCP to the gateway leaves through the TAP and pasta carries it to
/// the host's loopback, as it did before the egress proxy existed: a closed host port
/// refuses the guest's connection (curl exits 7). Through the egress proxy the guest's
/// connection is accepted before the host side dials, and curl would see it accepted and
/// then closed.
#[tokio::test]
async fn test_pasta_carries_gateway_tcp_and_its_refusal() -> Result<()> {
    let (vm_name, _, _, _) = common::unique_names("pasta-gw");
    let (tcp_port, tcp) = tcp_answer("pasta-tcp-ok").await?;
    let (_held, refused) = common::test_ports::refused_address();
    let closed_port = refused.port();
    let (mut child, pid) = common::spawn_fcvm(&[
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "rootless",
        "--rootless-stack",
        "pasta",
        "--no-snapshot",
        common::ALPINE_IMAGE,
        "sleep",
        "infinity",
    ])
    .await
    .context("spawn fcvm")?;

    let result = async {
        common::poll_health_by_pid(pid, 180)
            .await
            .context("VM never became healthy")?;
        let open = common::exec_in_vm(
            pid,
            &[&format!(
                "curl -s --max-time 10 --noproxy '*' http://10.0.2.2:{tcp_port}/"
            )],
        )
        .await?;
        anyhow::ensure!(
            open.trim() == "pasta-tcp-ok",
            "TCP to 10.0.2.2:{tcp_port}: {open:?}"
        );
        let closed = common::exec_in_vm(
            pid,
            &[&format!(
                "curl -s --max-time 10 --noproxy '*' http://10.0.2.2:{closed_port}/; echo rc=$?"
            )],
        )
        .await?;
        anyhow::ensure!(
            closed.trim() == "rc=7",
            "TCP to the closed port 10.0.2.2:{closed_port} was not refused: {closed:?}"
        );
        Ok(())
    }
    .await;

    common::kill_process(pid).await;
    let _ = child.wait().await;
    tcp.abort();
    result
}

/// One HTTP GET of `/` from `addr`, returning the whole response.
async fn http_get(addr: &str) -> Result<String> {
    let mut stream = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        tokio::net::TcpStream::connect(addr),
    )
    .await
    .with_context(|| format!("connecting to {addr} timed out"))?
    .with_context(|| format!("connecting to {addr}"))?;
    stream
        .write_all(b"GET / HTTP/1.0\r\nHost: tun\r\n\r\n")
        .await?;
    let mut response = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        stream.read_to_end(&mut response),
    )
    .await
    .with_context(|| format!("reading the response from {addr} timed out"))??;
    Ok(String::from_utf8_lossy(&response).into_owned())
}

/// Sends `ping` to the published UDP address `addr` once a second until an answer comes
/// back from that address, and returns the answer.
async fn udp_exchange(addr: &str) -> Result<String> {
    let target: std::net::SocketAddr = addr.parse()?;
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
    let mut buffer = [0u8; 256];
    for _ in 0..20 {
        socket.send_to(b"ping\n", target).await?;
        if let Ok(received) = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            socket.recv_from(&mut buffer),
        )
        .await
        {
            let (len, from) = received?;
            anyhow::ensure!(from == target, "the answer came from {from}, not {target}");
            return Ok(String::from_utf8_lossy(&buffer[..len]).into_owned());
        }
    }
    anyhow::bail!("no answer from {addr} in 20 s")
}

/// The guest's services for the publish test: nginx on port 80, and on UDP port 5000 a
/// listener that logs what it receives and answers each client with `pong`. busybox `nc`
/// answers one client and exits a second after its input ends, so it runs in a loop.
const PUBLISH_GUEST: &str = "while :; do echo pong | nc -lu -p 5000 -w 1 >> /tmp/udp.log; done & \
     exec nginx -g 'daemon off;'";

/// `--publish` with the TUN stack: fcvm forwards the ports, TCP and UDP, with no pasta.
///
/// The run uses the snapshot cache with a variable unique to it, so it boots cold and its
/// published ports are checked after the pre-start and startup snapshots have paused it. A
/// snapshot of the VM then restores as a clone that publishes the same guest ports on other
/// host ports (`snapshot run --publish`).
#[tokio::test]
async fn test_tun_stack_publishes_tcp_and_udp_ports() -> Result<()> {
    let (vm_name, clone_name, snapshot_name, _) = common::unique_names("tun-pub");
    let (_held, ports) = common::test_ports::reserved_ports_in_a_row(4);
    let port = |index: u16| ports.port() + index;
    let unique = format!("TUN_TEST_RUN={vm_name}");
    let publish_tcp = format!("{}:80", port(0));
    let publish_udp = format!("{}:5000/udp", port(1));

    let (mut child, pid, log) = common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--network",
            "rootless",
            "--rootless-stack",
            "tun",
            "--env",
            &unique,
            "--publish",
            &publish_tcp,
            "--publish",
            &publish_udp,
            "--health-check",
            "http://localhost:80",
            common::TEST_IMAGE,
            "sh",
            "-c",
            PUBLISH_GUEST,
        ],
        &[],
    )
    .await
    .context("spawn fcvm")?;

    let result = async {
        common::poll_health_by_pid(pid, 180)
            .await
            .context("VM never became healthy")?;
        anyhow::ensure!(
            children_named(pid, "pasta").is_empty(),
            "pasta ran for a tun VM"
        );
        let choices = common::cache_choices(&log);
        anyhow::ensure!(
            choices.len() == 1 && choices[0].0 == "cold boot",
            "the run was not one cold boot: {choices:?}"
        );
        let loopback = common::get_loopback_ip(pid).await?;
        let page = http_get(&format!("{loopback}:{}", port(0))).await?;
        anyhow::ensure!(
            page.contains("200 OK") && page.contains("nginx"),
            "TCP through {loopback}:{}: {page:?}",
            port(0)
        );
        let answer = udp_exchange(&format!("{loopback}:{}", port(1))).await?;
        anyhow::ensure!(
            answer.trim() == "pong",
            "UDP through {loopback}:{}: {answer:?}",
            port(1)
        );
        let received = common::exec_in_container(pid, &["cat", "/tmp/udp.log"]).await?;
        anyhow::ensure!(
            received.contains("ping"),
            "the guest's UDP log: {received:?}"
        );
        common::create_snapshot_by_pid(pid, &snapshot_name).await
    }
    .await;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    result?;

    let clone_tcp = format!("{}:80", port(2));
    let clone_udp = format!("{}:5000/udp", port(3));
    let (mut child, pid, _log) = common::spawn_fcvm_with_env_and_log_path(
        &[
            "snapshot",
            "run",
            "--snapshot",
            &snapshot_name,
            "--name",
            &clone_name,
            "--rootless-stack",
            "tun",
            "--publish",
            &clone_tcp,
            "--publish",
            &clone_udp,
        ],
        &[],
    )
    .await
    .context("spawn the clone")?;
    let result = async {
        common::poll_health_by_pid(pid, 180)
            .await
            .context("the clone never became healthy")?;
        anyhow::ensure!(
            children_named(pid, "pasta").is_empty(),
            "pasta ran for a tun clone"
        );
        let loopback = common::get_loopback_ip(pid).await?;
        let page = http_get(&format!("{loopback}:{}", port(2))).await?;
        anyhow::ensure!(
            page.contains("200 OK") && page.contains("nginx"),
            "the clone's TCP through {loopback}:{}: {page:?}",
            port(2)
        );
        let answer = udp_exchange(&format!("{loopback}:{}", port(3))).await?;
        anyhow::ensure!(
            answer.trim() == "pong",
            "the clone's UDP through {loopback}:{}: {answer:?}",
            port(3)
        );
        Ok(())
    }
    .await;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    result
}
