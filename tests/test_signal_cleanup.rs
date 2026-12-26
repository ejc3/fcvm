//! Tests for signal handling and cleanup
//!
//! Verifies that when fcvm receives SIGINT/SIGTERM, it properly cleans up
//! child processes (firecracker, pasta, etc.)

#![cfg(feature = "integration-fast")]

mod common;

use common::test_child::{spawn_sleep, spawn_sleep_std, Pinned, TestChild};

use anyhow::{Context, Result};
use std::process::Command;
use std::time::Duration;

/// A host server started with `common::spawn_host_server` ends when its handle is dropped, as it
/// is on every early return and panic of the test that holds it (#3051).
#[tokio::test]
async fn dropping_a_host_server_handle_ends_the_server() -> Result<()> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let mut cmd = tokio::process::Command::new("sleep");
    cmd.arg("600");
    let server = common::spawn_host_server(cmd).context("spawning sleep")?;
    let pid = server.id().context("the server has no pid")?;
    // A pidfd taken while the handle still owns the child names this process and no other.
    // SAFETY: pidfd_open takes a pid and flags and returns a new descriptor or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
    anyhow::ensure!(fd >= 0, "pidfd_open: {}", std::io::Error::last_os_error());
    // SAFETY: fd is open and owned by nothing else.
    let pidfd = unsafe { OwnedFd::from_raw_fd(fd as i32) };

    drop(server);

    let mut poll = libc::pollfd {
        fd: pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // Readable once the process has exited. The limit is only a guard against a hang.
    // SAFETY: one valid pollfd.
    let ready = unsafe { libc::poll(&mut poll, 1, 100_000) };
    assert_eq!(
        ready, 1,
        "server {pid} was still running after its handle was dropped"
    );
    Ok(())
}

/// Check if fcvm ls JSON output indicates a healthy VM (proper JSON parsing, not string matching)
fn is_vm_healthy(json_str: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(json_str)
        .ok()
        .and_then(|v| {
            v.as_array()?
                .first()?
                .get("health_status")?
                .as_str()
                .map(|s| s == "healthy")
        })
        .unwrap_or(false)
}

/// Read `(state, start_time)` from `/proc/<pid>/stat`. `start_time` (field 22) together
/// with the pid uniquely identifies a process even after PID reuse. `comm` (field 2) can
/// contain spaces and `)`, so parse the remainder after the last `") "`.
fn proc_state_start(pid: u32) -> Option<(char, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    let after = stat.rsplit_once(") ")?.1;
    let fields: Vec<&str> = after.split_whitespace().collect();
    let state = fields.first()?.chars().next()?;
    let start = fields.get(19)?.parse::<u64>().ok()?; // field 22 = index 19 after "pid (comm) "
    Some((state, start))
}

/// Read `comm` (the executable basename, field 2 of `/proc/<pid>/stat`) — the text between
/// the FIRST `(` and the LAST `)`, which tolerates a `comm` containing `(`/`)`/spaces.
fn proc_comm(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    (open < close).then(|| stat[open + 1..close].to_string())
}

/// A terminal/zombie state means the process is gone for our purposes: `Z` (zombie,
/// SIGKILL'd-but-unreaped) and the rare dead states `X`/`x`. `/proc/<pid>` still exists in
/// these windows, so a bare existence check spuriously reports "running" (the #628 flake).
fn is_dead_state(state: char) -> bool {
    matches!(state, 'Z' | 'X' | 'x')
}

/// True iff the SAME process (matched by pid + captured `start_time`) is still present and
/// not in a dead state. Defeats BOTH the post-kill zombie window and PID reuse — the two
/// causes of the #628 flake. `start_time` is `None` when the process was already gone at capture.
fn same_process_running(pid: u32, start_time: Option<u64>) -> bool {
    let Some(start) = start_time else {
        return false;
    };
    matches!(proc_state_start(pid), Some((state, st)) if !is_dead_state(state) && st == start)
}

/// `pidfd_open(2)` — returns a fd that refers to THIS exact process for its whole lifetime.
/// Unlike a bare PID, a pidfd never aliases a reused PID, so signalling through it can never
/// hit a stranger. Returns `None` if the process is already gone.
fn pidfd_open(pid: u32) -> Option<i32> {
    // SAFETY: pidfd_open has no memory effects; we check the return value.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
    if fd < 0 {
        None
    } else {
        Some(fd as i32)
    }
}

/// A child process tracked by `(pid, start_time)` for liveness checks plus a `pidfd` for
/// race-free signalling. Liveness survives the post-kill zombie window and PID reuse under
/// parallel load (#628); kills target the exact captured process, never a reused PID.
///
/// `Copy` for ergonomics: the `pidfd` is intentionally never closed (test-lifetime leak of
/// at most three fds — firecracker/pasta/holder — reclaimed when the test process exits).
#[derive(Clone, Copy, Debug)]
struct Tracked {
    pid: u32,
    start: u64,
    pidfd: i32,
}

impl Tracked {
    /// Capture identity for a live pid; `None` if it is already gone/unreadable. Opens the
    /// pidfd FIRST so the handle is pinned to the process observed at this instant.
    fn capture(pid: u32) -> Option<Self> {
        let pidfd = pidfd_open(pid)?;
        let Some((_, start)) = proc_state_start(pid) else {
            // Process died between pidfd_open and the stat read; drop the (now-useless) fd.
            // SAFETY: fd was just returned by pidfd_open and is not used elsewhere.
            unsafe { libc::close(pidfd) };
            return None;
        };
        Some(Tracked { pid, start, pidfd })
    }
    /// Is this exact process still present and not in a dead/zombie state?
    fn running(&self) -> bool {
        same_process_running(self.pid, Some(self.start))
    }
    /// What has happened to this exact process: see [`Fate`]. A pid that is gone, or that
    /// now names a different process, is `Dead`.
    fn fate(&self) -> Fate {
        match proc_sample(self.pid) {
            Some(s) if s.start == self.start => {
                fate_from_proc(s.state, s.flags, s.sig_pending, s.shared_pending)
            }
            _ => Fate::Dead,
        }
    }
    /// Send `sig` to the exact captured process through its pidfd.
    fn signal(&self, sig: libc::c_int) -> std::io::Result<()> {
        // SAFETY: pidfd is a valid open fd; the siginfo arg is NULL (kernel synthesises it).
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.pidfd as libc::c_long,
                sig as libc::c_long,
                std::ptr::null::<libc::siginfo_t>(),
                0 as libc::c_long,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    /// SIGKILL the exact captured process via its pidfd. No-op (ESRCH) if already dead, and
    /// can NEVER signal a reused stranger PID because the pidfd refers to the original process.
    fn kill_if_running(&self) {
        // SAFETY: pidfd is a valid open fd; the siginfo arg is NULL (kernel synthesises it).
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.pidfd as libc::c_long,
                libc::SIGKILL as libc::c_long,
                std::ptr::null::<libc::siginfo_t>(),
                0 as libc::c_long,
            );
        }
    }
    /// Close the pidfd. Only used on a discovery rejection path (the process turned out not to
    /// be ours), where keeping the fd would be a genuine leak rather than an intended one.
    fn close(self) {
        // SAFETY: pidfd is a valid open fd owned here and not used after this point.
        unsafe { libc::close(self.pidfd) };
    }
}

/// `PF_EXITING` (include/linux/sched.h): `do_exit()` sets it in `exit_signals()`, before any
/// teardown, and nothing clears it. Field 9 of `/proc/<pid>/stat`.
const PF_EXITING: u64 = 0x0000_0004;

/// SIGKILL's bit in the `SigPnd`/`ShdPnd` masks of `/proc/<pid>/status` (bit `signo - 1`).
const SIGKILL_PENDING: u64 = 1 << (libc::SIGKILL - 1);

/// What has happened to a process after its parent was SIGKILLed.
///
/// "Still has a `/proc` entry and is not a zombie" is not "survived". A process the kernel
/// has sent SIGKILL runs none of its own code again, but the kernel still has to finish its
/// exit, and that can wait on a global lock: closing a TAP fd takes `rtnl_lock`
/// (`tun_chr_close`), so pasta's and Firecracker's exits queue behind any long holder of it.
/// #1559 was that: pasta had been killed and was still exiting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fate {
    /// No SIGKILL pending and not exiting: nothing has told this process to die.
    Running,
    /// SIGKILL is pending or the process is inside `do_exit()`, and it is not a zombie yet.
    Dying,
    /// Zombie, dead, reaped, or its pid now names a different process.
    Dead,
}

/// Classify one procfs sample: `state` and `flags` from `/proc/<pid>/stat`, the two pending
/// masks from `/proc/<pid>/status`.
fn fate_from_proc(state: char, flags: u64, sig_pending: u64, shared_pending: u64) -> Fate {
    if is_dead_state(state) {
        Fate::Dead
    } else if flags & PF_EXITING != 0 || (sig_pending | shared_pending) & SIGKILL_PENDING != 0 {
        Fate::Dying
    } else {
        Fate::Running
    }
}

/// One read of `/proc/<pid>/stat` and `/proc/<pid>/status`.
struct ProcSample {
    state: char,
    flags: u64,
    start: u64,
    sig_pending: u64,
    shared_pending: u64,
}

/// `None` only when the pid is gone. A file that exists but does not parse panics instead:
/// reading it as "gone" would report a live process as dead.
fn proc_sample(pid: u32) -> Option<ProcSample> {
    let gone = |e: &std::io::Error| {
        e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH)
    };
    let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(s) => s,
        Err(e) if gone(&e) => return None,
        Err(e) => panic!("reading /proc/{pid}/stat: {e}"),
    };
    let status = match std::fs::read_to_string(format!("/proc/{pid}/status")) {
        Ok(s) => s,
        Err(e) if gone(&e) => return None,
        Err(e) => panic!("reading /proc/{pid}/status: {e}"),
    };
    // Fields after "pid (comm) ": state, ppid, pgrp, session, tty_nr, tpgid, flags (field 9),
    // ..., starttime (field 22).
    let fields: Vec<&str> = stat
        .rsplit_once(") ")
        .unwrap_or_else(|| panic!("unparsable /proc/{pid}/stat: {stat:?}"))
        .1
        .split_whitespace()
        .collect();
    let field = |i: usize| {
        fields
            .get(i)
            .and_then(|f| f.parse::<u64>().ok())
            .unwrap_or_else(|| panic!("field {} of /proc/{pid}/stat: {stat:?}", i + 3))
    };
    let mask = |key: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .and_then(|v| u64::from_str_radix(v.trim(), 16).ok())
            .unwrap_or_else(|| panic!("no {key} in /proc/{pid}/status"))
    };
    Some(ProcSample {
        state: fields
            .first()
            .and_then(|s| s.chars().next())
            .unwrap_or_else(|| panic!("no state in /proc/{pid}/stat: {stat:?}")),
        flags: field(6),
        start: field(19),
        sig_pending: mask("SigPnd:"),
        shared_pending: mask("ShdPnd:"),
    })
}

/// What a process that has not finished exiting is doing, for the failure message: its
/// state, flags and pending masks, where it sleeps, and its kernel stack (readable as root).
/// A file that cannot be read says so rather than printing nothing.
fn exit_diagnostics(pid: u32) -> String {
    let read = |path: String| {
        std::fs::read_to_string(&path)
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|e| format!("<{path} unreadable: {e}>"))
    };
    let sample = match proc_sample(pid) {
        Some(s) => format!(
            "state={} flags={:#x} SigPnd={:#x} ShdPnd={:#x}",
            s.state, s.flags, s.sig_pending, s.shared_pending
        ),
        None => "gone".to_string(),
    };
    format!(
        "{sample}; wchan={}; loadavg={}; kernel stack:\n{}",
        read(format!("/proc/{pid}/wchan")),
        read("/proc/loadavg".to_string()),
        read(format!("/proc/{pid}/stack"))
    )
}

/// How long the kernel may take to finish a SIGKILLed child's exit, and to stop a child that
/// is asleep in D. In CI run 42098530199 (#1559) a host-wide stall held exits that close a
/// TAP fd for up to 4.55 s and namespace creations for up to 6.34 s.
const EXIT_BOUND: Duration = Duration::from_secs(30);

/// A `sleep` that joins the process group `pid` leads, killed and reaped when dropped.
struct Anchor(std::process::Child);

impl Drop for Anchor {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Put a child of this test into the process group of `pid`, which must lead a group of its
/// own in this test's session. With a member whose parent is outside the group, the group
/// is not orphaned when `pid`'s parent dies.
fn anchor_process_group(pid: u32) -> Result<Anchor> {
    use std::os::unix::process::CommandExt;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .with_context(|| format!("reading /proc/{pid}/stat"))?;
    // After the command name, which may hold spaces: state, ppid, pgrp.
    let pgid: i32 = stat
        .rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().nth(2))
        .and_then(|field| field.parse().ok())
        .with_context(|| format!("no process group in /proc/{pid}/stat"))?;
    anyhow::ensure!(
        pgid == pid as i32,
        "PID {pid} is in process group {pgid}, not one of its own"
    );
    let mut command = Command::new("sleep");
    command.arg("600").process_group(pgid);
    common::set_test_pdeathsig_std(&mut command);
    let anchor = command
        .spawn()
        .with_context(|| format!("starting an anchor in process group {pgid}"))?;
    Ok(Anchor(anchor))
}

