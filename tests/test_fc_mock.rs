//! Integration tests for fc-mock (Firecracker mock binary)
//!
//! Tests verify that fc-mock correctly emulates the Firecracker API and
//! can be substituted for real Firecracker to run containers without KVM.
//!
//! Tests auto-skip if fc-mock binary is not found.
//! Build with: cargo build --release -p fc-mock

#![cfg(feature = "integration-fast")]

mod common;

use anyhow::{Context, Result};
use common::hang_guard::HangGuard;
use fcvm::utils::ProcessWatch;
use std::path::PathBuf;
use std::time::Duration;

/// Find the fc-mock binary. Returns None if not found (test will skip).
///
/// Checks /usr/local/bin first (installed by `make build-fc-mock`), which is
/// accessible from within user namespaces (rootless networking). Falls back
/// to the cargo target directory for direct testing.
fn find_fc_mock_binary() -> Option<PathBuf> {
    for path in &[
        PathBuf::from("/usr/local/bin/fc-mock"),
        PathBuf::from("./target/release/fc-mock"),
        PathBuf::from("./target/debug/fc-mock"),
    ] {
        if path.exists() {
            return Some(path.clone());
        }
    }
    None
}

/// fc-mock serving `socket_path`, killed by the kernel if this test process dies.
/// A container name of its own for each fc-mock, so that tests can run at once.
fn container_name() -> String {
    common::unique_names("fc-mock-ctr").0
}

fn fc_mock_command(
    fc_mock: &std::path::Path,
    socket_path: &str,
    container: &str,
) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(fc_mock);
    cmd.args(["--api-sock", socket_path])
        .env("FC_MOCK_CONTAINER_NAME", container)
        .stdout(std::process::Stdio::null());
    common::set_test_pdeathsig(&mut cmd);
    cmd
}

/// Verify fc-mock --version outputs a valid Firecracker version string.
///
/// fcvm requires a release at or above 1.14.0 (`MIN_FIRECRACKER_VERSION` in
/// src/commands/common.rs), and treats a suffixed version as a pre-release.
/// The version must match the pattern `v?(\d+)\.(\d+)\.(\d+)`.
#[tokio::test]
async fn test_fc_mock_version() -> Result<()> {
    let fc_mock = match find_fc_mock_binary() {
        Some(p) => p,
        None => {
            println!("SKIP: fc-mock binary not found");
            return Ok(());
        }
    };

    println!("\nfc-mock version test");
    println!("====================");

    let output = tokio::process::Command::new(&fc_mock)
        .arg("--version")
        .output()
        .await
        .context("running fc-mock --version")?;

    assert!(output.status.success(), "fc-mock --version should exit 0");

    let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
    println!("  Version output: {}", version);

    // Must contain "Firecracker" (fcvm checks for this)
    assert!(
        version.contains("Firecracker"),
        "version should contain 'Firecracker', got: {}",
        version
    );

    // The mock's version carries a suffix, so it has to be above 1.14.0, not at it.
    assert!(
        version.contains("v1.14.1-mock"),
        "version should be v1.14.1-mock, a pre-release above the minimum 1.14.0, got: {}",
        version
    );

    println!("✅ FC-MOCK VERSION TEST PASSED!");
    Ok(())
}

