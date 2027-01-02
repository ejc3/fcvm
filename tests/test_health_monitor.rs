use fcvm::health::spawn_health_monitor_with_state_dir;
use fcvm::network::NetworkConfig;
use fcvm::paths;
use fcvm::state::{HealthStatus, ProcessType, StateManager, VmConfig, VmState, VmStatus};
use jiff::Timestamp;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::time::{sleep, Duration};

/// Counter for generating unique test IDs
static TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Create a unique temp directory for this test instance
fn create_unique_test_dir() -> std::path::PathBuf {
    let id = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
    let pid = std::process::id();
    let temp_dir = tempfile::tempdir().expect("create temp base dir");
    let path = temp_dir.keep();
    // Rename to include unique suffix for debugging
    let unique_path = std::path::PathBuf::from(format!("/tmp/fcvm-test-health-{}-{}", pid, id));
    let _ = std::fs::remove_dir_all(&unique_path);
    std::fs::rename(&path, &unique_path).unwrap_or_else(|_| {
        // If rename fails, just use original path
        std::fs::create_dir_all(&unique_path).ok();
    });
    unique_path
}

/// The state of a running VM with an HTTP health check on `health_check_url`.
fn vm_state(vm_id: &str, pid: u32, network: NetworkConfig, health_check_url: &str) -> VmState {
    let now = Timestamp::now();
    VmState {
        schema_version: 1,
        vm_id: vm_id.to_string(),
        name: Some("health-test".to_string()),
        status: VmStatus::Running,
        health_status: HealthStatus::Unknown,
        exit_code: None,
        pid: Some(pid),
        pid_start_time: None,
        lifecycle_ready: false,
        restore_acknowledged: false,
        holder_pid: None,
        netpool: None,
        confinement: None,
        vsock_epoch: 0,
        network_gate_closed: false,
        boundary_token: None,
        created_at: now,
        last_updated: now,
        config: VmConfig {
            vm_runtime_dir: None,
            vm_disk_dir: None,
            image: "test:latest".to_string(),
            vcpu: 1,
            memory_mib: 256,
            network,
            volumes: vec![],
            extra_disks: vec![],
            pmem_devices: vec![],
            nfs_shares: vec![],
            health_check_url: Some(health_check_url.to_string()),
            snapshot_name: None,
            snapshot_generation: None,
            overlay_base: None,
            process_type: Some(ProcessType::Vm),
            serve_pid: None,
            uffd_mode: None,
            original_vsock_vm_id: None,
            vsock_socket_path: None,
            source_vsock_socket_path: None,
            port_mappings: vec![],
            published_guest_ports: None,
            forward_localhost: vec![],
            host_loopback_ports: None,
            network_mode: Default::default(),
            ipv6_prefix: None,
            kernel_profile: None,
            image_mode: None,
            image_disk_path: None,
            image_disk_identity: None,
            image_disk_pmem: false,
            tty: false,
            interactive: false,
            labels: std::collections::HashMap::new(),
            hugepages: false,
            host_thp: false,
            portable_volumes: false,
            user: None,
            username: None,
            health_check_timeout: 5,
            restore_hook: None,
            guest_thp: None,
            guest_thp_restore: false,
            clock_hold_restore: false,
            dns_override: None,
            hypervisor: Default::default(),
            firecracker_bin: None,
            balloon_mib: None,
            balloon_free_page_reporting: false,
            drive_queues: None,
            gpus: Vec::new(),
            container_start_version: None,
            guest_protocols: None,
            guest: Default::default(),
            firmware: None,
            health_port: None,
            rdp_socket: None,
        },
    }
}

