// Common test utilities for fcvm integration tests
#![allow(dead_code)]

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

mod podman_store;
#[allow(unused_imports)]
pub use podman_store::{
    podman_build, podman_build_blocking, podman_remove, podman_remove_blocking,
};

/// Default test image - use AWS ECR to avoid Docker Hub rate limits
// ecr-public.aws.com is dual-stack (has AAAA records), unlike public.ecr.aws (IPv4-only).
// This enables routed mode VMs to pull images over native IPv6 without MASQUERADE.
pub const TEST_IMAGE: &str = "ecr-public.aws.com/nginx/nginx:alpine";

/// Alpine test image - use AWS ECR to avoid Docker Hub rate limits
pub const ALPINE_IMAGE: &str = "ecr-public.aws.com/docker/library/alpine:latest";

/// The words that start a busybox `wget`, run in a guest or its container, whose request
/// must reach its target directly. fcvm hands the guest the host's proxy variables
/// (README, "auto-forwards `http_proxy`/`https_proxy`"), and busybox wget sends every
/// request to `http_proxy` and ignores `no_proxy`. So on a host that exports a proxy, a
/// fetch of a test server or of the guest's own loopback goes to that proxy, which cannot
/// reach it. `-Y off` keeps the request direct. `http_proxy` names a port nothing listens
/// on, so a fetch that does use a proxy fails on every host, not only on one that exports
/// a proxy.
pub const DIRECT_WGET: [&str; 5] = ["env", "http_proxy=http://127.0.0.1:9/", "wget", "-Y", "off"];

/// [`DIRECT_WGET`] followed by `args`.
/// A data directory for one test, `<base>/<tag><6 hex>`, short enough that a VM's deepest
/// socket fits `sockaddr_un` when the runtime directory is in the data directory's own place
/// (`<dir>/run/boot-<16>`, `fcvm::paths::check_socket_path_budget_under`, which a launch
/// also runs). Checked here, so a fixture too deep for a lane's base (the container lane's is
/// the longest) fails with that message rather than as a launch refused partway through the
/// test.
pub fn short_data_dir(base: &std::path::Path, tag: &str) -> PathBuf {
    let dir = base.join(format!(
        "{tag}{}",
        &uuid::Uuid::new_v4().simple().to_string()[..6]
    ));
    let runtime = fcvm::runtime_dir::RuntimeDir {
        dir: dir
            .join(fcvm::runtime_dir::STORE_PLACE)
            .join("boot-0000000000000000"),
        place: fcvm::runtime_dir::Place::Store,
        followed: false,
    };
    if let Err(error) =
        fcvm::paths::check_socket_path_budget_under(&runtime, "vm-00000000000000000000000000000000")
    {
        panic!("{error:#}");
    }
    dir
}

pub fn direct_wget<'a>(args: &[&'a str]) -> Vec<&'a str> {
    DIRECT_WGET
        .iter()
        .copied()
        .chain(args.iter().copied())
        .collect()
}

/// Standard log directory for test logs
pub const TEST_LOG_DIR: &str = "/tmp/fcvm-test-logs";

/// Test logger that writes detailed logs to a file while keeping console output clean.
///
/// Usage:
/// ```ignore
/// let logger = TestLogger::new("my_test_name");
/// logger.info("Starting test...");
/// logger.debug("Detailed info that would clutter console");
/// // At test end, logger.finish() prints the log file path
/// ```
pub struct TestLogger {
    test_name: String,
    log_path: PathBuf,
    file: Arc<Mutex<std::fs::File>>,
    start_time: std::time::Instant,
}

impl TestLogger {
    /// Create a new test logger. Logs are written to
    /// /tmp/fcvm-test-logs/{test_name}-{timestamp}-{pid}-{seq}.log. The seq
    /// counter disambiguates spawns that share a name (e.g. two name-less
    /// `snapshot create` children) within the same second and process, which
    /// would otherwise interleave into one file.
    pub fn new(test_name: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static LOG_SEQ: AtomicU64 = AtomicU64::new(0);

        // Create log directory if needed
        std::fs::create_dir_all(TEST_LOG_DIR).ok();

        // Include PID to avoid conflicts between host and container tests
        let timestamp = jiff::Timestamp::now().strftime("%Y%m%d-%H%M%S");
        let pid = std::process::id();
        let seq = LOG_SEQ.fetch_add(1, Ordering::Relaxed);
        let log_path = PathBuf::from(format!(
            "{}/{}-{}-{}-{}.log",
            TEST_LOG_DIR, test_name, timestamp, pid, seq
        ));

        // Create the file — panic immediately if directory isn't writable.
        // Silent fallbacks hide bugs (this exact failure broke CI for 2 days).
        let file = std::fs::File::create(&log_path).unwrap_or_else(|e| {
            let dir_meta = std::fs::metadata(TEST_LOG_DIR)
                .map(|m| {
                    format!(
                        "mode={:o} uid={}",
                        m.permissions().mode(),
                        std::os::unix::fs::MetadataExt::uid(&m)
                    )
                })
                .unwrap_or_else(|_| "directory does not exist".to_string());
            panic!(
                "Cannot create test log file: {}\n  path: {}\n  dir:  {} ({})\n  \
                 Fix: sudo rm -rf {} && mkdir -p {} (or: make clean-test-data)",
                e,
                log_path.display(),
                TEST_LOG_DIR,
                dir_meta,
                TEST_LOG_DIR,
                TEST_LOG_DIR
            );
        });

        // The gate scans the logs of its own lane's tests, by this list.
        if let Err(error) =
            record_for_the_gate("FCVM_CONFINE_LOG_LIST", &log_path.display().to_string())
        {
            panic!("{error:#}");
        }

        let logger = Self {
            test_name: test_name.to_string(),
            log_path,
            file: Arc::new(Mutex::new(file)),
            start_time: std::time::Instant::now(),
        };

        logger.log_raw(&format!(
            "=== Test: {} ===\nStarted: {}\n\n",
            test_name,
            jiff::Timestamp::now().strftime("%Y-%m-%d %H:%M:%S UTC")
        ));

        logger
    }

    /// Log a raw message (no prefix)
    pub fn log_raw(&self, msg: &str) {
        if let Ok(mut file) = self.file.lock() {
            writeln!(file, "{}", msg).ok();
        }
    }

    /// Log an info message with timestamp
    pub fn info(&self, msg: &str) {
        let elapsed = self.start_time.elapsed().as_secs_f64();
        self.log_raw(&format!("[{:>8.3}s] INFO  {}", elapsed, msg));
    }

    /// Log a debug message with timestamp (detailed info)
    pub fn debug(&self, msg: &str) {
        let elapsed = self.start_time.elapsed().as_secs_f64();
        self.log_raw(&format!("[{:>8.3}s] DEBUG {}", elapsed, msg));
    }

    /// Log an error message with timestamp
    pub fn error(&self, msg: &str) {
        let elapsed = self.start_time.elapsed().as_secs_f64();
        self.log_raw(&format!("[{:>8.3}s] ERROR {}", elapsed, msg));
    }

    /// Log a section header
    pub fn section(&self, name: &str) {
        let elapsed = self.start_time.elapsed().as_secs_f64();
        self.log_raw(&format!("\n[{:>8.3}s] === {} ===", elapsed, name));
    }

    /// Log command output (stdout and stderr)
    pub fn log_output(&self, label: &str, output: &std::process::Output) {
        self.debug(&format!("{} status: {}", label, output.status));
        if !output.stdout.is_empty() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            self.debug(&format!("{} stdout:\n{}", label, stdout));
        }
        if !output.stderr.is_empty() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            self.debug(&format!("{} stderr:\n{}", label, stderr));
        }
    }

    /// Get the log file path
    pub fn path(&self) -> &PathBuf {
        &self.log_path
    }

    /// Finish logging and print the log file path to console.
    /// Call this at the end of the test.
    pub fn finish(&self, success: bool) {
        let status = if success { "PASSED" } else { "FAILED" };
        let elapsed = self.start_time.elapsed();

        self.log_raw(&format!(
            "\n=== Test {} in {:.2}s ===",
            status,
            elapsed.as_secs_f64()
        ));

        // Print log path to console (visible in test output)
        eprintln!(
            "\n📋 Test log: {} ({:.2}s)",
            self.log_path.display(),
            elapsed.as_secs_f64()
        );
    }

    /// Finish with failure and print the log file path prominently
    pub fn finish_failed(&self, error: &str) {
        self.error(error);
        self.finish(false);
        // Also print error to console for immediate visibility
        eprintln!("❌ Test failed: {}", error);
    }
}

impl Clone for TestLogger {
    fn clone(&self) -> Self {
        Self {
            test_name: self.test_name.clone(),
            log_path: self.log_path.clone(),
            file: self.file.clone(),
            start_time: self.start_time,
        }
    }
}

/// Polling interval for status checks (100ms)
pub const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Resolve the same active fcvm config directory used by the test wrapper.
/// L1 runs its nested fcvm process as root, so callers mount this directory at
/// `/root/.config/fcvm` instead of letting L2 reopen a shared host config.
pub fn active_fcvm_config_dir() -> std::path::PathBuf {
    if let Some(config_dir) = std::env::var_os("FCVM_CONFIG_DIR") {
        std::path::PathBuf::from(config_dir).join("fcvm")
    } else if let Some(config_home) = std::env::var_os("XDG_CONFIG_HOME") {
        std::path::PathBuf::from(config_home).join("fcvm")
    } else if let Some(home) = std::env::var_os("HOME") {
        std::path::PathBuf::from(home).join(".config/fcvm")
    } else {
        std::path::PathBuf::from("/tmp/fcvm-config")
    }
}

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Once;
use std::time::Duration;
use tokio::time::sleep;

/// Global counter for unique test IDs
static TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Ensure config is generated once per test run
static CONFIG_INIT: Once = Once::new();

/// Ensure the fcvm config file exists.
///
/// Uses file locking to prevent race conditions when multiple test processes
/// try to generate the config simultaneously. Each process:
/// 1. Acquires an exclusive lock on /tmp/fcvm-config-gen.lock
/// 2. Checks if config already exists and is valid
/// 3. If not, generates it with `fcvm setup --generate-config --force`
/// 4. Releases lock (automatically on drop)
fn ensure_config_exists() {
    CONFIG_INIT.call_once(|| {
        let uid = unsafe { libc::getuid() };
        let lock_path = format!("/tmp/fcvm-config-gen-{}.lock", uid);
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(lock_path)
            .expect("failed to open config generation lock file");

        // Acquire exclusive lock (blocks until available)
        lock_file
            .lock()
            .expect("failed to acquire config generation lock");

        // Check if config already exists and is valid
        let config_path = std::env::var_os("FCVM_CONFIG_DIR")
            .map(PathBuf::from)
            .map(|dir| dir.join("fcvm/rootfs-config.toml"))
            .or_else(|| {
                std::env::var_os("XDG_CONFIG_HOME")
                    .map(PathBuf::from)
                    .map(|dir| dir.join("fcvm/rootfs-config.toml"))
            })
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .map(|dir| dir.join(".config/fcvm/rootfs-config.toml"))
            })
            .unwrap_or_else(|| PathBuf::from("/tmp/fcvm-config/rootfs-config.toml"));

        let needs_generation = if config_path.exists() {
            // A config generated by an older fcvm can contain familiar sections while still
            // being invalid for the current schema (for example, before [kernel] became
            // required). Deserialize the same Plan type production uses instead of checking
            // for a marker string, so tests atomically regenerate every stale schema.
            std::fs::read_to_string(&config_path)
                .ok()
                .and_then(|content| toml::from_str::<fcvm::setup::rootfs::Plan>(&content).ok())
                .is_none()
        } else {
            true
        };

        if needs_generation {
            let fcvm_path = find_fcvm_binary().expect("fcvm binary not found");
            let output = Command::new(&fcvm_path)
                .args(["setup", "--generate-config", "--force"])
                .output()
                .expect("failed to run fcvm setup --generate-config");

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                panic!("Failed to generate config: {}", stderr);
            }
            eprintln!(">>> Generated config at {}", config_path.display());
        }
        // Lock is released when lock_file is dropped
    });
}

/// Make a spawned fcvm child die when THIS test process exits, via `PR_SET_PDEATHSIG`.
///
/// A failing test (a panic, or — far more common — an `?`/`bail!` Err-return from an
/// `async fn -> Result<()>`) and even a passing test that forgets `kill_process` would
/// otherwise leave its fcvm VM running. Under nextest each test runs in its own process and
/// a retry is a fresh process, so when the test process exits the kernel SIGKILLs fcvm —
/// whose firecracker + rootless holder die via their own `PR_SET_PDEATHSIG`, and whose
/// `pasta` exits once the holder's namespace it serves is torn down — so a leaked VM cannot
/// survive into the retry and accumulate hugepages/disks/sockets/netns (#637).
///
/// This only governs process teardown: during the test fcvm runs normally, and the usual
/// `kill_process` cleanup still does the graceful shutdown on the success path. Zero blast
/// radius — it does not change what any test must hold or do.
///
/// **Every long-lived fcvm spawn must go through this** (`spawn_fcvm*` does it for you; tests
/// that build their own command call it directly). The reaping chain is per-hop: the kernel
/// only kills a child whose OWN pdeathsig is set, so one unprotected hop orphans everything
/// below it — an fcvm spawned without it survives its dead test process and keeps its
/// firecracker alive, which is how a CI runner accumulated ~490 live microVMs.
pub fn set_test_pdeathsig(cmd: &mut tokio::process::Command) {
    // SAFETY: pre_exec runs in the forked child before exec; see `pdeathsig_hook`.
    unsafe {
        cmd.pre_exec(pdeathsig_hook());
    }
}

/// `std::process::Command` flavour of [`set_test_pdeathsig`], for the tests that build their
/// fcvm command with the blocking API. Same guarantee, same hook.
pub fn set_test_pdeathsig_std(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: pre_exec runs in the forked child before exec; see `pdeathsig_hook`.
    unsafe {
        cmd.pre_exec(pdeathsig_hook());
    }
}

/// Spawn a server a test runs on the host, such as `iperf3 -s`, so that it cannot outlive the
/// test. Dropping the returned handle kills it, which covers an early `?` return and a panic.
/// [`set_test_pdeathsig`] covers a test process that dies without dropping anything.
pub fn spawn_host_server(
    mut cmd: tokio::process::Command,
) -> std::io::Result<tokio::process::Child> {
    cmd.kill_on_drop(true);
    set_test_pdeathsig(&mut cmd);
    cmd.spawn()
}

/// The `pre_exec` body shared by both flavours: set `PR_SET_PDEATHSIG(SIGKILL)`, then close
/// the fork-vs-prctl race.
///
/// Async-signal-safe: `prctl`/`getppid` only, and the parent pid is captured BEFORE the fork
/// so the closure allocates nothing.
fn pdeathsig_hook() -> impl FnMut() -> std::io::Result<()> + Send + Sync + 'static {
    let parent = std::process::id() as i32;
    move || {
        // Full varargs form (the kernel ignores args 3-5 for PR_SET_PDEATHSIG, but pass
        // them explicitly for the C varargs ABI).
        // SAFETY: prctl with a constant option and no memory effects.
        if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // If the parent (test process) already exited between fork and here, getppid() no
        // longer matches — abort the spawn rather than launch an unsupervised fcvm. Use a raw
        // OS error (no allocation in the forked child); ESRCH ("no such process") fits.
        // SAFETY: getppid has no arguments and no memory effects.
        if unsafe { libc::getppid() } != parent {
            return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
        }
        Ok(())
    }
}

