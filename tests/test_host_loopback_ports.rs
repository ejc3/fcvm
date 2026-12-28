//! `--host-loopback-ports`: a rootless guest limited to named ports of the host's loopback.
//!
//! The guest's root tries this host's services on every path it has: its own kernel's TCP
//! and UDP (TCP with and without the guest's own nat rules), and OPEN frames it writes itself to the egress proxy's vsock port. Each case runs
//! with the limit, after a snapshot and restore of the limited VM, and without the option,
//! where every service answers, so a refusal is the limit's.

#![cfg(feature = "integration-fast")]

mod common;

use std::net::{IpAddr, SocketAddr};

use anyhow::{Context, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A host service on every address of the host, TCP and UDP on one port, that answers any
/// request with `ANSWER`.
struct Service {
    port: u16,
    tasks: [tokio::task::JoinHandle<()>; 2],
}

const ANSWER: &[u8] = b"HOST-ANSWERED";

impl Service {
    async fn start() -> Result<Self> {
        for _ in 0..100 {
            let tcp = tokio::net::TcpListener::bind("[::]:0").await?;
            let port = tcp.local_addr()?.port();
            let Ok(udp) = tokio::net::UdpSocket::bind(("::", port)).await else {
                continue;
            };
            let tcp = tokio::spawn(async move {
                while let Ok((mut stream, _)) = tcp.accept().await {
                    tokio::spawn(async move {
                        let _ = stream.read(&mut [0u8; 64]).await;
                        let _ = stream.write_all(ANSWER).await;
                    });
                }
            });
            let udp = tokio::spawn(async move {
                while let Ok((_, from)) = udp.recv_from(&mut [0u8; 64]).await {
                    let _ = udp.send_to(ANSWER, from).await;
                }
            });
            return Ok(Self {
                port,
                tasks: [tcp, udp],
            });
        }
        anyhow::bail!("no port free for both TCP and UDP")
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.tasks.iter().for_each(|task| task.abort());
    }
}

/// Runs in the VM as root. Each argument is PATH,ADDRESS,PORT; prints one line per argument,
/// `answered` when the host's service answered there and `refused` otherwise. PATH is `tcp`
/// or `udp` for a socket of the guest's kernel, and `frame` for an OPEN frame on a vsock
/// connection of this script's own to the egress proxy (CID 2, port 52000).
const PROBE: &str = r#"
import socket, struct, sys

def frame(kind, payload):
    return struct.pack("<IBBI", 1, kind, 0, len(payload)) + payload

def ask(path, address, port):
    v6 = ":" in address
    if path == "frame":
        s = socket.socket(socket.AF_VSOCK, socket.SOCK_STREAM)
        s.settimeout(10)
        s.connect((2, 52000))
        packed = socket.inet_pton(socket.AF_INET6 if v6 else socket.AF_INET, address)
        s.sendall(frame(1, bytes([6 if v6 else 4]) + packed + struct.pack(">H", port)))
        kind = s.recv(10, socket.MSG_WAITALL)[4]
        if kind != 5:
            assert kind == 6, kind
            return b""
        s.sendall(frame(2, b"hello"))
        return s.recv(23, socket.MSG_WAITALL)[10:]
    kind = socket.SOCK_STREAM if path == "tcp" else socket.SOCK_DGRAM
    s = socket.socket(socket.AF_INET6 if v6 else socket.AF_INET, kind)
    s.settimeout(10)
    s.connect((address, port))
    s.send(b"hello")
    return s.recv(64)

for probe in sys.argv[1:]:
    path, address, port = probe.split(",")
    try:
        answer = ask(path, address, int(port))
    except (ConnectionError, PermissionError):
        answer = b""
    assert answer in (b"", b"HOST-ANSWERED"), answer
    print(probe, "answered" if answer else "refused")
"#;

/// An address of this host that another machine would use: global IPv6, else IPv4.
async fn own_address() -> Result<IpAddr> {
    let address = match common::get_host_ipv6().await {
        Ok(address) => address,
        Err(_) => common::get_host_primary_ip().await?,
    };
    address
        .parse()
        .with_context(|| format!("this host's address {address:?}"))
}

/// Every way to one of `listed`'s or `unlisted`'s sockets, with whether the limit
/// (`listed` alone) lets it through.
fn probes(listed: u16, unlisted: u16, own: IpAddr) -> Vec<(String, bool)> {
    let mut probes = Vec::new();
    for path in ["tcp", "udp", "frame"] {
        for gateway in ["10.0.2.2", "fd00::2"] {
            // The forwarder carries the guest's datagrams, and the proxy everything else.
            probes.push((format!("{path},{gateway},{listed}"), true));
            probes.push((format!("{path},{gateway},{unlisted}"), false));
        }
        // A container's address can be the guest's own, where the guest's kernel answers.
        if path == "frame" || !["10.0.2.100", "fd00::100"].contains(&own.to_string().as_str()) {
            probes.push((format!("{path},{own},{listed}"), false));
        }
    }
    for address in ["127.0.0.1", "::1", "::ffff:127.0.0.1", "0.0.0.0", "::"] {
        probes.push((format!("frame,{address},{listed}"), false));
    }
    if let IpAddr::V4(own) = own {
        probes.push((format!("frame,::ffff:{own},{listed}"), false));
    }
    probes
}

/// Runs the probes in the VM and compares every one with what it should find.
async fn assert_reach(pid: u32, probes: &[(String, bool)], limited: bool) -> Result<()> {
    let arguments: Vec<&str> = probes.iter().map(|(probe, _)| probe.as_str()).collect();
    let script = format!(
        "cat > /tmp/probe.py <<'PROBE'\n{PROBE}\nPROBE\npython3 /tmp/probe.py {}",
        arguments.join(" ")
    );
    let found = common::exec_in_vm(pid, &[&script]).await?;
    let expected: Vec<String> = probes
        .iter()
        .map(|(probe, allowed)| {
            let reached = !limited || *allowed;
            format!("{probe} {}", if reached { "answered" } else { "refused" })
        })
        .collect();
    let found: Vec<&str> = found.trim().lines().collect();
    anyhow::ensure!(
        found == expected,
        "limited: {limited}\nexpected {expected:#?}\nfound {found:#?}"
    );
    Ok(())
}

/// `podman run` arguments of a VM of `image` on the TUN stack.
fn run_args<'a>(name: &'a str, extra: &[&'a str], image: &'a str) -> Vec<&'a str> {
    let mut args = vec!["podman", "run", "--name", name, "--rootless-stack", "tun"];
    args.extend_from_slice(extra);
    args.extend_from_slice(&[image, "sleep", "infinity"]);
    args
}

