//! Tests for port forwarding functionality
//!
//! Verifies that --publish correctly forwards ports from host to guest

#![cfg(feature = "integration-fast")]

mod common;

use anyhow::{Context, Result};
use serde::Deserialize;
use std::process::Command;
use std::time::Duration;

/// Deserialization helper for VM state from fcvm ls --json
/// Uses the actual fcvm types for correct parsing
#[derive(Deserialize)]
struct VmDisplay {
    #[serde(flatten)]
    vm: fcvm::state::VmState,
    #[allow(dead_code)]
    stale: bool,
}

/// Test port forwarding with bridged networking
#[cfg(feature = "privileged-tests")]
#[test]
fn test_port_forward_bridged() -> Result<()> {
    println!("\ntest_port_forward_bridged");

    let fcvm_path = common::find_fcvm_binary()?;
    let vm_name = format!("port-bridged-{}", std::process::id());

    // Port 8080:80 - DNAT is scoped to veth IP so same port works across parallel VMs
    let host_port: u16 = 8080;

    // Start VM with port forwarding
    // Use --health-check to wait for nginx to be ready (not just container running)
    let mut cmd = Command::new(&fcvm_path);
    cmd.args([
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "bridged",
        "--publish",
        "8080:80",
        "--health-check",
        "http://localhost/",
        common::TEST_IMAGE,
    ]);
    common::set_test_pdeathsig_std(&mut cmd);
    let mut fcvm = cmd.spawn().context("spawning fcvm")?;

    let fcvm_pid = fcvm.id();
    println!("Started fcvm with PID: {}", fcvm_pid);

    // Wait for VM to become healthy
    let start = std::time::Instant::now();
    let mut healthy = false;
    let mut guest_ip = String::new();
    let mut veth_host_ip = String::new();

    while start.elapsed() < Duration::from_secs(120) {
        std::thread::sleep(common::POLL_INTERVAL);

        let output = Command::new(&fcvm_path)
            .args(["ls", "--json", "--pid", &fcvm_pid.to_string()])
            .output()
            .context("running fcvm ls")?;

        if !output.status.success() {
            continue;
        }

        let stdout = String::from_utf8_lossy(&output.stdout);

        // Parse JSON using actual fcvm types
        let vms: Vec<VmDisplay> = match serde_json::from_str(&stdout) {
            Ok(v) => v,
            Err(_) => continue,
        };

        // Find our VM and check health (filtered by PID so should be only one)
        if let Some(display) = vms.first() {
            if matches!(display.vm.health_status, fcvm::state::HealthStatus::Healthy) {
                // Extract guest_ip and host_ip (veth's host IP) from config.network
                if let Some(ref ip) = display.vm.config.network.guest_ip {
                    guest_ip = ip.clone();
                }
                if let Some(ref ip) = display.vm.config.network.host_ip {
                    veth_host_ip = ip.clone();
                }
                healthy = true;
                println!(
                    "VM is healthy, guest_ip: {}, veth_host_ip: {}",
                    guest_ip, veth_host_ip
                );
                break;
            }
        }
    }

    if !healthy {
        fcvm::utils::graceful_kill(fcvm_pid, 2000);
        let _ = fcvm.wait();
        anyhow::bail!("VM did not become healthy within 60 seconds");
    }

    // Test 1: Direct access to guest IP should work
    // Retry loop: Container is marked healthy when it starts, but nginx needs a moment to bind to port 80
    println!("Testing direct access to guest...");
    let mut direct_works = false;
    let retry_start = std::time::Instant::now();
    while retry_start.elapsed() < Duration::from_secs(30) {
        let output = common::direct_curl()
            .args(["-s", "--max-time", "2", &format!("http://{}:80", guest_ip)])
            .output()
            .context("curl to guest")?;

        if output.status.success() && !output.stdout.is_empty() {
            direct_works = true;
            println!("Direct access: OK");
            println!(
                "Response: {}",
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .next()
                    .unwrap_or("")
            );
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }

    if !direct_works {
        println!("Direct access: FAIL (timed out after 30s)");
    }

    // Test 2: Access via port forwarding (veth's host IP)
    // DNAT rules are scoped to the veth IP, so this is what we test
    println!(
        "Testing port forwarding via veth IP {}:{}...",
        veth_host_ip, host_port
    );
    let mut forward_works = false;
    let retry_start = std::time::Instant::now();
    while retry_start.elapsed() < Duration::from_secs(30) {
        let output = common::direct_curl()
            .args([
                "-s",
                "--max-time",
                "2",
                &format!("http://{}:{}", veth_host_ip, host_port),
            ])
            .output()
            .context("curl to forwarded port")?;

        if output.status.success() && !output.stdout.is_empty() {
            forward_works = true;
            println!("Port forwarding (veth IP): OK");
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }

    if !forward_works {
        println!("Port forwarding (veth IP): FAIL (timed out after 30s)");
    }

    // Cleanup
    println!("Cleaning up...");
    let _ = Command::new("kill")
        .args(["-TERM", &fcvm_pid.to_string()])
        .output();

    std::thread::sleep(common::POLL_INTERVAL);
    let _ = fcvm.wait();

    // Assertions - both direct and port forwarding must work
    assert!(direct_works, "Direct access to guest should work");
    assert!(forward_works, "Port forwarding via veth IP should work");

    println!("test_port_forward_bridged PASSED");
    Ok(())
}

/// Test port forwarding with rootless (pasta) networking
///
/// Rootless mode uses unique loopback IPs (127.x.y.z) for each VM,
/// allowing multiple VMs to all forward the same port.
#[test]
fn test_port_forward_rootless() -> Result<()> {
    println!("\ntest_port_forward_rootless");

    let fcvm_path = common::find_fcvm_binary()?;
    let vm_name = format!("port-rootless-{}", std::process::id());

    // Use dynamic port to avoid conflicts with system services
    let (_host_port_held, host_port) = common::test_ports::reserved_port_number();
    let publish_arg = format!("{}:80", host_port);
    // A mapping on the host's ::1 as well. pasta splices a connection from a loopback
    // client into the VM's namespace and connects to the guest's IPv6 address from
    // there, so the namespace needs an IPv6 address on the guest's link.
    let (_held, ipv6_port) = common::test_ports::reserved_ipv6_loopback_port();
    let publish_ipv6 = format!("[::1]:{ipv6_port}:80");

    // Start VM with rootless networking and port forwarding
    // Rootless uses unique loopback IPs (127.x.y.z) per VM
    // Use --health-check to wait for nginx to be ready (not just container running)
    let mut cmd = Command::new(&fcvm_path);
    cmd.args([
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "rootless",
        // The kernel's connection table is smallest in a small guest: 2,048 entries here.
        "--mem",
        "256",
        "--publish",
        &publish_arg,
        "--publish",
        &publish_ipv6,
        "--health-check",
        "http://localhost/",
        common::TEST_IMAGE,
    ]);
    common::set_test_pdeathsig_std(&mut cmd);
    let mut fcvm = cmd.spawn().context("spawning fcvm")?;

    let fcvm_pid = fcvm.id();
    println!("Started fcvm with PID: {}", fcvm_pid);

    // Wait for VM to become healthy
    let start = std::time::Instant::now();
    let mut healthy = false;
    let mut loopback_ip = String::new();

    while start.elapsed() < Duration::from_secs(90) {
        std::thread::sleep(common::POLL_INTERVAL);

        let output = Command::new(&fcvm_path)
            .args(["ls", "--json", "--pid", &fcvm_pid.to_string()])
            .output()
            .context("running fcvm ls")?;

        if !output.status.success() {
            continue;
        }

        let stdout = String::from_utf8_lossy(&output.stdout);

        // Parse JSON using actual fcvm types
        let vms: Vec<VmDisplay> = match serde_json::from_str(&stdout) {
            Ok(v) => v,
            Err(_) => continue,
        };

        // Find our VM and check health (filtered by PID so should be only one)
        if let Some(display) = vms.first() {
            if matches!(display.vm.health_status, fcvm::state::HealthStatus::Healthy) {
                // Extract loopback_ip from config.network (used for port forwarding in rootless)
                if let Some(ref ip) = display.vm.config.network.loopback_ip {
                    loopback_ip = ip.clone();
                }
                healthy = true;
                println!("VM is healthy, loopback_ip: {}", loopback_ip);
                break;
            }
        }
    }

    if !healthy {
        fcvm::utils::graceful_kill(fcvm_pid, 2000);
        let _ = fcvm.wait();
        anyhow::bail!("VM did not become healthy within 90 seconds");
    }

    // Test: Access via loopback IP and forwarded port
    // In rootless mode, each VM gets a unique 127.x.y.z IP
    // post_start() verifies pasta bound the port; for fresh VMs, the 30+ second
    // boot time gives pasta plenty of time to initialize L2 forwarding.
    println!(
        "Testing access via loopback IP {}:{}...",
        loopback_ip, host_port
    );
    let output = common::direct_curl()
        .args([
            "-s",
            "--max-time",
            "5",
            &format!("http://{}:{}", loopback_ip, host_port),
        ])
        .output()
        .context("curl to loopback")?;

    let loopback_works = output.status.success() && !output.stdout.is_empty();
    if loopback_works {
        println!("Loopback access: OK");
        println!(
            "Response: {}",
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .next()
                .unwrap_or("")
        );
    } else {
        println!("Loopback access: FAIL");
    }

    let ipv6 = common::direct_curl()
        .args([
            "-s",
            "--max-time",
            "5",
            "-o",
            "/dev/null",
            "-w",
            "%{http_code} %{errormsg}",
            &format!("http://[::1]:{ipv6_port}/"),
        ])
        .output()
        .context("curl to ::1")?;
    let ipv6_answer = String::from_utf8_lossy(&ipv6.stdout).to_string();
    println!("::1 access: {ipv6_answer}");

    // More short connections than that table held. Each stays in it for two minutes after it
    // closed, and a full table drops the first packet of every new connection.
    let requested = std::time::Instant::now();
    let mut answered = 0;
    while answered < 2500 && requested.elapsed() < Duration::from_secs(60) {
        let mut stream = std::net::TcpStream::connect((loopback_ip.as_str(), host_port))
            .context("connecting to the published port")?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        std::io::Write::write_all(
            &mut stream,
            b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )?;
        let mut answer = String::new();
        if std::io::Read::read_to_string(&mut stream, &mut answer).is_ok() && !answer.is_empty() {
            answered += 1;
        }
    }
    let table = Command::new(&fcvm_path)
        .args(["exec", "--pid", &fcvm_pid.to_string(), "--vm", "--"])
        .args(["cat", "/proc/sys/net/netfilter/nf_conntrack_count"])
        .arg("/proc/net/stat/nf_conntrack")
        .output()
        .context("reading the guest's connection table")?;
    let table = String::from_utf8_lossy(&table.stdout).to_string();
    println!(
        "{answered} connections in {:?}; the guest's table:\n{table}",
        requested.elapsed()
    );

    // Cleanup
    println!("Cleaning up...");
    let _ = Command::new("kill")
        .args(["-TERM", &fcvm_pid.to_string()])
        .output();

    std::thread::sleep(common::POLL_INTERVAL);
    let _ = fcvm.wait();

    // Assertions
    assert!(
        loopback_works,
        "Rootless port forwarding via loopback IP should work"
    );
    assert!(
        ipv6_answer.starts_with("200"),
        "a mapping on the host's ::1 answers {ipv6_answer:?}"
    );

    let tracked: u32 = table.lines().next().unwrap_or("").trim().parse()?;
    assert!(
        answered == 2500 && tracked > 2048,
        "{answered} connections answered, {tracked} tracked"
    );
    // One line of hexadecimal counters per CPU under a line of their names.
    let names: Vec<&str> = table
        .lines()
        .nth(1)
        .unwrap_or("")
        .split_whitespace()
        .collect();
    let drop = names
        .iter()
        .position(|n| *n == "drop")
        .context("no drop counter")?;
    let mut dropped = 0;
    for cpu in table.lines().skip(2) {
        let value = cpu.split_whitespace().nth(drop).context("a short line")?;
        dropped += u64::from_str_radix(value, 16)?;
    }
    assert_eq!(dropped, 0, "the guest dropped new connections");

    println!("test_port_forward_rootless PASSED");
    Ok(())
}

/// Test port forwarding with routed networking
///
/// Routed mode uses TCP proxy + unique loopback IPs (like rootless),
/// so the test follows the same pattern. A second mapping names its host
/// address: it must answer there and not on the loopback IP.
#[cfg(feature = "privileged-tests")]
#[test]
fn test_port_forward_routed() -> Result<()> {
    println!("\ntest_port_forward_routed");

    let fcvm_path = common::find_fcvm_binary()?;
    let vm_name = format!("port-routed-{}", std::process::id());

    // Use dynamic port to avoid conflicts with system services
    let (_host_port_held, host_port) = common::test_ports::reserved_port_number();
    let publish_arg = format!("{}:80", host_port);
    // A different port for the mapping that names its host address, so a listener on
    // the loopback IP at that port could only be this mapping's.
    let (_addressed_port_held, addressed_port) = common::test_ports::reserved_port_number();
    let addressed_ip = common::private_loopback_ip();
    let addressed_publish_arg = format!("{}:{}:80", addressed_ip, addressed_port);

    // Start VM with routed networking and port forwarding
    // Routed uses TCP proxy + unique loopback IPs (like rootless)
    let mut cmd = Command::new(&fcvm_path);
    cmd.args([
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "routed",
        "--publish",
        &publish_arg,
        "--publish",
        &addressed_publish_arg,
        "--health-check",
        "http://localhost/",
        common::TEST_IMAGE,
    ]);
    common::set_test_pdeathsig_std(&mut cmd);
    let mut fcvm = cmd.spawn().context("spawning fcvm")?;

    let fcvm_pid = fcvm.id();
    println!("Started fcvm with PID: {}", fcvm_pid);

    // Wait for VM to become healthy
    let start = std::time::Instant::now();
    let mut healthy = false;
    let mut loopback_ip = String::new();

    while start.elapsed() < Duration::from_secs(120) {
        std::thread::sleep(common::POLL_INTERVAL);

        let output = Command::new(&fcvm_path)
            .args(["ls", "--json", "--pid", &fcvm_pid.to_string()])
            .output()
            .context("running fcvm ls")?;

        if !output.status.success() {
            continue;
        }

        let stdout = String::from_utf8_lossy(&output.stdout);

        let vms: Vec<VmDisplay> = match serde_json::from_str(&stdout) {
            Ok(v) => v,
            Err(_) => continue,
        };

        if let Some(display) = vms.first() {
            if matches!(display.vm.health_status, fcvm::state::HealthStatus::Healthy) {
                if let Some(ref ip) = display.vm.config.network.loopback_ip {
                    loopback_ip = ip.clone();
                }
                healthy = true;
                println!("VM is healthy, loopback_ip: {}", loopback_ip);
                break;
            }
        }
    }

    if !healthy {
        fcvm::utils::graceful_kill(fcvm_pid, 2000);
        let _ = fcvm.wait();
        anyhow::bail!("VM did not become healthy within 120 seconds");
    }

    // Test: Access via loopback IP and forwarded port
    // Routed mode uses TCP proxy to forward: host loopback → ip netns exec → guest
    println!(
        "Testing access via loopback IP {}:{}...",
        loopback_ip, host_port
    );
    let mut loopback_works = false;
    let retry_start = std::time::Instant::now();
    while retry_start.elapsed() < Duration::from_secs(30) {
        let output = common::direct_curl()
            .args([
                "-s",
                "--max-time",
                "5",
                &format!("http://{}:{}", loopback_ip, host_port),
            ])
            .output()
            .context("curl to loopback")?;

        if output.status.success() && !output.stdout.is_empty() {
            loopback_works = true;
            println!("Loopback access: OK");
            println!(
                "Response: {}",
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .next()
                    .unwrap_or("")
            );
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }

    if !loopback_works {
        println!("Loopback access: FAIL (timed out after 30s)");
    }

    // Test: the mapping that names a host address answers on it
    println!("Testing access via {}:{}...", addressed_ip, addressed_port);
    let mut addressed_works = false;
    let retry_start = std::time::Instant::now();
    while retry_start.elapsed() < Duration::from_secs(30) {
        let output = common::direct_curl()
            .args([
                "-s",
                "--max-time",
                "5",
                &format!("http://{}:{}", addressed_ip, addressed_port),
            ])
            .output()
            .context("curl to the mapping's host address")?;

        if output.status.success() && !output.stdout.is_empty() {
            addressed_works = true;
            println!("Host address access: OK");
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }

    // Test: nothing listens for that mapping on the VM's loopback IP. curl exits 7
    // when the connection is refused.
    let stray = common::direct_curl()
        .args([
            "-s",
            "--max-time",
            "5",
            &format!("http://{}:{}", loopback_ip, addressed_port),
        ])
        .output()
        .context("curl to the loopback IP at the host-addressed port")?;
    let stray_exit = stray.status.code();
    println!(
        "Loopback IP at the host-addressed port: curl exit {:?}",
        stray_exit
    );

    // Cleanup
    println!("Cleaning up...");
    let _ = Command::new("kill")
        .args(["-TERM", &fcvm_pid.to_string()])
        .output();

    std::thread::sleep(common::POLL_INTERVAL);
    let _ = fcvm.wait();

    // Assertions
    assert!(
        loopback_works,
        "Routed port forwarding via loopback IP should work"
    );
    assert!(
        addressed_works,
        "Routed port forwarding on the host address a mapping names should work"
    );
    assert_eq!(
        stray_exit,
        Some(7),
        "a mapping that names a host address must not also listen on the VM's loopback IP {}",
        loopback_ip
    );

    println!("test_port_forward_routed PASSED");
    Ok(())
}