#[tokio::test]
async fn test_health_monitor_behaviors() {
    // Create unique temp directory for this test instance
    let base_dir = create_unique_test_dir();

    // Initialize paths module with test directory (required for path lookups)
    // OnceLock::set() is idempotent - safe to call multiple times
    paths::init_with_paths(&base_dir, &base_dir);

    // Use the shared base dir so the monitor and test agree on where state lives.
    let manager = StateManager::new(base_dir.join("state"));
    manager.init().await.unwrap();

    // Create a VM state without a real process: the PID is above /proc/sys/kernel/pid_max.
    let state = vm_state(
        "health-test-vm",
        4194305,
        NetworkConfig {
            tap_device: "tap-test".to_string(),
            tap_fd: None,
            guest_mac: "02:00:00:00:00:01".to_string(),
            guest_ip: Some("192.168.1.100".to_string()),
            host_ip: Some("192.168.1.1".to_string()),
            guest_gateway_ip: None,
            host_veth: Some("veth-test".to_string()),
            loopback_ip: None,
            dns_server: None,
            guest_ipv6: None,
            host_ipv6: None,
            guest_ipv6_local_only: false,
            dns_search: None,
            http_proxy: None,
            https_proxy: None,
            namespace_name: None,
            guest_mtu: None,
            gateway_through_egress_proxy: None,
            guest_tcp_direct: Default::default(),
            proxy: None,
        },
        "http://localhost/health",
    );

    // Save initial state
    manager.save_state(&state).await.unwrap();

    // Run a single health check iteration
    let status = fcvm::health::run_health_check_once(
        "health-test-vm",
        Some(4194305),
        base_dir.join("state"),
    )
    .await
    .expect("health check should complete");

    // Since PID doesn't exist, health should be Unreachable (not Unknown)
    // The health monitor should have detected the missing PID
    let updated_state = manager.load_state("health-test-vm").await.unwrap();
    assert_ne!(updated_state.health_status, HealthStatus::Unknown);
    assert_eq!(updated_state.health_status, HealthStatus::Unreachable);
    assert_eq!(status, HealthStatus::Unreachable);

    // Test that health monitor can be properly cancelled
    let handle = spawn_health_monitor_with_state_dir(
        "cancel-test".to_string(),
        None,
        base_dir.join("state"),
    );

    // Cancel immediately
    handle.abort();

    // Should complete with cancellation error
    let result = handle.await;
    assert!(result.is_err());
    assert!(result.unwrap_err().is_cancelled());

    // Test that multiple health monitors can run independently
    let handles = vec![
        spawn_health_monitor_with_state_dir("vm-1".to_string(), Some(1001), base_dir.join("state")),
        spawn_health_monitor_with_state_dir("vm-2".to_string(), Some(1002), base_dir.join("state")),
        spawn_health_monitor_with_state_dir("vm-3".to_string(), Some(1003), base_dir.join("state")),
    ];

    // Let them run briefly
    sleep(Duration::from_millis(100)).await;

    // Cancel all monitors
    for handle in handles {
        handle.abort();
        let _ = handle.await; // Ignore cancellation errors
    }

    // Test passes if no panic occurred
}

/// Without an HTTP health check, a VM is healthy once fc-agent has reported the container
/// running, which the status listener records in the VM's container-ready file. The check
/// reads that file; it does not run `fcvm exec ... podman inspect` in the guest (#1161).
///
/// The VM here is the test process itself, so no exec into it can answer: a check that
/// still asked podman reads Unknown.
#[tokio::test]
async fn a_container_start_notification_makes_the_vm_healthy_without_asking_podman() {
    let base_dir = create_unique_test_dir();
    paths::init_with_paths(&base_dir, &base_dir);
    let manager = StateManager::new(base_dir.join("state"));
    manager.init().await.unwrap();

    let vm_id = "start-notified-vm";
    let mut state = vm_state(
        vm_id,
        std::process::id(),
        NetworkConfig::default(),
        "unused",
    );
    state.config.health_check_url = None;
    // What a start of this build records: the directory the status listener writes into.
    let runtime_dir = base_dir.join("runtime").join(vm_id);
    state.config.vm_runtime_dir = Some(runtime_dir.clone());
    manager.save_state(&state).await.unwrap();
    std::fs::create_dir_all(&runtime_dir).unwrap();

    let check = || {
        fcvm::health::run_health_check_once(vm_id, Some(std::process::id()), base_dir.join("state"))
    };
    assert_eq!(
        check().await.unwrap(),
        HealthStatus::Unknown,
        "healthy before the container was reported running"
    );

    // What the status listener writes for fc-agent's "ready".
    std::fs::write(runtime_dir.join("container-ready"), "ready\n").unwrap();
    assert_eq!(check().await.unwrap(), HealthStatus::Healthy);
    assert_eq!(
        manager.load_state(vm_id).await.unwrap().health_status,
        HealthStatus::Healthy
    );

    // A container that exited is stopped, whatever the start said.
    std::fs::write(runtime_dir.join("container-exit"), "3\n").unwrap();
    assert_eq!(check().await.unwrap(), HealthStatus::Stopped);
}