#[tokio::test]
async fn test_host_loopback_ports_hold_against_guest_root_and_across_a_restore() -> Result<()> {
    let (listed, unlisted) = (Service::start().await?, Service::start().await?);
    let own = own_address().await?;
    // The services answer on it from the host, so a refusal in the guest is not theirs.
    for service in [&listed, &unlisted] {
        let mut stream = tokio::net::TcpStream::connect(SocketAddr::new(own, service.port)).await?;
        stream.write_all(b"hello").await?;
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).await?;
        anyhow::ensure!(answer == ANSWER, "{own}: {answer:?}");
    }
    let probes = probes(listed.port, unlisted.port, own);
    let ports = listed.port.to_string();
    let (vm, clone, snapshot, _) = common::unique_names("hostports");

    let (mut child, pid) = common::spawn_fcvm(&run_args(
        &vm,
        &["--host-loopback-ports", &ports],
        common::ALPINE_IMAGE,
    ))
    .await?;
    let source = async {
        common::poll_health_by_pid(pid, 180).await?;
        assert_reach(pid, &probes, true).await?;
        common::create_snapshot_by_pid(pid, &snapshot).await
    }
    .await;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    source.context("the limited VM")?;

    // The limit is the snapshot's: a restore on the default stack cannot keep it.
    let restore = ["snapshot", "run", "--snapshot", &snapshot, "--name", &clone];
    let stderr = refusal(&restore).await?;
    anyhow::ensure!(stderr.contains("needs --rootless-stack tun"), "{stderr}");

    // Unasked, a clone has the recorded limit.
    let (mut child, pid) =
        common::spawn_fcvm(&[&restore[..], &["--rootless-stack", "tun"]].concat()).await?;
    let restored = async {
        common::poll_health_by_pid(pid, 180).await?;
        assert_reach(pid, &probes, true).await?;
        // Guest root drops every rule that redirects its TCP. Its segments leave through
        // the TAP as they do without that here, and the namespace's relays hold the limit.
        common::exec_in_vm(pid, &["iptables -t nat -F && ip6tables -t nat -F"]).await?;
        let bypass: Vec<_> = probes
            .iter()
            .filter(|(probe, _)| probe.starts_with("tcp,"))
            .cloned()
            .collect();
        assert_reach(pid, &bypass, true).await
    }
    .await;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    restored.context("the restored VM")
}

/// `snapshot run` arguments of a clone on the TUN stack, with its own list if given.
fn restore_args<'a>(name: &'a str, snapshot: &'a str, ports: Option<&'a str>) -> Vec<&'a str> {
    let mut args = vec!["snapshot", "run", "--snapshot", snapshot, "--name", name];
    args.extend(["--rootless-stack", "tun"]);
    if let Some(ports) = ports {
        args.extend(["--host-loopback-ports", ports]);
    }
    args
}

/// Runs `fcvm` with `args`, which it must refuse, and returns what it wrote to stderr. The
/// stack is the default one unless `args` name another.
async fn refusal(args: &[&str]) -> Result<String> {
    let run = tokio::process::Command::new(common::find_fcvm_binary()?)
        .args(args)
        .env_remove("FCVM_ROOTLESS_STACK")
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(std::time::Duration::from_secs(60), run)
        .await
        .with_context(|| format!("fcvm {args:?} was not refused"))??;
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    anyhow::ensure!(!output.status.success(), "fcvm {args:?} passed: {stderr}");
    Ok(stderr)
}