/// One budget for a test's waits, under the test runner's own kill.
pub mod hang_guard;

/// The list of fcvm commands that a service which bakes VM images runs.
pub mod image_bake;

/// The guard for a helper process that a test starts for itself (a `sleep`, never fcvm):
/// `test_child::spawn_sleep`, `test_child::spawn_sleep_std`, and
/// `test_child::die_with_the_spawning_thread` for a child that the test hands to the code
/// under test. A bare `Child` is not ended when it is dropped, so a test that failed before
/// its own cleanup left the `sleep` behind, holding the lock `make` takes on the cargo
/// target directory.
///
/// This is the library's `cfg(test)` module `src/test_child.rs`, included by path so that
/// unit tests and integration tests share one implementation. Integration tests link the
/// library without its `cfg(test)` modules, so they cannot reach it any other way.
///
/// [`set_test_pdeathsig`] is not for these. It arms the fcvm processes that tests spawn.
#[path = "../../src/test_child.rs"]
pub mod test_child;

/// The library's `cfg(test)` module `src/test_ports.rs`, shared the same way: an address
/// that refuses for as long as the test holds it, and a port for a program that binds it.
#[path = "../../src/test_ports.rs"]
pub mod test_ports;

/// Check if we're running inside a container.
///
/// Containers create marker files that we can use to detect containerized environments.
fn is_in_container() -> bool {
    // Podman creates /run/.containerenv
    if std::path::Path::new("/run/.containerenv").exists() {
        return true;
    }
    // Docker creates /.dockerenv
    if std::path::Path::new("/.dockerenv").exists() {
        return true;
    }
    false
}

/// A 64 MiB ext4 image at `image` holding `files` (name, contents) in its root directory.
///
/// `mkfs.ext4 -d` writes the files into the new filesystem, so the image is never mounted on
/// the host. A host mount can be copied into another process's private mount namespace (a
/// restored clone's Firecracker, `unshare --mount`, a container) while it is up. While that
/// copy is in use, the host `umount` and the removal of the mountpoint both succeed and the
/// filesystem stays mounted with its journal flagged for recovery, and a guest given the
/// image read-only cannot mount it.
pub async fn ext4_disk_image(
    image: &std::path::Path,
    files: &[(&str, &str)],
) -> anyhow::Result<()> {
    use anyhow::Context;
    let source = tempfile::TempDir::new().context("creating the image's source directory")?;
    std::fs::set_permissions(source.path(), std::fs::Permissions::from_mode(0o755))?;
    for (name, contents) in files {
        std::fs::write(source.path().join(name), contents)
            .with_context(|| format!("writing {name} into the image's source directory"))?;
    }
    let truncate = tokio::process::Command::new("truncate")
        .args(["-s", "64M"])
        .arg(image)
        .output()
        .await
        .context("running truncate")?;
    anyhow::ensure!(
        truncate.status.success(),
        "truncate -s 64M {}: {}",
        image.display(),
        String::from_utf8_lossy(&truncate.stderr).trim()
    );
    let mkfs = tokio::process::Command::new("mkfs.ext4")
        .args(["-q", "-F", "-d"])
        .arg(source.path())
        .arg(image)
        .output()
        .await
        .context("running mkfs.ext4")?;
    anyhow::ensure!(
        mkfs.status.success(),
        "mkfs.ext4 -d {} {}: {}",
        source.path().display(),
        image.display(),
        String::from_utf8_lossy(&mkfs.stderr).trim()
    );
    Ok(())
}

/// The Firecracker process that fcvm process `fcvm_pid` has started, if it has one now.
pub fn firecracker_child_of(fcvm_pid: u32) -> Option<u32> {
    firecracker_children(fcvm_pid).into_iter().next()
}

/// Every process's PID and its parent's, from `/proc/<pid>/stat`. A process that exits
/// during the scan is left out.
fn parent_pids() -> Vec<(u32, u32)> {
    std::fs::read_dir("/proc")
        .expect("reading /proc")
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|pid| {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            // The command name can hold spaces and parentheses; the fields after the
            // last ')' are the state, then the parent's PID.
            let (_, rest) = stat.rsplit_once(')')?;
            Some((pid, rest.split_whitespace().nth(1)?.parse().ok()?))
        })
        .collect()
}

/// The processes whose parent is `parent`, found by the parent PID in each process's
/// `/proc/<pid>/stat`. Tests never read `/proc/<pid>/task/<tid>/children`: a kernel built
/// without `CONFIG_PROC_CHILDREN` has no such file, and a test that took its absence for
/// "no children" failed for that alone (#2605). `no_test_reads_the_proc_children_file`
/// (tests/test_proc_children.rs) holds every test to this.
pub fn children_of(parent: u32) -> Vec<u32> {
    parent_pids()
        .into_iter()
        .filter(|&(_, ppid)| ppid == parent)
        .map(|(pid, _)| pid)
        .collect()
}

/// Every process below `pid` (not `pid` itself), from one scan of `/proc`.
pub fn descendants_of(pid: u32) -> Vec<u32> {
    let all = parent_pids();
    let mut found = Vec::new();
    let mut queue = vec![pid];
    while let Some(parent) = queue.pop() {
        for &(child, ppid) in &all {
            if ppid == parent {
                found.push(child);
                queue.push(child);
            }
        }
    }
    found
}

/// The NUMA policy of process `pid`'s largest mapping (`/proc/<pid>/numa_maps`) and the file
/// the mapping is of (empty for anonymous memory). A running Firecracker's largest mapping is
/// its guest memory. `None` when the process is gone or its mappings changed between the
/// two reads.
pub fn largest_mapping_numa_policy(pid: u32) -> Option<(String, String)> {
    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).ok()?;
    let (start, _, file) = maps
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let (lo, hi) = fields.next()?.split_once('-')?;
            let (lo, hi) = (
                u64::from_str_radix(lo, 16).ok()?,
                u64::from_str_radix(hi, 16).ok()?,
            );
            // perms, offset, device, inode, then the path when there is one.
            let file = fields.nth(4).unwrap_or_default().to_string();
            Some((lo, hi - lo, file))
        })
        .max_by_key(|&(_, len, _)| len)?;
    let numa_maps = std::fs::read_to_string(format!("/proc/{pid}/numa_maps")).ok()?;
    let policy = numa_maps
        .lines()
        .find(|line| line.starts_with(&format!("{start:x} ")))?
        .split_whitespace()
        .nth(1)?
        .to_string();
    Some((policy, file))
}

/// Generate unique names for snapshot/clone tests.
///
/// Returns (baseline_name, clone_name, snapshot_name, serve_name) with unique suffixes.
/// Uses process ID and atomic counter to ensure uniqueness across parallel tests.
///
/// # Arguments
/// * `prefix` - Base name for the test (e.g., "portfwd", "internet")
///
/// # Returns
/// Tuple of (baseline, clone, snapshot, serve) names
pub fn unique_names(prefix: &str) -> (String, String, String, String) {
    let id = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
    let pid = std::process::id();
    let suffix = format!("{}-{}", pid, id);

    (
        format!("{}-base-{}", prefix, suffix),
        format!("{}-clone-{}", prefix, suffix),
        format!("{}-snap-{}", prefix, suffix),
        format!("{}-serve-{}", prefix, suffix),
    )
}

/// Fixture for managing a VM with FUSE volume for testing
pub struct VmFixture {
    pub child: tokio::process::Child,
    pub pid: u32,
    pub vm_name: String,
    pub host_dir: PathBuf,
    pub mount_dir: PathBuf,
}

impl VmFixture {
    /// Create a new VM with a FUSE volume mounted
    pub async fn new(test_name: &str) -> anyhow::Result<Self> {
        let id = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        let pid = std::process::id();
        let vm_name = format!("{}-{}-{}", test_name, pid, id);

        let base_dir = PathBuf::from(format!("/tmp/fcvm-test-{}-{}", pid, id));
        std::fs::create_dir_all(&base_dir)?;

        let host_dir = base_dir.join("host");
        let mount_dir = base_dir.join("mount");
        std::fs::create_dir_all(&host_dir)?;
        std::fs::create_dir_all(&mount_dir)?;

        // Start VM with FUSE volume using spawn_fcvm helper
        // (uses Stdio::null() to prevent pipe buffer deadlock)
        let map_arg = format!("{}:/mnt/test", host_dir.display());
        let (mut child, pid) = spawn_fcvm(&[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--network",
            "bridged", // Use bridged for more reliable health checks
            "--map",
            &map_arg,
            "--",
            TEST_IMAGE,
        ])
        .await?;

        // Wait for VM to become healthy
        // Use 180 second timeout to account for rootfs creation on first run (~60 sec)
        if let Err(e) = poll_health_by_pid(pid, 180).await {
            let _ = child.kill().await;
            anyhow::bail!("VM failed to become healthy: {}", e);
        }

        Ok(Self {
            child,
            pid,
            vm_name,
            host_dir,
            mount_dir,
        })
    }

    /// Get the mount directory inside the guest (guest path)
    pub fn guest_mount(&self) -> &str {
        "/mnt/test"
    }

    /// Get the host directory (host path)
    pub fn host_dir(&self) -> &PathBuf {
        &self.host_dir
    }

    /// Get the PID of the VM process
    pub fn pid(&self) -> u32 {
        self.pid
    }
}

impl Drop for VmFixture {
    fn drop(&mut self) {
        // Use centralized graceful kill (SIGTERM first, then SIGKILL)
        // This allows fcvm to run cleanup handlers
        fcvm::utils::graceful_kill(self.pid, 2000);
        let _ = self.child.try_wait();

        // Cleanup directories
        if let Some(parent) = self.host_dir.parent() {
            std::fs::remove_dir_all(parent).ok();
        }
    }
}

/// Spawn fcvm with safe stdio settings to prevent pipe buffer deadlock.
///
/// Uses `Stdio::inherit()` - output goes directly to parent's stdout/stderr.
/// Simple and safe, but output is not prefixed with process name.
///
/// **Debug logging:** When `FCVM_DEBUG_LOGS=1`, logs are written to
/// `/tmp/fcvm-test-logs/` with RUST_LOG=debug.
///
/// For prefixed output like `[vm-name] ...`, use `spawn_fcvm_with_logs()` instead.
///
/// # Arguments
/// * `args` - Arguments to pass to fcvm (e.g., ["podman", "run", "--name", "test", ...])
///
/// # Returns
/// Tuple of (Child process, PID)
pub async fn spawn_fcvm(args: &[&str]) -> anyhow::Result<(tokio::process::Child, u32)> {
    // Extract name from args (--name value) for log file naming
    let name = args
        .windows(2)
        .find(|w| w[0] == "--name")
        .map(|w| w[1])
        .unwrap_or("fcvm");

    // Delegate to spawn_fcvm_with_logs which handles debug logging
    spawn_fcvm_with_logs(args, name).await
}

/// Add implicit flags to fcvm commands for tests
fn maybe_add_test_flags(args: &[&str]) -> Vec<String> {
    let strace_enabled = std::env::var("FCVM_STRACE_AGENT")
        .map(|v| v == "1")
        .unwrap_or(false);

    let mut result: Vec<String> = args.iter().map(|s| s.to_string()).collect();

    // Only add flags for "podman run" and "snapshot run" commands
    let is_podman_run = args.len() >= 2 && args[0] == "podman" && args[1] == "run";
    let is_snapshot_run = args.len() >= 2 && args[0] == "snapshot" && args[1] == "run";

    if (is_podman_run || is_snapshot_run) && strace_enabled {
        result.insert(2, "--strace-agent".to_string());
        eprintln!(">>> STRACE MODE: Adding --strace-agent flag");
    }

    result
}

/// Spawn fcvm with environment variables set.
///
/// # Arguments
/// * `args` - Arguments to pass to fcvm
/// * `env_vars` - Environment variables to set (key, value pairs)
///
/// # Returns
/// Tuple of (Child process, PID)
pub async fn spawn_fcvm_with_env(
    args: &[&str],
    env_vars: &[(&str, &str)],
) -> anyhow::Result<(tokio::process::Child, u32)> {
    let (child, pid, _log_path) = spawn_fcvm_with_env_and_log_path(args, env_vars).await?;
    Ok((child, pid))
}

/// Same as `spawn_fcvm_with_env` but also returns the debug log file path.
///
/// Use this when a test needs BOTH environment variables (e.g. `FCVM_FAILPOINT` /
/// `FCVM_GUEST_FAILPOINT`) AND the log path, to sequence on marker lines like
/// `FAILPOINT <name> reached` (see the failpoint crate's marker contract).
pub async fn spawn_fcvm_with_env_and_log_path(
    args: &[&str],
    env_vars: &[(&str, &str)],
) -> anyhow::Result<(tokio::process::Child, u32, PathBuf)> {
    spawn_fcvm_with_env_and_log_path_inner(&[], args, env_vars, &[]).await
}

/// Same as `spawn_fcvm_with_env_and_log_path`, with fcvm started by `wrapper`: a program and
/// its own arguments, which the fcvm binary and `args` follow.
///
/// The returned PID is the wrapper's. It is fcvm's only when the wrapper becomes fcvm by
/// exec, as `strace -D` does (tests/test_start_dir_reads.rs).
pub async fn spawn_fcvm_under_with_env_and_log_path(
    wrapper: &[&str],
    args: &[&str],
    env_vars: &[(&str, &str)],
) -> anyhow::Result<(tokio::process::Child, u32, PathBuf)> {
    spawn_fcvm_with_env_and_log_path_inner(wrapper, args, env_vars, &[]).await
}

/// Same as `spawn_fcvm_with_env_and_log_path`, but with the snapshot lifecycle
/// explicitly ENABLED regardless of the ambient test environment.
///
/// The CI SnapshotDisabled lane exports `FCVM_NO_SNAPSHOT=1` so that ORDINARY
/// tests cover fcvm's no-snapshot path. A test whose SUBJECT is the snapshot
/// lifecycle (startup-snapshot healthy gate, pre-start snapshot quiesce,
/// teardown racing a snapshot pause) would inherit that lane's env and assert
/// behavior the lane deliberately turned off. Such a test must opt back into
/// snapshots explicitly — then it tests what it claims in EVERY lane.
pub async fn spawn_fcvm_snapshots_enabled_with_env_and_log_path(
    args: &[&str],
    env_vars: &[(&str, &str)],
) -> anyhow::Result<(tokio::process::Child, u32, PathBuf)> {
    spawn_fcvm_with_env_and_log_path_inner(&[], args, env_vars, &["FCVM_NO_SNAPSHOT"]).await
}

/// Like [`spawn_fcvm_snapshots_enabled_with_env_and_log_path`], and also removes each of
/// `env_remove` from the child's environment.
pub async fn spawn_fcvm_snapshots_enabled_with_env_removed_and_log_path(
    args: &[&str],
    env_vars: &[(&str, &str)],
    env_remove: &[&str],
) -> anyhow::Result<(tokio::process::Child, u32, PathBuf)> {
    let mut remove = vec!["FCVM_NO_SNAPSHOT"];
    remove.extend_from_slice(env_remove);
    spawn_fcvm_with_env_and_log_path_inner(&[], args, env_vars, &remove).await
}

