//! A rootless guest does not connect to the host's instance metadata service through the
//! egress proxy, unless it runs with `--allow-host-metadata`.

#![cfg(feature = "integration-fast")]

mod common;

use std::path::Path;

use anyhow::{Context, Result};

/// Runs in the VM as root: a connection of the guest's kernel, then OPEN frames of this
/// script's own on the egress proxy's vsock port (CID 2, port 52000). The proxy takes frames
/// in order, so its answer to the last one, for a closed port of the host, says that it has
/// taken them all. A dial that is not refused may stay without an answer.
const PROBE: &str = r#"
import socket, struct

def opening(stream, address, port):
    v6 = ":" in address
    packed = socket.inet_pton(socket.AF_INET6 if v6 else socket.AF_INET, address)
    payload = bytes([6 if v6 else 4]) + packed + struct.pack(">H", port)
    return struct.pack("<IBBI", stream, 1, 0, len(payload)) + payload

kernel = socket.socket(socket.AF_INET6, socket.SOCK_STREAM)
kernel.settimeout(5)
kernel.connect(("fd00:ec2::254", 80))
proxy = socket.socket(socket.AF_VSOCK, socket.SOCK_STREAM)
proxy.settimeout(30)
proxy.connect((2, 52000))
addresses = ["169.254.169.254", "::ffff:169.254.169.254", "fd00:ec2::254"]
for stream, address in enumerate(addresses):
    proxy.sendall(opening(stream, address, 80))
proxy.sendall(opening(9, "10.0.2.2", 1))
while True:
    stream, kind, _, length = struct.unpack("<IBBI", proxy.recv(10, socket.MSG_WAITALL))
    if length:
        proxy.recv(length, socket.MSG_WAITALL)
    if stream == 9:
        assert kind == 6, kind
        break
print("asked")
"#;

/// Runs the probe in the VM and returns how many of its four connections fcvm refused.
async fn refusals(pid: u32, log: &Path) -> Result<usize> {
    // On a host without global IPv6 the guest has no default route, and its own kernel would
    // refuse the address before fcvm saw it.
    let route = "ip -6 route replace fd00:ec2::254 via fd00::2";
    let script = format!("{route} && python3 - <<'PROBE'\n{PROBE}\nPROBE");
    let output = common::exec_in_vm(pid, &[&script]).await?;
    anyhow::ensure!(output.trim() == "asked", "{output}");
    let count = || -> Result<usize> {
        let log = std::fs::read_to_string(log)?;
        let refused = "is refused without --allow-host-metadata";
        Ok(log.lines().filter(|line| line.contains(refused)).count())
    };
    // The log is written by another task: give it a moment to hold all four.
    for _ in 0..50 {
        if count()? >= 4 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    count()
}

#[tokio::test]
async fn test_a_guest_reaches_the_hosts_metadata_service_only_when_allowed() -> Result<()> {
    let (vm, clone, snapshot, _) = common::unique_names("metadata");
    let run = ["podman", "run", "--name", &vm, common::ALPINE_IMAGE];
    let run = [&run[..], &["sleep", "infinity"]].concat();
    let (mut child, pid, log) = common::spawn_fcvm_with_log_path(&run, &vm).await?;
    let source = async {
        common::poll_health_by_pid(pid, 180).await?;
        let refused = refusals(pid, &log).await?;
        anyhow::ensure!(refused == 4, "{refused} of 4 connections were refused");
        common::create_snapshot_by_pid(pid, &snapshot).await
    }
    .await;
    common::kill_process(pid).await;
    let _ = child.wait().await;
    source.context("the VM without the option")?;

    let restore = ["snapshot", "run", "--snapshot", &snapshot, "--name", &clone];
    for (option, expected) in [(&[][..], 4), (&["--allow-host-metadata"][..], 0)] {
        let restore = [&restore[..], option].concat();
        let (mut child, pid, log) = common::spawn_fcvm_with_log_path(&restore, &clone).await?;
        let restored = async {
            common::poll_health_by_pid(pid, 180).await?;
            let refused = refusals(pid, &log).await?;
            anyhow::ensure!(
                refused == expected,
                "{refused} of 4 connections were refused, expected {expected}"
            );
            Ok(())
        }
        .await;
        common::kill_process(pid).await;
        let _ = child.wait().await;
        restored.with_context(|| format!("the clone with {option:?}"))?;
    }
    Ok(())
}