/// Verify fc-mock API server accepts all Firecracker endpoints with 204.
///
/// Starts fc-mock directly with --api-sock and sends raw HTTP requests
/// to verify all endpoints return 204 No Content.
#[tokio::test]
async fn test_fc_mock_api_accepts_all_endpoints() -> Result<()> {
    let fc_mock = match find_fc_mock_binary() {
        Some(p) => p,
        None => {
            println!("SKIP: fc-mock binary not found");
            return Ok(());
        }
    };

    println!("\nfc-mock API acceptance test");
    println!("===========================");

    let socket_path = format!("/tmp/fc-mock-api-test-{}.sock", std::process::id());

    // Start fc-mock
    let mut child = fc_mock_command(&fc_mock, &socket_path, &container_name())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("spawning fc-mock")?;

    let mock_pid = child.id().context("getting fc-mock PID")?;

    // Wait for socket to appear
    let start = std::time::Instant::now();
    while !std::path::Path::new(&socket_path).exists() {
        if start.elapsed() > Duration::from_secs(5) {
            child.kill().await.ok();
            anyhow::bail!("fc-mock socket didn't appear within 5s");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    println!("  fc-mock started (PID: {})", mock_pid);

    // Config endpoints (store-and-ignore)
    let config_endpoints = [
        (
            "PUT",
            "/boot-source",
            r#"{"kernel_image_path":"vmlinux","boot_args":"console=ttyS0"}"#,
        ),
        (
            "PUT",
            "/machine-config",
            r#"{"vcpu_count":1,"mem_size_mib":128}"#,
        ),
        (
            "PUT",
            "/cpu-config",
            r#"{"vcpu_features":[{"index":0,"bitmap":"0b1xxxx"}]}"#,
        ),
        (
            "PUT",
            "/drives/rootfs",
            r#"{"drive_id":"rootfs","path_on_host":"/dev/null","is_root_device":true,"is_read_only":false}"#,
        ),
        (
            "PUT",
            "/network-interfaces/eth0",
            r#"{"iface_id":"eth0","host_dev_name":"tap0"}"#,
        ),
        ("PUT", "/mmds/config", r#"{"network_interfaces":["eth0"]}"#),
        ("PUT", "/entropy", r#"{"rate_limiter":{}}"#),
        (
            "PUT",
            "/balloon",
            r#"{"amount_mib":0,"stats_polling_interval_s":0}"#,
        ),
    ];

    for (method, path, body) in &config_endpoints {
        let status = send_http_request(&socket_path, method, path, body)
            .await
            .with_context(|| format!("{} {}", method, path))?;
        assert_eq!(
            status, 204,
            "{} {} should return 204, got {}",
            method, path, status
        );
        println!("  ✓ {} {} → 204", method, path);
    }

    // Vsock config (stores uds_path for exec listener)
    let status = send_http_request(
        &socket_path,
        "PUT",
        "/vsock",
        r#"{"guest_cid":3,"uds_path":"/tmp/fc-mock-test-vsock.sock"}"#,
    )
    .await?;
    assert_eq!(status, 204);
    println!("  ✓ PUT /vsock → 204");

    // InstanceStart action - triggers launch_container which fails harmlessly
    // because no MMDS data has been stored yet (PUT /mmds not called).
    // The HTTP response is still 204; the error is logged in a spawned task.
    let status = send_http_request(
        &socket_path,
        "PUT",
        "/actions",
        r#"{"action_type":"InstanceStart"}"#,
    )
    .await?;
    assert_eq!(status, 204);
    println!("  ✓ PUT /actions (InstanceStart) → 204");

    // MMDS data endpoints (after InstanceStart so the launch doesn't try to run a container)
    let status = send_http_request(
        &socket_path,
        "PUT",
        "/mmds",
        r#"{"latest":{"container-plan":{"image":"alpine:latest"}}}"#,
    )
    .await?;
    assert_eq!(status, 204);
    println!("  ✓ PUT /mmds → 204");

    let status = send_http_request(
        &socket_path,
        "PATCH",
        "/mmds",
        r#"{"latest":{"extra":"data"}}"#,
    )
    .await?;
    assert_eq!(status, 204);
    println!("  ✓ PATCH /mmds → 204");

    // State management
    let status = send_http_request(&socket_path, "PATCH", "/vm", r#"{"state":"Paused"}"#).await?;
    assert_eq!(status, 204);
    println!("  ✓ PATCH /vm → 204");

    let status = send_http_request(
        &socket_path,
        "PATCH",
        "/drives/rootfs",
        r#"{"drive_id":"rootfs","path_on_host":"/dev/null"}"#,
    )
    .await?;
    assert_eq!(status, 204);
    println!("  ✓ PATCH /drives/rootfs → 204");

    // Snapshot stubs
    let status = send_http_request(
        &socket_path,
        "PUT",
        "/snapshot/create",
        r#"{"snapshot_type":"Full","snapshot_path":"s","mem_file_path":"m"}"#,
    )
    .await?;
    assert_eq!(status, 204);
    println!("  ✓ PUT /snapshot/create → 204");

    let status = send_http_request(
        &socket_path,
        "PUT",
        "/snapshot/load",
        r#"{"snapshot_path":"s","mem_backend":{"backend_type":"Uffd","backend_path":"sock"}}"#,
    )
    .await?;
    assert_eq!(status, 204);
    println!("  ✓ PUT /snapshot/load → 204");

    // Cleanup
    common::kill_process(mock_pid).await;
    let _ = std::fs::remove_file(&socket_path);

    println!("✅ FC-MOCK API ACCEPTANCE TEST PASSED! (15 endpoints verified)");
    Ok(())
}

/// Verify the vsock CONNECT exec protocol works.
///
/// Starts fc-mock, sends InstanceStart with valid MMDS + vsock config,
/// waits for the exec listener socket, then verifies the CONNECT 4998
/// handshake and exec request/response protocol.
#[tokio::test]
async fn test_fc_mock_exec_connect_protocol() -> Result<()> {
    let fc_mock = match find_fc_mock_binary() {
        Some(p) => p,
        None => {
            println!("SKIP: fc-mock binary not found");
            return Ok(());
        }
    };

    println!("\nfc-mock exec CONNECT protocol test");
    println!("====================================");

    let socket_path = format!("/tmp/fc-mock-exec-test-{}.sock", std::process::id());
    let vsock_path = format!("/tmp/fc-mock-exec-test-vsock-{}", std::process::id());
    let status_socket = format!("{}_4999", vsock_path);

    // Create a dummy status listener so fc-mock can connect to it
    let _ = std::fs::remove_file(&status_socket);
    let status_listener =
        tokio::net::UnixListener::bind(&status_socket).context("binding status listener")?;

    // Start fc-mock
    let mut child = fc_mock_command(&fc_mock, &socket_path, &container_name())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("spawning fc-mock")?;

    let mock_pid = child.id().context("getting fc-mock PID")?;

    // Wait for API socket
    let start = std::time::Instant::now();
    while !std::path::Path::new(&socket_path).exists() {
        if start.elapsed() > Duration::from_secs(5) {
            child.kill().await.ok();
            anyhow::bail!("fc-mock socket didn't appear within 5s");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    println!("  fc-mock started (PID: {})", mock_pid);

    // Configure MMDS with a container plan that will exit quickly
    send_http_request(
        &socket_path,
        "PUT",
        "/mmds",
        &format!(
            r#"{{"latest":{{"container-plan":{{"image":"{}","cmd":["sleep","300"]}}}}}}"#,
            common::ALPINE_IMAGE
        ),
    )
    .await?;
    println!("  MMDS configured");

    // Configure vsock
    send_http_request(
        &socket_path,
        "PUT",
        "/vsock",
        &format!(r#"{{"guest_cid":3,"uds_path":"{}"}}"#, vsock_path),
    )
    .await?;
    println!("  Vsock configured (uds_path: {})", vsock_path);

    // Trigger InstanceStart
    send_http_request(
        &socket_path,
        "PUT",
        "/actions",
        r#"{"action_type":"InstanceStart"}"#,
    )
    .await?;
    println!("  InstanceStart sent");

    // Accept status connection and read "ready"
    let (status_stream, _) =
        tokio::time::timeout(Duration::from_secs(30), status_listener.accept())
            .await
            .context("timeout waiting for status connection")?
            .context("accepting status connection")?;
    println!("  Status socket connected");

    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut status_reader = BufReader::new(status_stream);
    let mut ready_line = String::new();
    tokio::time::timeout(
        Duration::from_secs(30),
        status_reader.read_line(&mut ready_line),
    )
    .await
    .context("timeout reading ready")?
    .context("reading ready line")?;
    assert_eq!(
        ready_line.trim(),
        "ready",
        "status socket should receive 'ready', got: {:?}",
        ready_line
    );
    println!("  Received 'ready' on status socket");

    // Now test the exec CONNECT protocol on the vsock socket
    // Wait for vsock socket to appear (exec listener creates it)
    let start = std::time::Instant::now();
    while !std::path::Path::new(&vsock_path).exists() {
        if start.elapsed() > Duration::from_secs(10) {
            anyhow::bail!("vsock exec socket didn't appear within 10s");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    println!("  Vsock exec socket available");

    // Connect and test CONNECT protocol
    use tokio::io::AsyncWriteExt;
    let stream = tokio::net::UnixStream::connect(&vsock_path)
        .await
        .context("connecting to vsock exec socket")?;
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    // Send CONNECT 4998
    write_half.write_all(b"CONNECT 4998\n").await?;
    println!("  Sent: CONNECT 4998");

    // Read OK 4998
    let mut ok_line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut ok_line))
        .await
        .context("timeout reading OK")?
        .context("reading OK line")?;
    assert_eq!(
        ok_line.trim(),
        "OK 4998",
        "should get 'OK 4998', got: {:?}",
        ok_line
    );
    println!("  Received: OK 4998");

    // Send exec request (run echo command directly, not in container)
    let exec_request = serde_json::json!({
        "command": ["echo", "hello-from-exec-protocol"],
        "in_container": false,
        "interactive": false,
        "tty": false
    });
    let request_json = serde_json::to_string(&exec_request)?;
    write_half
        .write_all(format!("{}\n", request_json).as_bytes())
        .await?;
    println!("  Sent exec request: {}", request_json);

    // Three-phase handshake: the server ACKs the consumed request and executes
    // only after our GO line (see exec_proto::HANDSHAKE_ACK).
    let mut ack_line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut ack_line))
        .await
        .context("timeout reading ACK")?
        .context("reading ACK line")?;
    assert_eq!(
        ack_line.trim(),
        exec_proto::HANDSHAKE_ACK,
        "should get ACK before any exec response, got: {:?}",
        ack_line
    );
    println!("  Received: ACK");
    write_half
        .write_all(format!("{}\n", exec_proto::HANDSHAKE_GO).as_bytes())
        .await?;
    println!("  Sent: GO");

    // Read response frames (stdout, then exit). The ACK line was read through
    // `reader`, so keep reading through it: it may already hold frame bytes.
    let mut stdout_data = Vec::new();
    let exit_code = loop {
        let frame = tokio::time::timeout(
            Duration::from_secs(10),
            exec_proto::Message::read_from_async(&mut reader),
        )
        .await
        .context("timeout reading exec frames")?
        .context("reading exec frame")?;
        match frame {
            exec_proto::Message::Data(data) => stdout_data.extend_from_slice(&data),
            exec_proto::Message::Exit(code) => break code,
            other => anyhow::bail!("unexpected frame from fc-mock: {other:?}"),
        }
    };
    println!(
        "  Received stdout {:?}, exit {}",
        String::from_utf8_lossy(&stdout_data),
        exit_code
    );

    assert_eq!(
        stdout_data, b"hello-from-exec-protocol\n",
        "stdout should be exactly what echo wrote"
    );
    assert_eq!(exit_code, 0, "exit code should be 0");

    // --- TIER 0 parity: drop-after-ACK against the real fc-mock server ---
    // Abandon a handshake between ACK and GO (the snapshot-pause orphan shape).
    // The command would create a marker file if it ever executed; fc-mock must
    // close the connection without executing and stay fully serviceable.
    let marker = format!("/tmp/fc-mock-exec-orphan-marker-{}", std::process::id());
    let _ = std::fs::remove_file(&marker);
    {
        let stream = tokio::net::UnixStream::connect(&vsock_path)
            .await
            .context("connecting orphan handshake")?;
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        write_half.write_all(b"CONNECT 4998\n").await?;
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .context("timeout reading orphan OK")?
            .context("reading orphan OK line")?;
        assert_eq!(line.trim(), "OK 4998");

        let orphan_request = serde_json::json!({
            "command": ["touch", marker],
            "in_container": false,
            "interactive": false,
            "tty": false
        });
        write_half
            .write_all(format!("{}\n", serde_json::to_string(&orphan_request)?).as_bytes())
            .await?;
        line.clear();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .context("timeout reading orphan ACK")?
            .context("reading orphan ACK line")?;
        assert_eq!(
            line.trim(),
            exec_proto::HANDSHAKE_ACK,
            "orphan connection should be ACKed before being dropped"
        );
        // Drop both halves WITHOUT sending GO.
    }
    println!("  Orphaned a handshake after ACK (no GO sent)");

    // The server must survive the orphan: a fresh connection completes a full
    // exec (this also strictly orders the runtime past the orphan's EOF handling).
    {
        let stream = tokio::net::UnixStream::connect(&vsock_path)
            .await
            .context("connecting post-orphan exec")?;
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        write_half.write_all(b"CONNECT 4998\n").await?;
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .context("timeout reading post-orphan OK")?
            .context("reading post-orphan OK line")?;
        assert_eq!(line.trim(), "OK 4998");

        let request = serde_json::json!({
            "command": ["echo", "alive-after-orphan"],
            "in_container": false,
            "interactive": false,
            "tty": false
        });
        write_half
            .write_all(format!("{}\n", serde_json::to_string(&request)?).as_bytes())
            .await?;
        line.clear();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .context("timeout reading post-orphan ACK")?
            .context("reading post-orphan ACK line")?;
        assert_eq!(line.trim(), exec_proto::HANDSHAKE_ACK);
        write_half
            .write_all(format!("{}\n", exec_proto::HANDSHAKE_GO).as_bytes())
            .await?;

        let mut post_stdout = String::new();
        let post_exit = loop {
            let frame = tokio::time::timeout(
                Duration::from_secs(10),
                exec_proto::Message::read_from_async(&mut reader),
            )
            .await
            .context("timeout reading post-orphan frames")?
            .context("reading post-orphan frame")?;
            match frame {
                exec_proto::Message::Data(data) => {
                    post_stdout.push_str(&String::from_utf8_lossy(&data))
                }
                exec_proto::Message::Exit(code) => break Some(code),
                _ => {}
            }
        };
        assert!(
            post_stdout.contains("alive-after-orphan"),
            "exec after an orphaned handshake should work, got stdout: {:?}",
            post_stdout
        );
        assert_eq!(post_exit, Some(0), "post-orphan exec should exit 0");
    }
    println!("  Server fully serviceable after the orphaned handshake");

    // Cleanup
    common::kill_process(mock_pid).await;
    let _ = std::fs::remove_file(&socket_path);
    let _ = std::fs::remove_file(&vsock_path);
    let _ = std::fs::remove_file(&status_socket);

    // With fc-mock dead, the marker verdict is final: the ACKed-but-never-GOed
    // command must not have executed.
    assert!(
        !std::path::Path::new(&marker).exists(),
        "fc-mock executed a command whose handshake never received GO"
    );

    println!("✅ FC-MOCK EXEC CONNECT PROTOCOL TEST PASSED!");
    Ok(())
}

// The three `leftover` tests: a container fc-mock started ends with fc-mock (#3062).
// conmon detaches from `podman run`, so each test watches the processes themselves.

/// Set for the copy of this test binary that the killed-test case kills.
const KILLED_TEST_ENV: &str = "FC_MOCK_KILLED_TEST";

/// A container command that prints a line for `running_container` and then sleeps.
const SAYS_UP: &str = "echo up; exec sleep 300";

/// An fc-mock that was told to start a container, and the sockets it reports on.
struct Launched {
    /// The container's name, this fc-mock's alone.
    name: String,
    fc_mock: tokio::process::Child,
    pid: u32,
    _status: tokio::io::BufReader<tokio::net::UnixStream>,
    output: tokio::net::UnixListener,
    dir: tempfile::TempDir,
}

/// Start fc-mock and a container that runs `script`, and return once
/// fc-mock reports `ready`, which it does as soon as it has spawned `podman run`.
async fn launch_container(
    fc_mock: &std::path::Path,
    path_first: Option<&std::path::Path>,
    script: &str,
    guard: &HangGuard,
) -> Result<Launched> {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let dir = tempfile::tempdir().context("creating a socket directory")?;
    let path = |name: &str| dir.path().join(name).display().to_string();
    let (api, vsock) = (path("api.sock"), path("vsock"));
    let status = tokio::net::UnixListener::bind(format!("{vsock}_4999"))?;
    let output = tokio::net::UnixListener::bind(format!("{vsock}_4997"))?;

    let name = container_name();
    let mut command = fc_mock_command(fc_mock, &api, &name);
    if let Some(first) = path_first {
        let rest = std::env::var("PATH").context("reading PATH")?;
        command.env("PATH", format!("{}:{rest}", first.display()));
    }
    let child = command
        .stderr(std::process::Stdio::inherit())
        .spawn()
        .context("spawning fc-mock")?;
    let pid = child.id().context("getting fc-mock PID")?;
    tokio::time::timeout(guard.left(), async {
        while tokio::net::UnixStream::connect(&api).await.is_err() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("waiting for the fc-mock API socket")?;

    let plan = serde_json::json!({"latest": {"container-plan": {
        "image": common::ALPINE_IMAGE,
        "cmd": ["sh", "-c", script],
    }}});
    send_http_request(&api, "PUT", "/mmds", &plan.to_string()).await?;
    let drive = serde_json::json!({"guest_cid": 3, "uds_path": vsock});
    send_http_request(&api, "PUT", "/vsock", &drive.to_string()).await?;
    send_http_request(
        &api,
        "PUT",
        "/actions",
        r#"{"action_type":"InstanceStart"}"#,
    )
    .await?;

    let (stream, _) = tokio::time::timeout(guard.left(), status.accept())
        .await
        .context("waiting for fc-mock's status connection")??;
    let mut status = BufReader::new(stream);
    let mut line = String::new();
    tokio::time::timeout(guard.left(), status.read_line(&mut line))
        .await
        .context("waiting for 'ready'")??;
    assert_eq!(line.trim(), "ready");

    Ok(Launched {
        name,
        fc_mock: child,
        pid,
        _status: status,
        output,
        dir,
    })
}

/// The id, the container process and the conmon of the launched container, once it
/// has printed.
async fn running_container(launched: &Launched, guard: &HangGuard) -> Result<(String, u32, u32)> {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let line = tokio::time::timeout(guard.left(), async {
        let (stream, _) = launched.output.accept().await?;
        BufReader::new(stream).lines().next_line().await
    })
    .await
    .context("waiting for the container's output")??;
    assert_eq!(line.as_deref(), Some("stdout:up"));

    let output = tokio::process::Command::new("podman")
        .args([
            "inspect",
            "--format",
            "{{.Id}} {{.State.Pid}} {{.State.ConmonPid}}",
        ])
        .arg(&launched.name)
        .output()
        .await?;
    let text = String::from_utf8(output.stdout)?;
    let fields: Vec<&str> = text.split_whitespace().collect();
    let [id, pid, conmon] = fields[..] else {
        anyhow::bail!("podman inspect printed {text:?}");
    };
    Ok((id.to_string(), pid.parse()?, conmon.parse()?))
}

/// Every process under `pid`.
fn descendants(pid: u32) -> Vec<u32> {
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    tasks
        .flatten()
        .filter_map(|task| std::fs::read_to_string(task.path().join("children")).ok())
        .flat_map(|children| {
            children
                .split_whitespace()
                .filter_map(|child| child.parse().ok())
                .collect::<Vec<u32>>()
        })
        .flat_map(|child| std::iter::once(child).chain(descendants(child)))
        .collect()
}

fn watch(pids: &[u32]) -> Result<Vec<ProcessWatch>> {
    pids.iter()
        .filter_map(|&pid| ProcessWatch::open(pid).transpose())
        .collect()
}

/// Wait for every watched process to exit, then require that `container` is gone.
async fn assert_all_end(
    watches: Vec<ProcessWatch>,
    container: &str,
    guard: &HangGuard,
) -> Result<()> {
    for mut process in watches {
        let pid = process.pid();
        if tokio::time::timeout(guard.left(), process.exited())
            .await
            .is_err()
        {
            let cmdline = std::fs::read_to_string(format!("/proc/{pid}/cmdline"))
                .unwrap_or_default()
                .replace('\0', " ");
            let _ = tokio::process::Command::new("podman")
                .args(["rm", "-f", "-t", "0", container])
                .status()
                .await;
            anyhow::bail!("process {pid} outlived fc-mock: {cmdline}");
        }
    }
    let exists = tokio::process::Command::new("podman")
        .args(["container", "exists", container])
        .status()
        .await?;
    assert_eq!(
        exists.code(),
        Some(1),
        "container {container} is still there"
    );
    Ok(())
}

#[tokio::test]
async fn test_fc_mock_leftover_container_ends_with_a_killed_test() -> Result<()> {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let Some(fc_mock) = find_fc_mock_binary() else {
        println!("SKIP: fc-mock binary not found");
        return Ok(());
    };
    let guard = HangGuard::start();

    if std::env::var_os(KILLED_TEST_ENV).is_some() {
        let launched = launch_container(&fc_mock, None, SAYS_UP, &guard).await?;
        let (id, container_pid, conmon) = running_container(&launched, &guard).await?;
        println!(
            "\nLAUNCHED {} {id} {container_pid} {conmon} {}",
            launched.pid,
            launched.dir.path().display()
        );
        std::future::pending::<()>().await;
    }

    // A second copy of this test is the test that gets killed.
    let mut command = tokio::process::Command::new(std::env::current_exe()?);
    command
        .args([
            "--exact",
            "test_fc_mock_leftover_container_ends_with_a_killed_test",
            "--nocapture",
        ])
        .env(KILLED_TEST_ENV, "1")
        .stdout(std::process::Stdio::piped());
    common::set_test_pdeathsig(&mut command);
    let mut test = command.spawn()?;
    let mut lines = BufReader::new(test.stdout.take().context("no stdout")?).lines();
    let report = tokio::time::timeout(guard.left(), async {
        while let Some(line) = lines.next_line().await? {
            if let Some(report) = line.strip_prefix("LAUNCHED ") {
                return Ok(report.to_string());
            }
        }
        anyhow::bail!("the second test ended without starting a container")
    })
    .await
    .context("waiting for the second test to start a container")??;
    let fields: Vec<&str> = report.split_whitespace().collect();
    let [mock, id, container_pid, conmon, dir] = fields[..] else {
        anyhow::bail!("unexpected report {report:?}");
    };
    let mock: u32 = mock.parse()?;
    let mut pids = vec![mock, container_pid.parse()?, conmon.parse()?];
    pids.extend(descendants(mock));
    let watches = watch(&pids)?;

    test.kill().await?;
    let ended = assert_all_end(watches, id, &guard).await;
    let _ = std::fs::remove_dir_all(dir);
    ended
}

/// The stop that left the container of #3062 behind: fc-mock is told to stop
/// before `podman run` has made the container, so there is nothing to remove by
/// name yet. A `podman` in front of the real one holds `run` until fc-mock is gone.
#[tokio::test]
async fn test_fc_mock_leftover_stop_before_the_container_exists() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let Some(fc_mock) = find_fc_mock_binary() else {
        println!("SKIP: fc-mock binary not found");
        return Ok(());
    };
    let guard = HangGuard::start();
    let shim = tempfile::tempdir()?;
    let gate = shim.path().join("gate");
    nix::unistd::mkfifo(&gate, nix::sys::stat::Mode::S_IRWXU)?;
    let podman = shim.path().join("podman");
    std::fs::write(
        &podman,
        format!(
            "#!/bin/sh\n[ \"$1\" != run ] || read -r _ < '{}'\nPATH=${{PATH#*:}}\nexec podman \"$@\"\n",
            gate.display()
        ),
    )?;
    std::fs::set_permissions(&podman, std::fs::Permissions::from_mode(0o755))?;

    // Silent, as in #3062: output into the pipe fc-mock left broken would end `podman run`.
    let mut launched =
        launch_container(&fc_mock, Some(shim.path()), "exec sleep 300", &guard).await?;
    let watches = watch(&descendants(launched.pid))?;
    assert!(!watches.is_empty(), "fc-mock has no child to run podman");

    // SAFETY: kill on a child this test has not reaped.
    assert_eq!(unsafe { libc::kill(launched.pid as i32, libc::SIGTERM) }, 0);
    tokio::time::timeout(guard.left(), launched.fc_mock.wait())
        .await
        .context("waiting for fc-mock to stop")??;
    tokio::time::timeout(guard.left(), tokio::fs::write(&gate, "go\n"))
        .await
        .context("waiting for 'podman run' to reach the gate")??;

    assert_all_end(watches, &launched.name, &guard).await
}

/// A test recipe holds a lock on the build directory through a descriptor that
/// every child inherits. conmon outlives all of them, so it must not get it.
#[tokio::test]
async fn test_fc_mock_leftover_container_gets_no_inherited_descriptor() -> Result<()> {
    let Some(fc_mock) = find_fc_mock_binary() else {
        println!("SKIP: fc-mock binary not found");
        return Ok(());
    };
    let guard = HangGuard::start();
    let lock = tempfile::NamedTempFile::new()?;
    let lock_path = lock.path().canonicalize()?;
    // `dup` leaves close-on-exec off, as the recipe's `exec 3<target` does.
    // SAFETY: dup of a descriptor this test owns.
    let inherited = unsafe { libc::dup(std::os::fd::AsRawFd::as_raw_fd(lock.as_file())) };
    assert!(inherited > 2);
    let mut launched = launch_container(&fc_mock, None, SAYS_UP, &guard).await?;
    // SAFETY: the descriptor made above, closed once.
    unsafe { libc::close(inherited) };
    let (id, container_pid, conmon) = running_container(&launched, &guard).await?;

    let holds = |pid: u32| -> Result<bool> {
        Ok(std::fs::read_dir(format!("/proc/{pid}/fd"))
            .with_context(|| format!("listing the descriptors of {pid}"))?
            .flatten()
            .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|to| to == lock_path)))
    };
    let held = (holds(conmon), holds(container_pid));

    // Removed here, so that this test is about the descriptor alone.
    launched.fc_mock.kill().await?;
    tokio::process::Command::new("podman")
        .args(["rm", "-f", "-i", "-t", "0", &id])
        .status()
        .await?;
    assert_eq!(
        (held.0?, held.1?),
        (false, false),
        "(conmon, container) hold the lock"
    );
    Ok(())
}

/// Each fc-mock removes the container of its name, so a second one must not take
/// the first one's.
#[tokio::test]
async fn test_fc_mock_leftover_second_fc_mock_keeps_the_first_container() -> Result<()> {
    let Some(fc_mock) = find_fc_mock_binary() else {
        println!("SKIP: fc-mock binary not found");
        return Ok(());
    };
    let guard = HangGuard::start();
    let first = launch_container(&fc_mock, None, SAYS_UP, &guard).await?;
    let (id, _, _) = running_container(&first, &guard).await?;
    let second = launch_container(&fc_mock, None, SAYS_UP, &guard).await?;
    running_container(&second, &guard).await?;

    let exists = tokio::process::Command::new("podman")
        .args(["container", "exists", &id])
        .status()
        .await?;
    assert_eq!(exists.code(), Some(0), "the first container was removed");
    for mut launched in [first, second] {
        let watches = watch(&descendants(launched.pid))?;
        launched.fc_mock.kill().await?;
        assert_all_end(watches, &launched.name, &guard).await?;
    }
    Ok(())
}

/// A `podman` whose `run` records its cidfile, names a container there and stays,
/// and whose other commands, `rm` among them, fail.
fn podman_that_cannot_remove(dir: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let podman = dir.join("podman");
    let record = dir.join("cidfile");
    std::fs::write(
        &podman,
        format!(
            "#!/bin/sh\n[ \"$1\" = run ] || exit 125\n\
             for arg; do case $arg in --cidfile=*) file=${{arg#*=}};; esac; done\n\
             echo no-such-id >\"$file\"\n\
             echo \"$file\" >'{0}.part' && mv '{0}.part' '{0}'\nexec sleep 300\n",
            record.display()
        ),
    )?;
    std::fs::set_permissions(&podman, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

/// The cidfile the `podman` above was given.
async fn recorded_cidfile(dir: &std::path::Path, guard: &HangGuard) -> Result<std::path::PathBuf> {
    tokio::time::timeout(guard.left(), async {
        loop {
            if let Ok(path) = std::fs::read_to_string(dir.join("cidfile")) {
                return std::path::PathBuf::from(path.trim_end());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("waiting for 'podman run'")
}

/// fc-mock passes the id in the cidfile to `podman rm`, so only its own user may
/// write where that file is.
#[tokio::test]
async fn test_fc_mock_leftover_cidfile_is_in_a_private_directory() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let Some(fc_mock) = find_fc_mock_binary() else {
        println!("SKIP: fc-mock binary not found");
        return Ok(());
    };
    let guard = HangGuard::start();
    let shim = tempfile::tempdir()?;
    podman_that_cannot_remove(shim.path())?;
    let mut launched =
        launch_container(&fc_mock, Some(shim.path()), "exec sleep 300", &guard).await?;
    let cidfile = recorded_cidfile(shim.path(), &guard).await?;
    let parent = cidfile.parent().context("cidfile has no directory")?;
    let mode = std::fs::metadata(parent)?.permissions().mode() & 0o7777;
    launched.fc_mock.kill().await?;
    assert_eq!(mode, 0o700, "{} is open to others", parent.display());
    Ok(())
}

/// A `podman rm` that fails must not leave the supervisor and `podman run`
/// behind: the grace given to a `podman run` with no fc-mock ends them.
#[tokio::test]
async fn test_fc_mock_leftover_failing_removal_still_ends() -> Result<()> {
    let Some(fc_mock) = find_fc_mock_binary() else {
        println!("SKIP: fc-mock binary not found");
        return Ok(());
    };
    let guard = HangGuard::start();
    let shim = tempfile::tempdir()?;
    podman_that_cannot_remove(shim.path())?;
    let mut launched =
        launch_container(&fc_mock, Some(shim.path()), "exec sleep 300", &guard).await?;
    let cidfile = recorded_cidfile(shim.path(), &guard).await?;
    let watches = watch(&descendants(launched.pid))?;
    launched.fc_mock.kill().await?;
    for mut process in watches {
        let pid = process.pid();
        tokio::time::timeout(guard.left(), process.exited())
            .await
            .with_context(|| format!("process {pid} outlived fc-mock"))?;
    }
    let parent = cidfile.parent().context("cidfile has no directory")?;
    assert!(!parent.exists(), "{} was left behind", parent.display());
    Ok(())
}

/// Full end-to-end: fcvm launches with fc-mock, container runs and exits cleanly.
///
/// Uses FCVM_FIRECRACKER_BIN to substitute fc-mock for real Firecracker.
/// Runs a container that exits immediately to verify the full lifecycle.
/// Requires root: uses --network bridged (rootless can't remount btrfs in user ns).
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_fc_mock_container_launch() -> Result<()> {
    let fc_mock = match find_fc_mock_binary() {
        Some(p) => p,
        None => {
            println!("SKIP: fc-mock binary not found");
            return Ok(());
        }
    };

    println!("\nfc-mock container launch test");
    println!("==============================");

    let (vm_name, _, _, _) = common::unique_names("fc-mock-launch");
    let fc_mock_path = fc_mock
        .canonicalize()
        .context("canonicalizing fc-mock path")?;

    // Use --network bridged (not rootless) because rootless creates a user namespace
    // where podman can't remount its storage (btrfs). Bridged mode only creates a
    // network namespace, which fc-mock's podman can handle fine.
    println!("  Starting fcvm with fc-mock as Firecracker binary...");
    let (mut child, fcvm_pid) = common::spawn_fcvm_with_env(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--network",
            "bridged",
            common::ALPINE_IMAGE,
            "echo",
            "fc-mock-works",
        ],
        &[("FCVM_FIRECRACKER_BIN", fc_mock_path.to_str().unwrap())],
    )
    .await
    .context("spawning fcvm with fc-mock")?;

    println!("  fcvm PID: {}", fcvm_pid);
    println!("  Waiting for process to exit (max 120s)...");

    let status = tokio::time::timeout(Duration::from_secs(120), child.wait())
        .await
        .context("timeout waiting for fcvm")?
        .context("waiting for child")?;

    println!("  Exit status: {}", status);
    assert!(
        status.success(),
        "fcvm with fc-mock should exit successfully, got: {}",
        status
    );

    println!("✅ FC-MOCK CONTAINER LAUNCH TEST PASSED!");
    Ok(())
}

/// Most important test: fcvm with fc-mock becomes healthy, exec works.
///
/// Verifies the full flow:
/// 1. fcvm starts fc-mock instead of Firecracker
/// 2. fc-mock launches container via podman
/// 3. Health monitor detects container as healthy
/// 4. Container exec works (via podman exec fcvm-container)
/// 5. VM-level exec works (direct command execution)
/// Requires root: uses --network bridged (rootless can't remount btrfs in user ns).
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn test_fc_mock_sanity() -> Result<()> {
    let fc_mock = match find_fc_mock_binary() {
        Some(p) => p,
        None => {
            println!("SKIP: fc-mock binary not found");
            return Ok(());
        }
    };

    println!("\nfc-mock sanity test (health + exec)");
    println!("====================================");

    let (vm_name, _, _, _) = common::unique_names("fc-mock-sanity");
    let fc_mock_path = fc_mock
        .canonicalize()
        .context("canonicalizing fc-mock path")?;

    // Use --network bridged (not rootless) because rootless creates a user namespace
    // where podman can't remount its storage (btrfs). Bridged mode only creates a
    // network namespace, which fc-mock's podman can handle fine.
    println!("  Starting fcvm with fc-mock + nginx...");
    let (mut _child, fcvm_pid) = common::spawn_fcvm_with_env(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--network",
            "bridged",
            common::TEST_IMAGE,
        ],
        &[("FCVM_FIRECRACKER_BIN", fc_mock_path.to_str().unwrap())],
    )
    .await
    .context("spawning fcvm with fc-mock")?;

    println!("  fcvm PID: {}", fcvm_pid);

    // Wait for health to become healthy
    println!("  Waiting for health check (max 120s)...");
    if let Err(e) = common::poll_health_by_pid(fcvm_pid, 120).await {
        common::kill_process(fcvm_pid).await;
        return Err(e.context("VM failed to become healthy with fc-mock"));
    }
    println!("  Health: Healthy!");

    // Test exec in container (runs via podman exec fcvm-container)
    println!("  Testing exec in container...");
    let output = common::exec_in_container(fcvm_pid, &["cat", "/etc/os-release"]).await?;
    let first_line = output.lines().next().unwrap_or("");
    println!("  Container OS: {}", first_line);
    assert!(
        output.contains("Alpine"),
        "container should be Alpine Linux, got: {}",
        output
    );

    // Test exec on VM level (runs directly on host via fc-mock)
    println!("  Testing VM-level exec...");
    let output = common::exec_in_vm(fcvm_pid, &["echo", "hello-from-fc-mock"]).await?;
    assert!(
        output.contains("hello-from-fc-mock"),
        "VM-level exec should work via fc-mock, got: {}",
        output
    );

    // Cleanup
    println!("  Stopping...");
    common::kill_process(fcvm_pid).await;

    println!("✅ FC-MOCK SANITY TEST PASSED!");
    println!("  Health checks work with fc-mock substitute");
    println!("  Container exec works via podman exec");
    println!("  VM-level exec works via direct execution");
    Ok(())
}

/// Send a raw HTTP request over a Unix socket and return the status code.
///
/// Uses HTTP/1.0 so the server closes the connection after the response,
/// making read_to_end() work without hanging.
async fn send_http_request(socket_path: &str, method: &str, path: &str, body: &str) -> Result<u16> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut stream = tokio::net::UnixStream::connect(socket_path)
        .await
        .with_context(|| format!("connecting to {}", socket_path))?;

    let request = format!(
        "{} {} HTTP/1.0\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        method, path, body.len(), body
    );

    stream.write_all(request.as_bytes()).await?;

    // Read response with timeout
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut response))
        .await
        .context("timeout reading HTTP response")?
        .context("reading HTTP response")?;

    let response_str = String::from_utf8_lossy(&response);
    let status_line = response_str
        .lines()
        .next()
        .context("empty response from server")?;

    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .context("no status code in response")?
        .parse()
        .context("invalid status code")?;

    Ok(status_code)
}