/// Shared implementation: spawn fcvm with `env_vars` set and `env_remove`
/// explicitly REMOVED from the child's environment (overriding inheritance).
async fn spawn_fcvm_with_env_and_log_path_inner(
    wrapper: &[&str],
    args: &[&str],
    env_vars: &[(&str, &str)],
    env_remove: &[&str],
) -> anyhow::Result<(tokio::process::Child, u32, PathBuf)> {
    // Ensure config exists (runs once per test process)
    ensure_config_exists();

    let fcvm_path = find_fcvm_binary()?;
    let final_args = maybe_add_test_flags(args);

    // Extract name from args for logging
    let name = args
        .windows(2)
        .find(|w| w[0] == "--name")
        .map(|w| w[1])
        .unwrap_or("fcvm");

    let logger = TestLogger::new(name);
    let log_path = logger.path().clone();

    let mut cmd = match wrapper.split_first() {
        Some((program, wrapper_args)) => {
            let mut cmd = tokio::process::Command::new(program);
            cmd.args(wrapper_args).arg(&fcvm_path);
            cmd
        }
        None => tokio::process::Command::new(&fcvm_path),
    };
    cmd.args(&final_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("RUST_LOG", "debug")
        .env("FCVM_KEEP_FIRECRACKER_LOG", "1");

    // Set additional environment variables
    for (key, value) in env_vars {
        cmd.env(key, value);
    }
    // Explicitly drop inherited variables (e.g. the SnapshotDisabled CI lane's
    // FCVM_NO_SNAPSHOT=1) that the test overrides for its subject.
    for key in env_remove {
        cmd.env_remove(key);
    }
    set_test_pdeathsig(&mut cmd);

    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow::anyhow!("failed to spawn fcvm: {}", e))?;

    let pid = child
        .id()
        .ok_or_else(|| anyhow::anyhow!("failed to get fcvm PID"))?;

    logger.info(&format!(
        "Spawned fcvm PID={} args={:?} env={:?} env_removed={:?} under={:?}",
        pid, args, env_vars, env_remove, wrapper
    ));

    spawn_log_consumer_to_file(child.stdout.take(), name, Some(logger.clone()), false);
    spawn_log_consumer_to_file(child.stderr.take(), name, Some(logger), true);

    Ok((child, pid, log_path))
}

/// Spawn fcvm with piped IO and automatic log consumers.
///
/// Output is prefixed with `[name]` for stdout and `[name ERR]` for stderr,
/// useful when running multiple VMs in parallel.
///
/// **Logging:** All output is automatically written to `/tmp/fcvm-test-logs/{name}-{timestamp}.log`
/// with RUST_LOG=debug for full debug output. Console shows only INFO/WARN/ERROR.
/// Log files are uploaded as CI artifacts on failure.
///
/// # Arguments
/// * `args` - Arguments to pass to fcvm
/// * `name` - Prefix for log output (e.g., "baseline", "clone-1")
///
/// # Returns
/// Tuple of (Child process, PID)
pub async fn spawn_fcvm_with_logs(
    args: &[&str],
    name: &str,
) -> anyhow::Result<(tokio::process::Child, u32)> {
    let (child, pid, _log_path) = spawn_fcvm_with_log_path(args, name).await?;
    Ok((child, pid))
}

/// Spawn fcvm with piped IO and automatic log consumers, returning the log path.
///
/// Same as `spawn_fcvm_with_logs` but also returns the path to the debug log file,
/// useful for tests that need to analyze log content.
pub async fn spawn_fcvm_with_log_path(
    args: &[&str],
    name: &str,
) -> anyhow::Result<(tokio::process::Child, u32, PathBuf)> {
    spawn_fcvm_with_log_path_inner(args, name, true).await
}

/// Like `spawn_fcvm_with_log_path` but never echoes the child's output to the
/// console — it only goes to the debug log file.
///
/// Use this for tests whose container deliberately emits a large volume of output
/// (verified by polling the log file): echoing megabytes of container output into
/// the CI job log can overwhelm the self-hosted runner's log uploader and drop the
/// runner. The file still captures everything for assertions and debugging.
pub async fn spawn_fcvm_with_log_path_quiet(
    args: &[&str],
    name: &str,
) -> anyhow::Result<(tokio::process::Child, u32, PathBuf)> {
    spawn_fcvm_with_log_path_inner(args, name, false).await
}

async fn spawn_fcvm_with_log_path_inner(
    args: &[&str],
    name: &str,
    console: bool,
) -> anyhow::Result<(tokio::process::Child, u32, PathBuf)> {
    // Ensure config exists (runs once per test process)
    ensure_config_exists();

    let fcvm_path = find_fcvm_binary()?;
    let final_args = maybe_add_test_flags(args);

    // Always create logger for debug output to file
    let logger = TestLogger::new(name);
    let log_path = logger.path().clone();

    let mut cmd = tokio::process::Command::new(&fcvm_path);
    cmd.args(&final_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("RUST_LOG", "debug")
        .env("FCVM_KEEP_FIRECRACKER_LOG", "1");
    set_test_pdeathsig(&mut cmd);

    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow::anyhow!("failed to spawn fcvm: {}", e))?;

    let pid = child
        .id()
        .ok_or_else(|| anyhow::anyhow!("failed to get fcvm PID"))?;

    logger.info(&format!("Spawned fcvm PID={} args={:?}", pid, args));

    // Spawn log consumers immediately to prevent pipe buffer deadlock
    spawn_log_consumer_opts(
        child.stdout.take(),
        name,
        Some(logger.clone()),
        false,
        console,
    );
    spawn_log_consumer_opts(child.stderr.take(), name, Some(logger), true, console);

    Ok((child, pid, log_path))
}

/// Spawn a task to consume stdout and print with `[name]` prefix
pub fn spawn_log_consumer(stdout: Option<tokio::process::ChildStdout>, name: &str) {
    spawn_log_consumer_to_file(stdout, name, None, false);
}

/// Spawn a task to consume stderr and print with `[name ERR]` prefix
pub fn spawn_log_consumer_stderr(stderr: Option<tokio::process::ChildStderr>, name: &str) {
    spawn_log_consumer_to_file(stderr, name, None, true);
}

/// Spawn a task to consume stdout with file logging
pub fn spawn_log_consumer_with_logger(
    stdout: Option<tokio::process::ChildStdout>,
    name: &str,
    logger: TestLogger,
) {
    spawn_log_consumer_to_file(stdout, name, Some(logger), false);
}

/// Spawn a task to consume stderr with file logging
pub fn spawn_log_consumer_stderr_with_logger(
    stderr: Option<tokio::process::ChildStderr>,
    name: &str,
    logger: TestLogger,
) {
    spawn_log_consumer_to_file(stderr, name, Some(logger), true);
}

/// Internal: spawn log consumer that writes to console and optionally to a file
///
/// When a logger is provided:
/// - All lines (including DEBUG/TRACE) are written to the file
/// - Only non-debug lines are printed to console for cleaner output
pub fn spawn_log_consumer_to_file<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    reader: Option<R>,
    name: &str,
    logger: Option<TestLogger>,
    is_stderr: bool,
) {
    spawn_log_consumer_opts(reader, name, logger, is_stderr, true);
}

/// Internal: spawn log consumer with explicit control over console echoing.
///
/// When `console` is false, lines are written only to the log file (if a logger
/// is provided), never to the test's stdout/stderr. This keeps a high-volume
/// container from flooding the CI job log while still capturing everything in the
/// debug log file for assertions.
fn spawn_log_consumer_opts<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    reader: Option<R>,
    name: &str,
    logger: Option<TestLogger>,
    is_stderr: bool,
    console: bool,
) {
    use tokio::io::{AsyncBufReadExt, BufReader};
    if let Some(reader) = reader {
        let name = name.to_string();
        let has_logger = logger.is_some();
        tokio::spawn(async move {
            let mut reader = BufReader::new(reader);
            let mut raw = Vec::new();
            loop {
                raw.clear();
                // `read_until` + `from_utf8`, not `Lines`: tokio's `Lines` reports
                // a UTF-8 decode failure AND an `InvalidData` error from the
                // reader itself the same way, and only the former is "one bad
                // line, keep going". Every reader error ends the capture with
                // the failure record below, never the clean marker.
                let line = match reader.read_until(b'\n', &mut raw).await {
                    Ok(0) => break,
                    Ok(_) => {
                        if raw.last() == Some(&b'\n') {
                            raw.pop();
                            if raw.last() == Some(&b'\r') {
                                raw.pop();
                            }
                        }
                        match String::from_utf8(std::mem::take(&mut raw)) {
                            Ok(line) => line,
                            // A guest console is not obliged to emit UTF-8. One
                            // undecodable line must not end the capture: the rest
                            // of the stream is still coming.
                            Err(e) => {
                                if let Some(ref log) = logger {
                                    log.log_raw(&format!(
                                        "[fcvm-test] {} consumer skipped an unreadable line: {}",
                                        name, e
                                    ));
                                }
                                continue;
                            }
                        }
                    }
                    // The stream itself failed, whatever the error's kind:
                    // whatever the child wrote after this is lost, so this is
                    // NOT end-of-stream. `wait_for_log_eof` turns the record
                    // into an error; the clean marker is deliberately not
                    // written.
                    Err(e) => {
                        if let Some(ref log) = logger {
                            log.log_raw(&format!("{}{}", log_failure_prefix(is_stderr), e));
                        }
                        return;
                    }
                };
                let prefix = if is_stderr {
                    format!("[{} ERR]", name)
                } else {
                    format!("[{}]", name)
                };
                let formatted = format!("{} {}", prefix, line);

                // Always write to file if logger provided
                if let Some(ref log) = logger {
                    log.log_raw(&formatted);
                }

                // Only print non-debug lines to console when logging to file
                // This keeps console clean while file has full debug output
                let is_debug = line.contains(" DEBUG ") || line.contains(" TRACE ");
                if console && (!has_logger || !is_debug) {
                    eprintln!("{}", formatted);
                }
            }

            // The stream is closed: every line this consumer will ever write is
            // in the file. `Child::wait()` only waits for the PROCESS; this task
            // can still be copying buffered output when it returns, so a test that
            // reads the log right after `wait()` races it. The marker is what
            // `wait_for_log_eof` polls for.
            if let Some(ref log) = logger {
                log.log_raw(log_eof_marker(is_stderr));
            }

            // Print log file path when stderr stream ends (once per process)
            if is_stderr {
                if let Some(ref log) = logger {
                    eprintln!("📋 Debug log: {}", log.path().display());
                }
            }
        });
    }
}

/// The line a log consumer appends when its stream reaches end-of-file.
///
/// Deliberately free of the words tests grep log files for (error, panic,
/// leak, cleanup, delete), so its presence never trips an absence check.
fn log_eof_marker(is_stderr: bool) -> &'static str {
    if is_stderr {
        "[fcvm-test] child stderr reached end of stream"
    } else {
        "[fcvm-test] child stdout reached end of stream"
    }
}

/// The record a consumer writes instead of the marker when its stream FAILS.
/// The read error follows the prefix on the same line.
fn log_failure_prefix(is_stderr: bool) -> &'static str {
    if is_stderr {
        "[fcvm-test] child stderr capture failed: "
    } else {
        "[fcvm-test] child stdout capture failed: "
    }
}

/// Wait until BOTH of a spawned fcvm's log consumers have drained their streams
/// into `log_path`, then return. Call this after the child has exited and before
/// asserting on the log's contents.
///
/// The consumers spawned by `spawn_fcvm_with_env_and_log_path` (and every helper
/// built on it) are detached tokio tasks; the child's exit does not join them,
/// and a stream only closes once every holder of its write end has exited, which
/// for fcvm includes the VMM it spawned. Reading the file before both end-of-stream
/// markers are present can miss the last lines fcvm wrote: a positive control
/// looking for a shutdown line fails spuriously, and an absence check passes
/// vacuously against a still-filling file.
pub async fn wait_for_log_eof(log_path: &std::path::Path, timeout: Duration) -> anyhow::Result<()> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let text = std::fs::read_to_string(log_path)
            .with_context(|| format!("reading log {}", log_path.display()))?;
        // Whole-line match: child output is written with a `[name]` prefix and
        // the harness's own records with a timestamp, so nothing but the marker
        // itself can produce this line. A substring test would be satisfied by
        // an argv or a child line that merely quotes the marker's text.
        // A failed stream never reaches end-of-stream; report it rather than
        // wait out the timeout, and never certify the file as complete.
        for is_stderr in [false, true] {
            if let Some(line) = text
                .lines()
                .find(|line| line.starts_with(log_failure_prefix(is_stderr)))
            {
                anyhow::bail!(
                    "log {} is incomplete: {}",
                    log_path.display(),
                    line.trim_start_matches("[fcvm-test] ")
                );
            }
        }
        let reached = |marker: &str| text.lines().any(|line| line == marker);
        if reached(log_eof_marker(false)) && reached(log_eof_marker(true)) {
            return Ok(());
        }
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "log {} did not reach end of stream on both stdout and stderr within {:?}; \
             the child (or a process holding its pipes) is still alive, or the log \
             consumer is wedged",
            log_path.display(),
            timeout
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Find the fcvm binary
pub fn find_fcvm_binary() -> anyhow::Result<PathBuf> {
    // Try several possible locations
    let candidates = vec![
        PathBuf::from("./target/release/fcvm"),
        PathBuf::from("./target/debug/fcvm"),
        PathBuf::from("/usr/local/bin/fcvm"),
        PathBuf::from("/usr/bin/fcvm"),
    ];

    for path in candidates {
        if path.exists() {
            // Absolute, so a command that sets its own current_dir still finds it.
            return Ok(std::path::absolute(&path)?);
        }
    }

    // Try which command
    if let Ok(output) = Command::new("which").arg("fcvm").output() {
        if output.status.success() {
            let path = String::from_utf8_lossy(&output.stdout);
            let path = path.trim();
            if !path.is_empty() {
                return Ok(PathBuf::from(path));
            }
        }
    }

    anyhow::bail!("fcvm binary not found. Build with: cargo build --release")
}

/// Poll VM health status, checking child process for early exit.
/// Fails immediately if the child process exits.
/// The firecracker processes whose parent is `parent`. The binary is content-addressed
/// (`firecracker-default-<sha>.bin`), so its comm is a prefix of that name.
pub fn firecracker_children(parent: u32) -> Vec<u32> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        // comm is in parentheses and may hold spaces; the fields after it are plain.
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        let comm = &stat[stat.find('(').map_or(0, |o| o + 1)..close];
        let ppid = stat[close + 2..].split_whitespace().nth(1);
        if comm.starts_with("firecracker") && ppid == Some(parent.to_string().as_str()) {
            found.push(pid);
        }
    }
    found
}

/// What a host that cannot confine says when asked to, or `None` on one that can (see
/// `test_confine_rootless_vm`, which asserts the refusal itself).
pub fn confine_host_refusal() -> Option<String> {
    let floor = fcvm::confine::LANDLOCK_ABI_FLOOR;
    let core_pattern = std::fs::read_to_string("/proc/sys/kernel/core_pattern")
        .map(|p| p.trim_end().to_string())
        .ok();
    let core_hard = fcvm::confine::core_hard_limit();
    let core_refusal = match core_pattern.as_deref() {
        None => Some("process: the host's core_pattern cannot be read".to_string()),
        Some(p) if p.starts_with('@') => Some(format!("process: the host's core_pattern ({p})")),
        Some(p) if p.starts_with('|') && core_hard < 1 => Some(format!(
            "process: the host's core_pattern ({p}) pipes core dumps"
        )),
        Some(_) => None,
    };
    match fcvm::confine::landlock_abi() {
        Ok(abi) if abi >= floor => core_refusal,
        Ok(abi) => Some(format!("landlock: the kernel's Landlock ABI is {abi};")),
        Err(_) => Some("landlock: Landlock is unavailable".to_string()),
    }
}