/// SIGKILLs every tracked process when dropped, on unwinding as well as on return.
struct KillOnDrop<const N: usize>([Tracked; N]);

impl<const N: usize> Drop for KillOnDrop<N> {
    fn drop(&mut self) {
        for t in &self.0 {
            t.kill_if_running();
        }
    }
}

/// Sample `fate(i)` for each of `N` processes until each has been seen other than `Running`
/// at least once, or `bound` passes, and say which were. One such sample is proof that the
/// process was sent SIGKILL, so it is kept: a later sample can read stat before PF_EXITING is
/// set and status after the reap has cleared the pending masks, which reads as `Running`.
fn seen_signalled<const N: usize>(
    mut fate: impl FnMut(usize) -> Fate,
    bound: Duration,
) -> [bool; N] {
    let start = std::time::Instant::now();
    let mut seen = [false; N];
    loop {
        for (i, s) in seen.iter_mut().enumerate() {
            *s |= fate(i) != Fate::Running;
        }
        if seen.iter().all(|s| *s) || start.elapsed() >= bound {
            return seen;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// True iff the tracked process (if any) is still running.
fn opt_running(t: Option<Tracked>) -> bool {
    t.is_some_and(|p| p.running())
}

/// Send a signal to a process
/// SIGTERM, await the exit, escalate only if it hangs.
///
/// `Child::kill()` is SIGKILL, which fcvm's `cleanup_vm` cannot survive — so a
/// fixture torn down with it leaks the VM's state file AND its multi-GB reflinked
/// `vm-disks/<vm_id>` directory every run, which is exactly the artifact class the
/// tests in this file exist to police. No process leaks (pdeathsig reaps the
/// tree), so the leak is invisible to every stray-VM guard.
///
/// Signal first, `wait()` second. `Child::kill()` is `start_kill()` + `wait()`, so
/// it REAPS — a `kill_process(pid)` issued afterwards targets a freed PID, which
/// is precisely the bare-PID signalling this file's #628 tests exist to forbid.
async fn graceful_shutdown(child: &mut tokio::process::Child, pid: u32) {
    let _ = send_signal(pid, "TERM");
    if tokio::time::timeout(Duration::from_secs(30), child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
    }
}

fn send_signal(pid: u32, signal: &str) -> Result<()> {
    let output = Command::new("kill")
        .arg(format!("-{}", signal))
        .arg(pid.to_string())
        .output()
        .context("running kill command")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("kill failed: {}", stderr);
    }
    Ok(())
}

/// Test that SIGINT properly kills the VM and cleans up firecracker
///
/// NOTE: This test tracks SPECIFIC PIDs rather than global process counts to work
/// correctly when running in parallel with other tests.
#[cfg(feature = "privileged-tests")]
#[test]
fn test_sigint_kills_firecracker_bridged() -> Result<()> {
    println!("\ntest_sigint_kills_firecracker_bridged");

    // Start fcvm in background
    let fcvm_path = common::find_fcvm_binary()?;
    let (vm_name, _, _, _) = common::unique_names("signal-int");
    let mut cmd = Command::new(&fcvm_path);
    cmd.args([
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "bridged",
        // One-shot test: boot, send a signal, verify cleanup. It never restores
        // a snapshot, so skip the pre-start snapshot create (#618) — under
        // SnapshotEnabled CI its ~1GB memory dump can exceed the health-wait
        // budget when this VM is first-to-create under disk contention.
        "--no-snapshot",
        common::TEST_IMAGE,
    ]);
    common::set_test_pdeathsig_std(&mut cmd);
    let mut fcvm = cmd.spawn().context("spawning fcvm")?;

    let fcvm_pid = fcvm.id();
    println!("Started fcvm with PID: {}", fcvm_pid);

    // Wait for VM to become healthy (max 60 seconds)
    let start = std::time::Instant::now();
    let mut healthy = false;
    while start.elapsed() < Duration::from_secs(120) {
        std::thread::sleep(common::POLL_INTERVAL);

        // IMPORTANT: Use --pid to query only OUR VM, not all VMs (parallel test safety)
        let output = Command::new(&fcvm_path)
            .args(["ls", "--json", "--pid", &fcvm_pid.to_string()])
            .output()
            .context("running fcvm ls")?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        if is_vm_healthy(&stdout) {
            healthy = true;
            println!("VM is healthy after {:?}", start.elapsed());
            break;
        }
    }

    if !healthy {
        // Kill fcvm gracefully if it didn't become healthy
        fcvm::utils::graceful_kill(fcvm_pid, 2000);
        let _ = fcvm.wait();
        anyhow::bail!("VM did not become healthy within 60 seconds");
    }

    // Find the specific firecracker process for THIS VM
    let our_fc_pid = find_firecracker_for_fcvm(fcvm_pid);
    println!("Our firecracker PID: {:?}", our_fc_pid);

    // Verify firecracker is running
    assert!(
        our_fc_pid.is_some(),
        "should have started a firecracker process"
    );
    let fc = our_fc_pid.unwrap();
    let fc_pid = fc.pid;
    assert!(fc.running(), "firecracker should be running before SIGINT");

    // Send SIGINT to fcvm (simulates Ctrl-C)
    println!("Sending SIGINT to fcvm (PID {})", fcvm_pid);
    send_signal(fcvm_pid, "INT").context("sending SIGINT to fcvm")?;

    // Wait for fcvm to exit (max 30 seconds — cleanup can be slow under CI load)
    let start = std::time::Instant::now();
    let mut exited = false;
    while start.elapsed() < Duration::from_secs(30) {
        match fcvm.try_wait() {
            Ok(Some(status)) => {
                println!("fcvm exited with status: {:?}", status);
                exited = true;
                break;
            }
            Ok(None) => {
                std::thread::sleep(common::POLL_INTERVAL);
            }
            Err(e) => {
                println!("Error waiting for fcvm: {}", e);
                break;
            }
        }
    }

    if !exited {
        println!("fcvm didn't exit after SIGINT, killing forcefully");
        let _ = fcvm.kill();
        let _ = fcvm.wait();
    }

    // Poll for firecracker cleanup (max 15 seconds — under CI load, cleanup can be slow)
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(15) {
        if !fc.running() {
            break;
        }
        std::thread::sleep(common::POLL_INTERVAL);
    }

    // Check if our specific firecracker is still running
    let still_running = fc.running();
    if still_running {
        // This is a bug - firecracker should have been killed
        println!(
            "BUG: firecracker (PID {}) is still running after fcvm exit!",
            fc_pid
        );
        // Clean up for the test (race-free: pidfd targets the exact captured process)
        fc.kill_if_running();
    }
    assert!(
        !still_running,
        "firecracker (PID {}) should be killed when fcvm receives SIGINT",
        fc_pid
    );

    // Verify fcvm process itself is gone
    // fcvm.wait()/kill above already reaped the exact child; a bare /proc check here would
    // only risk a PID-reuse false failure, so we don't re-assert it.

    println!("test_sigint_kills_firecracker_bridged PASSED");
    Ok(())
}

/// Test that SIGTERM properly kills the VM and cleans up firecracker
///
/// NOTE: This test tracks SPECIFIC PIDs rather than global process counts to work
/// correctly when running in parallel with other tests.
#[cfg(feature = "privileged-tests")]
#[test]
fn test_sigterm_kills_firecracker_bridged() -> Result<()> {
    println!("\ntest_sigterm_kills_firecracker_bridged");

    // Start fcvm in background
    let fcvm_path = common::find_fcvm_binary()?;
    let (vm_name, _, _, _) = common::unique_names("signal-term");
    let mut cmd = Command::new(&fcvm_path);
    cmd.args([
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "bridged",
        // One-shot test: boot, send a signal, verify cleanup. It never restores
        // a snapshot, so skip the pre-start snapshot create (#618) — under
        // SnapshotEnabled CI its ~1GB memory dump can exceed the health-wait
        // budget when this VM is first-to-create under disk contention.
        "--no-snapshot",
        common::TEST_IMAGE,
    ]);
    common::set_test_pdeathsig_std(&mut cmd);
    let mut fcvm = cmd.spawn().context("spawning fcvm")?;

    let fcvm_pid = fcvm.id();
    println!("Started fcvm with PID: {}", fcvm_pid);

    // Wait for VM to become healthy (max 60 seconds)
    // IMPORTANT: Use --pid to query only OUR VM, not all VMs (parallel test safety)
    let start = std::time::Instant::now();
    let mut healthy = false;
    while start.elapsed() < Duration::from_secs(120) {
        std::thread::sleep(common::POLL_INTERVAL);

        let output = Command::new(&fcvm_path)
            .args(["ls", "--json", "--pid", &fcvm_pid.to_string()])
            .output()
            .context("running fcvm ls")?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        if is_vm_healthy(&stdout) {
            healthy = true;
            println!("VM is healthy after {:?}", start.elapsed());
            break;
        }
    }

    if !healthy {
        fcvm::utils::graceful_kill(fcvm_pid, 2000);
        let _ = fcvm.wait();
        anyhow::bail!("VM did not become healthy within 60 seconds");
    }

    // Find the specific firecracker process for THIS VM
    let our_fc_pid = find_firecracker_for_fcvm(fcvm_pid);
    println!("Our firecracker PID: {:?}", our_fc_pid);

    // Verify firecracker is running
    assert!(
        our_fc_pid.is_some(),
        "should have started a firecracker process"
    );
    let fc = our_fc_pid.unwrap();
    let fc_pid = fc.pid;

    // Send SIGTERM to fcvm
    println!("Sending SIGTERM to fcvm (PID {})", fcvm_pid);
    send_signal(fcvm_pid, "TERM").context("sending SIGTERM to fcvm")?;

    // Wait for fcvm to exit (max 30 seconds — cleanup can be slow under CI load)
    let start = std::time::Instant::now();
    let mut exited = false;
    while start.elapsed() < Duration::from_secs(30) {
        match fcvm.try_wait() {
            Ok(Some(status)) => {
                println!("fcvm exited with status: {:?}", status);
                exited = true;
                break;
            }
            Ok(None) => {
                std::thread::sleep(common::POLL_INTERVAL);
            }
            Err(_) => break,
        }
    }

    if !exited {
        println!("fcvm didn't exit after SIGTERM, killing forcefully");
        let _ = fcvm.kill();
        let _ = fcvm.wait();
    }

    // Poll for firecracker cleanup (max 15 seconds — under CI load, cleanup can be slow)
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(15) {
        if !fc.running() {
            break;
        }
        std::thread::sleep(common::POLL_INTERVAL);
    }

    // Check if our specific firecracker is still running
    let still_running = fc.running();
    if still_running {
        println!(
            "BUG: firecracker (PID {}) is still running after fcvm exit!",
            fc_pid
        );
        // Clean up for the test (race-free: pidfd targets the exact captured process)
        fc.kill_if_running();
    }
    assert!(
        !still_running,
        "firecracker (PID {}) should be killed when fcvm receives SIGTERM",
        fc_pid
    );

    // Verify fcvm process itself is gone
    // fcvm.wait()/kill above already reaped the exact child; a bare /proc check here would
    // only risk a PID-reuse false failure, so we don't re-assert it.

    println!("test_sigterm_kills_firecracker_bridged PASSED");
    Ok(())
}

/// Test that SIGTERM properly kills the VM and cleans up ALL resources in rootless mode
/// This includes: firecracker, pasta, namespace holder, and state files
///
/// NOTE: This test tracks SPECIFIC PIDs rather than global process counts to work
/// correctly when running in parallel with other tests.
#[test]
fn test_sigterm_cleanup_rootless() -> Result<()> {
    println!("\ntest_sigterm_cleanup_rootless");

    // Start fcvm in rootless mode
    let fcvm_path = common::find_fcvm_binary()?;
    let (vm_name, _, _, _) = common::unique_names("cleanup-rootless");
    let mut cmd = Command::new(&fcvm_path);
    cmd.args([
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "rootless",
        // One-shot test (boot, signal, verify cleanup); never restores a
        // snapshot, so skip the pre-start snapshot create (#618).
        "--no-snapshot",
        common::TEST_IMAGE,
    ]);
    common::set_test_pdeathsig_std(&mut cmd);
    let mut fcvm = cmd.spawn().context("spawning fcvm")?;

    let fcvm_pid = fcvm.id();
    println!("Started fcvm with PID: {}", fcvm_pid);

    // Wait for VM to become healthy (max 60 seconds)
    // IMPORTANT: Use --pid to query only OUR VM, not all VMs (parallel test safety)
    let start = std::time::Instant::now();
    let mut healthy = false;
    while start.elapsed() < Duration::from_secs(120) {
        std::thread::sleep(common::POLL_INTERVAL);

        let output = Command::new(&fcvm_path)
            .args(["ls", "--json", "--pid", &fcvm_pid.to_string()])
            .output()
            .context("running fcvm ls")?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        if is_vm_healthy(&stdout) {
            healthy = true;
            println!("VM is healthy after {:?}", start.elapsed());
            break;
        }
    }

    if !healthy {
        fcvm::utils::graceful_kill(fcvm_pid, 2000);
        let _ = fcvm.wait();
        anyhow::bail!("VM did not become healthy within 60 seconds");
    }

    // Find the specific firecracker process for THIS VM by looking for our VM name pattern
    // The VM ID contains the unique name prefix, so we can find our specific process
    let our_fc_pid = find_firecracker_for_fcvm(fcvm_pid);
    let our_pasta_pid = find_pasta_for_fcvm(fcvm_pid);
    println!(
        "Our processes: firecracker={:?}, pasta={:?}",
        our_fc_pid, our_pasta_pid
    );

    // Verify we found our firecracker process
    assert!(
        our_fc_pid.is_some(),
        "should have started a firecracker process"
    );

    // Send SIGTERM to fcvm
    println!("Sending SIGTERM to fcvm (PID {})", fcvm_pid);
    send_signal(fcvm_pid, "TERM").context("sending SIGTERM to fcvm")?;

    // Wait for fcvm to exit (max 60 seconds — snapshot abort + cleanup can be slow)
    // When snapshots are enabled, SIGTERM may arrive during snapshot creation.
    // The abortable snapshot code cancels the in-flight snapshot before cleanup.
    let start = std::time::Instant::now();
    let mut exited = false;
    while start.elapsed() < Duration::from_secs(60) {
        match fcvm.try_wait() {
            Ok(Some(status)) => {
                println!("fcvm exited with status: {:?}", status);
                exited = true;
                break;
            }
            Ok(None) => {
                std::thread::sleep(common::POLL_INTERVAL);
            }
            Err(_) => break,
        }
    }

    if !exited {
        println!("fcvm didn't exit after SIGTERM, killing forcefully");
        let _ = fcvm.kill();
        let _ = fcvm.wait();
    }

    // Poll for child process cleanup (max 15 seconds — snapshot abort may extend cleanup)
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(15) {
        let fc_alive = opt_running(our_fc_pid);
        let pasta_alive = opt_running(our_pasta_pid);
        if !fc_alive && !pasta_alive {
            break;
        }
        std::thread::sleep(common::POLL_INTERVAL);
    }

    // Verify our SPECIFIC processes are cleaned up
    if let Some(fc) = our_fc_pid {
        let still_running = fc.running();
        assert!(
            !still_running,
            "our firecracker (PID {}) should be killed after SIGTERM",
            fc.pid
        );
        println!("Firecracker PID {} correctly cleaned up", fc.pid);
    }

    if let Some(pasta) = our_pasta_pid {
        let still_running = pasta.running();
        assert!(
            !still_running,
            "our pasta (PID {}) should be killed after SIGTERM",
            pasta.pid
        );
        println!("pasta PID {} correctly cleaned up", pasta.pid);
    }

    // Verify fcvm process itself is gone
    // fcvm.wait()/kill above already reaped the exact child; a bare /proc check here would
    // only risk a PID-reuse false failure, so we don't re-assert it.

    println!("test_sigterm_cleanup_rootless PASSED");
    Ok(())
}

/// SIGKILL on fcvm must reap the ENTIRE rootless process tree via PR_SET_PDEATHSIG:
/// Firecracker, the namespace holder, AND pasta.
///
/// Unlike SIGTERM/SIGINT, SIGKILL cannot be caught — fcvm gets no chance to run cleanup
/// code, so nothing in `cleanup_vm` executes. Each child survives or dies purely on whether
/// its own `pre_exec` armed `PR_SET_PDEATHSIG(SIGKILL)`; teardown is per-hop, and one
/// unprotected hop orphans everything under it.
///
/// pasta is asserted here because it is the hop that most recently gained its own
/// pdeathsig, and because an orphaned pasta is worse than wasted memory: it would keep
/// listening on the loopback IP:port it was forwarding for a VM that no longer exists, and
/// loopback IPs are allocated sequentially and recycled, so a later clone can be handed the
/// same address while the old listener is still bound.
///
/// The test checks each hop's own pdeathsig, then the end state. The three children are
/// stopped before fcvm is killed. A stopped process runs none of its own code, so passt's PID
/// watch (pasta exits once the holder's PID is gone) cannot end pasta, and only a SIGKILL the
/// kernel sends can end any of them. Without the stop, pasta also died with its `pre_exec`
/// removed, through that PID watch, and the hop's pdeathsig went unchecked.
///
/// It then tells "never sent SIGKILL" apart from "sent SIGKILL, still exiting" (`Fate`). The
/// first is the leak this test exists for, and its check takes no timing. The second is the
/// kernel finishing an exit, which can wait seconds on a host-wide lock (#1559: a pasta that
/// had been killed was still exiting when a 5 s limit expired, and was reported as a
/// survivor), so it has its own bound and prints the kernel stack of anything still exiting.
#[test]
fn test_sigkill_reaps_rootless_vm_tree() -> Result<()> {
    println!("\ntest_sigkill_reaps_rootless_vm_tree");

    let fcvm_path = common::find_fcvm_binary()?;
    let (vm_name, _, _, _) = common::unique_names("sigkill-rootless");
    let mut cmd = Command::new(&fcvm_path);
    cmd.args([
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "rootless",
        // One-shot test (boot, signal, verify cleanup); never restores a
        // snapshot, so skip the pre-start snapshot create (#618).
        "--no-snapshot",
        common::TEST_IMAGE,
    ]);
    common::set_test_pdeathsig_std(&mut cmd);
    let mut fcvm = cmd.spawn().context("spawning fcvm")?;

    let fcvm_pid = fcvm.id();
    println!("Started fcvm with PID: {}", fcvm_pid);

    // Wait for VM to become healthy
    let start = std::time::Instant::now();
    let mut healthy = false;
    while start.elapsed() < Duration::from_secs(120) {
        std::thread::sleep(common::POLL_INTERVAL);

        let output = Command::new(&fcvm_path)
            .args(["ls", "--json", "--pid", &fcvm_pid.to_string()])
            .output()
            .context("running fcvm ls")?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        if is_vm_healthy(&stdout) {
            healthy = true;
            println!("VM is healthy after {:?}", start.elapsed());
            break;
        }
    }

    if !healthy {
        fcvm::utils::graceful_kill(fcvm_pid, 2000);
        let _ = fcvm.wait();
        anyhow::bail!("VM did not become healthy within 120 seconds");
    }

    // Find the specific child processes for THIS VM. A healthy rootless VM ALWAYS has all
    // three, so a missing one is a failure, not a reason to skip an assertion — silently
    // not-asserting is how an orphaned pasta stayed invisible in the first place.
    // Each is tracked by (pid, start_time) + pidfd so the post-kill checks survive both the
    // SIGKILL'd-but-unreaped zombie window and PID reuse under parallel load (#628).
    //
    // Bailing out of here must tear the VM down first. `set_test_pdeathsig_std` only fires
    // when the whole test BINARY exits, which can be many minutes and many tests away — so
    // an early return would leave a live microVM holding a loopback port for the rest of
    // the run, i.e. exactly the leak this test exists to catch.
    let discover = || -> Result<(Tracked, Tracked, Tracked)> {
        let fc = find_firecracker_for_fcvm(fcvm_pid)
            .context("no firecracker process found under this fcvm")?;
        let holder =
            find_holder_for_fcvm(fcvm_pid).context("no namespace holder found under this fcvm")?;
        let pasta =
            find_pasta_for_fcvm(fcvm_pid).context("no pasta process found under this fcvm")?;
        anyhow::ensure!(fc.running(), "firecracker should be running before SIGKILL");
        anyhow::ensure!(holder.running(), "holder should be running before SIGKILL");
        anyhow::ensure!(pasta.running(), "pasta should be running before SIGKILL");
        Ok((fc, holder, pasta))
    };
    let (fc, holder, pasta) = match discover() {
        Ok(tree) => tree,
        Err(e) => {
            fcvm::utils::graceful_kill(fcvm_pid, 2000);
            let _ = fcvm.wait();
            return Err(e);
        }
    };
    println!(
        "Our tree: firecracker={}, holder={}, pasta={}",
        fc.pid, holder.pid, pasta.pid
    );
    let tree = [("firecracker", fc), ("holder", holder), ("pasta", pasta)];
    // From the first SIGSTOP on, every exit from this test, a panic included, SIGKILLs the
    // three children through their pidfds: a stopped child whose pdeathsig is missing would
    // otherwise stay stopped for ever, since passt's PID watch cannot run in it either.
    let _children = KillOnDrop(tree.map(|(_, t)| t));
    let abandon = |fcvm: &mut std::process::Child| {
        let _ = fcvm.kill();
        let _ = fcvm.wait();
    };

    // Each child is the only member of its own process group, so fcvm's death would orphan
    // that group, and the kernel sends a stopped member of a newly orphaned group SIGHUP and
    // SIGCONT. Continued, the holder reads end-of-file on its channel and exits by itself
    // (and so would anything SIGHUP ends), with no parent-death signal involved. An anchor
    // in each group, whose parent is this test, keeps the group from being orphaned: the
    // stopped child then stays stopped unless the kernel kills it.
    let mut anchors = Vec::new();
    for (role, t) in &tree {
        match anchor_process_group(t.pid) {
            Ok(anchor) => anchors.push(anchor),
            Err(e) => {
                abandon(&mut fcvm);
                return Err(e).with_context(|| format!("anchoring the {role}'s process group"));
            }
        }
    }

    // Stop all three first. A stopped process runs none of its own code, so passt's PID watch
    // (pasta exits once the holder's PID is gone) cannot end pasta, and the only thing that
    // can end any of them is a SIGKILL from the kernel: the parent-death signal its hop armed.
    for (role, t) in &tree {
        if let Err(e) = t.signal(libc::SIGSTOP) {
            abandon(&mut fcvm);
            anyhow::bail!("SIGSTOP to {} (PID {}): {}", role, t.pid, e);
        }
    }
    // A child asleep in D (the stall described under EXIT_BOUND) stops when it wakes.
    let stop_deadline = std::time::Instant::now() + EXIT_BOUND;
    while !tree
        .iter()
        .all(|(_, t)| matches!(proc_sample(t.pid), Some(s) if s.start == t.start && s.state == 'T'))
    {
        if std::time::Instant::now() > stop_deadline {
            abandon(&mut fcvm);
            anyhow::bail!("the VM tree did not reach the stopped state within {EXIT_BOUND:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    println!("Sending SIGKILL to fcvm (PID {})", fcvm_pid);
    if let Err(e) = send_signal(fcvm_pid, "KILL") {
        abandon(&mut fcvm);
        return Err(e).context("sending SIGKILL to fcvm");
    }
    let _ = fcvm.wait();
    let killed = std::time::Instant::now();
    println!("fcvm process reaped");
    // The anchors outlive fcvm: that is what kept each group from being orphaned by its
    // death. They go when this test returns.
    let _anchors = anchors;

    // 1. Delivery. fcvm's exit sent each child its parent-death signal before wait() returned,
    // so each one already has SIGKILL pending or is inside do_exit(). A child without it is
    // still stopped with nothing pending and stays Running for ever, so this check does not
    // depend on how long anything takes; the bound only covers the few instructions between
    // dequeueing SIGKILL and setting PF_EXITING, where neither is visible.
    //
    // One sample showing Dying or Dead is proof, so it is latched: a later sample can read
    // stat before PF_EXITING is set and status after the reap has cleared the pending masks,
    // and that mixed sample would read as Running.
    let signalled = seen_signalled::<3>(|i| tree[i].1.fate(), Duration::from_secs(10));
    let unsignalled: Vec<String> = tree
        .iter()
        .zip(signalled)
        .filter(|(_, s)| !s)
        .map(|((role, t), _)| format!("{} (PID {})", role, t.pid))
        .collect();
    if !unsignalled.is_empty() {
        abandon(&mut fcvm);
    }
    assert!(
        unsignalled.is_empty(),
        "fcvm was SIGKILLed and these children were never sent SIGKILL: {:?}. Each was stopped \
         first, so passt's PID watch could not end pasta and only the kernel could; their \
         hop did not arm PR_SET_PDEATHSIG, or something cleared it after it was armed.",
        unsignalled
    );

    // 2. Completion. The kernel finishes each exit, and it can wait on a global lock first:
    // closing a TAP fd takes rtnl_lock, which pasta's and Firecracker's exits both do. In
    // #1559 this test's old 5 s limit expired on a pasta that had already been killed, during
    // a stall EXIT_BOUND's comment measures. The bound still fails on an exit the kernel
    // never finishes, and prints the kernel stack of anything still exiting after 5 s.
    const REPORT_AFTER: Duration = Duration::from_secs(5);
    let mut exited: [Option<Duration>; 3] = [None; 3];
    let mut reported = false;
    while killed.elapsed() < EXIT_BOUND {
        for (i, (_, t)) in tree.iter().enumerate() {
            if exited[i].is_none() && t.fate() == Fate::Dead {
                exited[i] = Some(killed.elapsed());
            }
        }
        if exited.iter().all(Option::is_some) {
            break;
        }
        if !reported && killed.elapsed() > REPORT_AFTER {
            reported = true;
            for (i, (role, t)) in tree.iter().enumerate() {
                if exited[i].is_none() {
                    println!(
                        "{} (PID {}) still exiting {:?} after fcvm's SIGKILL: {}",
                        role,
                        t.pid,
                        killed.elapsed(),
                        exit_diagnostics(t.pid)
                    );
                }
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    for (i, (role, t)) in tree.iter().enumerate() {
        match exited[i] {
            Some(d) => println!(
                "{} (PID {}) exited {:?} after fcvm was reaped",
                role, t.pid, d
            ),
            None => println!("{} (PID {}) {}", role, t.pid, exit_diagnostics(t.pid)),
        }
    }
    let stuck: Vec<String> = tree
        .iter()
        .zip(exited)
        .filter(|(_, e)| e.is_none())
        .map(|((role, t), _)| format!("{} (PID {})", role, t.pid))
        .collect();
    assert!(
        stuck.is_empty(),
        "these children were sent SIGKILL but the kernel had not finished their exit {:?} \
         later: {:?}. Their kernel stacks are printed above.",
        EXIT_BOUND,
        stuck
    );
    println!("firecracker, holder and pasta were all killed by the kernel and have exited");

    println!("test_sigkill_reaps_rootless_vm_tree PASSED");
    Ok(())
}

/// A namespace pool's holders and pastas die with the pool (`fcvm netpool serve`), each by
/// its own parent-death signal.
///
/// Same method as [`test_sigkill_reaps_rootless_vm_tree`]: every child is stopped before the
/// pool is killed, so a holder cannot exit on its owner's closed channel and passt's PID
/// watch cannot end a pasta, and each child's process group is anchored, so the kernel
/// does not continue it. Only a SIGKILL from the kernel ends a child then. A pooled
/// namespace has no VM's fcvm above it; the pool is the hop.
#[test]
fn test_sigkill_reaps_a_namespace_pools_holders_and_pastas() -> Result<()> {
    const SLOTS: usize = 2;
    let fcvm_path = common::find_fcvm_binary()?;
    let data_dir = std::path::PathBuf::from(format!(
        "/mnt/fcvm-btrfs/netpool-sigkill-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&data_dir)?;
    let mut cmd = Command::new(&fcvm_path);
    cmd.args(["netpool", "serve", "--slots", &SLOTS.to_string()])
        .env("FCVM_DATA_DIR", &data_dir);
    common::set_test_pdeathsig_std(&mut cmd);
    let mut pool = cmd.spawn().context("starting the pool")?;
    let pool_pid = pool.id();
    let abandon = |pool: &mut std::process::Child| {
        let _ = pool.kill();
        let _ = pool.wait();
        let _ = std::fs::remove_dir_all(&data_dir);
    };

    // Every namespace built: the pool says so, and it has a holder and a pasta for each.
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    loop {
        let stats = Command::new(&fcvm_path)
            .args(["netpool", "stats"])
            .env("FCVM_DATA_DIR", &data_dir)
            .output()?;
        let ready = serde_json::from_slice::<serde_json::Value>(&stats.stdout)
            .ok()
            .and_then(|stats| stats["ready"].as_u64());
        if ready == Some(SLOTS as u64) {
            break;
        }
        if std::time::Instant::now() > deadline || pool.try_wait()?.is_some() {
            abandon(&mut pool);
            anyhow::bail!("the pool did not build its namespaces (ready: {ready:?})");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut children: Vec<(String, Tracked)> = Vec::new();
    for pid in common::children_of(pool_pid) {
        if let Some(tracked) = Tracked::capture(pid) {
            children.push((proc_comm(pid).unwrap_or_default(), tracked));
        }
    }
    let holders = children
        .iter()
        .filter(|(comm, _)| comm == "fcvm-netns")
        .count();
    let pastas = children
        .iter()
        .filter(|(comm, _)| comm.starts_with("pasta"))
        .count();
    if (children.len(), holders, pastas) != (2 * SLOTS, SLOTS, SLOTS) {
        let found: Vec<&String> = children.iter().map(|(comm, _)| comm).collect();
        abandon(&mut pool);
        anyhow::bail!("the pool's children are {found:?}, not {SLOTS} holders and {SLOTS} pastas");
    }
    let tree: [(String, Tracked); 2 * SLOTS] = children
        .try_into()
        .unwrap_or_else(|_| unreachable!("counted above"));
    let _children = KillOnDrop([tree[0].1, tree[1].1, tree[2].1, tree[3].1]);

    let mut anchors = Vec::new();
    for (role, t) in &tree {
        match anchor_process_group(t.pid) {
            Ok(anchor) => anchors.push(anchor),
            Err(e) => {
                abandon(&mut pool);
                return Err(e).with_context(|| format!("anchoring the group of {role}"));
            }
        }
    }
    for (role, t) in &tree {
        if let Err(e) = t.signal(libc::SIGSTOP) {
            abandon(&mut pool);
            anyhow::bail!("SIGSTOP to {role} (PID {}): {e}", t.pid);
        }
    }
    let stop_deadline = std::time::Instant::now() + EXIT_BOUND;
    while !tree
        .iter()
        .all(|(_, t)| matches!(proc_sample(t.pid), Some(s) if s.start == t.start && s.state == 'T'))
    {
        if std::time::Instant::now() > stop_deadline {
            abandon(&mut pool);
            anyhow::bail!("the pool's children did not reach the stopped state");
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    send_signal(pool_pid, "KILL").context("sending SIGKILL to the pool")?;
    let _ = pool.wait();
    let killed = std::time::Instant::now();
    let _anchors = anchors;

    let signalled = seen_signalled::<4>(|i| tree[i].1.fate(), Duration::from_secs(10));
    let unsignalled: Vec<String> = tree
        .iter()
        .zip(signalled)
        .filter(|(_, s)| !s)
        .map(|((role, t), _)| format!("{role} (PID {})", t.pid))
        .collect();
    assert!(
        unsignalled.is_empty(),
        "the pool was SIGKILLed and these children were never sent SIGKILL: {unsignalled:?}. \
         Each was stopped first, so only the kernel could end it: its hop did not arm \
         PR_SET_PDEATHSIG, or it was not forked from a thread that lives as long as the pool."
    );
    while killed.elapsed() < EXIT_BOUND && tree.iter().any(|(_, t)| t.fate() != Fate::Dead) {
        std::thread::sleep(Duration::from_millis(10));
    }
    let stuck: Vec<String> = tree
        .iter()
        .filter(|(_, t)| t.fate() != Fate::Dead)
        .map(|(role, t)| format!("{role} (PID {}): {}", t.pid, exit_diagnostics(t.pid)))
        .collect();
    assert!(
        stuck.is_empty(),
        "sent SIGKILL but not gone {EXIT_BOUND:?} later: {stuck:?}"
    );
    let _ = std::fs::remove_dir_all(&data_dir);
    Ok(())
}

/// The `sudo` hop in the CI process tree must not break VM teardown.
///
/// `make test-root` runs cargo-nextest UNPRIVILEGED and elevates only the test binary, via
/// `CARGO_TARGET_*_RUNNER='sudo -E env PATH=... scripts/root-test-runner.sh'`. The resulting
/// tree is `nextest (uid 1000) -> sudo (ruid 1000) -> test binary (uid 0) -> fcvm -> firecracker`.
/// When nextest's `slow-timeout.terminate-after` fires it signals the test's process group —
/// but the kernel refuses uid 1000 -> uid 0 signals, so the ONLY member it can actually kill is
/// the `sudo` front-end, and SIGKILL cannot be caught, so `sudo` never forwards it. Everything
/// below `sudo` is orphaned to init and keeps running; because the test binary never dies, the
/// PR_SET_PDEATHSIG chain beneath it (test binary -> fcvm -> firecracker) never fires either.
/// A self-hosted runner accumulated ~490 live `firecracker` processes this way and wedged.
///
/// So this test reproduces that topology exactly — the real runner script, a real `sudo` hop, a
/// real VM — and SIGKILLs ONLY the `sudo` front-end, the single process nextest can reach.
/// Everything below it must be gone. Drop `setpriv --pdeathsig KILL` from the runner script and
/// this test fails with fcvm reparented to init and its Firecracker still serving a live VM.
#[cfg(feature = "privileged-tests")]
#[test]
fn test_root_test_runner_reaps_vm_when_sudo_is_killed() -> Result<()> {
    println!("\ntest_root_test_runner_reaps_vm_when_sudo_is_killed");

    // The SAME runner the Makefile installs as CARGO_TARGET_*_RUNNER — one source of truth.
    let runner = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/root-test-runner.sh");
    assert!(
        std::path::Path::new(runner).is_file(),
        "privileged test runner missing at {runner}"
    );

    let fcvm_path = common::find_fcvm_binary()?;
    let (vm_name, _, _, _) = common::unique_names("sudo-hop");
    let path_env = std::env::var("PATH").unwrap_or_default();

    // Never Stdio::piped() without a consumer (pipe-buffer deadlock); a file keeps the VM's
    // output for post-mortem.
    std::fs::create_dir_all("/tmp/fcvm-test-logs").ok();
    let log_path = format!("/tmp/fcvm-test-logs/{}.log", vm_name);
    let log = std::fs::File::create(&log_path).context("creating VM log file")?;

    // Reproduce the runner invocation verbatim: sudo -E env PATH=... <runner> <program> <args>.
    let mut sudo = Command::new("sudo")
        .args([
            "-E",
            "env",
            &format!("PATH={}", path_env),
            runner,
            fcvm_path.to_str().context("fcvm path is not UTF-8")?,
            "podman",
            "run",
            "--name",
            &vm_name,
            "--network",
            "rootless",
            // One-shot test (boot, signal, verify cleanup); never restores a snapshot,
            // so skip the pre-start snapshot create (#618).
            "--no-snapshot",
            common::TEST_IMAGE,
        ])
        .stdout(log.try_clone().context("cloning log file")?)
        .stderr(log)
        .spawn()
        .context("spawning sudo runner")?;

    let sudo_pid = sudo.id();
    println!("sudo front-end PID: {} (log: {})", sudo_pid, log_path);

    // fcvm replaces the runner's own image (env -> sh -> setpriv -> fcvm all exec in place),
    // so it is a descendant of sudo. Search by ancestry rather than assuming a direct child,
    // which also covers the pty path where sudo interposes a monitor process.
    let start = std::time::Instant::now();
    let fcvm = loop {
        if let Some(t) = find_descendant_by_comm(sudo_pid, "fcvm") {
            break t;
        }
        if start.elapsed() > Duration::from_secs(60) {
            let _ = sudo.kill();
            anyhow::bail!(
                "fcvm never appeared under the sudo runner (see {})",
                log_path
            );
        }
        std::thread::sleep(common::POLL_INTERVAL);
    };
    println!("fcvm PID under sudo: {}", fcvm.pid);

    // Wait for the VM to be fully up, so the kill lands on a real running microVM.
    let start = std::time::Instant::now();
    let mut healthy = false;
    while start.elapsed() < Duration::from_secs(180) {
        std::thread::sleep(common::POLL_INTERVAL);
        let output = Command::new(&fcvm_path)
            .args(["ls", "--json", "--pid", &fcvm.pid.to_string()])
            .output()
            .context("running fcvm ls")?;
        if is_vm_healthy(&String::from_utf8_lossy(&output.stdout)) {
            healthy = true;
            println!("VM is healthy after {:?}", start.elapsed());
            break;
        }
    }
    if !healthy {
        fcvm.kill_if_running();
        let _ = sudo.kill();
        let _ = sudo.wait();
        anyhow::bail!("VM did not become healthy within 180s (see {})", log_path);
    }

    let fc = find_firecracker_for_fcvm(fcvm.pid);
    assert!(
        fc.is_some(),
        "should have started a firecracker process under fcvm (PID {})",
        fcvm.pid
    );
    let fc = fc.unwrap();
    println!("firecracker PID: {}", fc.pid);

    // Exactly what cargo-nextest can reach: the sudo front-end, and nothing else.
    println!("SIGKILL to the sudo front-end (PID {}) only", sudo_pid);
    send_signal(sudo_pid, "KILL").context("sending SIGKILL to sudo")?;
    let _ = sudo.wait();

    // PR_SET_PDEATHSIG chain: sudo dies -> kernel SIGKILLs fcvm -> kernel SIGKILLs firecracker.
    // Each hop is one scheduler wakeup; 30s is orders of magnitude of headroom for a loaded runner.
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(30) {
        if !fcvm.running() && !fc.running() {
            break;
        }
        std::thread::sleep(common::POLL_INTERVAL);
    }
    let fcvm_alive = fcvm.running();
    let fc_alive = fc.running();

    // Clean up before asserting so a failure of THIS test cannot itself leak a microVM.
    if fcvm_alive {
        fcvm.kill_if_running();
    }
    if fc_alive {
        fc.kill_if_running();
    }

    assert!(
        !fcvm_alive,
        "fcvm (PID {}) survived the death of its sudo parent — the privileged test runner is \
         not setting PR_SET_PDEATHSIG, so a nextest timeout kill orphans the whole VM tree",
        fcvm.pid
    );
    assert!(
        !fc_alive,
        "firecracker (PID {}) survived the death of the sudo parent of its fcvm (PID {})",
        fc.pid, fcvm.pid
    );

    println!("test_root_test_runner_reaps_vm_when_sudo_is_killed PASSED");
    Ok(())
}

/// Find the SHALLOWEST live descendant of `root_pid` whose `comm` starts with `comm_prefix`,
/// tracked by (pid, start_time) + pidfd so later liveness checks survive PID reuse and the
/// post-kill zombie window.
///
/// Breadth-first on purpose: fcvm spawns its own short-lived `fcvm exec` health-check children,
/// which have the same `comm`. A flat /proc scan could return one of those (and then "the
/// process died" would mean nothing); the shallowest match is always the VM's own fcvm.
#[cfg(feature = "privileged-tests")]
fn find_descendant_by_comm(root_pid: u32, comm_prefix: &str) -> Option<Tracked> {
    // One /proc pass -> pid -> ppid, so the walk sees a single consistent snapshot.
    let mut parents: Vec<(u32, u32)> = Vec::new();
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if let Some(ppid) = proc_ppid(pid) {
            parents.push((pid, ppid));
        }
    }

    let mut frontier = vec![root_pid];
    for _ in 0..6 {
        let children: Vec<u32> = parents
            .iter()
            .filter(|(_, ppid)| frontier.contains(ppid))
            .map(|(pid, _)| *pid)
            .collect();
        if children.is_empty() {
            return None;
        }
        for pid in &children {
            if proc_comm(*pid).is_some_and(|c| c.starts_with(comm_prefix)) {
                if let Some(t) = capture_descendant(*pid, root_pid, comm_prefix) {
                    return Some(t);
                }
            }
        }
        frontier = children;
    }
    None
}

/// Parent pid from `/proc/<pid>/stat` (field 4). `comm` (field 2) can contain spaces and
/// parens, so parse the remainder after the last `") "`.
#[cfg(feature = "privileged-tests")]
fn proc_ppid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    stat.rsplit_once(") ")?
        .1
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// Find the firecracker process spawned by a specific fcvm process
/// by looking at the parent PID chain
fn find_firecracker_for_fcvm(fcvm_pid: u32) -> Option<Tracked> {
    // Get all firecracker PIDs
    let output = Command::new("pgrep")
        .args(["-f", "firecracker.*--api-sock"])
        .output()
        .ok()?;

    println!(
        "  pgrep status: {:?}, stdout: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout).trim()
    );

    if !output.status.success() {
        println!("  pgrep failed, checking all processes...");
        // Fallback: show all firecracker processes
        if let Ok(ps) = Command::new("ps").args(["aux"]).output() {
            for line in String::from_utf8_lossy(&ps.stdout).lines() {
                if line.contains("firecracker") {
                    println!("  ps: {}", line);
                }
            }
        }
        return None;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        if let Ok(fc_pid) = line.trim().parse::<u32>() {
            let is_desc = is_descendant_of(fc_pid, fcvm_pid);
            println!(
                "  firecracker PID {} is_descendant_of({}) = {}",
                fc_pid, fcvm_pid, is_desc
            );
            // Check if this firecracker's parent chain includes our fcvm PID
            if is_desc {
                if let Some(t) = capture_descendant(fc_pid, fcvm_pid, "firecracker") {
                    return Some(t);
                }
            }
        }
    }
    None
}

/// Pin `pid` via a pidfd, then RE-confirm it is STILL the process we want: a descendant of
/// `fcvm_pid`, still alive, and whose `comm` still starts with `comm_prefix`. The ancestry
/// pre-filter and the capture are separate procfs reads, so the pid could be reaped and reused
/// in between; re-checking ancestry rejects a reused non-descendant, and re-checking `comm`
/// rejects the (vanishingly rare) case where the pid is reused by ANOTHER descendant of the
/// same fcvm with a different role.
///
/// `comm` is the executable basename truncated to 15 chars (`TASK_COMM_LEN`), e.g. the
/// firecracker binary `firecracker-default-….bin` shows as `firecracker-def`, so we match by
/// prefix rather than equality. Returns `None`, closing the pidfd, if gone or no longer ours.
fn capture_descendant(pid: u32, fcvm_pid: u32, comm_prefix: &str) -> Option<Tracked> {
    let t = Tracked::capture(pid)?;
    let ours = is_descendant_of(t.pid, fcvm_pid)
        && t.running()
        && proc_comm(t.pid).is_some_and(|c| c.starts_with(comm_prefix));
    if ours {
        Some(t)
    } else {
        t.close();
        None
    }
}

/// Find the pasta process spawned by a specific fcvm process
fn find_pasta_for_fcvm(fcvm_pid: u32) -> Option<Tracked> {
    let output = Command::new("pgrep").args(["-f", "pasta"]).output().ok()?;

    if !output.status.success() {
        return None;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        if let Ok(pasta_pid) = line.trim().parse::<u32>() {
            // Check if this pasta's parent chain includes our fcvm PID
            if is_descendant_of(pasta_pid, fcvm_pid) {
                if let Some(t) = capture_descendant(pasta_pid, fcvm_pid, "pasta") {
                    return Some(t);
                }
            }
        }
    }
    None
}

/// The namespace holder under `fcvm_pid`. Discovery uses the holder's own constants: the
/// argument its command line starts with and the `comm` it gives itself
/// (`fcvm::network::netns_agent`), so a change to either cannot leave this looking for a
/// process that no longer exists while the leak assertions pass on `None`.
fn find_holder_for_fcvm(fcvm_pid: u32) -> Option<Tracked> {
    let output = Command::new("pgrep")
        .args(["-f", fcvm::network::netns_agent::SUBCOMMAND])
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        if let Ok(pid) = line.trim().parse::<u32>() {
            if is_descendant_of(pid, fcvm_pid) {
                let comm = fcvm::network::netns_agent::COMM.to_str().unwrap();
                if let Some(t) = capture_descendant(pid, fcvm_pid, comm) {
                    return Some(t);
                }
            }
        }
    }
    None
}

/// Check if a process is a descendant of another process
fn is_descendant_of(pid: u32, ancestor_pid: u32) -> bool {
    let mut current = pid;
    let mut chain = vec![pid];
    // Walk up the parent chain (max 10 levels to prevent infinite loops)
    for _ in 0..10 {
        if current == ancestor_pid {
            println!(
                "    parent chain: {:?} -> found ancestor {}",
                chain, ancestor_pid
            );
            return true;
        }
        if current <= 1 {
            println!("    parent chain: {:?} -> hit init/0", chain);
            return false;
        }
        // Read parent PID from /proc/[pid]/stat
        let stat_path = format!("/proc/{}/stat", current);
        if let Ok(content) = std::fs::read_to_string(&stat_path) {
            // Format: pid (comm) state ppid ...
            // Find the closing paren for comm (can contain spaces/parens)
            if let Some(paren_end) = content.rfind(')') {
                let after_comm = &content[paren_end + 1..];
                let fields: Vec<&str> = after_comm.split_whitespace().collect();
                // fields[0] is state, fields[1] is ppid
                if let Some(ppid_str) = fields.get(1) {
                    if let Ok(ppid) = ppid_str.parse::<u32>() {
                        current = ppid;
                        chain.push(ppid);
                        continue;
                    }
                }
            }
        }
        println!("    parent chain: {:?} -> failed to read /proc", chain);
        return false;
    }
    println!("    parent chain: {:?} -> max depth reached", chain);
    false
}

/// Test that SIGTERM properly cleans up resources in bridged mode
///
/// NOTE: This test tracks SPECIFIC PIDs rather than global process counts to work
/// correctly when running in parallel with other tests.
#[cfg(feature = "privileged-tests")]
#[test]
fn test_sigterm_cleanup_bridged() -> Result<()> {
    println!("\ntest_sigterm_cleanup_bridged");

    // Start fcvm in bridged mode
    let fcvm_path = common::find_fcvm_binary()?;
    let (vm_name, _, _, _) = common::unique_names("cleanup-bridged");
    let mut cmd = Command::new(&fcvm_path);
    cmd.args([
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "bridged",
        // One-shot test: boot, send a signal, verify cleanup. It never restores
        // a snapshot, so skip the pre-start snapshot create (#618) — under
        // SnapshotEnabled CI its ~1GB memory dump can exceed the health-wait
        // budget when this VM is first-to-create under disk contention.
        "--no-snapshot",
        common::TEST_IMAGE,
    ]);
    common::set_test_pdeathsig_std(&mut cmd);
    let mut fcvm = cmd.spawn().context("spawning fcvm")?;

    let fcvm_pid = fcvm.id();
    println!("Started fcvm with PID: {}", fcvm_pid);

    // Wait for VM to become healthy
    // IMPORTANT: Use --pid to query only OUR VM, not all VMs (parallel test safety)
    let start = std::time::Instant::now();
    let mut healthy = false;
    while start.elapsed() < Duration::from_secs(120) {
        std::thread::sleep(common::POLL_INTERVAL);

        let output = Command::new(&fcvm_path)
            .args(["ls", "--json", "--pid", &fcvm_pid.to_string()])
            .output()
            .context("running fcvm ls")?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        if is_vm_healthy(&stdout) {
            healthy = true;
            println!("VM is healthy after {:?}", start.elapsed());
            break;
        }
    }

    if !healthy {
        fcvm::utils::graceful_kill(fcvm_pid, 2000);
        let _ = fcvm.wait();
        anyhow::bail!("VM did not become healthy within 60 seconds");
    }

    // Find the specific firecracker process for THIS VM
    let our_fc_pid = find_firecracker_for_fcvm(fcvm_pid);
    println!("Our firecracker PID: {:?}", our_fc_pid);

    // Verify we found our firecracker process
    assert!(
        our_fc_pid.is_some(),
        "should have started a firecracker process"
    );

    // Send SIGTERM
    println!("Sending SIGTERM to fcvm (PID {})", fcvm_pid);
    send_signal(fcvm_pid, "TERM").context("sending SIGTERM to fcvm")?;

    // Wait for fcvm to exit (max 30 seconds — cleanup can be slow under CI load)
    let start = std::time::Instant::now();
    let mut exited = false;
    while start.elapsed() < Duration::from_secs(30) {
        match fcvm.try_wait() {
            Ok(Some(status)) => {
                println!("fcvm exited with status: {:?}", status);
                exited = true;
                break;
            }
            Ok(None) => std::thread::sleep(common::POLL_INTERVAL),
            Err(_) => break,
        }
    }

    if !exited {
        println!("fcvm didn't exit after SIGTERM, killing forcefully");
        let _ = fcvm.kill();
        let _ = fcvm.wait();
    }

    // Poll for child process cleanup (max 5 seconds)
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        let fc_alive = opt_running(our_fc_pid);
        if !fc_alive {
            break;
        }
        std::thread::sleep(common::POLL_INTERVAL);
    }

    // Verify our SPECIFIC processes are cleaned up
    if let Some(fc) = our_fc_pid {
        let still_running = fc.running();
        assert!(
            !still_running,
            "our firecracker (PID {}) should be killed after SIGTERM",
            fc.pid
        );
        println!("Firecracker PID {} correctly cleaned up", fc.pid);
    }

    // Verify fcvm process itself is gone
    // fcvm.wait()/kill above already reaped the exact child; a bare /proc check here would
    // only risk a PID-reuse false failure, so we don't re-assert it.

    println!("test_sigterm_cleanup_bridged PASSED");
    Ok(())
}

/// Test that SIGTERM properly cleans up ALL routed network resources.
///
/// Routed mode creates: network namespace, veth pair, host IPv6 route,
/// proxy NDP entry, ip6tables MASQUERADE rule, TCP proxy tasks.
/// After SIGTERM, every one of these must be gone.
///
/// This test extracts the exact namespace name, veth name, and VM IPv6
/// from fcvm's JSON state so it checks specific resources — not counts.
#[cfg(feature = "privileged-tests")]
#[test]
fn test_sigterm_cleanup_routed() -> Result<()> {
    println!("\ntest_sigterm_cleanup_routed");

    // Start fcvm in routed mode with port forwarding
    let fcvm_path = common::find_fcvm_binary()?;
    let (vm_name, _, _, _) = common::unique_names("cleanup-routed");
    let (_host_port_held, host_port) = common::test_ports::reserved_port_number();
    let publish_arg = format!("{}:80", host_port);

    let mut cmd = Command::new(&fcvm_path);
    cmd.args([
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        "routed",
        // One-shot test (boot, signal, verify cleanup); never restores a
        // snapshot, so skip the pre-start snapshot create (#618).
        "--no-snapshot",
        "--publish",
        &publish_arg,
        common::TEST_IMAGE,
    ]);
    common::set_test_pdeathsig_std(&mut cmd);
    let mut fcvm = cmd.spawn().context("spawning fcvm")?;

    let fcvm_pid = fcvm.id();
    println!("Started fcvm with PID: {}", fcvm_pid);

    // Wait for VM to become healthy and extract state JSON
    let start = std::time::Instant::now();
    let mut state_json = String::new();
    let mut healthy = false;
    while start.elapsed() < Duration::from_secs(120) {
        std::thread::sleep(common::POLL_INTERVAL);

        let output = Command::new(&fcvm_path)
            .args(["ls", "--json", "--pid", &fcvm_pid.to_string()])
            .output()
            .context("running fcvm ls")?;

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        if is_vm_healthy(&stdout) {
            healthy = true;
            state_json = stdout;
            println!("VM is healthy after {:?}", start.elapsed());
            break;
        }
    }

    if !healthy {
        fcvm::utils::graceful_kill(fcvm_pid, 2000);
        let _ = fcvm.wait();
        anyhow::bail!("VM did not become healthy within 120 seconds");
    }

    // Parse state to get exact resource names
    let state: serde_json::Value =
        serde_json::from_str(&state_json).context("parsing fcvm ls JSON")?;
    let vm = &state[0];
    let network = &vm["config"]["network"];
    let ns_name = network["namespace_name"]
        .as_str()
        .context("namespace_name missing from state")?;
    let host_veth = network["host_veth"]
        .as_str()
        .context("host_veth missing from state")?;
    let vm_ipv6 = network["guest_ipv6"]
        .as_str()
        .context("guest_ipv6 missing from state")?;
    println!(
        "Resources: namespace={}, host_veth={}, vm_ipv6={}",
        ns_name, host_veth, vm_ipv6
    );

    // Record processes BEFORE killing
    let our_fc_pid = find_firecracker_for_fcvm(fcvm_pid);
    println!("Our firecracker PID: {:?}", our_fc_pid);
    assert!(
        our_fc_pid.is_some(),
        "should have started a firecracker process"
    );

    // Verify resources exist BEFORE cleanup
    assert!(
        std::path::Path::new(&format!("/var/run/netns/{}", ns_name)).exists(),
        "namespace {} should exist before SIGTERM",
        ns_name
    );
    let link_output = Command::new("ip")
        .args(["link", "show", host_veth])
        .output()
        .context("checking host veth")?;
    assert!(
        link_output.status.success(),
        "host veth {} should exist before SIGTERM",
        host_veth
    );
    println!("Verified resources exist before SIGTERM");

    // Send SIGTERM
    println!("Sending SIGTERM to fcvm (PID {})", fcvm_pid);
    send_signal(fcvm_pid, "TERM").context("sending SIGTERM to fcvm")?;

    // Wait for fcvm to exit
    let start = std::time::Instant::now();
    let mut exited = false;
    while start.elapsed() < Duration::from_secs(60) {
        match fcvm.try_wait() {
            Ok(Some(status)) => {
                println!("fcvm exited with status: {:?}", status);
                exited = true;
                break;
            }
            Ok(None) => std::thread::sleep(common::POLL_INTERVAL),
            Err(_) => break,
        }
    }

    if !exited {
        println!("fcvm didn't exit after SIGTERM, killing forcefully");
        let _ = fcvm.kill();
        let _ = fcvm.wait();
    }

    // Poll for child process cleanup (max 15 seconds)
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(15) {
        let fc_alive = opt_running(our_fc_pid);
        if !fc_alive {
            break;
        }
        std::thread::sleep(common::POLL_INTERVAL);
    }

    // === Verify ALL resources are cleaned up ===

    // 1. Firecracker process
    if let Some(fc) = our_fc_pid {
        assert!(
            !fc.running(),
            "firecracker (PID {}) should be killed after SIGTERM",
            fc.pid
        );
        println!("  [OK] Firecracker process cleaned up");
    }

    // 2. TCP proxy tasks are in-process (killed with fcvm), no external PIDs to check.

    // 3. Network namespace deleted
    assert!(
        !std::path::Path::new(&format!("/var/run/netns/{}", ns_name)).exists(),
        "namespace {} should be deleted after SIGTERM",
        ns_name
    );
    println!("  [OK] Network namespace {} deleted", ns_name);

    // 4. Host veth interface deleted
    let link_output = Command::new("ip")
        .args(["link", "show", host_veth])
        .output()
        .context("checking host veth after cleanup")?;
    assert!(
        !link_output.status.success(),
        "host veth {} should be deleted after SIGTERM",
        host_veth
    );
    println!("  [OK] Host veth {} deleted", host_veth);

    // 5. Host IPv6 route for VM removed
    let route_output = Command::new("ip")
        .args(["-6", "route", "show", &format!("{}/128", vm_ipv6)])
        .output()
        .context("checking IPv6 route after cleanup")?;
    let route_stdout = String::from_utf8_lossy(&route_output.stdout);
    assert!(
        route_stdout.trim().is_empty(),
        "host route for {}/128 should be removed after SIGTERM, got: {}",
        vm_ipv6,
        route_stdout.trim()
    );
    println!("  [OK] Host IPv6 route for {} removed", vm_ipv6);

    // 6. Proxy NDP entry removed
    let neigh_output = Command::new("ip")
        .args(["-6", "neigh", "show", "proxy"])
        .output()
        .context("checking proxy NDP after cleanup")?;
    let neigh_stdout = String::from_utf8_lossy(&neigh_output.stdout);
    assert!(
        !neigh_stdout.contains(vm_ipv6),
        "proxy NDP entry for {} should be removed after SIGTERM, found in: {}",
        vm_ipv6,
        neigh_stdout.trim()
    );
    println!("  [OK] Proxy NDP entry for {} removed", vm_ipv6);

    // 7. ip6tables MASQUERADE rule removed
    let ip6t_output = Command::new("ip6tables")
        .args(["-t", "nat", "-S", "POSTROUTING"])
        .output()
        .context("checking ip6tables after cleanup")?;
    let ip6t_stdout = String::from_utf8_lossy(&ip6t_output.stdout);
    assert!(
        !ip6t_stdout.contains(vm_ipv6),
        "ip6tables MASQUERADE for {} should be removed after SIGTERM, found in: {}",
        vm_ipv6,
        ip6t_stdout.trim()
    );
    println!("  [OK] ip6tables MASQUERADE rule for {} removed", vm_ipv6);

    // 8. fcvm process itself is gone
    // fcvm.wait()/kill above already reaped the exact child; a bare /proc check here would
    // only risk a PID-reuse false failure, so we don't re-assert it.
    println!("  [OK] fcvm process terminated");

    // 9. State file cleaned up
    let ls_output = Command::new(&fcvm_path)
        .args(["ls", "--json", "--pid", &fcvm_pid.to_string()])
        .output()
        .context("running fcvm ls after cleanup")?;
    let ls_stdout = String::from_utf8_lossy(&ls_output.stdout);
    let post_state: serde_json::Value =
        serde_json::from_str(&ls_stdout).unwrap_or(serde_json::Value::Array(vec![]));
    assert!(
        post_state.as_array().map(|a| a.is_empty()).unwrap_or(true),
        "state file should be cleaned up after SIGTERM, got: {}",
        ls_stdout.trim()
    );
    println!("  [OK] State file cleaned up");

    println!("test_sigterm_cleanup_routed PASSED");
    Ok(())
}

/// #1559: a SIGKILLed process that the kernel has not finished exiting is dying, not running.
///
/// The samples are the states such a process passes through. In CI, pasta was in one of the
/// first three for more than 5 s while every TAP close and namespace creation on the host
/// waited on the same lock, and the test called it a survivor of the parent-death signal.
#[test]
fn a_killed_process_that_is_still_exiting_is_dying_not_running_1559() {
    // SIGKILL queued, not yet dequeued: asleep in D (or still on a run queue).
    assert_eq!(fate_from_proc('D', 0, SIGKILL_PENDING, 0), Fate::Dying);
    assert_eq!(fate_from_proc('R', 0, 0, SIGKILL_PENDING), Fate::Dying);
    // Dequeued and inside do_exit(): blocked on rtnl_lock in tun_chr_close, say.
    assert_eq!(fate_from_proc('D', PF_EXITING, 0, 0), Fate::Dying);
    // Finished: a zombie, whatever the flags say.
    assert_eq!(fate_from_proc('Z', PF_EXITING, 0, 0), Fate::Dead);
    // Nothing pending, not exiting: running, also while stopped or asleep.
    assert_eq!(fate_from_proc('T', 0, 0, 0), Fate::Running);
    assert_eq!(
        fate_from_proc('S', 0, 1 << (libc::SIGTERM - 1), 0),
        Fate::Running
    );
}

/// #1559 review: a child seen dying stays counted as signalled when a later sample, taken
/// across its reap, reads as `Running`.
#[test]
fn a_child_seen_dying_once_stays_signalled_1559() {
    // Child 0 is seen dying only on the second round; child 1 is seen dying on the first
    // round and reads Running on every sample after it.
    let mut calls = [0usize; 2];
    let seen = seen_signalled::<2>(
        |i| {
            calls[i] += 1;
            match (i, calls[i]) {
                (0, 1) => Fate::Running,
                (0, _) => Fate::Dead,
                (1, 1) => Fate::Dying,
                _ => Fate::Running,
            }
        },
        Duration::from_millis(200),
    );
    assert_eq!(seen, [true, true]);
}

/// #1559 review: a panic after the SIGKILL test has stopped its children must still kill
/// them. A stopped child whose pdeathsig is missing would otherwise stay stopped for ever.
#[test]
fn a_panic_still_kills_a_stopped_child_1559() {
    let child = spawn_sleep_std(1000);
    let t = Tracked::capture(child.id()).expect("capture live child");
    t.signal(libc::SIGSTOP).expect("SIGSTOP child");
    let body = std::panic::catch_unwind(|| {
        let _children = KillOnDrop([t]);
        panic!("a test body that fails after stopping its children");
    });
    assert!(body.is_err());
    let start = std::time::Instant::now();
    while t.fate() != Fate::Dead && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
    }
    let fate = t.fate();
    t.kill_if_running();
    assert_eq!(fate, Fate::Dead, "the stopped child outlived the panic");
}

/// Regression test for #628: a SIGKILL'd-but-unreaped child is a zombie whose `/proc/<pid>`
/// still exists, so the OLD liveness check (bare `/proc/<pid>` existence) reported it as "still
/// running" right after the kill — exactly the spurious failure the cleanup tests hit.
///
/// This reproduces the bug deterministically with no VM and no root: spawn a child, SIGKILL it
/// WITHOUT reaping, and assert the zombie window is handled correctly.
#[test]
fn test_zombie_is_not_running_regression_628() {
    // Spawn a child we fully own (no root needed) and pin its identity while alive.
    let mut child = spawn_sleep_std(1000);
    let pid = child.id();

    let tracked = Tracked::capture(pid).expect("capture live child");
    assert!(
        tracked.running(),
        "child should be running right after spawn"
    );

    // Kill it but DELIBERATELY do not reap (no wait()), so it lingers as a zombie — the exact
    // state that produced the #628 flake.
    send_signal(pid, "KILL").expect("SIGKILL child");

    // Wait for it to actually enter the zombie state (Z). Bounded so a stuck test fails loudly.
    let start = std::time::Instant::now();
    let mut became_zombie = false;
    while start.elapsed() < Duration::from_secs(5) {
        if matches!(proc_state_start(pid), Some(('Z', _))) {
            became_zombie = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        became_zombie,
        "child (PID {}) should be a zombie after SIGKILL without reaping",
        pid
    );

    // The trap that broke the old check: the bare procfs entry STILL exists for a zombie.
    assert!(
        std::path::Path::new(&format!("/proc/{}", pid)).exists(),
        "/proc/<pid> still exists for a zombie — this is exactly why a bare existence check \
         spuriously reported the killed process as 'running' (#628)"
    );

    // THE FIX: identity-aware liveness treats the zombie as gone.
    assert!(
        !tracked.running(),
        "Tracked::running() must report a SIGKILL'd zombie as NOT running (#628 regression)"
    );

    // Reap so we leave no zombie behind.
    let _ = child.wait();

    // After reaping, the pid is gone entirely.
    assert!(
        !tracked.running(),
        "Tracked::running() must stay false after the zombie is reaped"
    );
}

/// Runs a stand-in test body on a named thread. `spawn` starts a guarded `sleep` and
/// `let_go` is how that body stops holding it. The body runs inside a tokio runtime because
/// the tokio flavour spawns only inside one. Returns how the thread ended and a pidfd on the
/// child, taken while the body still held it.
fn run_as_a_test_body<C: 'static>(
    thread_name: &str,
    spawn: fn() -> (C, u32),
    let_go: fn(C),
) -> (std::thread::Result<()>, Pinned) {
    let (pinned_tx, pinned_rx) = std::sync::mpsc::channel();
    let outcome = std::thread::Builder::new()
        .name(thread_name.to_string())
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("building the test body's runtime")
                .block_on(async move {
                    let (child, pid) = spawn();
                    pinned_tx
                        .send(Pinned::new(pid))
                        .expect("handing the pidfd over");
                    let_go(child);
                })
        })
        .expect("spawning the test body's thread")
        .join();
    let pinned = pinned_rx
        .recv()
        .expect("the child was pinned while the body held it");
    (outcome, pinned)
}

fn guarded_sleep_std() -> (TestChild<std::process::Child>, u32) {
    let child = spawn_sleep_std(1000);
    let pid = child.id();
    (child, pid)
}

fn guarded_sleep_tokio() -> (TestChild<tokio::process::Child>, u32) {
    let child = spawn_sleep(1000);
    let pid = child.id().expect("tokio child PID");
    (child, pid)
}

/// A `sleep` started through `common::test_child` must not outlive a test that fails before
/// its own cleanup.
///
/// `test_zombie_is_not_running_regression_628` above has an `expect` and an assert between
/// its spawn and its kill. A bare `Child` does nothing when it is dropped, so a failure there
/// left `sleep 1000` behind as an orphan, and an orphan keeps every descriptor it inherited,
/// including the build's lock on the cargo target directory.
///
/// The named thread is such a test body. The pidfd reads gone only once the process has been
/// reaped, so a guard that kills without reaping fails this too. The library's unit tests
/// cover the same guard. These two pin that an integration test reaches it through
/// `tests/common`.
#[test]
fn test_spawned_sleep_does_not_outlive_a_test_that_panics() {
    fn check<C: 'static>(flavour: &str, spawn: fn() -> (C, u32)) {
        let (outcome, pinned) = run_as_a_test_body("panics-on-purpose", spawn, |_child| {
            panic!("stand-in for an assert that fails before the child is ended")
        });
        assert!(outcome.is_err(), "the {flavour} test body must panic");

        // Read the verdict, then clean up BEFORE asserting on it: where the child does
        // outlive the panic, this test must not leak the orphan it exists to catch.
        let outlived = pinned.is_present();
        if outlived {
            pinned.kill();
            let _ = pinned.reap();
        }
        assert!(
            !outlived,
            "the {flavour} sleep (pid {}) was still there after the test body that spawned it \
             panicked, and nothing else would have ended it for the rest of its 1000 s",
            pinned.pid()
        );
    }

    check("std", guarded_sleep_std);
    check("tokio", guarded_sleep_tokio);
}

/// The exit no drop guard covers is the test process being killed outright, which is what
/// nextest does to a test that outlives its timeout: nothing unwinds, so nothing is dropped.
/// `forget` stands in for that here. What is left is the kernel, which must end the child
/// when the thread that spawned it goes away.
#[test]
fn test_spawned_sleep_whose_guard_never_runs_dies_with_its_spawning_thread() {
    fn check<C: 'static>(flavour: &str, spawn: fn() -> (C, u32)) {
        let (outcome, pinned) = run_as_a_test_body("forgets-its-child", spawn, std::mem::forget);
        outcome.expect("the spawning thread returns");

        let died = pinned.terminated_within(Duration::from_secs(5));
        if !died {
            // Never leave behind the orphan this test exists to catch.
            pinned.kill();
        }
        // Its handle was forgotten, so nothing else reaps it.
        let ended_by = pinned.reap().expect("reaping the sleep through its pidfd");

        assert!(
            died,
            "the {flavour} sleep (pid {}) was still running 5 s after the thread that spawned \
             it returned without dropping it; a test process that is killed outright would \
             leave it behind for the rest of its 1000 s",
            pinned.pid()
        );
        assert_eq!(
            ended_by,
            Some(libc::SIGTERM),
            "the kernel must end the {flavour} sleep with the pdeath signal"
        );
    }

    check("std", guarded_sleep_std);
    check("tokio", guarded_sleep_tokio);
}

/// Regression test for #628 (PID-reuse half): identity is `(pid, start_time)`, so a live pid
/// whose `start_time` differs from the captured one (i.e. the PID was reused by a different
/// process) is correctly reported as NOT our process — a bare PID check would be fooled.
#[test]
fn test_start_time_identity_defeats_pid_reuse_628() {
    // Our own process is guaranteed alive; field 22 start_time is stable for its lifetime.
    let me = std::process::id();
    let (_, real_start) = proc_state_start(me).expect("read own /proc stat");

    // Same pid, correct start_time -> recognised as alive.
    assert!(
        same_process_running(me, Some(real_start)),
        "matching (pid, start_time) should report running"
    );

    // Same (alive) pid, WRONG start_time -> recognised as a different (reused) process.
    let wrong_start = real_start.wrapping_add(1);
    assert!(
        !same_process_running(me, Some(wrong_start)),
        "a mismatched start_time must defeat PID reuse, even though the PID is alive (#628)"
    );

    // No captured start_time (process was already gone at capture) -> never running.
    assert!(
        !same_process_running(me, None),
        "absent start_time must report not running"
    );

    // Dead/zombie states are all treated as gone.
    for s in ['Z', 'X', 'x'] {
        assert!(is_dead_state(s), "{} should count as a dead state", s);
    }
    for s in ['R', 'S', 'D', 'T', 't', 'I'] {
        assert!(!is_dead_state(s), "{} should count as a live state", s);
    }
}

/// The bench fast-teardown path must not leak a microVM. Clone flavour.
///
/// `bench/chromium/reqbench.py` (arm `cdp-fast`) delivers the rendered image the instant
/// it is in hand and then SIGKILLs the clone's `fcvm`. It never signals Firecracker, the
/// namespace holder or pasta itself: `PR_SET_PDEATHSIG(SIGKILL)` is armed on all three
/// (`src/utils.rs::install_namespace_pre_exec`, `src/commands/common.rs::spawn_namespace_holder`,
/// `src/network/pasta.rs`), so the kernel's `exit_notify`/`forget_original_parent` pass
/// delivers SIGKILL to every one of them in a single go — concurrently by construction, with
/// no ordering for the harness to get wrong and no cleanup code of ours that has to survive
/// a SIGKILL in order to run.
///
/// `test_sigkill_reaps_rootless_vm_tree` already proves that chain for a `podman run` VM.
/// This test proves it for the shape the bench actually uses: a CLONE restored from a
/// `snapshot serve` memory server, which reaches Firecracker through the restore path in
/// `src/commands/snapshot.rs` rather than the fresh-boot path. Same guarantee, different
/// spawn site — and a regression in either one is a repeat of #730, where a broken pdeathsig
/// chain orphaned ~490 microVMs and wedged two CI runners at load 523.
///
/// ALL THREE CHILDREN MUST BE FOUND, and a missing one is a hard failure rather than a
/// skipped assertion. Until 2026-08-08 the holder was captured as a bare `Option` and the
/// leak assertion read `assert!(!holder.as_ref().is_some_and(|h| h.running()))` — which is
/// `assert!(!false)` when discovery returns `None`, i.e. an assertion that CANNOT FAIL when
/// the thing it checks is absent. Discovery was coupled to production by a literal string
/// (a pgrep for the holder's argv), so any drift in that argv silently converted
/// this test into coverage-shaped nothing. Verified by fault injection: with the holder argv
/// changed the OLD test still passed while a real orphan sat on
/// the box; with this `.context(...)?` it fails at discovery. Same reasoning applies to pasta,
/// which the old version did not look for at all.
///
/// Scope, honestly (same caveat as `test_sigkill_reaps_rootless_vm_tree`): this asserts the
/// END STATE — nothing from the VM tree outlives fcvm — not the mechanism by which each
/// process dies. pasta joins the holder by PID and passt exits when that PID exits, so pasta
/// dies here even with its own `pre_exec` removed.
///
/// It also pins the OTHER half of the fast-path contract: because SIGKILL cannot be caught,
/// `cleanup_vm` never runs, so the state file AND the clone's data directory survive the
/// kill. The harness is therefore REQUIRED to reap both synchronously (it does; there is no
/// janitor). Asserting that they are still there after the kill is what stops someone
/// "simplifying" the harness by deleting that step and silently leaking state files and
/// multi-GB reflinked rootfs images instead of VMs.
#[test]
fn test_bench_fast_teardown_leaks_nothing_clone() -> Result<()> {
    println!("\ntest_bench_fast_teardown_leaks_nothing_clone");

    let rt = tokio::runtime::Runtime::new().context("creating tokio runtime")?;
    rt.block_on(async {
        let fcvm_path = common::find_fcvm_binary()?;
        let (base_name, clone_name, snapshot_name, serve_name) =
            common::unique_names("fastteardown");

        // Baseline VM -> snapshot -> memory server: the exact topology the bench uses.
        let (mut base_child, base_pid, base_log) = common::spawn_fcvm_with_env_and_log_path(
            &["podman", "run", "--name", &base_name, common::TEST_IMAGE],
            &[],
        )
        .await
        .context("spawning baseline VM")?;
        common::poll_health_by_pid(base_pid, 120).await?;

        let out = tokio::process::Command::new(&fcvm_path)
            .args([
                "snapshot",
                "create",
                "--pid",
                &base_pid.to_string(),
                "--tag",
                &snapshot_name,
            ])
            .output()
            .await
            .context("running snapshot create")?;
        anyhow::ensure!(
            out.status.success(),
            "snapshot create failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let (mut serve_child, serve_pid) =
            common::spawn_fcvm_with_logs(&["snapshot", "serve", &snapshot_name], &serve_name)
                .await
                .context("spawning memory server")?;
        common::poll_serve_ready(&snapshot_name, serve_pid, 60).await?;

        // The clone: no --exec, exactly as the `cdp-fast` arm restores it.
        let (mut clone_child, clone_pid, clone_log) = common::spawn_fcvm_with_env_and_log_path(
            &[
                "snapshot",
                "run",
                "--pid",
                &serve_pid.to_string(),
                "--name",
                &clone_name,
            ],
            &[],
        )
        .await
        .context("spawning clone")?;
        common::poll_health_by_pid(clone_pid, 120).await?;
        println!("clone healthy (fcvm PID {})", clone_pid);

        // Capture the exact children by (pid, start_time) + pidfd, so neither the post-kill
        // zombie window nor PID reuse can fake a pass (#628).
        //
        // A healthy rootless clone ALWAYS has all three, so a missing one is a failure, not a
        // reason to skip an assertion — an assertion that cannot fail when its subject is
        // absent reads as coverage while proving nothing. Bailing out must tear the fixture
        // down first, or a discovery failure leaks the very microVM this test polices.
        let discover = || -> Result<(Tracked, Tracked, Tracked)> {
            let fc =
                find_firecracker_for_fcvm(clone_pid).context("clone has no firecracker child")?;
            let holder = find_holder_for_fcvm(clone_pid).context(
                "clone has no namespace holder child — the rootless restore path spawns \
                 `fcvm __netns-agent`, and find_holder_for_fcvm looks for that. If discovery \
                 drifts, the holder-leak assertion below checks nothing at all",
            )?;
            let pasta = find_pasta_for_fcvm(clone_pid)
                .context("clone has no pasta child — rootless networking always spawns one")?;
            anyhow::ensure!(
                fc.running(),
                "firecracker should be running before teardown"
            );
            anyhow::ensure!(holder.running(), "holder should be running before teardown");
            anyhow::ensure!(pasta.running(), "pasta should be running before teardown");
            Ok((fc, holder, pasta))
        };
        let (fc, holder, pasta) = match discover() {
            Ok(tree) => tree,
            Err(e) => {
                common::kill_process(clone_pid).await;
                let _ = clone_child.wait().await;
                // GRACEFUL, not `Child::kill()` — see `graceful_shutdown`. A
                // SIGKILLed baseline leaks its state file and its reflinked
                // vm-disks dir, which this very test asserts about for the clone.
                graceful_shutdown(&mut serve_child, serve_pid).await;
                graceful_shutdown(&mut base_child, base_pid).await;
                // The snapshot is uniquely tagged per run (`unique_names`), so
                // nothing ever overwrites it: without an explicit delete it
                // accumulates one guest-RAM `memory.bin` (default --mem 1024 MiB)
                // plus vmstate and a reflinked disk per run. Ordering is
                // load-bearing — `snapshot serve` holds memory.bin open and takes
                // the snapshot-dir lock, so the delete must come AFTER it is dead.
                let _ = common::delete_snapshot(&snapshot_name).await;
                return Err(e);
            }
        };
        println!(
            "clone tree: firecracker={}, holder={}, pasta={}",
            fc.pid, holder.pid, pasta.pid
        );

        // State files are keyed by vm_id (a UUID), NOT by the VM's name — find a VM's
        // file by its recorded fcvm pid, the same way reqbench.py does. A VM has two
        // directories: its disk directory `<data_root>/vm-disks/<bucket>/<vm_id>` on the
        // store, and its runtime directory (sockets, pid files) where its state records it.
        let artifacts_for = |want_pid: u32| -> Result<
            Option<(std::path::PathBuf, std::path::PathBuf, std::path::PathBuf)>,
        > {
            let dir = fcvm::paths::state_dir();
            for path in fcvm::state::StateManager::new(dir).state_files()? {
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };
                if v.get("pid").and_then(|p| p.as_u64()) == Some(want_pid as u64) {
                    // NEVER default this. `vm_disk_dir("")` is a bucket of
                    // `<data_dir>/vm-disks` ITSELF, and this test later calls
                    // `remove_dir_all` on that path, so a state file missing `vm_id`
                    // would delete every disk in that bucket on the machine, including those of tests running concurrently in CI. A
                    // missing id means the state file is not what we think it is; fail
                    // loudly instead of computing a path that is catastrophic when wrong.
                    let vm_id = v
                        .get("vm_id")
                        .and_then(|s| s.as_str())
                        .filter(|s| !s.is_empty())
                        .with_context(|| {
                            format!(
                                "state file {} matched PID {} but carries no vm_id; \
                                 refusing to derive a runtime directory from an empty id",
                                path.display(),
                                want_pid
                            )
                        })?
                        .to_string();
                    let dir = fcvm::paths::vm_disk_dir(&vm_id);
                    anyhow::ensure!(
                        dir.parent().and_then(|bucket| bucket.parent())
                            == Some(fcvm::paths::vm_disks_dir().as_path()),
                        "refusing to treat {} as a per-VM disk directory",
                        dir.display()
                    );
                    let runtime = v
                        .pointer("/config/vm_runtime_dir")
                        .and_then(|s| s.as_str())
                        .map(std::path::PathBuf::from)
                        .with_context(|| {
                            format!("state file {} records no vm_runtime_dir", path.display())
                        })?;
                    anyhow::ensure!(
                        runtime == fcvm::paths::vm_runtime_dir(&vm_id),
                        "refusing to treat {} as {vm_id}'s runtime directory",
                        runtime.display()
                    );
                    return Ok(Some((path, dir, runtime)));
                }
            }
            Ok(None)
        };
        // The clone's pair must survive the SIGKILL (asserted below).
        let (state_file, data_dir, runtime_dir) =
            artifacts_for(clone_pid)?.context("no state file recorded for the clone")?;
        // The BASELINE's pair, captured now so the fixture's own teardown can be
        // held to the same standard. It is torn down gracefully, so fcvm's
        // `cleanup_vm` runs and BOTH of these must be GONE afterwards.
        // Required, and asserted after the teardown below with the other verdicts: an
        // early return here would skip the baseline's and the serve's shutdown.
        let base_artifacts = artifacts_for(base_pid)
            .and_then(|found| found.context("no state file recorded for the baseline"));

        // THE FAST TEARDOWN: one signal to fcvm. Nothing else is signalled by us.
        send_signal(clone_pid, "KILL").context("SIGKILL to clone fcvm")?;
        let _ = clone_child.wait().await;

        // THE REAPER, ON PURPOSE. `StateManager::load_state_by_pid` and
        // `allocate_loopback_ip` both run `cleanup_stale_state`, which removes
        // the state file of any dead PID -- this clone's, the instant it is
        // dead. So every `fcvm exec --pid`, every `snapshot ... --pid`, and
        // every VM START on the box is a reaper. In the shared container state
        // dir that is exactly what a CONCURRENT test's fcvm did on 2026-08-28
        // (Container-x64, #867: a starting `uffd-slot-exit-base-…` logged
        // "cleanup_stale_state: removing state file for dead or replaced
        // process pid=<this clone>"), and this test then asserted the file had
        // survived and failed. Main was green only by scheduling. Running a
        // reaper here makes that interleaving deterministic, so the assertions
        // below must hold against it rather than hope to precede it.
        //
        // The trigger is precise: `load_state_by_pid` cleans only on a MISS,
        // and the cleanup it runs scans EVERY state file, not just the one
        // asked for. So the PID passed here is one no process can ever hold
        // (`pid_max` is at most 2^22; `u32::MAX` is far above it): always a
        // miss, so the cleanup always runs, and never a hit on some OTHER
        // test's VM that happened to be handed the dead clone's PID number,
        // which `exec --pid <the dead clone>` would have run `true` inside.
        // Two earlier drafts reaped nothing: `fcvm ls` (`list_vms` does not
        // clean) and `exec --pid <base>` (a hit, so the cleanup never ran).
        // Both passed; neither proved anything. Hence the assertion after it.
        let reaper = match common::find_fcvm_binary() {
            Ok(fcvm) => tokio::process::Command::new(fcvm)
                .args(["exec", "--pid", &u32::MAX.to_string(), "--", "true"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .await
                .context("running `fcvm exec` as the stale-state reaper"),
            Err(e) => Err(e),
        };
        // Verdicts are RECORDED here and asserted after the fixture is torn down
        // (below, with the others): a panic or `?` at this point would skip the
        // baseline's and the serve's graceful shutdown and the snapshot delete.
        // That includes the reaper failing to START (fd or process exhaustion
        // is exactly when it would), which is why its spawn error is a verdict
        // too and not an early return.
        let reaper_hit_a_vm = matches!(&reaper, Ok(status) if status.success());
        let reaper_could_not_run = reaper.err().map(|e| format!("{e:#}"));
        let state_reaped = !state_file.exists();

        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while std::time::Instant::now() < deadline {
            if !fc.running() && !holder.running() && !pasta.running() {
                break;
            }
            tokio::time::sleep(common::POLL_INTERVAL).await;
        }

        // Snapshot all three BEFORE asserting, then clean up whatever survived, so a failure
        // of this test cannot itself leak a microVM or a stray forwarding listener.
        let survivors: Vec<(&str, Tracked)> =
            [("firecracker", fc), ("holder", holder), ("pasta", pasta)]
                .into_iter()
                .filter(|(_, t)| t.running())
                .collect();
        for (role, t) in &survivors {
            println!("LEAK: {} (PID {}) survived the fast teardown", role, t.pid);
            t.kill_if_running();
        }

        let data_survived = data_dir.is_dir();

        // Clean up the rest of the fixture before asserting, so a failure does not also
        // leak. GRACEFULLY: this block used to be `serve_child.kill()` +
        // `base_child.kill()` (both SIGKILL) followed by `kill_process()` calls against
        // already-reaped PIDs, so fcvm's `cleanup_vm` never ran for the baseline or the
        // serve and every run left behind the baseline's state file, its multi-GB
        // reflinked `vm-disks/<vm_id>`, the serve's state file and its uffd socket.
        // Proven by this test's OWN passing assertions below: SIGKILL => both artifacts
        // survive. It reaped them for the clone and not for the fixture.
        graceful_shutdown(&mut serve_child, serve_pid).await;
        graceful_shutdown(&mut base_child, base_pid).await;
        // AFTER the serve is dead, never before: `snapshot serve` holds memory.bin
        // open and takes the snapshot-dir lock, so removing the directory under a
        // live UFFD server pulls files out from under it. The tag is unique per run
        // (`unique_names`), so nothing ever overwrote it and each run left a guest-RAM
        // memory.bin (default --mem 1024 MiB) + vmstate + a reflinked disk behind.
        // ONLY this tag: the baseline may also have populated the image-keyed SYSTEM
        // startup-snapshot cache, which is shared and intended to persist.
        let snapshot_delete = common::delete_snapshot(&snapshot_name).await;
        let snapshot_leaked = common::snapshot_exists(&snapshot_name);
        std::fs::remove_file(&state_file).ok();
        std::fs::remove_dir_all(&data_dir).ok();
        std::fs::remove_dir_all(&runtime_dir).ok();

        let base_leak = base_artifacts
            .as_ref()
            .ok()
            .map(|(s, d, r)| (s.exists(), d.is_dir() || r.is_dir()));
        if let Ok((s, d, r)) = &base_artifacts {
            std::fs::remove_file(s).ok();
            std::fs::remove_dir_all(d).ok();
            std::fs::remove_dir_all(r).ok();
        }

        assert!(
            reaper_could_not_run.is_none(),
            "the stale-state reaper (`fcvm exec --pid {}`) could not be run: {}",
            u32::MAX,
            reaper_could_not_run.clone().unwrap_or_default()
        );
        assert!(
            !reaper_hit_a_vm,
            "`fcvm exec --pid {}` SUCCEEDED: no process can hold that PID, so a hit \
             means load_state_by_pid no longer checks the PID at all",
            u32::MAX
        );
        assert!(
            state_reaped,
            "the reaper ran and the SIGKILLed clone's state file {} was still there \
             afterwards: `fcvm exec --pid <impossible>` no longer reaches \
             cleanup_stale_state on a miss, or the cleanup no longer treats a dead PID \
             as stale. The rest of this test relies on that reap being deterministic.",
            state_file.display()
        );
        assert!(
            survivors.is_empty(),
            "LEAK: the fast teardown's single SIGKILL to fcvm left these orphaned to init: \
             {:?}. The PR_SET_PDEATHSIG chain through the snapshot-restore spawn path is \
             broken (#730). A surviving pasta is the dangerous one: it keeps the dead clone's \
             forwarded loopback port bound, and that IP is recycled to a later clone.",
            survivors
                .iter()
                .map(|(role, t)| format!("{} (PID {})", role, t.pid))
                .collect::<Vec<_>>()
        );

        // The other half of the contract: SIGKILL cannot be caught, so cleanup_vm did NOT run
        // and BOTH on-disk artifacts are still there. The harness must reap both synchronously.
        // The contract fcvm owns is narrower than "the file is still there": it is
        // that fcvm's OWN cleanup did not run under SIGKILL. Whether the file is
        // still there also depends on every other fcvm on the box (see the reaper
        // above), which this test does not control and reqbench.py must already
        // tolerate. The killed process's own debug log is the direct evidence:
        // `cleanup_vm` logs "cleaning up resources" and `delete_state` logs
        // "delete_state: deleting state file"; under SIGKILL neither can appear.
        // Both of the clone's log consumers must have drained before the file is
        // read: `Child::wait()` returns when fcvm is dead, not when the tasks
        // copying its last buffered lines have finished.
        common::wait_for_log_eof(&clone_log, Duration::from_secs(30))
            .await
            .context("waiting for the clone's log to drain")?;
        let clone_trace = std::fs::read_to_string(&clone_log)
            .with_context(|| format!("reading the clone's debug log {}", clone_log.display()))?;
        // A line the CLONE PROCESS wrote, not the harness: the helper's own
        // "Spawned fcvm ... args=["snapshot", ...]" record is in this file before
        // a single byte of child output, so any word from the command line would
        // be satisfied by an empty capture and the absence checks below would
        // pass against nothing. "VM resume completed" is logged by fcvm's restore
        // path (src/commands/common.rs) before the guest can become healthy, and
        // the clone was healthy when it was killed.
        assert!(
            clone_trace.contains("VM resume completed"),
            "the clone's debug log {} carries no restore line written by the clone \
             itself; an absence check against an empty or wrong log proves nothing",
            clone_log.display()
        );
        for self_cleanup in ["delete_state: deleting state file", "cleaning up resources"] {
            assert!(
                !clone_trace.contains(self_cleanup),
                "the SIGKILLed clone's own log contains {self_cleanup:?}: fcvm gained a \
                 cleanup path that runs under SIGKILL, and reqbench.py's synchronous \
                 on-disk reap should be revisited ({})",
                clone_log.display()
            );
        }
        // Whether the clone's data dir is still on disk is not asserted: since the reclaim
        // records, any fcvm launching on the box removes a SIGKILLed VM's directory once its
        // owner lock is free, and parallel tests launch VMs all the time. The log checks
        // above are the evidence that fcvm's own cleanup did not run under SIGKILL.
        println!("clone data dir still present after SIGKILL: {data_survived}");

        // ...and the FIXTURE is held to the same standard as the thing under test.
        // The baseline is torn down with SIGTERM, so `cleanup_vm` runs and both of
        // its artifacts must be gone. With the old `Child::kill()` teardown they
        // both survived — by this test's own state_survived/data_survived logic —
        // and every run leaked a state file plus a multi-GB reflinked rootfs.
        {
            let (s, d, r) = base_artifacts
                .as_ref()
                .unwrap_or_else(|error| panic!("the baseline's artifacts: {error:#}"));
            let (s_left, d_left) = base_leak.expect("measured whenever the artifacts were found");
            assert!(
                !s_left && !d_left,
                "the BASELINE VM's teardown leaked: state_file_left={} ({}) \
                 vm_dirs_left={} ({}, {}). It must be shut down with SIGTERM so fcvm's \
                 cleanup_vm runs; Child::kill() is SIGKILL and cleanup_vm cannot \
                 survive it.",
                s_left,
                s.display(),
                d_left,
                d.display(),
                r.display()
            );
        }

        // Each run creates a uniquely-tagged snapshot (`unique_names`), so without an
        // explicit delete they accumulate one guest-RAM memory.bin + vmstate +
        // reflinked disk per run. `let _ = delete_snapshot(...)` alone would swallow a
        // failed delete and reinstate the leak, which is the reasoning
        // bench/chromium/reqbench.py applies to rmtree ("never ignore_errors=True").
        snapshot_delete.with_context(|| format!("deleting snapshot {}", snapshot_name))?;
        assert!(
            !snapshot_leaked,
            "leaked snapshot {} — this test creates a uniquely-tagged memory+disk \
             snapshot per run, so without an explicit delete they accumulate one per \
             run. Bounded only by `make clean-test-data`, and the CI counter that \
             prints snapshot entries does not gate the run.",
            snapshot_name
        );

        // POSITIVE CONTROL for the absence check above: the baseline was torn
        // down gracefully, so its log MUST show the very line the clone's log must
        // not. A detector that cannot fire is the class of test this repo keeps
        // finding; this proves it fires on the path where the event is real.
        common::wait_for_log_eof(&base_log, Duration::from_secs(30))
            .await
            .context("waiting for the baseline's log to drain")?;
        let base_trace = std::fs::read_to_string(&base_log)
            .with_context(|| format!("reading the baseline's debug log {}", base_log.display()))?;
        assert!(
            base_trace.contains("delete_state: deleting state file"),
            "the baseline's graceful teardown logged no state-file delete in {}; the \
             self-cleanup detector above would then be checking for a line fcvm \
             never emits",
            base_log.display()
        );
        println!("test_bench_fast_teardown_leaks_nothing_clone PASSED");
        Ok::<(), anyhow::Error>(())
    })
}

/// `vm_disk_dir("")` is a shared bucket of `vm-disks`, not a per-VM directory.
///
/// A test that derives a disk directory from a state file and then `remove_dir_all`s it
/// must never accept an empty id: doing so deletes every VM's disks in that bucket,
/// including those of tests running concurrently in CI. This pins the arithmetic so the
/// guard above cannot be simplified away by someone who has not thought about it.
#[test]
fn an_empty_vm_id_resolves_to_a_shared_bucket_and_must_be_rejected() {
    let shared = fcvm::paths::vm_disks_dir();
    let bucket = shared.join(fcvm::paths::vm_bucket(""));

    assert_eq!(
        fcvm::paths::vm_disk_dir(""),
        bucket,
        "an empty vm_id collapses to a SHARED bucket of vm-disks, not a VM directory. Any \
         caller that deletes its computed disk directory would wipe every VM in that \
         bucket, which is why the lookup rejects an empty id rather than defaulting it."
    );
    assert_eq!(bucket.parent(), Some(shared.as_path()));
    let dir = fcvm::paths::vm_disk_dir("vm-abc123");
    assert_ne!(
        dir, bucket,
        "a real vm_id must resolve BELOW its bucket, never to the shared bucket"
    );
    assert_eq!(
        dir.parent().and_then(|b| b.parent()),
        Some(shared.as_path()),
        "a per-VM directory lives one bucket below the shared root"
    );
}
