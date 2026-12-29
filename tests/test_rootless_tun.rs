//! Integration tests for `--rootless-stack tun`: a rootless VM with no pasta.
//!
//! Guest TCP leaves the VM as packets and fcvm relays it from transparent listeners in the
//! namespace (`src/network/tcp_forward.rs`); where the namespace cannot take it, it goes
//! through the egress proxy over vsock. Every other packet the guest sends beyond its
//! namespace reaches fcvm's TUN forwarder (`src/network/tun_forward.rs`).
//! Each test also checks that no pasta process ran for the VM.

#![cfg(feature = "integration-fast")]

mod common;

use anyhow::{Context, Result};
use fcvm::network::tcp_forward;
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
    tcp_answer_on("127.0.0.1:0", body).await
}

/// The same on the host address `bind`.
async fn tcp_answer_on(
    bind: &str,
    body: &'static str,
) -> Result<(u16, tokio::task::JoinHandle<()>)> {
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("binding a TCP service on {bind}"))?;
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
/// namespace's transparent listeners, and ICMP echo to the gateway. Runs with the snapshot cache and a variable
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

/// A pre-start snapshot made under one rootless stack restores under the other: the stack
/// is not part of the snapshot key, and the restore tells the restored fc-agent how this
/// stack carries guest TCP. Under tun the guest redirects none of it; under pasta it
/// redirects all but the gateway's, which pasta carries.
async fn a_snapshot_restores_under_the_other_stack(
    first: &'static str,
    second: &'static str,
) -> Result<()> {
    let (vm_name, _, _, _) = common::unique_names("cross-stack");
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

    // A cold boot that makes the pre-start snapshot.
    let (mut child, pid, log) = run(first, format!("{vm_name}-{first}")).await?;
    let made = common::poll_health_by_pid(pid, 180).await;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    made.context("the first VM never became healthy")?;
    let key = match common::cache_choice(&log) {
        Some(("cold boot", key)) => key,
        choice => anyhow::bail!("the {first} run was not a cold boot: {choice:?}"),
    };

    // Under the other stack, with the same key: a restore of that snapshot.
    let (mut child, pid, log) = run(second, format!("{vm_name}-{second}")).await?;
    let result = async {
        common::poll_health_by_pid(pid, 180)
            .await
            .context("the restored VM never became healthy")?;
        // Every decision the run logged: a restore that failed after the hit would fall back
        // to a cold boot, which logs a second one.
        let choices = common::cache_choices(&log);
        anyhow::ensure!(
            choices == [("pre-start snapshot", key.clone())],
            "the {second} run did not restore the {first} run's snapshot, and only that: \
             {choices:?}"
        );
        anyhow::ensure!(
            second != "tun" || children_named(pid, "pasta").is_empty(),
            "pasta ran for a tun VM"
        );
        let chain = gateway_chain(pid).await?;
        let expected = if second == "tun" {
            [ACCEPT_ALL, ACCEPT_ALL].join("\n")
        } else {
            "-A FCVM-GATEWAY -d 10.0.2.0/24 -p tcp -j ACCEPT\n\
             -A FCVM-GATEWAY -d fd00::/64 -p tcp -j ACCEPT"
                .to_string()
        };
        anyhow::ensure!(
            chain == expected,
            "the gateway chain under {second}: {chain:?}"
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

#[tokio::test]
async fn test_a_pasta_snapshot_restores_under_the_tun_stack() -> Result<()> {
    a_snapshot_restores_under_the_other_stack("pasta", "tun").await
}

#[tokio::test]
async fn test_a_tun_snapshot_restores_under_pasta() -> Result<()> {
    a_snapshot_restores_under_the_other_stack("tun", "pasta").await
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

/// The rule the guest's chain holds, in either family, where it redirects no TCP.
const ACCEPT_ALL: &str = "-A FCVM-GATEWAY -p tcp -j ACCEPT";

/// The rules of the guest's FCVM-GATEWAY chain, IPv4's then IPv6's.
async fn gateway_chain(pid: u32) -> Result<String> {
    let rules = common::exec_in_vm(
        pid,
        &["{ /usr/sbin/iptables -w -t nat -S FCVM-GATEWAY; \
             /usr/sbin/ip6tables -w -t nat -S FCVM-GATEWAY; } | sed -n '/^-A/p'"],
    )
    .await?;
    Ok(rules.trim().to_string())
}

/// `curl` in the VM for `url`: its exit status and what it received.
async fn guest_curl(pid: u32, url: &str) -> Result<String> {
    let said = common::exec_in_vm(
        pid,
        &[&format!(
            "curl -s -g --max-time 60 --noproxy '*' '{url}'; echo \" rc=$?\""
        )],
    )
    .await?;
    Ok(said.trim().to_string())
}

/// Guest TCP leaves the VM as packets and fcvm relays it from the namespace: it reaches the
/// host's loopback through both gateways and this host's own address, a closed port resets
/// it, the listeners cannot be dialed as themselves, and an open connection survives
/// `snapshot create` of the VM, which through the egress proxy it does not.
#[tokio::test]
async fn test_tun_stack_relays_guest_tcp_from_the_namespace() -> Result<()> {
    use tokio::io::AsyncBufReadExt;
    let (vm_name, _, snapshot, _) = common::unique_names("tun-tcp");
    let (tcp_port, tcp) = tcp_answer("direct-ok").await?;
    let v6 = tokio::net::TcpListener::bind("[::1]:0").await?;
    let v6_port = v6.local_addr()?.port();
    let v6_service = tokio::spawn(async move {
        while let Ok((mut stream, _)) = v6.accept().await {
            tokio::spawn(async move {
                let _ = stream.read(&mut [0u8; 1024]).await;
                let _ = stream
                    .write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 5\r\n\r\nsix-6")
                    .await;
            });
        }
    });
    let own = common::get_host_primary_ip().await?;
    let elsewhere = tokio::net::TcpListener::bind((own.as_str(), 0)).await?;
    let elsewhere_port = elsewhere.local_addr()?.port();
    let elsewhere_service = tokio::spawn(async move {
        while let Ok((mut stream, _)) = elsewhere.accept().await {
            tokio::spawn(async move {
                let _ = stream.read(&mut [0u8; 1024]).await;
                let _ = stream
                    .write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 3\r\n\r\nown")
                    .await;
            });
        }
    });
    let (_held, refused) = common::test_ports::refused_address();
    let closed = refused.port();
    let held = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let held_port = held.local_addr()?.port();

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
        let chain = gateway_chain(pid).await?;
        anyhow::ensure!(
            chain == [ACCEPT_ALL, ACCEPT_ALL].join("\n"),
            "the guest still redirects TCP: {chain:?}"
        );
        // Where the host is a container its address can be the guest's own, and the guest's
        // kernel answers for it.
        let own_url =
            (own != "10.0.2.100").then(|| (format!("http://{own}:{elsewhere_port}/"), "own rc=0"));
        for (url, expected) in own_url.into_iter().chain([
            (format!("http://10.0.2.2:{tcp_port}/"), "direct-ok rc=0"),
            (format!("http://[fd00::2]:{v6_port}/"), "six-6 rc=0"),
            // The namespace's own addresses are not relayed, and nothing listens on them.
            (format!("http://10.0.2.1:{}/", tcp_forward::PORT), "rc=7"),
            (format!("http://[fd00::1]:{}/", tcp_forward::PORT), "rc=7"),
        ]) {
            let said = guest_curl(pid, &url).await?;
            anyhow::ensure!(
                said == expected,
                "{url} from the guest: {said:?}, not {expected:?}"
            );
        }
        // A closed host port resets the connection. The guest's handshake ends before the
        // host dials, so the reset arrives at the connect or at the read after it. The
        // client sends nothing: closing a socket with unread data would reset it anyway.
        for gateway in ["10.0.2.2", "fd00::2"] {
            let said = common::exec_in_vm(
                pid,
                &[&format!(
                    "bash -c 'exec 3<>/dev/tcp/{gateway}/{closed} && cat <&3' 2>&1; echo rc=$?"
                )],
            )
            .await?;
            anyhow::ensure!(
                said.contains("Connection reset by peer") && said.trim().ends_with("rc=1"),
                "the closed port {closed} at {gateway}: {said:?}"
            );
        }

        // A connection the guest holds while its VM is snapshotted.
        common::exec_in_vm(
            pid,
            &[&format!(
                "nohup bash -c 'exec 3<>/dev/tcp/10.0.2.2/{held_port}; \
                 while read -r line <&3; do echo \"got:$line\" >&3; done' \
                 >/dev/null 2>&1 &"
            )],
        )
        .await?;
        let guard = std::time::Duration::from_secs(120);
        let (stream, _) = tokio::time::timeout(guard, held.accept())
            .await
            .context("the guest never opened its held connection")??;
        let mut stream = tokio::io::BufReader::new(stream);
        for round in ["before", "after"] {
            if round == "after" {
                common::create_snapshot_by_pid(pid, &snapshot).await?;
            }
            stream.write_all(format!("{round}\n").as_bytes()).await?;
            let mut line = String::new();
            tokio::time::timeout(guard, stream.read_line(&mut line))
                .await
                .with_context(|| format!("no answer {round} the snapshot"))??;
            anyhow::ensure!(
                line.trim() == format!("got:{round}"),
                "the held connection {round} the snapshot: {line:?}"
            );
        }
        Ok(())
    }
    .await;

    common::kill_process(pid).await;
    let _ = child.wait().await;
    tcp.abort();
    v6_service.abort();
    elsewhere_service.abort();
    result
}

/// Where the namespace's rules cannot be loaded (here an `nft` that fails), the VM says so
/// once and its guest's TCP goes through the egress proxy, as it did before.
#[tokio::test]
async fn test_tun_stack_falls_back_to_the_egress_proxy() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let (vm_name, _, _, _) = common::unique_names("tun-fallback");
    let (tcp_port, tcp) = tcp_answer("fallback-ok").await?;
    let stubs = tempfile::tempdir()?;
    let nft = stubs.path().join("nft");
    std::fs::write(
        &nft,
        "#!/bin/sh\necho 'nft refused by this test' >&2\nexit 1\n",
    )?;
    std::fs::set_permissions(&nft, std::fs::Permissions::from_mode(0o755))?;
    let path = format!(
        "{}:{}",
        stubs.path().display(),
        std::env::var("PATH").context("reading PATH")?
    );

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
            "--no-snapshot",
            common::ALPINE_IMAGE,
            "sleep",
            "infinity",
        ],
        &[("PATH", path.as_str())],
    )
    .await
    .context("spawn fcvm")?;

    let result = async {
        common::poll_health_by_pid(pid, 180)
            .await
            .context("VM never became healthy")?;
        let chain = gateway_chain(pid).await?;
        anyhow::ensure!(chain.is_empty(), "the gateway chain: {chain:?}");
        let said = guest_curl(pid, &format!("http://10.0.2.2:{tcp_port}/")).await?;
        anyhow::ensure!(
            said == "fallback-ok rc=0",
            "TCP through the proxy: {said:?}"
        );
        let log = std::fs::read_to_string(&log)?;
        let warned: Vec<&str> = log
            .lines()
            .filter(|line| line.contains("guest TCP stays on the egress proxy"))
            .collect();
        anyhow::ensure!(
            warned.len() == 1 && warned[0].contains("nft refused by this test"),
            "the fallback's warning: {warned:?}"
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

/// A command line that starts the program after it with `/proc/sys` mounted read-only, as a
/// rootless container has it. The shell becomes fcvm, so the spawned PID is fcvm's. The
/// mount takes root, or a user namespace, in which fcvm keeps its own user ID.
fn with_read_only_proc_sys() -> Vec<&'static str> {
    let mut command = vec!["unshare", "--mount"];
    if !nix::unistd::geteuid().is_root() {
        command.extend(["--user", "--map-current-user", "--keep-caps"]);
    }
    command.extend([
        "sh",
        "-c",
        "mount --rbind /proc/sys /proc/sys && \
         mount -o remount,bind,ro,nosuid,nodev,noexec /proc/sys && exec \"$@\"",
        "sh",
    ]);
    command
}

/// The host services the guest of [`reaches_everything`] talks to.
struct HostServices {
    udp4: u16,
    udp6: u16,
    tcp4: u16,
    tcp6: u16,
}

/// Every way through the TUN stack, from a VM run where `/proc/sys` is read-only: TCP, UDP
/// and echo to the gateways in both families, a DNS lookup, a hop limit that runs out at the
/// namespace, and the guest's published ports.
async fn reaches_everything(
    pid: u32,
    host: &HostServices,
    [http, http6, udp]: [u16; 3],
) -> Result<()> {
    anyhow::ensure!(
        children_named(pid, "pasta").is_empty(),
        "pasta ran for a tun VM"
    );
    let forwarding = in_namespace(pid, "cat /proc/sys/net/ipv6/conf/all/forwarding").await?;
    anyhow::ensure!(
        forwarding.trim() == "0",
        "the namespace's kernel forwards IPv6, so this is not the case under test"
    );
    // With br_netfilter loaded on the host, the namespace's bridge keeps guest TCP from the
    // rules, which fcvm cannot turn off here, so guest TCP uses the egress proxy.
    if !std::path::Path::new("/proc/sys/net/bridge").exists() {
        let chain = gateway_chain(pid).await?;
        anyhow::ensure!(
            chain == [ACCEPT_ALL, ACCEPT_ALL].join("\n"),
            "the guest still redirects TCP: {chain:?}"
        );
    }
    for (address, udp, url, body) in [
        (
            "10.0.2.2",
            host.udp4,
            format!("http://10.0.2.2:{}/", host.tcp4),
            "four",
        ),
        (
            "fd00::2",
            host.udp6,
            format!("http://[fd00::2]:{}/", host.tcp6),
            "six",
        ),
    ] {
        let said = common::exec_in_vm(
            pid,
            &[&format!(
                "bash -c \"exec 3<>/dev/udp/{address}/{udp}; printf hello >&3; \
                 timeout 5 head -c 11 <&3; echo\"; \
                 ping -c 1 -W 5 {address} >/dev/null && echo PING-OK || echo PING-FAILED"
            )],
        )
        .await?;
        anyhow::ensure!(
            said.split_whitespace().eq(["reply:hello", "PING-OK"]),
            "UDP and ping to {address}: {said:?}"
        );
        let said = guest_curl(pid, &url).await?;
        anyhow::ensure!(said == format!("{body} rc=0"), "{url}: {said:?}");
    }
    let lookup = common::exec_in_vm(pid, &["getent ahosts facebook.com; true"]).await?;
    anyhow::ensure!(
        lookup
            .split_whitespace()
            .next()
            .is_some_and(|address| address.parse::<std::net::IpAddr>().is_ok()),
        "facebook.com did not resolve: {lookup:?}"
    );
    // The guest of a host with no IPv6 has no route beyond its gateway.
    let hop = common::exec_in_vm(
        pid,
        &["ip -6 route replace 2001:db8::1/128 via fd00::2 dev eth0; \
           ping -c 1 -t 1 -W 5 2001:db8::1 2>&1; true"],
    )
    .await?;
    anyhow::ensure!(
        hop.contains("fd00::1") && hop.contains("Time exceeded"),
        "a hop limit of 1: {hop:?}"
    );

    let loopback = common::get_loopback_ip(pid).await?;
    for address in [format!("{loopback}:{http}"), format!("[::1]:{http6}")] {
        let page = http_get(&address).await?;
        anyhow::ensure!(
            page.contains("200 OK") && page.contains("nginx"),
            "the published port {address}: {page:?}"
        );
    }
    let answer = udp_exchange(&format!("{loopback}:{udp}")).await?;
    anyhow::ensure!(
        answer.trim() == "pong",
        "the published UDP port: {answer:?}"
    );
    Ok(())
}

/// The TUN stack carries everything where fcvm may not write `/proc/sys`, as in a rootless
/// container: a VM restored from its pre-start snapshot, and a clone of that VM. Neither the
/// namespace's IPv6 forwarding nor its proxy neighbours can be turned on there, so fcvm
/// carries the guest's IPv6 over a packet socket (`src/network/packet6.rs`).
///
/// RED before the packet socket: the run ends with "setting net.ipv4.conf.all.forwarding to
/// 1: Read-only file system (os error 30)".
#[tokio::test]
async fn test_tun_stack_works_where_proc_sys_is_read_only() -> Result<()> {
    let (vm_name, clone_name, snapshot_name, _) = common::unique_names("tun-ro");
    let (_held, ports) = common::test_ports::reserved_ports_in_a_row(6);
    let port = |index: u16| ports.port() + index;
    let (udp4, udp4_service) = udp_echo("127.0.0.1:0").await?;
    let (udp6, udp6_service) = udp_echo("[::1]:0").await?;
    let (tcp4, tcp4_service) = tcp_answer_on("127.0.0.1:0", "four").await?;
    let (tcp6, tcp6_service) = tcp_answer_on("[::1]:0", "six").await?;
    let host = HostServices {
        udp4,
        udp6,
        tcp4,
        tcp6,
    };
    let unique = format!("TUN_TEST_RUN={vm_name}");
    let publish = |first: u16| {
        [
            format!("{}:80", port(first)),
            format!("[::1]:{}:80", port(first + 1)),
            format!("{}:5000/udp", port(first + 2)),
        ]
    };

    let published = publish(0);
    let mut args = vec![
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
        "--health-check",
        "http://localhost:80",
    ];
    for mapping in &published {
        args.extend(["--publish", mapping]);
    }
    // The image's nginx listens on IPv4 only.
    let guest = format!(
        "sed -i 's/listen  *80;/& listen [::]:80;/' /etc/nginx/conf.d/default.conf; \
         {PUBLISH_GUEST}"
    );
    args.extend([common::TEST_IMAGE, "sh", "-c", &guest]);
    let (mut child, pid, _log) =
        common::spawn_fcvm_under_with_env_and_log_path(&with_read_only_proc_sys(), &args, &[])
            .await
            .context("spawn fcvm")?;
    let result = async {
        common::poll_health_by_pid(pid, 180)
            .await
            .context("VM never became healthy")?;
        reaches_everything(pid, &host, [port(0), port(1), port(2)]).await?;
        common::create_snapshot_by_pid(pid, &snapshot_name).await?;
        reaches_everything(pid, &host, [port(0), port(1), port(2)])
            .await
            .context("after the snapshot")
    }
    .await;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    result?;

    let published = publish(3);
    let mut args = vec![
        "snapshot",
        "run",
        "--snapshot",
        &snapshot_name,
        "--name",
        &clone_name,
        "--rootless-stack",
        "tun",
    ];
    for mapping in &published {
        args.extend(["--publish", mapping]);
    }
    let (mut child, pid, _log) =
        common::spawn_fcvm_under_with_env_and_log_path(&with_read_only_proc_sys(), &args, &[])
            .await
            .context("spawn the clone")?;
    let result = async {
        common::poll_health_by_pid(pid, 180)
            .await
            .context("the clone never became healthy")?;
        reaches_everything(pid, &host, [port(3), port(4), port(5)])
            .await
            .context("in the clone")
    }
    .await;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    for service in [udp4_service, udp6_service, tcp4_service, tcp6_service] {
        service.abort();
    }
    result
}

/// The guest sends outbound IPv6 from its own address, not from the host identity address
/// it holds beside it (`HOST_IPV6`, `--host-ipv6`): in a booted VM, and in a clone that
/// takes another host's identity.
///
/// RED before the identity address was deprecated: the kernel chose it for every global
/// destination, and the TUN stack drops what does not come from the guest's own address,
/// so such a guest resolved no name over IPv6 and opened no IPv6 connection.
#[tokio::test]
async fn test_tun_guest_does_not_send_from_its_host_identity_address() -> Result<()> {
    let (vm_name, clone_name, snapshot_name, _) = common::unique_names("tun-ident");
    let check = |pid: u32, identity: &'static str| async move {
        let held = common::exec_in_vm(pid, &["/usr/sbin/ip -6 -o addr show"]).await?;
        for device in ["lo", "eth0"] {
            anyhow::ensure!(
                held.lines()
                    .any(|line| line.contains(device) && line.contains(identity)),
                "{device} does not hold {identity}:\n{held}"
            );
        }
        // The guest of a host with no IPv6 has no route beyond its gateway.
        let route = common::exec_in_vm(
            pid,
            &[
                "/usr/sbin/ip -6 route replace 2001:db8:c::1/128 via fd00::2 dev eth0 && \
               /usr/sbin/ip -6 route get 2001:db8:c::1",
            ],
        )
        .await?;
        anyhow::ensure!(
            route.contains("src fd00::100"),
            "the guest sends from another address than its own: {route}"
        );
        // A service that looks up its host's address still reaches itself there.
        let own =
            common::exec_in_vm(pid, &[&format!("/usr/sbin/ip -6 route get {identity}")]).await?;
        anyhow::ensure!(
            own.contains(&format!("src {identity}")),
            "the guest does not reach the identity address as itself: {own}"
        );
        anyhow::Ok(())
    };

    let args = [
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "rootless",
        "--rootless-stack",
        "tun",
        "--env",
        "HOST_IPV6=2001:db8:a::1",
        common::TEST_IMAGE,
    ];
    let (mut child, pid) = common::spawn_fcvm(&args).await.context("spawn fcvm")?;
    let result = async {
        common::poll_health_by_pid(pid, 180)
            .await
            .context("VM never became healthy")?;
        check(pid, "2001:db8:a::1").await.context("in the VM")?;
        common::create_snapshot_by_pid(pid, &snapshot_name).await
    }
    .await;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    result?;

    let args = [
        "snapshot",
        "run",
        "--snapshot",
        &snapshot_name,
        "--name",
        &clone_name,
        "--rootless-stack",
        "tun",
        "--host-ipv6",
        "2001:db8:b::1",
    ];
    let (mut child, pid) = common::spawn_fcvm(&args).await.context("spawn the clone")?;
    let result = async {
        common::poll_health_by_pid(pid, 180)
            .await
            .context("the clone never became healthy")?;
        check(pid, "2001:db8:b::1").await.context("in the clone")
    }
    .await;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    result
}