/// Why the process `vmm` is not a confined VMM, read from /proc and not from anything fcvm
/// reports: a thread under no seccomp filter, a thread that can gain privileges or holds a
/// capability, or a command line that was not handed the confined filter. Empty when it is
/// confined.
pub fn vmm_confinement_failures(vmm: u32) -> Vec<String> {
    let mut failures = Vec::new();
    // More filters than this test process has: fcvm, and so its VMM, inherits those.
    match fcvm::confine::own_seccomp_filters()
        .and_then(|own| fcvm::confine::unfiltered_threads(vmm, own))
    {
        Ok(unfiltered) if unfiltered.is_empty() => {}
        Ok(unfiltered) => failures.push(format!(
            "threads under no seccomp filter: {}",
            unfiltered.join(", ")
        )),
        Err(error) => failures.push(format!("its threads cannot be read: {error:#}")),
    }
    for task in std::fs::read_dir(format!("/proc/{vmm}/task"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let Ok(status) = std::fs::read_to_string(task.path().join("status")) else {
            continue;
        };
        let field = |name: &str| {
            status
                .lines()
                .find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))
                .map(str::trim)
                .unwrap_or("absent")
        };
        for (name, want) in [
            ("NoNewPrivs", "1"),
            ("CapEff", "0000000000000000"),
            ("CapPrm", "0000000000000000"),
        ] {
            if field(name) != want {
                failures.push(format!(
                    "thread {} has {name}: {} (a confined VMM has {want})",
                    field("Name"),
                    field(name)
                ));
            }
        }
    }
    let args: Vec<String> = std::fs::read(format!("/proc/{vmm}/cmdline"))
        .unwrap_or_default()
        .split(|b| *b == 0)
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    let filter = args
        .iter()
        .position(|a| a == "--seccomp-filter")
        .and_then(|i| args.get(i + 1));
    // The verified bytes in a descriptor fcvm passed, never a path in the store.
    if !filter.is_some_and(|path| path.starts_with("/proc/self/fd/")) {
        failures.push(format!(
            "its command line has no --seccomp-filter /proc/self/fd/<n>: {args:?}"
        ));
    }
    if args.iter().any(|a| a == "--no-seccomp") {
        failures.push("its command line has --no-seccomp".to_string());
    }
    failures
}

/// The name nextest gave this test (`--exact <name>`), else the test thread's name.
fn current_test_name() -> String {
    let args: Vec<String> = std::env::args().collect();
    args.iter()
        .position(|a| a == "--exact")
        .and_then(|i| args.get(i + 1))
        .cloned()
        .or_else(|| std::thread::current().name().map(str::to_string))
        .unwrap_or_else(|| "unknown".to_string())
}

/// Under the confinement gate (`FCVM_CONFINE=required`, as `make test-confine` runs the
/// tests), the VMM of the fcvm process `fcvm_pid` is confined
/// ([`vmm_confinement_failures`]), or the test fails. Every helper that waits for a VM to
/// become healthy calls this, so a test in the gate cannot pass on an unconfined VMM. Each
/// VMM that passes is recorded in `FCVM_CONFINE_ASSERT_LOG` (test, VMM pid, `healthy`),
/// which is how scripts/confine-gate.sh knows the assertion ran in each test it counts.
pub fn assert_vmm_confined_under_the_gate(fcvm_pid: u32) -> anyhow::Result<()> {
    if std::env::var("FCVM_CONFINE").as_deref() != Ok("required") {
        return Ok(());
    }
    let vmms = firecracker_children(fcvm_pid);
    anyhow::ensure!(
        !vmms.is_empty(),
        "FCVM_CONFINE=required and fcvm {fcvm_pid} has no firecracker child to check"
    );
    for vmm in vmms {
        let failures = vmm_confinement_failures(vmm);
        anyhow::ensure!(
            failures.is_empty(),
            "FCVM_CONFINE=required and the VMM {vmm} of fcvm {fcvm_pid} is not confined: {}",
            failures.join("; ")
        );
        if let Some(dead) = vmm_api_failure(vmm) {
            anyhow::bail!("FCVM_CONFINE=required and {dead}");
        }
        record_for_the_gate("FCVM_CONFINE_ASSERT_LOG", &format!("{vmm}\thealthy"))?;
    }
    Ok(())
}

/// [`assert_vmm_confined_under_the_gate`] on the blocking pool. The checks read `/proc` and
/// wait on a socket, and a test's runtime thread must not wait with them: the tests are
/// current-thread runtimes whose tasks drain the output pipes of every fcvm they started
/// (a pipe nobody reads stops its writer at the next line it logs).
pub async fn assert_vmm_confined_off_the_runtime(fcvm_pid: u32) -> anyhow::Result<()> {
    tokio::task::spawn_blocking(move || assert_vmm_confined_under_the_gate(fcvm_pid))
        .await
        .map_err(|e| anyhow::anyhow!("the confinement assertion did not finish: {e}"))?
}

/// How long a VMM's API has to answer the gate's `GET /`. A healthy one answers in
/// milliseconds.
const VMM_API_ANSWER_LIMIT: Duration = Duration::from_secs(10);

/// The API socket the VMM `vmm` was started with (`--api-sock`), from its command line.
pub fn vmm_api_socket(vmm: u32) -> Option<PathBuf> {
    let cmdline = std::fs::read(format!("/proc/{vmm}/cmdline")).ok()?;
    let mut args = cmdline.split(|b| *b == 0);
    args.find(|arg| *arg == b"--api-sock")?;
    args.next()
        .map(|path| PathBuf::from(String::from_utf8_lossy(path).into_owned()))
}

/// Whether the Firecracker API at `socket` answers `GET /` within `limit`. Firecracker
/// answers it through its API thread and its main thread, so an answer says both run.
///
/// A syscall the policy traps while a Firecracker thread is writing a log line stops that
/// thread for good: its handler logs, and waits for the logger the thread already holds.
/// Nothing is written and the process does not exit, so neither fcvm's report nor the
/// gate's scan of the logs sees it. A VMM in that state does not answer here.
pub fn vmm_api_answers(socket: &std::path::Path, limit: Duration) -> bool {
    use std::io::Read;
    let socket = socket.to_owned();
    let (answer, answered) = std::sync::mpsc::channel();
    // On a thread of its own: a connect to a listener that accepts nothing can wait too.
    std::thread::spawn(move || {
        let outcome = (|| -> std::io::Result<bool> {
            let mut stream = std::os::unix::net::UnixStream::connect(&socket)?;
            stream.set_read_timeout(Some(limit))?;
            stream.set_write_timeout(Some(limit))?;
            stream.write_all(
                b"GET / HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\n\r\n",
            )?;
            let mut status = [0u8; 16];
            let read = stream.read(&mut status)?;
            Ok(status[..read].starts_with(b"HTTP/1.1 "))
        })();
        let _ = answer.send(outcome.unwrap_or(false));
    });
    answered.recv_timeout(limit).unwrap_or(false)
}

/// Whether process `pid` still runs (it exists and is not a zombie).
fn process_runs(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| !stat.contains(") Z "))
}

/// Why the VMM `vmm` counts as hung, or `None`: its API does not answer while the process
/// keeps running. A VMM that is gone, or goes within two seconds of not answering (it was
/// exiting), is not hung; a stop by the policy that ends the process is the log scan's.
pub fn vmm_api_failure(vmm: u32) -> Option<String> {
    vmm_api_failure_within(vmm, VMM_API_ANSWER_LIMIT)
}

fn vmm_api_failure_within(vmm: u32, limit: Duration) -> Option<String> {
    if !process_runs(vmm) {
        return None;
    }
    let Some(socket) = vmm_api_socket(vmm) else {
        return process_runs(vmm).then(|| format!("the VMM {vmm} has no --api-sock argument"));
    };
    if vmm_api_answers(&socket, limit) {
        return None;
    }
    let gone_by = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < gone_by {
        if !process_runs(vmm) {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Some(format!(
        "the API of the VMM {vmm} ({}) did not answer GET / within {limit:?} and the process \
         still runs: a Firecracker thread stopped inside its logging hangs like this, and \
         nothing reports it",
        socket.display()
    ))
}

/// Under the gate, before a test stops the fcvm process `fcvm_pid`: its VMM's API still
/// answers ([`vmm_api_failure`]). The outcome goes to `FCVM_CONFINE_API_LOG` (`ok` or
/// `dead`, the test, the reason), and scripts/confine-gate.sh fails the lane on any `dead`
/// line: this runs in a test's cleanup, where a panic would leave the VM behind.
fn check_vmm_apis_before_the_stop(fcvm_pid: u32) {
    if std::env::var("FCVM_CONFINE").as_deref() != Ok("required") {
        return;
    }
    let Some(log) = std::env::var_os("FCVM_CONFINE_API_LOG") else {
        return;
    };
    for vmm in firecracker_children(fcvm_pid) {
        let line = match vmm_api_failure(vmm) {
            None => format!("ok\t{}\n", current_test_name()),
            Some(dead) => {
                eprintln!("confine gate: {dead}");
                format!("dead\t{}\t{dead}\n", current_test_name())
            }
        };
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .and_then(|mut file| file.write_all(line.as_bytes()));
        if let Err(error) = written {
            eprintln!("confine gate: recording the API check of VMM {vmm}: {error}");
        }
    }
}

/// Append `<this test's name> <TAB> record` to the file the environment variable `list`
/// names, when scripts/confine-gate.sh set one. One write per line, so lines of tests that
/// run at the same time do not interleave.
fn record_for_the_gate(list: &str, record: &str) -> anyhow::Result<()> {
    if let Some(path) = std::env::var_os(list) {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut file| {
                file.write_all(format!("{}\t{record}\n", current_test_name()).as_bytes())
            })
            .map_err(|e| anyhow::anyhow!("writing the gate's {list} record: {e}"))?;
    }
    Ok(())
}

/// Under the gate, inside a health poll: whether a VMM of `fcvm_pid` was seen confined
/// just now, in which case that is recorded as `seen`. A test whose VM is meant to fail
/// before it turns healthy never reaches [`assert_vmm_confined_under_the_gate`]; its VMM
/// still runs the guest for a while, and this sees it then. The gate counts a `seen`
/// record only for the tests it is told fail their boot. Before Firecracker builds the VM
/// its main thread has no filter yet, so an unconfined reading here is not a failure: the
/// poll looks again, and a VM that turns healthy is asserted strictly.
fn saw_confined_vmm_under_the_gate(fcvm_pid: u32) -> bool {
    if std::env::var("FCVM_CONFINE").as_deref() != Ok("required") {
        return false;
    }
    firecracker_children(fcvm_pid)
        .into_iter()
        .find(|vmm| vmm_confinement_failures(*vmm).is_empty())
        .is_some_and(|vmm| {
            record_for_the_gate("FCVM_CONFINE_ASSERT_LOG", &format!("{vmm}\tseen")).is_ok()
        })
}

pub async fn poll_health(
    child: &mut tokio::process::Child,
    timeout_secs: u64,
) -> anyhow::Result<()> {
    let pid = child
        .id()
        .ok_or_else(|| anyhow::anyhow!("child has no pid"))?;
    let start = std::time::Instant::now();
    let timeout = Duration::from_secs(timeout_secs);

    loop {
        if start.elapsed() > timeout {
            anyhow::bail!("timeout waiting for VM to become healthy");
        }

        // Check if child exited
        if let Some(status) = child.try_wait()? {
            anyhow::bail!(
                "fcvm process exited with code {:?}. Check logs above for details.",
                status.code()
            );
        }

        // Query health status
        let fcvm_path = find_fcvm_binary()?;
        let output = tokio::process::Command::new(&fcvm_path)
            .args(["ls", "--json", "--pid", &pid.to_string()])
            .output()
            .await?;

        if !output.status.success() {
            sleep(Duration::from_millis(100)).await;
            continue;
        }

        let stdout = String::from_utf8_lossy(&output.stdout);

        // Deserialize to actual VmState type (with stale field from ls.rs)
        #[derive(serde::Deserialize)]
        struct VmDisplay {
            #[serde(flatten)]
            vm: fcvm::state::VmState,
            stale: bool,
        }

        let vms: Vec<VmDisplay> = match serde_json::from_str(&stdout) {
            Ok(v) => v,
            Err(_) => {
                sleep(Duration::from_millis(100)).await;
                continue;
            }
        };

        // Check if VM is healthy using proper enum comparison
        for display in &vms {
            if matches!(display.vm.health_status, fcvm::state::HealthStatus::Healthy) {
                assert_vmm_confined_off_the_runtime(pid).await?;
                return Ok(());
            }
        }

        sleep(Duration::from_millis(100)).await;
    }
}

/// Poll VM health status by PID (legacy - prefer poll_health with child handle).
pub async fn poll_health_by_pid(pid: u32, timeout_secs: u64) -> anyhow::Result<()> {
    let start = std::time::Instant::now();
    let timeout = Duration::from_secs(timeout_secs);
    let mut seen_confined = false;

    loop {
        if start.elapsed() > timeout {
            anyhow::bail!("timeout waiting for VM to become healthy");
        }
        if !seen_confined {
            seen_confined =
                tokio::task::spawn_blocking(move || saw_confined_vmm_under_the_gate(pid))
                    .await
                    .unwrap_or(false);
        }

        // Check if process exited (zombie or gone)
        let is_gone = std::fs::read_to_string(format!("/proc/{}/stat", pid))
            .map(|s| s.contains(") Z "))
            .unwrap_or(true);

        if is_gone {
            anyhow::bail!("fcvm process (pid {}) exited. Check logs above.", pid);
        }

        let fcvm_path = find_fcvm_binary()?;
        let output = tokio::process::Command::new(&fcvm_path)
            .args(["ls", "--json", "--pid", &pid.to_string()])
            .output()
            .await?;

        if !output.status.success() {
            sleep(Duration::from_millis(100)).await;
            continue;
        }

        #[derive(serde::Deserialize)]
        struct VmDisplay {
            #[serde(flatten)]
            vm: fcvm::state::VmState,
            #[allow(dead_code)]
            stale: bool,
        }

        if let Ok(vms) =
            serde_json::from_str::<Vec<VmDisplay>>(&String::from_utf8_lossy(&output.stdout))
        {
            for d in &vms {
                if matches!(d.vm.health_status, fcvm::state::HealthStatus::Healthy) {
                    assert_vmm_confined_off_the_runtime(pid).await?;
                    return Ok(());
                }
            }
        }

        sleep(Duration::from_millis(100)).await;
    }
}

/// Poll VM health status by PID until it matches the expected status.
/// Returns Ok(()) when the expected status is reached, or error on timeout.
pub async fn poll_health_status_by_pid(
    pid: u32,
    expected: fcvm::state::HealthStatus,
    timeout_secs: u64,
) -> anyhow::Result<()> {
    let start = std::time::Instant::now();
    let timeout = Duration::from_secs(timeout_secs);
    let mut last_status: Option<fcvm::state::HealthStatus> = None;

    loop {
        if start.elapsed() > timeout {
            anyhow::bail!(
                "timeout waiting for VM to become {:?} (last status: {:?})",
                expected,
                last_status
            );
        }

        // Check if process exited (zombie or gone)
        let is_gone = std::fs::read_to_string(format!("/proc/{}/stat", pid))
            .map(|s| s.contains(") Z "))
            .unwrap_or(true);

        if is_gone {
            anyhow::bail!("fcvm process (pid {}) exited. Check logs above.", pid);
        }

        let fcvm_path = find_fcvm_binary()?;
        let output = tokio::process::Command::new(&fcvm_path)
            .args(["ls", "--json", "--pid", &pid.to_string()])
            .output()
            .await?;

        if !output.status.success() {
            sleep(Duration::from_millis(500)).await;
            continue;
        }

        #[derive(serde::Deserialize)]
        struct VmDisplay {
            #[serde(flatten)]
            vm: fcvm::state::VmState,
            #[allow(dead_code)]
            stale: bool,
        }

        if let Ok(vms) =
            serde_json::from_str::<Vec<VmDisplay>>(&String::from_utf8_lossy(&output.stdout))
        {
            for d in &vms {
                let current = d.vm.health_status;
                if current != last_status.unwrap_or(fcvm::state::HealthStatus::Unknown) {
                    println!("  Health status: {:?}", current);
                    last_status = Some(current);
                }
                if current == expected {
                    if expected == fcvm::state::HealthStatus::Healthy {
                        assert_vmm_confined_off_the_runtime(pid).await?;
                    }
                    return Ok(());
                }
            }
        }

        sleep(Duration::from_millis(500)).await;
    }
}

/// Poll for serve process state to exist by PID (serve processes don't have health status)
pub async fn poll_serve_state_by_pid(pid: u32, timeout_secs: u64) -> anyhow::Result<()> {
    let start = std::time::Instant::now();
    let timeout = Duration::from_secs(timeout_secs);

    loop {
        if start.elapsed() > timeout {
            anyhow::bail!("timeout waiting for serve state to be saved");
        }

        // Query state - serve processes show up in `fcvm ls` once state is saved
        let fcvm_path = find_fcvm_binary()?;
        let output = tokio::process::Command::new(&fcvm_path)
            .args(["ls", "--json", "--pid", &pid.to_string()])
            .output()
            .await?;

        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            // Check if we got any results (non-empty array)
            if stdout.trim() != "[]" && !stdout.trim().is_empty() {
                return Ok(());
            }
        }

        sleep(Duration::from_millis(100)).await;
    }
}

