//! Clone benchmarks measuring snapshot restore and execution latency.
//!
//! Measures clone startup time with both exec and HTTP workloads.
//! Uses rootless networking only (bridged has dnsmasq timing issues under load).
//!
//! Run with: cargo bench --bench clone
//! Or: make bench-clone

use criterion::{criterion_group, criterion_main, Criterion};
use serde::Deserialize;
use std::fs::File;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const TEST_IMAGE: &str = "public.ecr.aws/nginx/nginx:alpine";

/// VM state from fcvm ls --json
#[derive(Deserialize)]
struct VmLsEntry {
    health_status: String,
    config: VmConfigEntry,
}

#[derive(Deserialize)]
struct VmConfigEntry {
    network: NetworkConfigEntry,
}

#[derive(Deserialize)]
struct NetworkConfigEntry {
    loopback_ip: Option<String>,
}

/// Find the fcvm binary
fn find_fcvm_binary() -> PathBuf {
    let candidates = [
        "./target/release/fcvm",
        "./target/debug/fcvm",
        "/usr/local/bin/fcvm",
    ];
    for path in candidates {
        let p = PathBuf::from(path);
        if p.exists() {
            return p;
        }
    }
    panic!("fcvm binary not found - run: cargo build --release");
}

/// Snapshot/clone fixture - baseline VM + serve process
struct CloneFixture {
    baseline_child: Child,
    serve_child: Child,
    serve_pid: u32,
}