/// A check covers the container-start notifications that came before it, so a VM found healthy
/// is not checked again at once for a notification that check already answered. A notification
/// that comes while a check runs may be news to it, and still ends the wait after it.
///
/// A restored VM is notified before its monitor starts, so every one with a health URL got a
/// second request just as its first command ran.
#[tokio::test]
async fn a_health_check_covers_the_notifications_that_came_before_it() {
    use futures_util::FutureExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let base_dir = create_unique_test_dir();
    paths::init_with_paths(&base_dir, &base_dir);
    let manager = StateManager::new(base_dir.join("state"));
    manager.init().await.unwrap();

    let server = tokio::net::TcpListener::bind("127.0.0.2:0").await.unwrap();
    let port = server.local_addr().unwrap().port();
    let state = vm_state(
        "notified-vm",
        std::process::id(),
        NetworkConfig {
            guest_ip: Some("127.0.0.2".to_string()),
            host_ip: Some("127.0.0.1".to_string()),
            host_veth: None,
            ..Default::default()
        },
        &format!("http://localhost:{port}/health"),
    );
    manager.save_state(&state).await.unwrap();

    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    started.notify_one();
    let stop = tokio_util::sync::CancellationToken::new();
    let monitor = fcvm::health::spawn_health_monitor_full(
        "notified-vm".to_string(),
        Some(std::process::id()),
        base_dir.join("state"),
        Some(stop.clone()),
        Some(started.clone()),
        None,
    );

    let hang = Duration::from_secs(120);
    let request = || async {
        let (mut stream, _) = tokio::time::timeout(hang, server.accept())
            .await
            .expect("no health check arrived")
            .unwrap();
        let _ = stream.read(&mut [0u8; 1024]).await;
        stream
    };

    // The first check is under way: the notification from before it is spent.
    let mut first = request().await;
    let left = started.notified().now_or_never();
    started.notify_one();
    let answered = std::time::Instant::now();
    first
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    drop(first);
    assert!(
        left.is_none(),
        "the notification from before the check is still queued, and would start another"
    );

    // The one sent during the check starts the next, long before the 10 s a healthy VM waits.
    drop(request().await);
    assert!(
        answered.elapsed() < Duration::from_secs(9),
        "a notification sent during a check was lost"
    );
    stop.cancel();
    monitor.await.unwrap();
}

