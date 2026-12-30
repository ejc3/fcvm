//! `fcvm serve` starts each sandbox as an `fcvm podman run` child, so a sandbox restores
//! from the snapshot cache the way the CLI does, `--no-snapshot` boots it cold, and the
//! children do not outlive the server.

#![cfg(feature = "integration-fast")]

mod common;

use anyhow::{bail, Context, Result};
use fcvm::state::{HealthStatus, ProcessType, StateManager, VmState};
use std::path::Path;
use std::time::{Duration, Instant};

/// Start `fcvm serve --port 0` and return the child and the base URL it listens on.
///
/// `snapshots_enabled` drops an inherited `FCVM_NO_SNAPSHOT` (the CI SnapshotDisabled lane
/// sets it) from the server and so from every sandbox it starts, and `FCVM_ROOTLESS_STACK` too,
/// so that the server runs on its own default stack.
async fn start_serve(
    extra: &[&str],
    snapshots_enabled: bool,
) -> Result<(tokio::process::Child, String)> {
    let mut args = vec!["serve", "--port", "0"];
    args.extend_from_slice(extra);
    let (child, _pid, log_path) = if snapshots_enabled {
        common::spawn_fcvm_snapshots_enabled_with_env_removed_and_log_path(
            &args,
            &[],
            &["FCVM_ROOTLESS_STACK"],
        )
        .await?
    } else {
        common::spawn_fcvm_with_env_and_log_path(&args, &[]).await?
    };
    let port = wait_for_listen_port(&log_path, Duration::from_secs(30)).await?;
    Ok((child, format!("http://127.0.0.1:{port}")))
}