impl CloneFixture {
    /// Create a baseline VM, snapshot it, and start serve process
    fn setup(name: &str, network: &str, extra_baseline_args: &[&str]) -> Self {
        let fcvm = find_fcvm_binary();
        let snapshot_name = format!("bench-snap-{}", name);
        let baseline_name = format!("bench-baseline-{}", name);

        // Start baseline VM
        eprintln!("  Starting baseline VM...");
        let log_path = format!("/tmp/fcvm-bench-{}.log", baseline_name);
        let log_file =
            File::create(&log_path).unwrap_or_else(|e| panic!("create {}: {}", log_path, e));
        let log_err = log_file.try_clone().expect("clone log file");
        let mut args = vec![
            "podman",
            "run",
            "--name",
            &baseline_name,
            "--network",
            network,
        ];
        args.extend_from_slice(extra_baseline_args);
        args.push(TEST_IMAGE);
        let baseline_child = Command::new(&fcvm)
            .args(&args)
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_err))
            .spawn()
            .expect("failed to spawn baseline VM");

        let baseline_pid = baseline_child.id();

        // Wait for healthy
        let start = Instant::now();
        let timeout = Duration::from_secs(180);
        loop {
            if start.elapsed() > timeout {
                if let Ok(logs) = std::fs::read_to_string(&log_path) {
                    let tail: Vec<&str> = logs.lines().rev().take(50).collect();
                    eprintln!("=== Last 50 lines of {} ===", log_path);
                    for line in tail.into_iter().rev() {
                        eprintln!("{}", line);
                    }
                }
                panic!("Baseline VM failed to become healthy");
            }
            let output = Command::new(&fcvm)
                .args(["ls", "--json", "--pid", &baseline_pid.to_string()])
                .output()
                .expect("failed to run fcvm ls");

            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout);
                if let Ok(vms) = serde_json::from_str::<Vec<VmLsEntry>>(&stdout) {
                    if vms
                        .first()
                        .map(|v| v.health_status == "healthy")
                        .unwrap_or(false)
                    {
                        eprintln!(
                            "  Baseline healthy after {:.1}s",
                            start.elapsed().as_secs_f64()
                        );
                        break;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }

        // Create snapshot
        eprintln!("  Creating snapshot...");
        let output = Command::new(&fcvm)
            .args([
                "snapshot",
                "create",
                "--pid",
                &baseline_pid.to_string(),
                "--tag",
                &snapshot_name,
            ])
            .output()
            .expect("failed to create snapshot");

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            panic!("Snapshot creation failed: {}", stderr);
        }

        // Start serve process
        eprintln!("  Starting serve process...");
        let serve_log_path = format!("/tmp/fcvm-bench-serve-{}.log", name);
        let serve_log = File::create(&serve_log_path)
            .unwrap_or_else(|e| panic!("create {}: {}", serve_log_path, e));
        let serve_log_err = serve_log.try_clone().expect("clone log file");
        let serve_child = Command::new(&fcvm)
            .args(["snapshot", "serve", &snapshot_name])
            .stdout(Stdio::from(serve_log))
            .stderr(Stdio::from(serve_log_err))
            .spawn()
            .expect("failed to spawn serve process");

        let serve_pid = serve_child.id();

        // Wait for serve socket.
        //
        // Derive it with the server's OWN function. The socket carries
        // `(pid, pid_start_time)` so two servers can never collide, and a hand-formatted
        // `uffd-{snap}-{pid}.sock` waits 30s for a file that is never created. This bench
        // and benches/exec.rs both drifted exactly that way.
        let serve_start_time = {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                if let Some(t) = fcvm::utils::process_start_time(serve_pid) {
                    break t;
                }
                assert!(
                    Instant::now() < deadline,
                    "serve process {serve_pid} never appeared in /proc"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        let socket_path = fcvm::uffd::UffdServer::socket_path_for(
            std::path::Path::new("/mnt/fcvm-btrfs"),
            &snapshot_name,
            serve_pid,
            serve_start_time,
        )
        .display()
        .to_string();
        let start = Instant::now();
        loop {
            if start.elapsed() > Duration::from_secs(30) {
                panic!("Serve socket never appeared: {}", socket_path);
            }
            // The serve binds its socket before it saves its state, and `snapshot run`
            // finds the serve through the state, so both must exist.
            if std::path::Path::new(&socket_path).exists()
                && tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("a runtime for the state lookup")
                    .block_on(
                        fcvm::state::StateManager::new(fcvm::paths::state_dir())
                            .load_state_by_pid(serve_pid),
                    )
                    .is_ok()
            {
                eprintln!("  Serve ready (PID: {})", serve_pid);
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }

        Self {
            baseline_child,
            serve_child,
            serve_pid,
        }
    }

    /// Run a clone with --exec and measure total time
    fn clone_exec(&self, cmd: &str) -> Duration {
        let fcvm = find_fcvm_binary();
        let start = Instant::now();

        let output = Command::new(&fcvm)
            .args([
                "snapshot",
                "run",
                "--pid",
                &self.serve_pid.to_string(),
                "--exec",
                cmd,
            ])
            .output()
            .expect("failed to run snapshot run --exec");

        let elapsed = start.elapsed();

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            panic!("clone exec failed: {}", stderr);
        }

        elapsed
    }

    /// Spawn a clone, wait for healthy, hit nginx via HTTP, kill clone
    fn clone_http(&self) -> Duration {
        let fcvm = find_fcvm_binary();
        let start = Instant::now();

        // Spawn clone (without --exec so it stays running)
        // Port mappings are inherited from the baseline VM's snapshot metadata
        let health_port = 8080;
        let clone_log_path = "/tmp/fcvm-bench-clone-http.log".to_string();
        let clone_log = File::create(&clone_log_path)
            .unwrap_or_else(|e| panic!("create {}: {}", clone_log_path, e));
        let clone_log_err = clone_log.try_clone().expect("clone log file");
        let mut child = Command::new(&fcvm)
            .args(["snapshot", "run", "--pid", &self.serve_pid.to_string()])
            .stdout(Stdio::from(clone_log))
            .stderr(Stdio::from(clone_log_err))
            .spawn()
            .expect("failed to spawn clone");

        let clone_pid = child.id();

        // Poll for healthy and get loopback IP
        let loopback_ip = loop {
            if start.elapsed() > Duration::from_secs(30) {
                let _ = Command::new("kill")
                    .args(["-9", &clone_pid.to_string()])
                    .output();
                panic!("clone failed to become healthy within 30s");
            }

            let output = Command::new(&fcvm)
                .args(["ls", "--json", "--pid", &clone_pid.to_string()])
                .output()
                .expect("failed to run fcvm ls");

            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout);
                if let Ok(vms) = serde_json::from_str::<Vec<VmLsEntry>>(&stdout) {
                    if let Some(vm) = vms.first() {
                        if vm.health_status == "healthy" {
                            let ip = vm
                                .config
                                .network
                                .loopback_ip
                                .clone()
                                .expect("no loopback_ip for healthy clone");
                            break ip;
                        }
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        };

        // Make one HTTP request to nginx via the loopback port forward (pasta).
        // The baseline ran with --health-check, so the snapshot holds a listening
        // nginx and this clone inherited the check: it read healthy only after
        // nginx answered, and the first request must succeed.
        let addr = format!("{}:{}", loopback_ip, health_port);
        let request = "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";

        let mut last_response = String::new();
        if let Ok(mut stream) = TcpStream::connect(&addr) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

            if stream.write_all(request.as_bytes()).is_ok() {
                let mut response = Vec::new();
                let _ = stream.read_to_end(&mut response);
                last_response = String::from_utf8_lossy(&response).to_string();
            }
        }

        if !last_response.contains("200 OK") {
            let clone_log = std::fs::read_to_string(&clone_log_path).unwrap_or_default();

            let ss_check = Command::new("ss")
                .args(["-tlnp", "src", &loopback_ip])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
                .unwrap_or_default();

            let connect_err = TcpStream::connect_timeout(
                &format!("{}:{}", loopback_ip, health_port).parse().unwrap(),
                Duration::from_secs(2),
            )
            .err()
            .map(|e| format!("{}", e))
            .unwrap_or_else(|| "connect succeeded".to_string());

            let log_tail: String = clone_log
                .lines()
                .rev()
                .take(30)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("\n");

            panic!(
                "clone HTTP request failed\n\
                 addr: {}:{}\n\
                 last_response: {} bytes\n\
                 clone_pid: {}\n\
                 connect_err: {}\n\
                 \n=== listening sockets on {} ===\n{}\
                 \n=== clone log (last 30 lines) ===\n{}",
                loopback_ip,
                health_port,
                last_response.len(),
                clone_pid,
                connect_err,
                loopback_ip,
                ss_check,
                log_tail,
            );
        }

        // Kill the clone
        let _ = Command::new("kill")
            .args(["-TERM", &clone_pid.to_string()])
            .output();

        // Wait for child to exit
        let kill_start = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {
                    if kill_start.elapsed() > Duration::from_secs(5) {
                        let _ = Command::new("kill")
                            .args(["-9", &clone_pid.to_string()])
                            .output();
                        let _ = child.wait();
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => break,
            }
        }

        start.elapsed()
    }

    fn kill(&mut self) {
        // Gracefully kill both processes (SIGTERM first, then SIGKILL)
        // Kill serve first (it will cascade to clones)
        fcvm::utils::graceful_kill(self.serve_pid, 2000);
        fcvm::utils::graceful_kill(self.baseline_child.id(), 2000);
        // Wait to reap and avoid zombies
        let _ = self.serve_child.wait();
        let _ = self.baseline_child.wait();
    }
}