/// A VM without a health check URL is healthy at its container's start notification. Only a
/// caller that snapshots it at that moment has podman asked in the guest first.
///
/// `fcvm serve`'s recording clone is told of its first Healthy as well. It used to ask, and
/// the exec wrote 10 MiB into the write set every later clone was given. The guest here
/// answers no exec, so a monitor that asks never says healthy.
#[tokio::test]
async fn only_a_snapshot_at_first_healthy_asks_podman_in_the_guest() {
    let base_dir = create_unique_test_dir();
    paths::init_with_paths(&base_dir, &base_dir);
    let manager = StateManager::new(base_dir.join("state"));
    manager.init().await.unwrap();
    let mut told = Vec::new();
    for confirm_running in [true, false] {
        let vm_id = format!("first-healthy-{confirm_running}");
        let runtime_dir = base_dir.join("vm-disks").join(&vm_id);
        let mut state = vm_state(&vm_id, std::process::id(), NetworkConfig::default(), "");
        state.config.health_check_url = None;
        state.config.vm_runtime_dir = Some(runtime_dir.clone());
        manager.save_state(&state).await.unwrap();
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::write(runtime_dir.join("container-ready"), "ready\n").unwrap();

        let (signal, first) = tokio::sync::oneshot::channel();
        let stop = tokio_util::sync::CancellationToken::new();
        let monitor = fcvm::health::spawn_health_monitor_full(
            vm_id,
            Some(std::process::id()),
            base_dir.join("state"),
            Some(stop.clone()),
            None,
            Some(fcvm::health::FirstHealthy {
                signal,
                confirm_running,
            }),
        );
        told.push((first, stop, monitor));
    }
    let (first, _, _) = &mut told[1];
    let ack = tokio::time::timeout(Duration::from_secs(120), first)
        .await
        .expect("a monitor that takes no snapshot waited for podman in the guest")
        .unwrap();
    ack.send(()).unwrap();
    assert!(
        told[0].0.try_recv().is_err(),
        "a snapshot would be taken of a container nobody confirmed running"
    );
    for (_, stop, monitor) in told {
        stop.cancel();
        monitor.await.unwrap();
    }
}

/// Answer every request on `listener` with `status`, counting them in `hits`.
fn answer_with(
    listener: tokio::net::TcpListener,
    status: &'static str,
    hits: std::sync::Arc<AtomicUsize>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            hits.fetch_add(1, Ordering::SeqCst);
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request).await;
            let reply =
                format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = stream.write_all(reply.as_bytes()).await;
        }
    });
}

/// A bridged VM's HTTP health check goes to the VM's own veth address (#948).
///
/// Every VM restored from one snapshot has the snapshot's guest address, and the host's
/// route to that address belongs to whichever of them set up last. A probe aimed at the
/// guest address therefore reaches a sibling, or nothing. A restored VM's own address is
/// the peer of the host end of its veth /30 (`bridged::host_reachable_ip`).
///
/// Loopback stands in for both, because all of 127/8 is local and binds with no setup. The
/// host end is 127.0.0.1, so the VM's own address is 127.0.0.2 and answers 200. 127.0.0.3
/// plays the shared guest address and answers 503.
#[tokio::test]
async fn bridged_health_check_goes_to_the_vms_own_veth_address() {
    let base_dir = create_unique_test_dir();
    paths::init_with_paths(&base_dir, &base_dir);
    let manager = StateManager::new(base_dir.join("state"));
    manager.init().await.unwrap();

    // The same port has to be free on both addresses.
    let (own, shared, port) = {
        let mut attempt = 0;
        loop {
            let own = tokio::net::TcpListener::bind("127.0.0.2:0")
                .await
                .expect("binding the VM's own address");
            let port = own.local_addr().unwrap().port();
            match tokio::net::TcpListener::bind(("127.0.0.3", port)).await {
                Ok(shared) => break (own, shared, port),
                Err(e) => {
                    attempt += 1;
                    assert!(attempt < 20, "no port free on both addresses: {e}");
                }
            }
        }
    };
    let own_hits = std::sync::Arc::new(AtomicUsize::new(0));
    let shared_hits = std::sync::Arc::new(AtomicUsize::new(0));
    answer_with(own, "200 OK", own_hits.clone());
    answer_with(shared, "503 Service Unavailable", shared_hits.clone());

    let state = vm_state(
        "own-address-vm",
        std::process::id(),
        NetworkConfig {
            guest_ip: Some("127.0.0.3".to_string()),
            host_ip: Some("127.0.0.1".to_string()),
            // No device to bind to: loopback has no veth.
            host_veth: None,
            ..Default::default()
        },
        &format!("http://localhost:{port}/health"),
    );
    manager.save_state(&state).await.unwrap();

    let status = fcvm::health::run_health_check_once(
        "own-address-vm",
        Some(std::process::id()),
        base_dir.join("state"),
    )
    .await
    .expect("health check should complete");

    assert_eq!(
        shared_hits.load(Ordering::SeqCst),
        0,
        "the probe went to the guest address, which a sibling restored from the same \
         snapshot may hold"
    );
    assert_eq!(status, HealthStatus::Healthy);
    assert_eq!(own_hits.load(Ordering::SeqCst), 1);
}