/// Host-side timeout for an exec helper. A hung guest exec server (e.g. #617: exec
/// into a restored VM that never accepts the connection) must fail fast with a clear
/// message instead of blocking to the 600s nextest ceiling, which hides the cause.
/// 120s is well under that ceiling but generous for any legitimately slow command.
const EXEC_HELPER_TIMEOUT: Duration = Duration::from_secs(120);

/// The script the exec helpers hand to the guest's `sh -c`: `cmd` joined with spaces, so a
/// caller writes a shell command line, as one element or as several.
///
/// A command that starts with a shell's `-c` must quote the inner script as one word, unless
/// that script is the command's last word. Otherwise it is refused, whether it arrives as one
/// element or several: joined, `["sh", "-c", "dd if=/dev/zero of=f"]` and
/// `["sh -c dd if=/dev/zero of=f"]` both run `sh -c dd if=/dev/zero of=f`, whose inner shell
/// runs `dd` with no operands (the other words become its `$0` and `$1`), and `dd` copies an
/// empty stdin and exits 0. A test written that way checked nothing. The rule does not parse
/// shell: `sh -c true; echo done` is correct and still refused; quote it as
/// `sh -c 'true'; echo done`. Only a shell that is the command's first word is checked:
/// `timeout 5 sh -c ...` or `sh -ec ...` are not.
pub fn exec_script(cmd: &[&str]) -> anyhow::Result<String> {
    let script = cmd.join(" ");
    let mut words = script.split_whitespace();
    let (Some(shell), Some("-c"), Some(inner), Some(_)) =
        (words.next(), words.next(), words.next(), words.next())
    else {
        return Ok(script);
    };
    let is_shell = matches!(
        shell.rsplit('/').next(),
        Some("sh" | "bash" | "ash" | "dash")
    );
    anyhow::ensure!(
        !is_shell || inner.starts_with(['\'', '"']),
        "the exec helpers already run the command through sh -c, and after a leading shell -c \
         an unquoted inner script must be the command's last word: quote it as one word, or \
         pass the script as the command, not {cmd:?}"
    );
    Ok(script)
}

/// Run `fcvm exec` with a host-side timeout, returning stdout on success.
/// `vm == true` execs at VM level (`--vm`); otherwise inside the container.
async fn exec_with_timeout(pid: u32, cmd: &[&str], vm: bool) -> anyhow::Result<String> {
    let fcvm_path = find_fcvm_binary()?;
    let script = exec_script(cmd)?;

    let mut command = tokio::process::Command::new(&fcvm_path);
    command.arg("exec").arg("--pid").arg(pid.to_string());
    if vm {
        command.arg("--vm");
    }
    command
        .args(["--", "sh", "-c", &script])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Kill the child if we drop it on timeout so it doesn't linger.
        .kill_on_drop(true);

    let child = command.spawn().context("spawning fcvm exec")?;
    let output = match tokio::time::timeout(EXEC_HELPER_TIMEOUT, child.wait_with_output()).await {
        Ok(result) => result.context("waiting for fcvm exec")?,
        Err(_) => anyhow::bail!(
            "fcvm exec timed out after {:?} (pid {}, cmd {:?}) — the guest exec server never \
             responded. On a restored VM this is #617 (restored-VM exec hang).",
            EXEC_HELPER_TIMEOUT,
            pid,
            cmd
        ),
    };

    if !output.status.success() {
        // The status says whether the command exited non-zero (fcvm exec passes its
        // code through and logs nothing) or exec itself failed (it logs the error).
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("exec failed ({}): {}", output.status, stderr);
    }

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Whether a Cloud Hypervisor test has a VMM to run on. `Ok(false)` means skip: the build
/// the config pins has not been built on this host (`fcvm setup --cloud-hypervisor`, which
/// `make test-root` runs first), or the config pins none and PATH has none. Anything else
/// that keeps fcvm from resolving the binary (a config that does not parse, a build that
/// does not answer `--version`) is an error: such a host would otherwise pass every Cloud
/// Hypervisor test without running one.
pub fn cloud_hypervisor_built() -> anyhow::Result<bool> {
    match fcvm::commands::common::find_cloud_hypervisor() {
        Ok(_) => Ok(true),
        Err(error) => {
            let text = format!("{error:#}");
            if text.contains("is not built here") || text.contains("cloud-hypervisor not found") {
                eprintln!("SKIP: {text}");
                Ok(false)
            } else {
                Err(error.context("resolving the Cloud Hypervisor build for a test"))
            }
        }
    }
}

/// Execute a command in the guest VM via exec (--vm flag for VM-level, default is container)
pub async fn exec_in_vm(pid: u32, cmd: &[&str]) -> anyhow::Result<String> {
    exec_with_timeout(pid, cmd, true).await
}

/// Execute a command in the container via exec (default behavior)
pub async fn exec_in_container(pid: u32, cmd: &[&str]) -> anyhow::Result<String> {
    exec_with_timeout(pid, cmd, false).await
}

/// Wait until nginx in the VM's container answers on its own loopback.
pub async fn wait_for_nginx(pid: u32, limit: Duration) -> anyhow::Result<()> {
    let deadline = std::time::Instant::now() + limit;
    loop {
        let fetch = direct_wget(&[
            "-q",
            "-O",
            "/dev/null",
            "--timeout=2",
            "http://127.0.0.1:80/",
        ]);
        let error = match exec_in_container(pid, &fetch).await {
            Ok(_) => return Ok(()),
            Err(error) => error,
        };
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "nginx in VM {pid} did not answer on 127.0.0.1:80 within {limit:?}: {error:#}"
        );
        sleep(Duration::from_millis(100)).await;
    }
}

/// Client for the API socket of a running Firecracker VM.
pub async fn firecracker_client_by_pid(
    pid: u32,
) -> anyhow::Result<fcvm::firecracker::FirecrackerClient> {
    let state = fcvm::state::StateManager::new(fcvm::paths::state_dir())
        .load_state_by_pid(pid)
        .await
        .with_context(|| format!("loading the state of fcvm process {pid}"))?;
    let socket = state.vm_runtime_dir().join("firecracker.sock");
    fcvm::firecracker::FirecrackerClient::new(socket)
}

/// Balloon target and current size of a running Firecracker VM, read from its API
/// socket. Errors when the VM has no balloon device (Firecracker answers 400).
pub async fn balloon_stats_by_pid(
    pid: u32,
) -> anyhow::Result<fcvm::firecracker::api::BalloonStats> {
    firecracker_client_by_pid(pid).await?.balloon_stats().await
}

/// Create a snapshot from a running VM by PID
///
/// # Arguments
/// * `pid` - The process ID of the fcvm process managing the VM
/// * `snapshot_name` - Name for the snapshot (tag)
pub async fn create_snapshot_by_pid(pid: u32, snapshot_name: &str) -> anyhow::Result<()> {
    let fcvm_path = find_fcvm_binary()?;
    let output = tokio::process::Command::new(&fcvm_path)
        .args([
            "snapshot",
            "create",
            "--pid",
            &pid.to_string(),
            "--tag",
            snapshot_name,
        ])
        // Callers race this future against a timeout; without kill_on_drop a
        // timed-out create would survive as an orphan mid pause/save and could
        // leave the target VM paused while the caller tears it down.
        .kill_on_drop(true)
        .output()
        .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Snapshot creation failed: {}", stderr);
    }

    Ok(())
}

/// Start a UFFD memory server for snapshot/clone operations
///
/// Returns the server process handle and its PID.
/// The server must be kept alive while clones are running.
/// Waits for the server to register in the state manager.
///
/// # Arguments
/// * `snapshot_name` - Name of the snapshot to serve
pub async fn start_memory_server(
    snapshot_name: &str,
) -> anyhow::Result<(tokio::process::Child, u32)> {
    // Use spawn_fcvm helper to avoid pipe buffer deadlock
    let (child, serve_pid) = spawn_fcvm(&["snapshot", "serve", snapshot_name]).await?;

    // Wait for serve process to save its state file
    // Serve processes don't have health status, so we just check state exists
    poll_serve_state_by_pid(serve_pid, 30).await?;

    Ok((child, serve_pid))
}

/// Spawn a clone VM from a memory server
///
/// # Arguments
/// * `serve_pid` - PID of the memory server process
/// * `clone_name` - Name for the clone VM
///
/// # Returns
/// The spawned process handle and its PID
pub async fn spawn_clone(
    serve_pid: u32,
    clone_name: &str,
) -> anyhow::Result<(tokio::process::Child, u32)> {
    let serve_pid_str = serve_pid.to_string();
    // Use spawn_fcvm helper to avoid pipe buffer deadlock
    // Network mode is baked into snapshot metadata, no --network flag needed
    spawn_fcvm(&[
        "snapshot",
        "run",
        "--pid",
        &serve_pid_str,
        "--name",
        clone_name,
    ])
    .await
}

/// Kill a process by PID gracefully (SIGTERM first, then SIGKILL after timeout)
///
/// This allows fcvm to cleanup network resources (veth, namespaces, iptables rules)
/// before terminating. Without cleanup, network resources accumulate and cause
/// routing conflicts when the same IPs are reused.
pub async fn kill_process(pid: u32) {
    // Off the runtime, like every check here that waits (see
    // `assert_vmm_confined_off_the_runtime`).
    let _ = tokio::task::spawn_blocking(move || check_vmm_apis_before_the_stop(pid)).await;
    // First try SIGTERM for graceful shutdown
    let _ = tokio::process::Command::new("kill")
        .arg("-TERM")
        .arg(pid.to_string())
        .output()
        .await;

    // Wait up to 5 seconds for process to exit
    for _ in 0..50 {
        sleep(Duration::from_millis(100)).await;

        // Check if process still exists
        let status = tokio::process::Command::new("kill")
            .arg("-0") // Check existence without signaling
            .arg(pid.to_string())
            .output()
            .await;

        if let Ok(output) = status {
            if !output.status.success() {
                // Process no longer exists
                return;
            }
        }
    }

    // Force kill if still running
    let _ = tokio::process::Command::new("kill")
        .arg("-9")
        .arg(pid.to_string())
        .output()
        .await;
}

/// Wait for a snapshot serve process to be ready by polling for its socket file.
///
/// The serve process creates a socket named by `UffdServer::socket_path_for`, i.e.
/// `<data_dir>/uffd-{snapshot}-{pid}-{pid_start_time}.sock` — the start time is what makes
/// two servers for the same snapshot unable to collide. Derive it, never hand-format it.
/// when it's ready to accept clone connections.
///
/// # Arguments
/// * `snapshot_name` - Name of the snapshot being served
/// * `serve_pid` - PID of the serve process
/// * `timeout_secs` - Maximum seconds to wait
pub async fn poll_serve_ready(
    snapshot_name: &str,
    serve_pid: u32,
    timeout_secs: u64,
) -> anyhow::Result<()> {
    // Same derivation the clone uses: the serve socket is named after the serve process's
    // (pid, start_time), so a reused PID can never point at the wrong server's socket.
    let serve_start_time = fcvm::utils::process_start_time(serve_pid).ok_or_else(|| {
        anyhow::anyhow!("serve process {serve_pid} has no /proc entry — it already exited")
    })?;
    let socket_path = fcvm::uffd::UffdServer::socket_path_for(
        &fcvm::paths::data_dir(),
        snapshot_name,
        serve_pid,
        serve_start_time,
    );

    let start = std::time::Instant::now();
    let timeout = Duration::from_secs(timeout_secs);

    loop {
        if start.elapsed() > timeout {
            anyhow::bail!(
                "timeout waiting for serve socket: {}",
                socket_path.display()
            );
        }

        // The serve binds the socket before it saves its state, and `snapshot run` finds the
        // serve through the state, so a clone may start only once both exist.
        if socket_path.exists()
            && fcvm::state::StateManager::new(fcvm::paths::state_dir())
                .load_state_by_pid(serve_pid)
                .await
                .is_ok()
        {
            return Ok(());
        }

        sleep(Duration::from_millis(50)).await;
    }
}

/// Snapshot test fixture: starts a baseline VM, creates a snapshot, and starts
/// a memory server. Call `cleanup()` to kill all fixture processes.
///
/// Use this to avoid repeating the baseline→snapshot→serve boilerplate in every
/// snapshot/clone integration test.
///
/// # Example
/// ```rust
/// let fixture = SnapshotFixture::new("mytest", "bridged").await?;
/// let (_clone_child, clone_pid) = common::spawn_fcvm_with_logs(
///     &["snapshot", "run", "--pid", &fixture.serve_pid.to_string(), "--name", "clone1"],
///     "clone1",
/// ).await?;
/// common::poll_health_by_pid(clone_pid, 120).await?;
/// // fixture drops and kills baseline + serve processes
/// ```
pub struct SnapshotFixture {
    pub baseline_pid: u32,
    pub serve_pid: u32,
    pub snapshot_name: String,
    pids_to_kill: Vec<u32>,
}