impl Drop for CloneFixture {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Benchmark clone exec latency: spawn clone + exec + cleanup
/// Uses rootless networking only (bridged has dnsmasq binding issues under load)
fn bench_clone_exec(c: &mut Criterion) {
    eprintln!("\n=== Setting up snapshot for clone exec benchmarks ===");

    // Only test rootless - bridged clones have dnsmasq binding issues under rapid iteration
    let fixture = CloneFixture::setup("clone2-exec", "rootless", &[]);

    let mut group = c.benchmark_group("clone");
    group.sample_size(10);
    group.measurement_time(Duration::from_secs(30));

    // Clone + exec + cleanup
    group.bench_function("exec/echo", |b| {
        b.iter_custom(|iters| {
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                total += fixture.clone_exec("echo hello");
            }
            total
        })
    });

    group.finish();
    eprintln!("\n=== Cleaning up clone exec fixtures ===");
}

/// Benchmark clone HTTP latency: spawn clone + wait healthy + HTTP request + cleanup
/// Measures raw network latency without exec overhead
fn bench_clone_http(c: &mut Criterion) {
    eprintln!("\n=== Setting up snapshot for clone HTTP benchmarks ===");

    // Port mappings are baked into the snapshot from the baseline VM. Without the
    // health check "healthy" means only that the container is running, so a snapshot
    // taken then can hold nginx still inside its entrypoint, and every clone of it
    // resets the first request until nginx binds its port (#943).
    let fixture = CloneFixture::setup(
        "clone2-http",
        "rootless",
        &[
            "--publish",
            "8080:80",
            "--health-check",
            "http://localhost:80",
        ],
    );

    let mut group = c.benchmark_group("clone");
    group.sample_size(10);
    group.measurement_time(Duration::from_secs(30));

    // Clone + wait healthy + HTTP GET + cleanup
    group.bench_function("http/nginx", |b| {
        b.iter_custom(|iters| {
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                total += fixture.clone_http();
            }
            total
        })
    });

    group.finish();
    eprintln!("\n=== Cleaning up clone HTTP fixtures ===");
}

criterion_group!(benches, bench_clone_exec, bench_clone_http);
criterion_main!(benches);