/// A bridged VM whose state names no probe target reads unhealthy, and the monitor writes
/// that down.
///
/// The bridged probe derives its target from `host_ip` (`bridged::host_reachable_ip`). A
/// state where that is missing or unparsable has nothing to probe, which is a failed health
/// check like any other. The status an earlier check persisted must not outlive it.
#[tokio::test]
async fn a_bridged_vm_with_no_probe_target_is_persisted_unhealthy() {
    let base_dir = create_unique_test_dir();
    paths::init_with_paths(&base_dir, &base_dir);
    let manager = StateManager::new(base_dir.join("state"));
    manager.init().await.unwrap();

    for (vm_id, host_ip) in [
        ("no-host-address-vm", None),
        ("bad-host-address-vm", Some("not-an-address")),
    ] {
        let mut state = vm_state(
            vm_id,
            std::process::id(),
            NetworkConfig {
                guest_ip: Some("127.0.0.3".to_string()),
                host_ip: host_ip.map(str::to_string),
                host_veth: None,
                ..Default::default()
            },
            "http://localhost/health",
        );
        // What a passing check left in the state file earlier.
        state.health_status = HealthStatus::Healthy;
        manager.save_state(&state).await.unwrap();

        let monitor = spawn_health_monitor_with_state_dir(
            vm_id.to_string(),
            Some(std::process::id()),
            base_dir.join("state"),
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let persisted = loop {
            let status = manager.load_state(vm_id).await.unwrap().health_status;
            if status != HealthStatus::Healthy || std::time::Instant::now() >= deadline {
                break status;
            }
            sleep(Duration::from_millis(50)).await;
        };
        monitor.abort();
        let _ = monitor.await;

        assert_eq!(
            persisted,
            HealthStatus::Unhealthy,
            "host_ip {host_ip:?}: the monitor left the earlier status in the state file"
        );
    }
}

/// What `test_bridged_clone_stays_healthy_after_a_sibling_takes_the_host_route` has to keep
/// doing, read from its source because only a host with bridged networking can run it.
///
/// - A VM that dies during the hold fails the test. A killed fcvm leaves its state file
///   reading healthy, and until the test reaps it the process still has a `/proc` entry, so
///   `fcvm ls` goes on reporting healthy. The child handle (`try_wait`) says it exited, and
///   an advancing `last_updated` says a monitor is still persisting checks.
/// - Cleanup goes through the child handles (`terminate_and_reap`). Once a handle is dropped
///   the child can be reaped and its PID handed out again, so a `kill_process(pid)` after
///   that has no claim on the process it signals.
#[test]
fn the_sibling_health_test_watches_the_processes_it_spawned() {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/test_snapshot_clone.rs");
    let source = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
    let name = "async fn test_bridged_clone_stays_healthy_after_a_sibling_takes_the_host_route(";
    let start = source
        .find(name)
        .unwrap_or_else(|| panic!("{} has no `{name}`", path.display()));
    let end = start
        + source[start..]
            .find("\n}\n")
            .expect("the test function never ends");
    let body = &source[start..end];

    let missing: Vec<&str> = ["try_wait()", "last_updated", "terminate_and_reap("]
        .into_iter()
        .filter(|needed| !body.contains(needed))
        .collect();
    assert!(
        missing.is_empty(),
        "the test no longer uses {missing:?}, so a VM that died during the hold, or a monitor \
         that stopped probing, would pass it"
    );
    assert!(
        !body.contains("kill_process("),
        "the test signals a bare PID after dropping the child handle that pinned it"
    );
}