/// The port from serve's `Listening addr=127.0.0.1:<port>` line.
async fn wait_for_listen_port(log_path: &Path, timeout: Duration) -> Result<u16> {
    let deadline = Instant::now() + timeout;
    loop {
        let log = std::fs::read_to_string(log_path).unwrap_or_default();
        for line in log.lines().filter(|l| l.contains("Listening")) {
            if let Some(rest) = line.split("addr=127.0.0.1:").nth(1) {
                let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(port) = digits.parse() {
                    return Ok(port);
                }
            }
        }
        if Instant::now() > deadline {
            bail!("serve did not log its listening address within {timeout:?}: {log_path:?}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn create(client: &reqwest::Client, base: &str) -> Result<String> {
    create_with(
        client,
        base,
        serde_json::json!({ "image": common::TEST_IMAGE }),
    )
    .await
}

async fn create_with(
    client: &reqwest::Client,
    base: &str,
    body: serde_json::Value,
) -> Result<String> {
    let resp: serde_json::Value = client
        .post(format!("{base}/v1/sandboxes"))
        .json(&body)
        .timeout(Duration::from_secs(300))
        .send()
        .await?
        .json()
        .await?;
    anyhow::ensure!(resp["success"] == true, "create failed: {resp}");
    Ok(resp["data"]["sandboxId"]
        .as_str()
        .context("create returned no sandboxId")?
        .to_string())
}

async fn destroy(client: &reqwest::Client, base: &str, id: &str) -> Result<()> {
    let resp: serde_json::Value = client
        .delete(format!("{base}/v1/sandboxes/{id}"))
        .timeout(Duration::from_secs(120))
        .send()
        .await?
        .json()
        .await?;
    anyhow::ensure!(resp["success"] == true, "destroy failed: {resp}");
    Ok(())
}

async fn run_command(client: &reqwest::Client, base: &str, id: &str, cmd: &str) -> Result<String> {
    let resp: serde_json::Value = client
        .post(format!("{base}/s/{id}/run/command"))
        .json(&serde_json::json!({ "command": cmd }))
        .timeout(Duration::from_secs(60))
        .send()
        .await?
        .json()
        .await?;
    anyhow::ensure!(
        resp["data"]["exit_code"] == 0,
        "command {cmd:?} failed: {resp}"
    );
    Ok(resp["data"]["stdout"]
        .as_str()
        .unwrap_or_default()
        .to_string())
}

async fn state_of(id: &str) -> Result<VmState> {
    StateManager::new(fcvm::paths::state_dir())
        .load_state(id)
        .await
}

/// A process by PID and start time (field 22 of /proc/<pid>/stat), so a recycled PID is not
/// taken for the process it once named.
#[derive(Clone, Copy, Debug)]
struct Proc {
    pid: u32,
    start: u64,
}

/// The state and start time of `pid`, if it exists.
fn stat_of(pid: u32) -> Option<(String, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(')')?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // After the comm, fields start at 3 (state); starttime is field 22.
    Some((fields.first()?.to_string(), fields.get(19)?.parse().ok()?))
}

impl Proc {
    fn of(pid: u32) -> Option<Self> {
        stat_of(pid).map(|(_, start)| Self { pid, start })
    }

    /// Still running: the PID exists, has this start time, and has not exited (a zombie has).
    fn alive(&self) -> bool {
        matches!(stat_of(self.pid), Some((state, start)) if start == self.start && state != "Z" && state != "X")
    }
}

/// Every live descendant of `pid`.
fn descendants(pid: u32) -> Vec<Proc> {
    common::descendants_of(pid)
        .into_iter()
        .filter_map(Proc::of)
        .collect()
}

async fn wait_gone(procs: &[Proc], timeout: Duration) -> Vec<Proc> {
    let deadline = Instant::now() + timeout;
    loop {
        let left: Vec<Proc> = procs.iter().copied().filter(Proc::alive).collect();
        if left.is_empty() || Instant::now() > deadline {
            return left;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The second sandbox of an image is restored from the snapshot the first one left in the
/// cache, it runs commands, and a destroy ends its `fcvm podman run` child.
#[tokio::test(flavor = "multi_thread")]
async fn serve_restores_sandboxes_from_the_snapshot_cache() -> Result<()> {
    let (mut serve, base) = start_serve(&[], true).await?;
    let client = fcvm::tls_provider::client_builder()
        .build()
        .expect("http client");

    let first = create(&client, &base).await?;
    destroy(&client, &base, &first).await?;

    // Labels are not in the snapshot key: the second create still hits the cache, and its
    // state carries its own labels.
    let second = create_with(
        &client,
        &base,
        serde_json::json!({ "image": common::TEST_IMAGE, "labels": { "suite": "serve-cache" } }),
    )
    .await?;
    let state = state_of(&second).await?;
    assert_eq!(state.health_status, HealthStatus::Healthy);
    assert_eq!(
        state.config.process_type,
        Some(ProcessType::Clone),
        "the second sandbox of an image must be restored from the snapshot cache, \
         got process_type {:?} snapshot {:?}",
        state.config.process_type,
        state.config.snapshot_name
    );
    assert!(state.config.snapshot_name.is_some());
    assert!(
        state.netpool.is_some(),
        "a restored sandbox built its own network instead of taking one of the server's"
    );
    assert_eq!(
        state.config.labels.get("suite").map(String::as_str),
        Some("serve-cache"),
        "a sandbox restored from the cache lost its labels: {:?}",
        state.config.labels
    );

    let out = run_command(&client, &base, &second, "echo serve-ok").await?;
    assert_eq!(out.trim(), "serve-ok");

    // The sandboxes and the pool's namespaces run without pasta, and a sandbox reaches the
    // host's loopback at the gateway.
    let names: Vec<String> = common::descendants_of(serve.id().context("serve pid")?)
        .into_iter()
        .filter_map(|pid| std::fs::read_to_string(format!("/proc/{pid}/comm")).ok())
        .collect();
    assert!(
        names.iter().any(|name| name.starts_with("firecracker")),
        "the VM is not below the server: {names:?}"
    );
    assert!(
        !names.iter().any(|name| name.starts_with("pasta")),
        "the server runs pasta: {names:?}"
    );
    let service = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = service.local_addr()?.port();
    let answer = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut stream, _) = service.accept().await?;
        let _ = stream.read(&mut [0u8; 1024]).await?;
        stream
            .write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 7\r\n\r\nhost-ok")
            .await
    });
    let wget = common::DIRECT_WGET.join(" ");
    let fetch = format!("{wget} -q -T 30 -O - http://10.0.2.2:{port}/");
    let out = run_command(&client, &base, &second, &fetch).await?;
    assert_eq!(out.trim(), "host-ok");
    answer.await??;

    let child = Proc::of(state.pid.context("sandbox state has no pid")?)
        .context("the sandbox's fcvm process is not running")?;
    destroy(&client, &base, &second).await?;
    assert!(
        !child.alive(),
        "destroy returned while the sandbox's fcvm process {child:?} was still running"
    );

    // A second server's sandbox takes nothing from the first one's pool: it outlives it.
    let (mut other, other_base) = start_serve(&[], true).await?;
    let id = create(&client, &other_base).await?;
    let pool = common::children_of(serve.id().context("serve pid")?);
    let tree = descendants(serve.id().context("serve pid")?);
    anyhow::ensure!(!pool.is_empty(), "the server has no pool process");
    // SIGTERM, which stops the pool after the sandboxes.
    // SAFETY: kill takes no pointers, and the server is not reaped yet.
    unsafe { libc::kill(serve.id().context("serve pid")? as i32, libc::SIGTERM) };
    let status = tokio::time::timeout(Duration::from_secs(120), serve.wait())
        .await
        .context("the server did not stop")??;
    assert!(status.success(), "{status}");
    let left = wait_gone(&tree, Duration::ZERO).await;
    assert!(
        left.is_empty(),
        "the server left its pool running: {left:?}"
    );
    let out = run_command(&client, &other_base, &id, "echo still-here").await?;
    assert_eq!(out.trim(), "still-here");
    destroy(&client, &other_base, &id).await?;
    common::kill_process(other.id().context("serve pid")?).await;
    let _ = other.wait().await;
    Ok(())
}

/// With `--pull host` the server looks an image up in the host's podman once. A lookup by each
/// sandbox made a burst of 100 creates ten times slower.
#[tokio::test(flavor = "multi_thread")]
async fn serve_asks_podman_for_a_known_image_once() -> Result<()> {
    let bin = tempfile::tempdir()?;
    let calls = bin.path().join("calls");
    let path = std::env::var("PATH")?;
    let real = std::env::split_paths(&path)
        .map(|dir| dir.join("podman"))
        .find(|podman| podman.is_file())
        .context("no podman on PATH")?;
    let shim = bin.path().join("podman");
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
            calls.display(),
            real.display()
        ),
    )?;
    std::fs::set_permissions(&shim, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    let path = format!("{}:{path}", bin.path().display());
    let (mut serve, _pid, log) = common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
        &["serve", "--port", "0", "--pull", "host"],
        &[("PATH", &path)],
    )
    .await?;
    let checked = async {
        let port = wait_for_listen_port(&log, Duration::from_secs(120)).await?;
        let base = format!("http://127.0.0.1:{port}");
        let client = fcvm::tls_provider::client_builder().build()?;
        // The first pulls the image if the host lacks it, which changes podman's index, so the
        // second looks once more.
        for _ in 0..2 {
            let id = create(&client, &base).await?;
            destroy(&client, &base, &id).await?;
        }
        let read = || std::fs::read_to_string(&calls).unwrap_or_default();
        let before = read();
        anyhow::ensure!(
            before.contains("image inspect"),
            "podman was not asked: {before}"
        );
        let id = create(&client, &base).await?;
        let after = read();
        let out = run_command(&client, &base, &id, "echo serve-ok").await?;
        destroy(&client, &base, &id).await?;
        anyhow::ensure!(out.trim() == "serve-ok", "{out}");
        // Another test may change the same podman's index at any time, which costs one lookup
        // by the server. A sandbox that looks for itself asks `image exists` too.
        let asked: Vec<&str> = after[before.len()..].lines().collect();
        anyhow::ensure!(
            asked.len() <= 1 && !asked.iter().any(|call| call.starts_with("image exists")),
            "a sandbox of a known image asked podman: {asked:?}"
        );
        Ok(())
    }
    .await;
    common::kill_process(serve.id().context("serve pid")?).await;
    let _ = serve.wait().await;
    checked
}

/// A create can name the command its container runs and the health check that says it is
/// ready. The first sandbox starts the command; the next is restored with it already
/// running.
#[tokio::test(flavor = "multi_thread")]
async fn serve_restores_a_sandbox_with_its_command_already_running() -> Result<()> {
    let (mut serve, base) = start_serve(&[], true).await?;
    let client = fcvm::tls_provider::client_builder()
        .build()
        .expect("http client");
    let request = serde_json::json!({
        "image": common::TEST_IMAGE,
        "command": "sh -c 'echo started >> /tmp/starts; exec nginx -g \"daemon off;\"'",
        "healthCheck": "http://localhost/",
    });

    let first = create_with(&client, &base, request.clone()).await?;
    destroy(&client, &base, &first).await?;
    let second = create_with(&client, &base, request).await?;
    let state = state_of(&second).await?;
    assert_eq!(
        state.config.process_type,
        Some(ProcessType::Clone),
        "the second sandbox was not restored: snapshot {:?}",
        state.config.snapshot_name
    );
    let page = run_command(
        &client,
        &base,
        &second,
        "wget -q -O - http://127.0.0.1/ && cat /tmp/starts",
    )
    .await?;
    assert!(page.contains("Welcome to nginx"), "{page}");
    assert_eq!(page.matches("started").count(), 1, "{page}");
    destroy(&client, &base, &second).await?;

    let refused = client
        .post(format!("{base}/v1/sandboxes"))
        .json(&serde_json::json!({
            "image": common::TEST_IMAGE, "health_check": "https://localhost/",
        }))
        .send()
        .await?;
    assert_eq!(refused.status(), 400);

    common::kill_process(serve.id().context("serve pid")?).await;
    let _ = serve.wait().await;
    Ok(())
}

/// The bytes in the write set the server records for snapshot `name`, once it has.
async fn recorded_write_set(name: &str) -> Result<u64> {
    let dir = fcvm::paths::snapshot_dir().join(name);
    let find = || {
        std::fs::read_dir(&dir).ok()?.flatten().find_map(|entry| {
            let file = entry.file_name().to_string_lossy().into_owned();
            let (_, key) = file.split_once(".write-set-")?;
            (!key.contains('.')).then(|| entry.path())
        })
    };
    let deadline = Instant::now() + Duration::from_secs(120);
    let path = loop {
        if let Some(path) = find() {
            break path;
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "the server did not record a write set for snapshot {name}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    // A line a run: its offset in the memory image and its length.
    std::fs::read_to_string(&path)?
        .lines()
        .map(|line| {
            let (_, length) = line.split_once(' ').context("a line without a length")?;
            anyhow::Ok(length.parse::<u64>()?)
        })
        .sum()
}

/// After the first sandbox of a kind, the server records the write set of the snapshot it saved,
/// with no other sandbox started, and leaves the snapshot itself as it was. The sandboxes on both
/// sides of the recording run the container that was started once.
#[tokio::test(flavor = "multi_thread")]
async fn serve_records_the_write_set_of_the_snapshot_its_sandboxes_start_from() -> Result<()> {
    let (mut serve, base) = start_serve(&[], true).await?;
    let client = fcvm::tls_provider::client_builder()
        .build()
        .expect("http client");
    let (mark, ..) = common::unique_names("write-set");
    // Its own snapshot key, so no other test's sandbox records it.
    let request = serde_json::json!({
        "image": common::TEST_IMAGE,
        "command": format!("sh -c 'echo {mark} >> /tmp/starts; exec nginx -g \"daemon off;\"'"),
        "healthCheck": "http://localhost/",
    });

    let first = create_with(&client, &base, request.clone()).await?;
    let config = state_of(&first).await?.config;
    let name = config
        .snapshot_name
        .context("the first sandbox saved no snapshot")?;
    recorded_write_set(&name).await?;

    let second = create_with(&client, &base, request).await?;
    assert_eq!(
        state_of(&second).await?.config.snapshot_generation,
        config.snapshot_generation,
        "the recording replaced the snapshot"
    );
    for id in [&first, &second] {
        let starts = run_command(
            &client,
            &base,
            id,
            "wget -q -O /dev/null http://127.0.0.1/ && cat /tmp/starts",
        )
        .await?;
        assert_eq!(starts.trim(), mark);
        destroy(&client, &base, id).await?;
    }

    common::kill_process(serve.id().context("serve pid")?).await;
    let _ = serve.wait().await;
    Ok(())
}

/// What the guest writes in the first two seconds after a restore stays within a budget. Every
/// sandbox of the snapshot is given those pages as private memory before it runs, so they are
/// both start time and memory, and a daemon or a timer added to the guest shows here.
///
/// An idle container recorded 7.4 MiB when this was written (arm64, three runs).
///
/// RED BEFORE THE FIX: with the podman exec back in the clone that records (e67b6552), it was
/// 25.5 MiB.
#[tokio::test(flavor = "multi_thread")]
async fn an_idle_sandbox_writes_little_after_its_restore() -> Result<()> {
    const BUDGET_MIB: u64 = 16;
    let (mut serve, base) = start_serve(&[], true).await?;
    let client = fcvm::tls_provider::client_builder()
        .build()
        .expect("http client");
    let (mark, ..) = common::unique_names("write-budget");
    // Its own snapshot key, so no other test's sandbox records it.
    let request = serde_json::json!({
        "image": common::TEST_IMAGE,
        "command": format!("sh -c 'exec sleep 100000 # {mark}'"),
    });

    let sandbox = create_with(&client, &base, request).await?;
    let name = state_of(&sandbox)
        .await?
        .config
        .snapshot_name
        .context("the sandbox saved no snapshot")?;
    let bytes = recorded_write_set(&name).await?;
    println!("an idle sandbox wrote {} KiB", bytes >> 10);
    assert!(
        (1 << 20..=BUDGET_MIB << 20).contains(&bytes),
        "an idle sandbox wrote {} KiB in its first seconds, over the budget of {BUDGET_MIB} MiB \
         (or almost nothing, which is no recording of a guest): find what the guest runs after \
         a restore",
        bytes >> 10
    );
    destroy(&client, &base, &sandbox).await?;

    common::kill_process(serve.id().context("serve pid")?).await;
    let _ = serve.wait().await;
    Ok(())
}

/// With `--no-snapshot` a sandbox boots cold and takes nothing from the cache.
#[tokio::test(flavor = "multi_thread")]
async fn serve_no_snapshot_boots_sandboxes_cold() -> Result<()> {
    let (mut serve, base) = start_serve(&["--no-snapshot"], true).await?;
    let client = fcvm::tls_provider::client_builder()
        .build()
        .expect("http client");

    let id = create(&client, &base).await?;
    let state = state_of(&id).await?;
    assert_eq!(state.health_status, HealthStatus::Healthy);
    assert_eq!(state.config.process_type, Some(ProcessType::Vm));
    assert_eq!(state.config.snapshot_name, None);
    let out = run_command(&client, &base, &id, "echo cold-ok").await?;
    assert_eq!(out.trim(), "cold-ok");
    destroy(&client, &base, &id).await?;

    common::kill_process(serve.id().context("serve pid")?).await;
    let _ = serve.wait().await;
    Ok(())
}

/// A SIGKILLed server cannot stop its sandboxes, so the kernel has to: every child is armed
/// with a parent-death signal, and the VM processes under it carry their own. One sandbox is
/// healthy and one is still being created when the server dies; nothing under either of them
/// may survive.
#[tokio::test(flavor = "multi_thread")]
async fn sigkill_of_serve_ends_its_sandboxes() -> Result<()> {
    let (mut serve, base) = start_serve(&[], false).await?;
    let serve_pid = serve.id().context("serve pid")?;
    let client = fcvm::tls_provider::client_builder()
        .build()
        .expect("http client");

    create(&client, &base).await?;
    let pending = {
        let (client, base) = (client.clone(), base.clone());
        tokio::spawn(async move { create(&client, &base).await })
    };
    // Kill the server as soon as the second sandbox's process exists, while its create is
    // still pending.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut children = Vec::new();
    // The healthy sandbox, the pending one and the server's network pool, which it runs only
    // where sandboxes restore from snapshots.
    let no_snapshot = std::env::var_os("FCVM_NO_SNAPSHOT").is_some_and(|v| !v.is_empty());
    let expected = if no_snapshot { 2 } else { 3 };
    while Instant::now() < deadline {
        children = common::children_of(serve_pid);
        if children.len() >= expected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    anyhow::ensure!(
        children.len() >= expected,
        "the second create never started a process"
    );
    let tree = descendants(serve_pid);
    anyhow::ensure!(
        tree.len() > children.len(),
        "the healthy sandbox has no VM processes under it: {tree:?}"
    );

    serve.start_kill()?;
    let _ = serve.wait().await;
    let _ = pending.await;

    let survivors = wait_gone(&tree, Duration::from_secs(60)).await;
    assert!(
        survivors.is_empty(),
        "processes under the SIGKILLed server outlived it: {survivors:?}"
    );
    Ok(())
}