/// A clone obeys the list it is given in place of the snapshot's, whether it resumes the
/// source's memory or boots its disk, and a snapshot of the clone records the clone's list. A
/// list the guest could not work under is refused at the start: one without a port the guest
/// forwards, or without 53 when its resolver is the host's loopback.
#[tokio::test]
async fn test_a_clones_own_host_loopback_ports_are_the_ones_it_keeps() -> Result<()> {
    let (listed, unlisted) = (Service::start().await?, Service::start().await?);
    let probes = probes(listed.port, unlisted.port, own_address().await?);
    let (vm, clone, memory, _) = common::unique_names("hostports-own");
    let (disk, again) = (format!("{memory}-disk"), format!("{memory}-again"));
    let port = &listed.port.to_string()[..];
    let wide = format!("53,{port},{}", unlisted.port);
    let narrow = format!("53,{port}");
    let no_forwarded = format!("53,{}", unlisted.port);
    // The guest's resolver is the host's loopback, where most hosts have none, so it cannot
    // pull its image from a registry.
    let images = tempfile::tempdir()?;
    let image = format!("docker-archive:{}/alpine.tar", images.path().display());
    let source = format!("docker://{}", common::ALPINE_IMAGE);
    let archive = format!("{image}:{}", common::ALPINE_IMAGE);
    // The image is public. skopeo fails on a credentials file it cannot read, so it gets one.
    let credentials = images.path().join("auth.json");
    std::fs::write(&credentials, "{}")?;
    let copy = tokio::process::Command::new("skopeo")
        .args(["copy", &source, &archive])
        .arg("--authfile")
        .arg(&credentials)
        .output()
        .await
        .context("running skopeo")?;
    let stderr = String::from_utf8_lossy(&copy.stderr);
    anyhow::ensure!(copy.status.success(), "copying the image: {stderr}");
    let gateway_dns = ["--dns", "10.0.2.2", "--host-loopback-ports"];

    let no_dns = [&gateway_dns[..], &[port]].concat();
    let stderr = refusal(&run_args(&vm, &no_dns, &image)).await?;
    anyhow::ensure!(stderr.contains("add 53 to the list"), "{stderr}");

    let source_args = [&gateway_dns[..], &[&wide, "--forward-localhost", port]].concat();
    let (mut child, pid) = common::spawn_fcvm(&run_args(&vm, &source_args, &image)).await?;
    let source = async {
        common::poll_health_by_pid(pid, 180).await?;
        common::create_snapshot_by_pid(pid, &memory).await?;
        let pid = pid.to_string();
        let create = ["snapshot", "create", "--pid", &pid, "--tag", &disk];
        let output = tokio::process::Command::new(common::find_fcvm_binary()?)
            .args(create)
            .arg("--disk-only")
            .output()
            .await?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::ensure!(output.status.success(), "{create:?}: {stderr}");
        Ok(())
    }
    .await;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    source.context("the source VM")?;

    let forwarded = format!("--forward-localhost {port}");
    for snapshot in [&memory, &disk] {
        for (ports, why) in [
            (&no_forwarded[..], &forwarded[..]),
            (port, "add 53 to the list"),
        ] {
            let stderr = refusal(&restore_args(&clone, snapshot, Some(ports))).await?;
            anyhow::ensure!(stderr.contains(why), "{snapshot} {ports}: {stderr}");
        }
    }

    for (snapshot, ports) in [
        (&disk, Some(&narrow[..])),
        (&memory, Some(&narrow[..])),
        (&again, None),
    ] {
        let (mut child, pid) = common::spawn_fcvm(&restore_args(&clone, snapshot, ports)).await?;
        let checked = async {
            common::poll_health_by_pid(pid, 180).await?;
            assert_reach(pid, &probes, true).await?;
            if snapshot == &memory {
                common::create_snapshot_by_pid(pid, &again).await?;
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        common::kill_process(pid).await;
        let _ = child.wait().await;
        checked.with_context(|| format!("the clone of {snapshot} given {ports:?}"))?;
    }
    Ok(())
}

/// The control: without the option the same guest reaches every one of them.
#[tokio::test]
async fn test_without_host_loopback_ports_every_host_service_answers() -> Result<()> {
    let (listed, unlisted) = (Service::start().await?, Service::start().await?);
    let probes = probes(listed.port, unlisted.port, own_address().await?);
    let (vm, _, _, _) = common::unique_names("hostports-all");
    let (mut child, pid) = common::spawn_fcvm(&run_args(&vm, &[], common::ALPINE_IMAGE)).await?;
    let result = async {
        common::poll_health_by_pid(pid, 180).await?;
        assert_reach(pid, &probes, false).await
    }
    .await;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    result
}