impl SnapshotFixture {
    /// Create a new snapshot fixture with a baseline VM, snapshot, and memory server.
    pub async fn new(prefix: &str, network: &str) -> anyhow::Result<Self> {
        let (baseline_name, _, snapshot_name, _) = unique_names(prefix);

        // Start baseline
        let (_child, baseline_pid) = spawn_fcvm_with_logs(
            &[
                "podman",
                "run",
                "--name",
                &baseline_name,
                "--network",
                network,
                TEST_IMAGE,
            ],
            &baseline_name,
        )
        .await?;
        poll_health_by_pid(baseline_pid, 120).await?;

        // "Healthy" without a health check means only that the container is running, and
        // nginx is still inside its entrypoint then. Snapshot it once it serves, or every
        // clone refuses connections until its own entrypoint finishes (#943). This asks
        // over exec and not with --health-check: a bridged health probe reaches the guest
        // through a host route keyed by guest address, baselines restored from one cached
        // snapshot share that address, and the newest takes the route (#948).
        wait_for_nginx(baseline_pid, Duration::from_secs(60)).await?;

        // Snapshot
        create_snapshot_by_pid(baseline_pid, &snapshot_name).await?;

        // Serve
        let serve_log_name = format!("{}-serve", snapshot_name);
        let (_serve_child, serve_pid) =
            spawn_fcvm_with_logs(&["snapshot", "serve", &snapshot_name], &serve_log_name).await?;
        poll_serve_ready(&snapshot_name, serve_pid, 30).await?;

        Ok(Self {
            baseline_pid,
            serve_pid,
            snapshot_name,
            pids_to_kill: vec![serve_pid, baseline_pid],
        })
    }

    /// Kill all fixture processes (serve + baseline). Call this before killing clones
    /// if you want clones to exit first, or after if you want graceful clone shutdown.
    pub async fn cleanup(&self) {
        for &pid in &self.pids_to_kill {
            kill_process(pid).await;
        }
    }
}

/// Build localhost/nested-test image (convenience wrapper)
pub async fn ensure_nested_image() -> anyhow::Result<()> {
    ensure_nested_container("localhost/nested-test", "Containerfile.nested").await
}

/// Serialize ALL concurrent podman builds with a single global file lock, held until the
/// returned file is dropped. Per-image locks are insufficient: different images (e.g.,
/// localhost/nested-test and localhost/pjdfstest) share base layers (FROM ubuntu:24.04) in the
/// same overlay storage. Concurrent builds race on shared layer cleanup, causing
/// "error unmounting container: directory not empty" on x64.
pub fn podman_build_lock() -> anyhow::Result<std::fs::File> {
    // Not the name it had while its maker's umask set its mode: such files are still on the CI
    // machines, and only their owner can write to them.
    podman_build_lock_at(Path::new("/tmp/fcvm-image-build.lock"))
}

/// Root's tests and another user's take the lock on one CI machine, in either order.
pub fn podman_build_lock_at(path: &Path) -> anyhow::Result<std::fs::File> {
    let lock_file =
        fcvm::utils::open_lock_file_for_all_users(path).context("opening the build lock file")?;
    lock_file.lock().context("acquiring build lock")?;
    Ok(lock_file)
}

/// Build a container image for nested testing, serialized via file lock.
///
/// Uses an exclusive file lock to prevent concurrent builds from racing on
/// overlay unmount. Redundant builds are fast due to podman's layer caching.
/// If the container extends localhost/nested-test, call ensure_nested_image() first.
///
/// # Arguments
/// * `image_name` - Full image name (e.g., "localhost/vsock-integrity")
/// * `containerfile` - Path to Containerfile (e.g., "Containerfile.vsock-integrity")
pub async fn ensure_nested_container(image_name: &str, containerfile: &str) -> anyhow::Result<()> {
    let fcvm_path = find_fcvm_binary()?;
    let fcvm_dir = fcvm_path.parent().unwrap();

    let lock_file = podman_build_lock()?;

    // Copy binaries to build context (needed for nested-test base)
    if image_name == "localhost/nested-test" {
        let profile = fcvm::setup::get_kernel_profile("nested")?
            .ok_or_else(|| anyhow::anyhow!("nested kernel profile not found"))?;

        // The Firecracker a `--kernel-profile nested` launch runs, resolved as the launch
        // resolves it: the profile's own pin when it has one, otherwise the default
        // profile's, which is the `[firecracker]` build.
        let src_firecracker =
            match fcvm::setup::get_configured_firecracker_for_profile(&profile, "nested").await? {
                Some(path) => path,
                None => {
                    let default = fcvm::setup::get_kernel_profile("default")?
                        .ok_or_else(|| anyhow::anyhow!("default kernel profile not found"))?;
                    fcvm::setup::get_firecracker_for_profile(&default, "default").await?
                }
            };

        tokio::fs::create_dir_all("artifacts").await.ok();
        std::fs::copy(fcvm_dir.join("fcvm"), "artifacts/fcvm")
            .context("copying fcvm to artifacts/")?;
        std::fs::copy(fcvm_dir.join("fc-agent"), "artifacts/fc-agent")
            .context("copying fc-agent to artifacts/")?;
        std::fs::copy(&src_firecracker, "artifacts/firecracker-nested")
            .context("copying firecracker to artifacts/")?;
    }

    // Build with podman layer caching. If the build fails due to overlay
    // storage corruption (e.g., "error unmounting container: directory not empty"),
    // the corrupted intermediate layers stay cached and all retries reuse them.
    // Detect this and rebuild with --no-cache to recover.
    println!("Building {}...", image_name);
    let output = podman_build(&["-t", image_name, "-f", containerfile, "."])
        .await
        .context("running podman build")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);

        // Overlay corruption leaves broken cached layers. Clean them and retry
        // with --no-cache so the next attempt starts from scratch.
        if stderr.contains("error unmounting") || stderr.contains("directory not empty") {
            println!(
                "Build failed with overlay corruption, cleaning cache and retrying: {}",
                image_name
            );
            // Remove the partially-built image (may not exist)
            let _ = podman_remove(&["rmi", "-f", image_name]).await;
            // Prune dangling build layers left by the failed build
            let _ = podman_remove(&["system", "prune", "-f"]).await;

            let retry = podman_build(&["--no-cache", "-t", image_name, "-f", containerfile, "."])
                .await
                .context("running podman build (retry after overlay cleanup)")?;

            if !retry.status.success() {
                drop(lock_file);
                let retry_stderr = String::from_utf8_lossy(&retry.stderr);
                anyhow::bail!(
                    "Failed to build {} (retry after overlay cleanup): {}",
                    image_name,
                    retry_stderr
                );
            }
        } else {
            drop(lock_file);
            anyhow::bail!("Failed to build {}: {}", image_name, stderr);
        }
    }

    // Export to CAS cache so nested VMs can access it
    let digest_out = tokio::process::Command::new("podman")
        .args(["inspect", image_name, "--format", "{{.Digest}}"])
        .output()
        .await?;
    let digest = String::from_utf8_lossy(&digest_out.stdout)
        .trim()
        .to_string();

    if !digest.is_empty() && digest.starts_with("sha256:") {
        let digest_stripped = digest.trim_start_matches("sha256:");
        let archive_path = format!("/mnt/fcvm-btrfs/image-cache/{}.oci.tar", digest_stripped);

        if !std::path::PathBuf::from(&archive_path).exists() {
            println!("Exporting to CAS cache: {}", archive_path);
            tokio::fs::create_dir_all("/mnt/fcvm-btrfs/image-cache")
                .await
                .ok();
            let save_out = tokio::process::Command::new("podman")
                .args([
                    "save",
                    "--format",
                    "oci-archive",
                    "-o",
                    &archive_path,
                    image_name,
                ])
                .output()
                .await?;
            if !save_out.status.success() {
                println!(
                    "Warning: podman save failed: {}",
                    String::from_utf8_lossy(&save_out.stderr)
                );
            }
        }

        println!(
            "✓ {} ready (digest: {})",
            image_name,
            &digest[..std::cmp::min(19, digest.len())]
        );
    } else {
        println!("✓ {} built", image_name);
    }

    drop(lock_file);
    Ok(())
}

use anyhow::Context as _;

/// Ftrace utility for kernel tracing during tests
///
/// Usage:
/// ```ignore
/// let tracer = Ftrace::new()?;
/// tracer.enable_events(&["kvm:kvm_exit", "kvm:kvm_entry"])?;
/// tracer.start()?;
/// // ... run test ...
/// tracer.stop()?;
/// let output = tracer.read(100)?;  // last 100 lines
/// println!("{}", output);
/// ```
///
/// Predefined event sets (by noise level):
/// - `Ftrace::EVENTS_PSCI` - Low noise, good for shutdown/PSCI debugging
/// - `Ftrace::EVENTS_ALL_KVM` - Everything (very noisy!)
pub struct Ftrace {
    tracing_path: std::path::PathBuf,
}

impl Ftrace {
    /// Low-noise events for PSCI/shutdown debugging (ARM64)
    #[cfg(target_arch = "aarch64")]
    pub const EVENTS_PSCI: &'static [&'static str] = &[
        "kvm:kvm_userspace_exit",
        "kvm:kvm_hvc_arm64",
        "kvm:kvm_vcpu_wakeup",
        "kvm:kvm_wfx_arm64",
    ];

    /// Low-noise events for shutdown debugging (x86)
    #[cfg(target_arch = "x86_64")]
    pub const EVENTS_PSCI: &'static [&'static str] = &[
        "kvm:kvm_userspace_exit",
        "kvm:kvm_hypercall",
        "kvm:kvm_vcpu_wakeup",
        "kvm:kvm_hlt",
    ];

    /// Medium-noise events including interrupts (ARM64)
    #[cfg(target_arch = "aarch64")]
    pub const EVENTS_INTERRUPTS: &'static [&'static str] = &[
        "kvm:kvm_userspace_exit",
        "kvm:kvm_set_irq",
        "kvm:kvm_irq_line",
        "kvm:kvm_vcpu_wakeup",
        "kvm:vgic_update_irq_pending",
    ];

    /// Medium-noise events including interrupts (x86)
    #[cfg(target_arch = "x86_64")]
    pub const EVENTS_INTERRUPTS: &'static [&'static str] = &[
        "kvm:kvm_userspace_exit",
        "kvm:kvm_set_irq",
        "kvm:kvm_vcpu_wakeup",
        "kvm:kvm_apic",
        "kvm:kvm_inj_virq",
    ];

    /// High-noise events for detailed VM tracing (arch-independent)
    pub const EVENTS_DETAILED: &'static [&'static str] =
        &["kvm:kvm_exit", "kvm:kvm_entry", "kvm:kvm_userspace_exit"];

    /// Create new Ftrace instance. Requires root.
    pub fn new() -> anyhow::Result<Self> {
        let tracing_path = std::path::PathBuf::from("/sys/kernel/debug/tracing");

        // Mount debugfs if needed
        if !tracing_path.exists() {
            std::process::Command::new("mount")
                .args(["-t", "debugfs", "none", "/sys/kernel/debug"])
                .status()
                .context("mounting debugfs")?;
        }

        if !tracing_path.exists() {
            anyhow::bail!("ftrace not available at {:?}", tracing_path);
        }

        Ok(Self { tracing_path })
    }

    /// Enable specific trace events (e.g., "kvm:kvm_exit")
    pub fn enable_events(&self, events: &[&str]) -> anyhow::Result<()> {
        // Disable all first
        std::fs::write(self.tracing_path.join("events/enable"), "0")?;

        for event in events {
            let path = self
                .tracing_path
                .join(format!("events/{}/enable", event.replace(':', "/")));
            std::fs::write(&path, "1")
                .with_context(|| format!("enabling event {} at {:?}", event, path))?;
        }
        Ok(())
    }

    /// Clear trace buffer
    pub fn clear(&self) -> anyhow::Result<()> {
        std::fs::write(self.tracing_path.join("trace"), "")?;
        Ok(())
    }

    /// Start tracing
    pub fn start(&self) -> anyhow::Result<()> {
        self.clear()?;
        std::fs::write(self.tracing_path.join("tracing_on"), "1")?;
        Ok(())
    }

    /// Stop tracing
    pub fn stop(&self) -> anyhow::Result<()> {
        std::fs::write(self.tracing_path.join("tracing_on"), "0")?;
        Ok(())
    }

    /// Read last N lines of trace
    pub fn read(&self, last_n: usize) -> anyhow::Result<String> {
        let content = std::fs::read_to_string(self.tracing_path.join("trace"))?;
        let lines: Vec<&str> = content.lines().collect();
        let start = if lines.len() > last_n {
            lines.len() - last_n
        } else {
            0
        };
        Ok(lines[start..].join("\n"))
    }

    /// Read trace, filtering for pattern
    pub fn read_grep(&self, pattern: &str, last_n: usize) -> anyhow::Result<String> {
        let content = std::fs::read_to_string(self.tracing_path.join("trace"))?;
        let lines: Vec<&str> = content
            .lines()
            .filter(|l| l.contains(pattern) || l.starts_with('#'))
            .collect();
        let start = if lines.len() > last_n {
            lines.len() - last_n
        } else {
            0
        };
        Ok(lines[start..].join("\n"))
    }

    /// List available KVM events
    pub fn list_kvm_events(&self) -> anyhow::Result<Vec<String>> {
        let events_file = std::fs::read_to_string(self.tracing_path.join("available_events"))?;
        Ok(events_file
            .lines()
            .filter(|l| l.starts_with("kvm:"))
            .map(|s| s.to_string())
            .collect())
    }
}

impl Drop for Ftrace {
    fn drop(&mut self) {
        // Stop tracing on drop
        let _ = self.stop();
    }
}

// ============================================================================
// Snapshot helpers
// ============================================================================

/// Check if a snapshot exists by key
///
/// A snapshot exists if it has a config.json file in its directory.
pub fn snapshot_exists(snapshot_key: &str) -> bool {
    let snapshot_path = fcvm::paths::snapshot_dir().join(snapshot_key);
    snapshot_path.join("config.json").exists()
}

/// A snapshot's `parent_snapshot`, from its config.json: the one its memory was saved as a
/// difference over. `None` for a snapshot with no parent, and for a name that is no snapshot.
///
/// A startup snapshot's parent is the run's pre-start snapshot. Their names do not say so:
/// the startup one's holds what the pre-start key leaves to the restore.
pub fn snapshot_parent(name: &str) -> anyhow::Result<Option<String>> {
    use anyhow::Context;
    let path = fcvm::paths::snapshot_dir().join(name).join("config.json");
    let config = match std::fs::read(&path) {
        Ok(config) => config,
        // Not a snapshot, or one that another test deleted.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let config: serde_json::Value =
        serde_json::from_slice(&config).with_context(|| format!("parsing {}", path.display()))?;
    Ok(config["parent_snapshot"].as_str().map(str::to_string))
}

/// Every snapshot in the store whose parent is `parent`.
pub fn snapshots_over(parent: &str) -> anyhow::Result<Vec<String>> {
    let mut over = Vec::new();
    for entry in std::fs::read_dir(fcvm::paths::snapshot_dir())? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        // A create's own directory is no snapshot, though it can hold a whole one: the one that
        // it has just replaced. A lock file beside the snapshots is not a directory.
        if !name.ends_with(".creating")
            && entry.path().is_dir()
            && snapshot_parent(&name)?.as_deref() == Some(parent)
        {
            over.push(name);
        }
    }
    Ok(over)
}

/// Delete a snapshot by key (for test cleanup)
///
/// Uses the production generation lock so cleanup cannot race a creator or
/// restore. The lock inode deliberately remains after deletion: unlinking a
/// held lock would let another process enter through a newly-created inode.
pub async fn delete_snapshot(snapshot_key: &str) -> anyhow::Result<()> {
    fcvm::storage::SnapshotManager::new(fcvm::paths::snapshot_dir())
        .delete_snapshot(snapshot_key)
        .await
}

/// Get the startup snapshot key for a base key, for a run without `--balloon`
///
/// Uses the same format as the production code: `{base_key}-startup`
pub fn startup_snapshot_key(base_key: &str) -> String {
    fcvm::commands::podman::startup_snapshot_key(
        base_key,
        None,
        None,
        fcvm::commands::podman::host_proxy_identity().as_deref(),
        None,
        false,
    )
}

/// A loopback address for one test process to publish on by name.
///
/// 127.0.0.1 is shared with every other test, so a port there can be taken before fcvm
/// binds it. All of 127/8 is local on Linux, VM loopback IPs are allocated upward from
/// 127.0.0.2, and the process id keeps concurrent test processes apart. The port to
/// publish there comes from `test_ports::reserved_port_number`, which keeps every
/// wildcard socket off it.
pub fn private_loopback_ip() -> String {
    let pid = std::process::id();
    format!(
        "127.{}.{}.{}",
        192 | ((pid >> 16) as u8 & 0x3f),
        (pid >> 8) as u8,
        pid as u8
    )
}

/// Read a string field out of a VM's `config.network` (from `fcvm ls --json`).
///
/// e.g. `loopback_ip` (rootless), `host_veth` / `namespace_name` (routed).
pub async fn get_network_field(pid: u32, field: &str) -> anyhow::Result<String> {
    let fcvm_path = find_fcvm_binary()?;
    let output = tokio::process::Command::new(&fcvm_path)
        .args(["ls", "--json", "--pid", &pid.to_string()])
        .output()
        .await
        .with_context(|| format!("getting VM state for network.{}", field))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str::<Vec<serde_json::Value>>(&stdout)
        .ok()
        .and_then(|v| v.first().cloned())
        .and_then(|v| {
            v.get("config")?
                .get("network")?
                .get(field)?
                .as_str()
                .map(|s| s.to_string())
        })
        .ok_or_else(|| anyhow::anyhow!("network.{} not found for VM PID {}", field, pid))
}

/// Get the loopback IP for a VM by PID (from `fcvm ls --json`).
pub async fn get_loopback_ip(pid: u32) -> anyhow::Result<String> {
    get_network_field(pid, "loopback_ip").await
}

/// Result of a single HTTP check via curl.
pub struct CurlResult {
    pub success: bool,
    pub body_len: usize,
    pub error: String,
}

/// A `curl` for a request that must reach its target directly: a guest, a published port, or
/// a listener of the test. curl sends every request to `http_proxy` when the environment sets
/// it, and on a host that exports one the proxy's own answer (an HTTP error page, exit status
/// 0) reads as an answer from the target. Every curl a test runs on the host is made here
/// (`host_curls_are_made_by_the_direct_helper`). For a tokio command, use
/// `tokio::process::Command::from`.
pub fn direct_curl() -> std::process::Command {
    let mut curl = std::process::Command::new("curl");
    curl.args(["--noproxy", "*"]);
    curl
}

/// Make a single HTTP request via curl and return the result.
pub async fn curl_check(ip: &str, port: u16, timeout_secs: u32) -> CurlResult {
    let url = format!("http://{}:{}", ip, port);
    match tokio::process::Command::from(direct_curl())
        .args(["-sS", "--max-time", &timeout_secs.to_string(), &url])
        .output()
        .await
    {
        Ok(output) => CurlResult {
            success: output.status.success(),
            body_len: output.stdout.len(),
            error: if output.status.success() {
                String::new()
            } else {
                String::from_utf8_lossy(&output.stderr).to_string()
            },
        },
        Err(e) => CurlResult {
            success: false,
            body_len: 0,
            error: format!("curl failed: {}", e),
        },
    }
}

/// Make a single HTTP request via curl and dump network diagnostics on failure.
///
/// Used for the first request through a clone's port forward after restore.
/// The request must succeed on the first attempt (pasta's forwarding target is
/// no longer retargeted by overheard bridge traffic, fixed upstream in
/// passt commit 3f57f0382f6a); a failure dumps the pasta and namespace
/// state needed to debug it.
pub async fn curl_check_with_diag(
    ip: &str,
    port: u16,
    timeout_secs: u32,
    clone_pid: Option<u32>,
) -> CurlResult {
    let result = curl_check(ip, port, timeout_secs).await;
    if result.success && result.body_len > 0 {
        return result;
    }

    println!(
        "\n    curl_check_with_diag FAILED for {}:{} (success={} body={} err={})",
        ip, port, result.success, result.body_len, result.error
    );

    // Verbose curl to see exactly what happens at TCP level
    let url = format!("http://{}:{}", ip, port);
    if let Ok(verbose) = tokio::process::Command::from(direct_curl())
        .args(["-v", "--max-time", "2", &url])
        .output()
        .await
    {
        let stderr = String::from_utf8_lossy(&verbose.stderr);
        println!("    curl -v output:");
        for line in stderr.lines() {
            println!("      {}", line);
        }
    }

    if let Some(pid) = clone_pid {
        dump_clone_network_diagnostics(pid).await;
    }

    result
}

/// Dump network diagnostics for a clone VM: pasta processes, ARP cache,
/// namespace sockets, bridge state, and VM listening sockets.
pub async fn dump_clone_network_diagnostics(pid: u32) {
    println!("    --- Network diagnostics for clone PID {} ---", pid);

    // Check if pasta is still running
    run_cmd_diagnostic("pasta processes", "pgrep", &["-a", "pasta"]).await;

    // Get holder PID from state for nsenter
    let fcvm_path = find_fcvm_binary().unwrap_or_default();
    let holder_pid = get_holder_pid(&fcvm_path, pid).await;

    if let Some(hp) = holder_pid {
        let hp_str = hp.to_string();
        run_nsenter_diagnostic(&hp_str, &["ip", "neigh", "show"], "ARP cache").await;
        run_nsenter_diagnostic(&hp_str, &["ss", "-tnp"], "namespace sockets").await;
        run_nsenter_diagnostic(&hp_str, &["bridge", "link"], "bridge links").await;
    }

    // Check what the VM sees (listening sockets). `--vm` matters: the default
    // execs into the container, where alpine images have no `ss` — the section
    // then prints empty and reads as "nothing is listening" (it misled the
    // #661 investigation exactly that way).
    let pid_str = pid.to_string();
    run_cmd_diagnostic(
        "VM listening sockets",
        &fcvm_path.to_string_lossy(),
        &["exec", "--pid", &pid_str, "--vm", "--", "ss", "-tnl"],
    )
    .await;
}

pub async fn get_holder_pid_for_diag(fcvm_path: &std::path::PathBuf, pid: u32) -> Option<u64> {
    get_holder_pid(fcvm_path, pid).await
}

async fn get_holder_pid(fcvm_path: &std::path::PathBuf, pid: u32) -> Option<u64> {
    let out = tokio::process::Command::new(fcvm_path)
        .args(["ls", "--json"])
        .output()
        .await
        .ok()?;
    let json_str = String::from_utf8_lossy(&out.stdout);
    let vms: Vec<serde_json::Value> = serde_json::from_str(&json_str).ok()?;
    let vm = vms.iter().find(|v| v["pid"].as_u64() == Some(pid as u64))?;
    vm["holder_pid"].as_u64()
}

async fn run_nsenter_diagnostic(holder_pid: &str, cmd: &[&str], label: &str) {
    let mut args = vec!["-t", holder_pid, "--net"];
    args.extend(cmd);
    run_cmd_diagnostic(label, "nsenter", &args).await;
}

async fn run_cmd_diagnostic(label: &str, program: &str, args: &[&str]) {
    if let Ok(out) = tokio::process::Command::new(program)
        .args(args)
        .output()
        .await
    {
        let stdout = String::from_utf8_lossy(&out.stdout);
        println!("    {}:", label);
        for line in stdout.lines() {
            println!("      {}", line);
        }
    }
}

/// Wait for a TCP server to be ready by attempting to connect.
///
/// # Arguments
/// * `addr` - Address to connect to (e.g., "127.0.0.1:8080" or "[::1]:8080")
/// * `timeout_ms` - Maximum time to wait in milliseconds
///
/// # Returns
/// Ok(()) if connection successful, Err if timeout reached
pub async fn wait_for_tcp(addr: &str, timeout_ms: u64) -> anyhow::Result<()> {
    let attempts = timeout_ms / 20;
    for attempt in 0..attempts {
        match tokio::net::TcpStream::connect(addr).await {
            Ok(_) => return Ok(()),
            Err(_) if attempt < attempts - 1 => {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Err(e) => {
                anyhow::bail!("server at {} not ready after {}ms: {}", addr, timeout_ms, e);
            }
        }
    }
    Ok(())
}

/// A simple local HTTP test server for integration tests.
///
/// Responds to GET requests with "TEST_SUCCESS\n".
/// Supports both IPv4 and IPv6 binding.
/// Uses pure Rust (tokio) - no external processes like Python.
pub struct LocalTestServer {
    shutdown_tx: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
    /// The listening socket, which the server's task owns.
    listener: std::sync::Weak<tokio::net::TcpListener>,
    pub url: String,
    pub port: u16,
}

impl LocalTestServer {
    /// Start a local test server on the specified address and port.
    ///
    /// # Arguments
    /// * `bind_addr` - Address to bind (e.g., "127.0.0.1", "::1", or IPv6 global address)
    /// * `port` - Port to listen on
    ///
    /// # Returns
    /// A LocalTestServer instance. Drop it to stop the server.
    pub async fn start(bind_addr: &str, port: u16) -> anyhow::Result<Self> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let is_ipv6 = bind_addr.contains(':');

        // Parse address for binding
        let socket_addr: std::net::SocketAddr = if is_ipv6 {
            format!("[{}]:{}", bind_addr, port).parse()?
        } else {
            format!("{}:{}", bind_addr, port).parse()?
        };

        // Bind listener before spawning task to ensure port is available
        let listener = std::sync::Arc::new(tokio::net::TcpListener::bind(socket_addr).await?);
        let listening = std::sync::Arc::downgrade(&listener);
        let actual_port = listener.local_addr()?.port();
        let url = if is_ipv6 {
            format!("http://[{}]:{}/", bind_addr, actual_port)
        } else {
            format!("http://{}:{}/", bind_addr, actual_port)
        };

        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel();

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    result = listener.accept() => {
                        if let Ok((mut stream, _)) = result {
                            // Spawn handler for each connection
                            tokio::spawn(async move {
                                // Read request (we don't care about content)
                                let mut buf = [0u8; 1024];
                                let _ = stream.read(&mut buf).await;

                                // Send minimal HTTP response
                                let response = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nTEST_SUCCESS\n";
                                let _ = stream.write_all(response.as_bytes()).await;
                            });
                        }
                    }
                }
            }
        });

        Ok(Self {
            shutdown_tx,
            task,
            listener: listening,
            url,
            port: actual_port,
        })
    }

    /// Start on an automatically selected port.
    pub async fn start_on_available_port(bind_addr: &str) -> anyhow::Result<Self> {
        Self::start(bind_addr, 0).await
    }

    /// The server's listening socket, dead once the server has stopped and closed it.
    ///
    /// This is the server's own end. Its port says less: once the socket is closed any
    /// process may bind the port, so a port that is taken does not show that this
    /// server still runs.
    pub fn listener(&self) -> std::sync::Weak<tokio::net::TcpListener> {
        self.listener.clone()
    }

    /// Stop the server.
    pub async fn stop(self) {
        let _ = self.shutdown_tx.send(());
        let _ = self.task.await;
    }
}

/// A simple DNS server for integration tests.
///
/// Responds to any DNS A record query with a configurable IP address.
/// Uses UDP and pure Rust (tokio) - no external processes.
/// Used to test DNS resolution without external network dependencies.
pub struct LocalDnsServer {
    shutdown_tx: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
    pub port: u16,
    pub response_ip: std::net::Ipv4Addr,
}

impl LocalDnsServer {
    /// Start a local DNS server on the specified address and port.
    ///
    /// # Arguments
    /// * `bind_addr` - Address to bind (e.g., "127.0.0.1" or "0.0.0.0")
    /// * `port` - Port to listen on (typically 53 or a high port for testing)
    /// * `response_ip` - IP address to return for all A record queries
    ///
    /// # Returns
    /// A LocalDnsServer instance. Drop it to stop the server.
    pub async fn start(
        bind_addr: &str,
        port: u16,
        response_ip: std::net::Ipv4Addr,
    ) -> anyhow::Result<Self> {
        let is_ipv6 = bind_addr.contains(':');
        let socket_addr: std::net::SocketAddr = if is_ipv6 {
            format!("[{}]:{}", bind_addr, port).parse()?
        } else {
            format!("{}:{}", bind_addr, port).parse()?
        };
        let socket = tokio::net::UdpSocket::bind(socket_addr).await?;
        let actual_port = socket.local_addr()?.port();

        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel();

        let task = tokio::spawn(async move {
            let mut buf = [0u8; 512];
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    result = socket.recv_from(&mut buf) => {
                        if let Ok((len, src)) = result {
                            // Parse minimal DNS query and construct response
                            if len >= 12 {
                                // Build DNS response
                                let response = Self::build_dns_response(&buf[..len], response_ip);
                                let _ = socket.send_to(&response, src).await;
                            }
                        }
                    }
                }
            }
        });

        Ok(Self {
            shutdown_tx,
            task,
            port: actual_port,
            response_ip,
        })
    }

    /// Build a minimal DNS response for an A record query.
    fn build_dns_response(query: &[u8], ip: std::net::Ipv4Addr) -> Vec<u8> {
        if query.len() < 12 {
            return query.to_vec(); // Invalid query, just echo back
        }

        let mut response = Vec::with_capacity(512);

        // Copy transaction ID from query (bytes 0-1)
        response.extend_from_slice(&query[0..2]);

        // Flags: QR=1 (response), Opcode=0, AA=1, TC=0, RD=0, RA=0, Z=0, RCODE=0
        // Byte 2: 0x84 = 1000 0100 (QR=1, Opcode=0, AA=1, TC=0, RD=0)
        // Byte 3: 0x00 = 0000 0000 (RA=0, Z=0, RCODE=0)
        response.extend_from_slice(&[0x84, 0x00]);

        // QDCOUNT = 1 (copy from query)
        response.extend_from_slice(&query[4..6]);
        // ANCOUNT = 1 (one answer)
        response.extend_from_slice(&[0x00, 0x01]);
        // NSCOUNT = 0
        response.extend_from_slice(&[0x00, 0x00]);
        // ARCOUNT = 0
        response.extend_from_slice(&[0x00, 0x00]);

        // Copy the question section from query (starts at byte 12)
        // The question section is: QNAME (variable) + QTYPE (2) + QCLASS (2)
        // We need to find where the question ends
        let mut pos = 12;
        // Skip QNAME (labels until we hit 0)
        while pos < query.len() && query[pos] != 0 {
            let label_len = query[pos] as usize;
            // Bounds check: ensure label doesn't extend past buffer
            if pos + 1 + label_len > query.len() {
                // Malformed query - label extends past buffer
                return query.to_vec(); // Just echo back
            }
            pos += label_len + 1; // Skip label length + label
        }
        pos += 1; // Skip the terminating 0
        pos += 4; // Skip QTYPE (2) + QCLASS (2)

        // Copy question section
        if pos <= query.len() {
            response.extend_from_slice(&query[12..pos]);
        } else {
            // Malformed query, just use a simple question
            response.extend_from_slice(&query[12..]);
        }

        // Answer section
        // Name pointer to question at offset 12
        response.extend_from_slice(&[0xc0, 0x0c]);
        // Type A (1)
        response.extend_from_slice(&[0x00, 0x01]);
        // Class IN (1)
        response.extend_from_slice(&[0x00, 0x01]);
        // TTL (300 seconds)
        response.extend_from_slice(&[0x00, 0x00, 0x01, 0x2c]);
        // RDLENGTH (4 bytes for IPv4)
        response.extend_from_slice(&[0x00, 0x04]);
        // RDATA (IP address)
        response.extend_from_slice(&ip.octets());

        response
    }

    /// Start on an automatically selected port.
    pub async fn start_on_available_port(
        bind_addr: &str,
        response_ip: std::net::Ipv4Addr,
    ) -> anyhow::Result<Self> {
        Self::start(bind_addr, 0, response_ip).await
    }

    /// Stop the server.
    pub async fn stop(self) {
        let _ = self.shutdown_tx.send(());
        let _ = self.task.await;
    }
}

/// A simple HTTP forward proxy for integration tests.
///
/// Proxies HTTP requests to their destination.
/// Supports both IPv4 and IPv6 binding.
/// Used to test that VMs can route through proxies via pasta gateways.
pub struct LocalProxyServer {
    shutdown_tx: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
    pub url: String,
    pub port: u16,
    request_count: std::sync::Arc<std::sync::atomic::AtomicU32>,
}

impl LocalProxyServer {
    /// Start a local HTTP proxy on the specified address and port.
    ///
    /// # Arguments
    /// * `bind_addr` - Address to bind (e.g., "127.0.0.1", "::1")
    /// * `port` - Port to listen on
    ///
    /// # Returns
    /// A LocalProxyServer instance. Drop it to stop the server.
    pub async fn start(bind_addr: &str, port: u16) -> anyhow::Result<Self> {
        let is_ipv6 = bind_addr.contains(':');

        let socket_addr: std::net::SocketAddr = if is_ipv6 {
            format!("[{}]:{}", bind_addr, port).parse()?
        } else {
            format!("{}:{}", bind_addr, port).parse()?
        };

        let listener = tokio::net::TcpListener::bind(socket_addr).await?;
        let actual_port = listener.local_addr()?.port();
        let url = if is_ipv6 {
            format!("http://[{}]:{}", bind_addr, actual_port)
        } else {
            format!("http://{}:{}", bind_addr, actual_port)
        };
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel();
        let request_count = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let request_count_clone = request_count.clone();

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    result = listener.accept() => {
                        if let Ok((stream, _)) = result {
                            let count = request_count_clone.clone();
                            tokio::spawn(async move {
                                if let Err(e) = Self::handle_proxy_request(stream, count).await {
                                    eprintln!("[proxy] Error: {}", e);
                                }
                            });
                        }
                    }
                }
            }
        });

        Ok(Self {
            shutdown_tx,
            task,
            url,
            port: actual_port,
            request_count,
        })
    }

    /// Handle a single proxy request.
    ///
    /// Parses the HTTP request, extracts the target URL, connects to it,
    /// forwards the request, and returns the response.
    async fn handle_proxy_request(
        mut client: tokio::net::TcpStream,
        request_count: std::sync::Arc<std::sync::atomic::AtomicU32>,
    ) -> anyhow::Result<()> {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        let (reader, mut writer) = client.split();
        let mut reader = BufReader::new(reader);

        // Read request line (e.g., "GET http://example.com/path HTTP/1.1")
        let mut request_line = String::new();
        reader.read_line(&mut request_line).await?;

        eprintln!("[proxy] Request line: {:?}", request_line.trim());

        let parts: Vec<&str> = request_line.split_whitespace().collect();
        if parts.len() < 3 {
            eprintln!("[proxy] Bad request: not enough parts");
            writer
                .write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n")
                .await?;
            return Ok(());
        }

        let method = parts[0];
        let url_str = parts[1];

        eprintln!("[proxy] Method={} URL={}", method, url_str);

        // Read headers first (we need Host header for relative URLs)
        let mut headers = Vec::new();
        let mut host_header: Option<String> = None;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).await?;
            if line.trim().is_empty() {
                break;
            }
            let lower = line.to_lowercase();
            if lower.starts_with("host:") {
                host_header = Some(line.trim()[5..].trim().to_string());
            }
            // Skip proxy-specific headers
            if !lower.starts_with("proxy-") {
                headers.push(line);
            }
        }

        // Parse URL to extract host and port
        // Handle both absolute URLs (proxy mode) and relative URLs (direct mode)
        let (host, port, path, query) =
            if url_str.starts_with("http://") || url_str.starts_with("https://") {
                // Absolute URL (proxy request)
                let url =
                    url::Url::parse(url_str).map_err(|e| anyhow::anyhow!("Invalid URL: {}", e))?;
                let h = url
                    .host_str()
                    .ok_or_else(|| anyhow::anyhow!("No host in URL"))?
                    .to_string();
                let p = url.port().unwrap_or(80);
                let path = url.path().to_string();
                let query = url.query().map(|q| format!("?{}", q)).unwrap_or_default();
                (h, p, path, query)
            } else {
                // Relative URL (direct request) - use Host header
                let host_str = host_header
                    .ok_or_else(|| anyhow::anyhow!("Relative URL without Host header"))?;
                let (h, p) = if host_str.contains(':') {
                    let parts: Vec<&str> = host_str.rsplitn(2, ':').collect();
                    (parts[1].to_string(), parts[0].parse().unwrap_or(80))
                } else {
                    (host_str, 80)
                };
                let path = url_str.to_string();
                (h, p, path, String::new())
            };

        eprintln!("[proxy] Parsed: host={} port={}", host, port);

        // Connect to target server
        let target_addr = format!("{}:{}", host, port);
        eprintln!("[proxy] Connecting to target: {}", target_addr);
        let mut target = tokio::net::TcpStream::connect(&target_addr).await?;

        // Forward request to target (use path only, not full URL)
        let request = format!("{} {}{} HTTP/1.1\r\n", method, path, query);
        target.write_all(request.as_bytes()).await?;

        // Write headers (add Host if not present)
        let has_host = headers
            .iter()
            .any(|h| h.to_lowercase().starts_with("host:"));
        if !has_host {
            target
                .write_all(format!("Host: {}\r\n", host).as_bytes())
                .await?;
        }
        for header in &headers {
            target.write_all(header.as_bytes()).await?;
        }
        target.write_all(b"\r\n").await?;

        // Read response and forward to client
        let mut response = Vec::new();
        target.read_to_end(&mut response).await?;
        eprintln!(
            "[proxy] Got {} bytes from target, forwarding to client",
            response.len()
        );
        request_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        writer.write_all(&response).await?;
        eprintln!("[proxy] Request complete");
        Ok(())
    }

    /// Start on an automatically selected port.
    pub async fn start_on_available_port(bind_addr: &str) -> anyhow::Result<Self> {
        Self::start(bind_addr, 0).await
    }

    /// Get the number of requests handled by this proxy.
    pub fn request_count(&self) -> u32 {
        self.request_count
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Stop the server.
    pub async fn stop(self) {
        let _ = self.shutdown_tx.send(());
        let _ = self.task.await;
    }
}

/// Get the host's primary IPv4 address (the one used for external traffic).
/// Uses `ip route get 8.8.8.8` to determine the source IP.
pub async fn get_host_primary_ip() -> anyhow::Result<String> {
    let output = tokio::process::Command::new("ip")
        .args(["route", "get", "8.8.8.8"])
        .output()
        .await
        .context("running ip route get")?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    // Output: "8.8.8.8 via 192.0.2.1 dev enp3s0 src 192.0.2.10 uid 0"
    for part in stdout.split_whitespace().collect::<Vec<_>>().windows(2) {
        if part[0] == "src" {
            return Ok(part[1].to_string());
        }
    }

    anyhow::bail!("Could not determine host primary IP from: {}", stdout)
}

/// What one `podman run` decided about the snapshot cache, from the line it logs
/// when it decides: which kind of start, and the snapshot key the line names.
pub fn cache_choice(log: &std::path::Path) -> Option<(&'static str, String)> {
    cache_choices(log).into_iter().next()
}

/// Every snapshot cache decision one `podman run` logged, in order. A pre-start snapshot
/// hit whose restore failed is followed by the cold boot it fell back to.
pub fn cache_choices(log: &std::path::Path) -> Vec<(&'static str, String)> {
    let Ok(text) = std::fs::read_to_string(log) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let which = if line.contains("Startup snapshot hit!") {
                "startup snapshot"
            } else if line.contains("Pre-start snapshot hit!") {
                "pre-start snapshot"
            } else if line.contains("Snapshot miss, will create snapshot") {
                "cold boot"
            } else {
                return None;
            };
            let key = line
                .split("snapshot_key=")
                .nth(1)?
                .split_whitespace()
                .next()?;
            Some((which, key.to_string()))
        })
        .collect()
}

/// The startup snapshot one `podman run` or `podman prepare` uses, from the line it logs
/// when it decides how to start: the snapshot it restored on a startup-snapshot hit, else
/// the one it looks up and saves (a prepare's content key). Its base holds the
/// health-check URL and the pre-start key does not, so for a run with `--health-check` it
/// is not `<pre-start key>-startup`.
pub fn startup_choice_key(log: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(log).ok()?;
    text.lines().find_map(|line| {
        let field = if line.contains("Startup snapshot hit!") {
            "snapshot_key="
        } else if line.contains("Pre-start snapshot hit!")
            || line.contains("Snapshot miss, will create snapshot")
        {
            "startup_snapshot_key="
        } else {
            return None;
        };
        let key = line.split(field).nth(1)?.split_whitespace().next()?;
        Some(key.to_string())
    })
}

/// Get the host's global IPv6 address.
/// Uses `ip -6 addr show scope global` and returns the first non-link-local address.
pub async fn get_host_ipv6() -> anyhow::Result<String> {
    let output = tokio::process::Command::new("ip")
        .args(["-6", "addr", "show", "scope", "global"])
        .output()
        .await
        .context("running ip -6 addr show")?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("inet6 ") {
            if let Some(addr_cidr) = rest.split_whitespace().next() {
                if let Some((addr, _prefix)) = addr_cidr.split_once('/') {
                    if !addr.starts_with("fe80") && !addr.starts_with("fd") {
                        return Ok(addr.to_string());
                    }
                }
            }
        }
    }

    anyhow::bail!("No global IPv6 address found on host")
}

/// The 4 KiB pages that a file has data for.
#[allow(dead_code)]
#[derive(Debug, Default)]
pub struct StoredPages {
    /// Pages of zeros. A full memory snapshot writes them where they are fewer than 16 in a
    /// row between two others, and leaves a hole for a longer run.
    pub zero: u64,
    pub other: u64,
    pub longest_zero_run: u64,
}

#[allow(dead_code)]
pub fn stored_pages(path: &std::path::Path) -> anyhow::Result<StoredPages> {
    use anyhow::Context;
    use std::os::{fd::AsRawFd, unix::fs::FileExt};
    let file = std::fs::File::open(path).with_context(|| path.display().to_string())?;
    let len = file.metadata()?.len();
    // The next data or hole at or after `from`; `len` when there is none.
    let seek = |from: u64, whence| {
        let at = unsafe { libc::lseek(file.as_raw_fd(), from as libc::off_t, whence) };
        u64::try_from(at).unwrap_or(len)
    };
    let mut pages = StoredPages::default();
    let mut page = [0u8; 4096];
    let mut at = seek(0, libc::SEEK_DATA);
    while at < len {
        let end = seek(at, libc::SEEK_HOLE);
        let mut run = 0;
        for offset in (at..end).step_by(page.len()) {
            file.read_exact_at(&mut page, offset)?;
            if page.iter().all(|byte| *byte == 0) {
                pages.zero += 1;
                run += 1;
                pages.longest_zero_run = pages.longest_zero_run.max(run);
            } else {
                pages.other += 1;
                run = 0;
            }
        }
        at = seek(end, libc::SEEK_DATA);
    }
    Ok(pages)
}

/// The lines fc-agent logs about its ready exec sessions (`--ready-exec`), read from an
/// fcvm log: how many sessions have started to wait, and how many commands one was given.
pub fn ready_sessions(log: &std::path::Path) -> (usize, usize) {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    let count = |needle: &str| text.matches(needle).count();
    (
        count("[fc-agent] ready session: waiting for a command"),
        count("[fc-agent] exec: the ready session runs the command")
            + count("[fc-agent] exec: the ready session could not start the command"),
    )
}

/// How many ready sessions fc-agent keeps (`KEEP` in fc-agent/src/ready.rs).
pub const READY_SESSIONS: usize = 2;

/// Which sessions a count of the waiting ones is about.
#[derive(Debug, Clone, Copy, Default)]
pub struct SessionsFrom {
    /// The log's length before the agent was restarted: a restarted agent has none of the
    /// sessions of the one before it. Its own start marker cannot say this, because it comes
    /// over the serial console and these lines over vsock, in either order.
    pub offset: usize,
    /// How many sessions the test ended while they waited, which no line says.
    pub ended: usize,
}

/// How many sessions wait, by an fcvm log: how many more have started to wait than have been
/// sent a command or were ended. A session is used up when its command is sent, whatever
/// comes back.
fn waiting_sessions(text: &str, from: SessionsFrom) -> usize {
    let text = text.get(from.offset..).unwrap_or_default();
    let count = |needle: &str| text.matches(needle).count();
    count("[fc-agent] ready session: waiting for a command")
        .saturating_sub(count("[fc-agent] exec: sent a command to the ready session") + from.ended)
}

#[test]
fn a_session_is_used_up_by_the_command_sent_to_it() {
    const WAITS: &str = "[fc-agent] ready session: waiting for a command\n";
    const SENT: &str = "[fc-agent] exec: sent a command to the ready session\n";
    const AGENT: &str = "[fc-agent] run_agent starting\n";
    let all = SessionsFrom::default();
    assert_eq!(waiting_sessions(AGENT, all), 0);
    assert_eq!(waiting_sessions(&[AGENT, WAITS].concat(), all), 1);
    // Nothing said that the command ran: the helper ended without an answer.
    assert_eq!(waiting_sessions(&[AGENT, WAITS, SENT].concat(), all), 0);
    assert_eq!(
        waiting_sessions(&[AGENT, WAITS, WAITS, SENT].concat(), all),
        1
    );
    // The new agent's sessions are logged over vsock, before its start marker is read from
    // the serial console.
    let old = [AGENT, WAITS, WAITS].concat();
    let restarted = SessionsFrom {
        offset: old.len(),
        ended: 0,
    };
    let new = [&old, WAITS, WAITS, AGENT].concat();
    assert_eq!(waiting_sessions(&new, restarted), 2);
    // The session of the agent before is not one of this agent's.
    assert_eq!(waiting_sessions(&[&old, AGENT].concat(), restarted), 0);
    // Two waited, one was sent a command and the other was killed; one has started since.
    let ended = SessionsFrom {
        offset: 0,
        ended: 1,
    };
    assert_eq!(
        waiting_sessions(&[AGENT, WAITS, WAITS, SENT, WAITS].concat(), ended),
        1
    );
}

/// Wait until every session fc-agent keeps waits for a command. Blocks the thread.
pub fn wait_for_ready_sessions(log: &std::path::Path) -> anyhow::Result<()> {
    wait_for_ready_sessions_from(log, SessionsFrom::default())
}

/// [`wait_for_ready_sessions`], for a log that holds sessions that are gone. Blocks the thread.
pub fn wait_for_ready_sessions_from(
    log: &std::path::Path,
    from: SessionsFrom,
) -> anyhow::Result<()> {
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    loop {
        if waiting_sessions(&std::fs::read_to_string(log).unwrap_or_default(), from)
            >= READY_SESSIONS
        {
            return Ok(());
        }
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "not {READY_SESSIONS} ready sessions in 120 s ((waited, answered) = {:?}): {}",
            ready_sessions(log),
            log.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}
