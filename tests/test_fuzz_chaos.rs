//! TIER 2: seeded lifecycle chaos harness.
//!
//! Boots ONE real rootless VM per seed and fires a randomized (but seeded)
//! schedule of lifecycle-adjacent operations at it — execs (plain + tty),
//! port-forward curls, state reads, snapshot creates, console floods, and
//! jitter sleeps — then shuts down gracefully and checks the end-state
//! oracles: every exec-appended nonce landed exactly once in the mapped file,
//! no firecracker/pasta process for the VM survived, and the state file is
//! gone. A state read that observes `Healthy` immediately chains a curl to
//! the forwarded port: the Healthy⇒live oracle, sampled at random times.
//!
//! # Determinism
//!
//! This harness is **schedule-deterministic, not cycle-deterministic**: the
//! same seed always produces the same op sequence, the same nonces/tags, and
//! the same jitter delays (`SmallRng::seed_from_u64(seed)`, one `u64` draw
//! per op), but the wall-clock interleaving against VM-internal events still
//! varies run to run. The shrinking path for a failure is therefore:
//! reproduce with the failing seed (see the replay hint in the panic), read
//! the `FUZZ seed=…` trace to identify the racing pair, then pin that exact
//! interleaving as a named failpoint case in `test_lifecycle_interleave.rs`
//! (crate `failpoint/` documents the marker contract).
//!
//! # Knobs
//!
//! - `FCVM_FUZZ_SEEDS` (default `"1"`): comma list of literal seeds
//!   (`"3,17,42"` — a trailing comma like `"7,"` forces list form for a
//!   single literal seed) or a bare count `N` meaning seeds `1..=N`.
//! - `FCVM_FUZZ_OPS` (default `10`): ops per seed.
//!
//! Run via `make fuzz SEEDS=25 OPS=30`.

#![cfg(feature = "integration-fast")]

mod common;

use anyhow::{bail, ensure, Context, Result};
use rand::rngs::SmallRng;
use rand::{RngExt, SeedableRng};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

/// Hard per-op timeout: an op that neither completes nor errors within this
/// FAILS the seed. Generous — every op here normally finishes in seconds.
const OP_TIMEOUT: Duration = Duration::from_secs(60);
/// Snapshot create pauses the VM and writes a multi-GB memory image; give it
/// a larger (still hard) budget than ordinary ops.
const SNAPSHOT_OP_TIMEOUT: Duration = Duration::from_secs(120);

/// Budget for a CloneRestore op. Deliberately LARGER than the waits inside it
/// (60s health poll + a 5s curl): if the outer timeout fired first, the op
/// future would be dropped mid-await and its clone teardown skipped, leaving a
/// restored VM running while the seed tears down around it (review finding on
/// #837). The registry below is the belt to this suspenders.
const CLONE_OP_TIMEOUT: Duration = Duration::from_secs(150);

/// Clone PIDs a CloneRestore op spawned and has not yet reaped.
///
/// The op kills its own clone on every path it can reach, but a future that is
/// DROPPED (outer timeout, or a panic unwinding through it) runs no cleanup at
/// all. Recording the pid the moment it exists lets the seed teardown reap what
/// the op could not, so a fuzz failure never leaves a live VM to poison the
/// next seed (review finding on #837).
static LIVE_CLONES: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

fn register_clone(pid: u32) {
    LIVE_CLONES.lock().unwrap().push(pid);
}

fn unregister_clone(pid: u32) {
    LIVE_CLONES.lock().unwrap().retain(|p| *p != pid);
}

/// Kills its clone the instant it is dropped, however the drop happens.
///
/// The registry above reaps at seed teardown, which is too late in one case
/// that matters: a dropped op (outer timeout, or a panic unwinding through it)
/// runs no async cleanup at all, so the clone keeps running while the rest of
/// the seed continues around it. Worse, a stranded fcvm child holds the test
/// binary's stdout pipe open, and nextest waits on that pipe — that is exactly
/// how a leaked `snapshot serve` turned a 5-second op failure into an
/// 18-minute apparent hang.
///
/// `Drop` cannot await, so this signals directly rather than going through
/// `kill_process`. SIGKILL, not SIGTERM: this path only runs when cleanup was
/// already skipped, and a clone that ignores TERM would keep the pipe open.
struct CloneGuard {
    pid: u32,
    armed: bool,
}

impl CloneGuard {
    /// Call once the child has been waited for. Signalling a pid that has been
    /// reaped is not harmless — the kernel is free to hand that number to an
    /// unrelated process — so the normal path disarms rather than relying on
    /// ESRCH. On the drop path the child was never waited, so it is either
    /// alive or an unreaped zombie, and its pid cannot have been reused.
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for CloneGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // Safety: kill(2) on a pid this process spawned and has not reaped.
        unsafe {
            libc::kill(self.pid as libc::pid_t, libc::SIGKILL);
        }
        unregister_clone(self.pid);
    }
}

/// Kill any clone a dropped op left running. Returns how many it reaped.
async fn reap_leaked_clones() -> usize {
    let leaked: Vec<u32> = std::mem::take(&mut *LIVE_CLONES.lock().unwrap());
    for pid in &leaked {
        eprintln!("FUZZ reaping leaked clone pid={}", pid);
        common::kill_process(*pid).await;
    }
    leaked.len()
}
/// At most this many SnapshotCreate ops per seed (disk: each is multi-GB).
const MAX_SNAPSHOTS_PER_SEED: usize = 2;
/// Bounded wait for first-healthy (covers cold-cache boot incl. the pre-start
/// startup-snapshot create + converge-on-miss relaunch).
const HEALTHY_TIMEOUT_SECS: u64 = 300;
/// Bounded wait for fcvm to exit after SIGTERM. Not exiting in time FAILS the
/// seed — graceful shutdown hanging is a bug, not something to force-kill over.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);
/// Bounded per-item cleanup. Cleanup is best-effort by nature, so it may not
/// block the run: it reports what it could not finish and moves on.
const CLEANUP_OP_TIMEOUT: Duration = Duration::from_secs(60);
/// Total wall-clock budget for the forensics dump fired when a forwarded port
/// goes silent. Diagnostics must never outlive the failure they explain.
const FORENSICS_BUDGET: Duration = Duration::from_secs(40);

const GUEST_NONCE_FILE: &str = "/mnt/fuzz/nonces.txt";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    /// Append a seeded nonce to the mapped file via plain (non-tty) exec.
    ExecNonce,
    /// Echo a token through a tty-mode exec.
    ExecTty,
    /// Single curl to the forwarded port.
    CurlPort,
    /// Read + parse the VM state; if it claims Healthy, chain an immediate
    /// CurlPort — the Healthy⇒live oracle at a random time.
    StateRead,
    /// `fcvm snapshot create --pid <vm> --tag <seeded>` (max 2 per seed).
    SnapshotCreate,
    /// Flood the console/exec stream with 5000 lines of output.
    ConsoleFlood,
    /// Restore a clone from a snapshot this seed took and immediately hit its
    /// forwarded port — the readiness contract a caller relies on.
    ///
    /// This is the op that reaches the restore-time network path: a restored
    /// guest inherits the snapshot's conntrack table and its published-port
    /// DNAT, and fcvm declares the clone ready only after the guest answers a
    /// TCP probe. A clone handed over before that path settles shows up here
    /// as a failed curl against a clone fcvm called ready. Observed in the
    /// wild at roughly 1 in 400 restores (2026-08-15), which no single-VM op
    /// in this harness could ever reach.
    CloneRestore,
    /// Seeded 0-400ms sleep (also substituted when the snapshot budget is
    /// spent, keeping rng consumption uniform at one draw per op).
    JitterSleep,
}

/// Sampling weights. Order matters only for the cumulative walk; the draw is
/// a single `gen_range` so the schedule is a pure function of the seed.
const OP_WEIGHTS: &[(Op, u32)] = &[
    (Op::ExecNonce, 20),
    (Op::ExecTty, 10),
    (Op::CurlPort, 20),
    (Op::StateRead, 15),
    (Op::SnapshotCreate, 6),
    (Op::ConsoleFlood, 9),
    (Op::CloneRestore, 12),
    (Op::JitterSleep, 20),
];

fn sample_op(rng: &mut SmallRng) -> Op {
    let total: u32 = OP_WEIGHTS.iter().map(|(_, w)| w).sum();
    let mut x = rng.random_range(0..total);
    for &(op, w) in OP_WEIGHTS {
        if x < w {
            return op;
        }
        x -= w;
    }
    unreachable!("weight walk exhausted");
}

/// Parse FCVM_FUZZ_SEEDS: comma list of literal seeds, or bare count N = 1..=N.
fn parse_seeds(spec: &str) -> Vec<u64> {
    let spec = spec.trim();
    if spec.contains(',') {
        let seeds: Vec<u64> = spec
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                s.parse()
                    .unwrap_or_else(|_| panic!("FCVM_FUZZ_SEEDS: bad seed {:?} in {:?}", s, spec))
            })
            .collect();
        assert!(
            !seeds.is_empty(),
            "FCVM_FUZZ_SEEDS: empty seed list {:?}",
            spec
        );
        seeds
    } else {
        let n: u64 = spec
            .parse()
            .unwrap_or_else(|_| panic!("FCVM_FUZZ_SEEDS: bad count {:?}", spec));
        assert!(n >= 1, "FCVM_FUZZ_SEEDS: count must be >= 1");
        (1..=n).collect()
    }
}

// ---------------------------------------------------------------------------
// /proc helpers for the leaked-process oracle
// ---------------------------------------------------------------------------

/// Fields of /proc/<pid>/stat AFTER the `(comm)` — comm may contain spaces and
/// parens, so split on the LAST ')'. Index 1 = ppid (field 4), index 19 =
/// starttime (field 22, clock ticks since boot).
fn proc_stat_after_comm(pid: u32) -> Option<Vec<String>> {
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    let (_, rest) = stat.rsplit_once(')')?;
    Some(rest.split_whitespace().map(str::to_string).collect())
}

fn ppid_of(pid: u32) -> Option<u32> {
    proc_stat_after_comm(pid)?.get(1)?.parse().ok()
}

fn start_time_of(pid: u32) -> Option<u64> {
    proc_stat_after_comm(pid)?.get(19)?.parse().ok()
}

/// Walk the ppid chain (bounded) to see whether `ancestor` is above `pid`.
fn is_descendant_of(pid: u32, ancestor: u32) -> bool {
    let mut cur = pid;
    for _ in 0..64 {
        match ppid_of(cur) {
            Some(0) | None => return false,
            Some(p) if p == ancestor => return true,
            Some(p) => cur = p,
        }
    }
    false
}

/// A (pid, starttime) pair uniquely identifies a process even after PID reuse
/// (same identity check the state manager uses).
#[derive(Debug)]
struct TrackedProc {
    pid: u32,
    start: u64,
    label: &'static str,
}

impl TrackedProc {
    fn alive(&self) -> bool {
        start_time_of(self.pid) == Some(self.start)
    }
}

/// Find live descendants of `fcvm_pid` whose cmdline matches `pattern`.
async fn find_descendants(fcvm_pid: u32, pattern: &str, label: &'static str) -> Vec<TrackedProc> {
    let mut found = Vec::new();
    let Ok(out) = tokio::process::Command::new("pgrep")
        .args(["-f", pattern])
        .output()
        .await
    else {
        return found;
    };
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Ok(pid) = line.trim().parse::<u32>() else {
            continue;
        };
        if !is_descendant_of(pid, fcvm_pid) {
            continue;
        }
        // The pid could die between pgrep and this read; a None start just
        // means it is already gone and there is nothing to track.
        if let Some(start) = start_time_of(pid) {
            found.push(TrackedProc { pid, start, label });
        }
    }
    found
}

// ---------------------------------------------------------------------------
// State parsing
// ---------------------------------------------------------------------------

#[derive(serde::Deserialize)]
struct VmDisplay {
    #[serde(flatten)]
    vm: fcvm::state::VmState,
    #[allow(dead_code)]
    stale: bool,
}

/// `fcvm ls --json --pid <pid>` parsed into typed state (never regex on JSON).
async fn read_vm_state(pid: u32) -> Result<Vec<VmDisplay>> {
    let fcvm_path = common::find_fcvm_binary()?;
    let output = tokio::process::Command::new(&fcvm_path)
        .args(["ls", "--json", "--pid", &pid.to_string()])
        .output()
        .await
        .context("running fcvm ls --json")?;
    ensure!(
        output.status.success(),
        "fcvm ls failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).context("parsing fcvm ls JSON")
}

/// State files in the state dir claiming this VM name (post-shutdown oracle).
fn state_files_for_vm(vm_name: &str) -> Vec<PathBuf> {
    fcvm::state::StateManager::new(fcvm::paths::state_dir())
        .state_files()
        .expect("listing the state files")
        .into_iter()
        .filter(|p| {
            std::fs::read_to_string(p)
                .ok()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                .and_then(|v| v.get("name").and_then(|n| n.as_str()).map(|n| n == vm_name))
                .unwrap_or(false)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Ops
// ---------------------------------------------------------------------------

/// Echo a token through a tty-mode exec (`script` provides the PTY, exactly
/// like test_exec.rs — the harness itself has no controlling terminal).
async fn exec_tty_echo(pid: u32, token: &str) -> Result<()> {
    let fcvm_path = common::find_fcvm_binary()?;
    let fcvm_cmd = format!(
        "{} exec --pid {} -t -- echo {}",
        shell_words::quote(&fcvm_path.to_string_lossy()),
        pid,
        token
    );
    // kill_on_drop: the per-op timeout drops this future on expiry, which must
    // kill the spawned exec instead of orphaning it.
    let child = tokio::process::Command::new("script")
        .args(["-q", "-c", &fcvm_cmd, "/dev/null"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("spawning tty exec via script")?;
    let output = child
        .wait_with_output()
        .await
        .context("waiting for tty exec")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    ensure!(
        output.status.success(),
        "tty exec exited with {:?}: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    ensure!(
        stdout.contains(token),
        "tty exec output missing token {:?}: {:?}",
        token,
        stdout
    );
    Ok(())
}

async fn curl_once(pid: u32, ip: &str, port: u16) -> Result<String> {
    let r = common::curl_check(ip, port, 5).await;
    if !(r.success && r.body_len > 0) {
        // A forwarded port that has gone silent is the failure we most need
        // evidence for, and every source of it (conntrack, the NAT rules, the
        // namespace, the guest itself) is gone the moment the seed tears the
        // VM down. Capture it HERE, while it is still true.
        dump_port_silence_forensics(pid, ip, port).await;
    }
    ensure!(
        r.success && r.body_len > 0,
        "curl {}:{} failed (success={} body_len={} err={})",
        ip,
        port,
        r.success,
        r.body_len,
        r.error
    );
    Ok(format!("body_len={}", r.body_len))
}

/// Run one diagnostic and print it, whatever it says. A probe that fails is
/// itself evidence, so its exit status and stderr are reported rather than
/// swallowed — a silent section is indistinguishable from a clean one.
/// Like `probe`, but returns the output instead of printing it, for numbers
/// that only mean something when compared against each other.
async fn capture(args: &[&str], budget: Duration) -> Option<String> {
    let (bin, rest) = args.split_first()?;
    let run = tokio::process::Command::new(bin).args(rest).output();
    match tokio::time::timeout(budget, run).await {
        Ok(Ok(out)) => Some(String::from_utf8_lossy(&out.stdout).trim().to_string()),
        _ => None,
    }
}

async fn probe(label: &str, args: &[&str], budget: Duration) {
    let Some((bin, rest)) = args.split_first() else {
        return;
    };
    let run = tokio::process::Command::new(bin).args(rest).output();
    match tokio::time::timeout(budget, run).await {
        Err(_) => println!("  [{}] TIMED OUT after {:?}", label, budget),
        Ok(Err(e)) => println!("  [{}] could not run ({}): {}", label, args.join(" "), e),
        Ok(Ok(out)) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let body = if stdout.trim().is_empty() {
                "(no output)".to_string()
            } else {
                stdout.trim().to_string()
            };
            println!("  [{}] exit={:?}", label, out.status.code());
            for line in body.lines().take(40) {
                println!("    {}", line);
            }
            if !stderr.trim().is_empty() {
                println!(
                    "    stderr: {}",
                    stderr
                        .trim()
                        .lines()
                        .take(4)
                        .collect::<Vec<_>>()
                        .join(" | ")
                );
            }
        }
    }
}

/// Everything that could explain "the port accepted nothing and said nothing".
///
/// Ordered most-discriminating first: if the guest still serves its own port
/// while the host sees silence, the guest is fine and the host-side forwarding
/// path (pasta, the loopback DNAT, or a stale conntrack entry) is what broke.
async fn dump_port_silence_forensics(pid: u32, ip: &str, port: u16) {
    let deadline = Instant::now() + FORENSICS_BUDGET;
    let left = || deadline.saturating_duration_since(Instant::now());
    println!(
        "FUZZ ===== port {}:{} went silent — forensics =====",
        ip, port
    );

    let fcvm_path = match common::find_fcvm_binary() {
        Ok(p) => p,
        Err(e) => {
            println!("  [fcvm] binary not found: {}", e);
            return;
        }
    };
    let fcvm = fcvm_path.to_string_lossy().to_string();
    let pid_s = pid.to_string();

    // 0. THE suspect, measured before anything else can eat the budget.
    //
    // The published port reaches the service through a DNAT to 127.0.0.1:80,
    // and that only works while net.ipv4.conf.eth0.route_localnet=1. fc-agent
    // sets it at boot precisely because, quoting its own comment, "the kernel
    // treats a packet routed to 127.0.0.0/8 that arrived on a non-loopback
    // interface as a martian source and drops it".
    //
    // A martian drop happens in ROUTING, before INPUT. That is consistent with
    // every measurement taken so far: the containment DROP counter stays 0, no
    // RST is emitted, eth0's RX counters keep climbing, and guest-local traffic
    // to 127.0.0.1 and to 10.0.2.100 keeps working because neither crosses eth0.
    //
    // TcpPassiveOpens is the corroborating half: if the SYN never reaches TCP,
    // it cannot increment, whatever the NIC counters say.
    for (label, cmd) in [
        (
            "guest-route-localnet",
            "for f in eth0 all default; do \
               printf '%s=' \"$f\"; \
               cat /proc/sys/net/ipv4/conf/$f/route_localnet 2>/dev/null || echo '?'; \
             done",
        ),
        (
            "guest-tcp-counters",
            "awk '/^Tcp:/{n=$0; getline; print n; print}' /proc/net/snmp | tail -2; \
             grep -iE 'listen|martian' /proc/net/netstat 2>/dev/null | head -2",
        ),
    ] {
        probe(
            label,
            &[
                &fcvm, "exec", "--pid", &pid_s, "--vm", "--", "sh", "-c", cmd,
            ],
            left().min(Duration::from_secs(5)),
        )
        .await;
    }

    // 1. Does the SERVICE still answer itself, inside the container? This is
    //    the probe that splits the layers, so it has to use a binary that is
    //    actually there: the first version shelled out to curl in the guest OS
    //    and came back exit=127 (not installed), which told us nothing at the
    //    exact moment we most needed an answer. nginx:alpine has busybox wget.
    probe(
        "container-self-http",
        &[
            &fcvm,
            "exec",
            "--pid",
            &pid_s,
            "--container",
            "--",
            "sh",
            "-c",
            "wget -q -O- --timeout=3 http://127.0.0.1/ 2>&1 | head -c 60; echo \" rc=$?\"",
        ],
        left().min(Duration::from_secs(6)),
    )
    .await;

    // 2. Is the service even alive, and listening where we think?
    probe(
        "container-listeners",
        &[
            &fcvm,
            "exec",
            "--pid",
            &pid_s,
            "--container",
            "--",
            "sh",
            "-c",
            "netstat -ltn | head -5; echo --; ps -o pid,comm | grep -i nginx | head -3",
        ],
        left().min(Duration::from_secs(6)),
    )
    .await;

    // 3. Guest side of the hop: listeners, the published-port DNAT, and the
    //    loopback containment rules that DROP eth0 traffic to 127/8 unless
    //    conntrack recorded our translation. If the DNAT is intact and the
    //    container answers itself, the guest's conntrack state is the suspect.
    // Guest netfilter state is NOT probeable from here, and it is worth saying
    // so rather than shipping probes that always come back empty: fc-agent
    // installs the DNAT and the containment DROP from the initrd, and the guest
    // rootfs carries no iptables and no nft (`command -v iptables` -> 127,
    // `find / -name "*iptables*"` -> nothing). The rules live in the kernel
    // where no shell in the running guest can read them back.
    //
    // What replaces them is the measurement that actually discriminates, taken
    // from this side: WHERE the five seconds went. `--max-time` spans connect
    // AND transfer, so the timeout alone cannot tell a dropped SYN from a
    // service that accepted and never answered.
    //   time_connect == 0        -> the handshake never completed; the packet
    //                               died before any listener saw it
    //   time_connect ~ 0.001 and
    //   time_starttransfer == 0  -> the guest ACCEPTED the connection, so eth0
    //                               ingress and the DNAT both worked, and the
    //                               service is what went quiet
    probe(
        "host-curl-timing",
        &[
            "curl",
            "--noproxy",
            "*",
            "-sS",
            "-o",
            "/dev/null",
            "-w",
            "connect=%{time_connect} starttransfer=%{time_starttransfer} code=%{http_code} exit=%{exitcode}\n",
            "--max-time",
            "5",
            &format!("http://{}:{}/", ip, port),
        ],
        left().min(Duration::from_secs(7)),
    )
    .await;

    // `fcvm exec` defaults to --container; the GUEST needs --vm. Everything
    // below was previously running inside nginx:alpine, which is why the
    // netfilter probes came back empty and produced a confident, wrong note
    // that the guest had no iptables. Ubuntu has /usr/sbin/iptables, plus
    // bash, ss, curl and wget. Absolute paths, because exec hands over a
    // minimal PATH.
    //
    // The DROP counter is THE measurement. On a healthy VM it reads:
    //   0  0  DROP  eth0  0.0.0.0/0  127.0.0.0/8  ! ctstate DNAT
    // so any non-zero value at failure names the containment rule as the
    // thing eating the connection, and a still-zero value exonerates it.
    for (label, cmd) in [
        (
            "guest-input-counters",
            "/usr/sbin/iptables -L INPUT -n -v -x | head -6",
        ),
        (
            "guest-nat-rules",
            "/usr/sbin/iptables -t nat -S PREROUTING | head -6",
        ),
        ("guest-listeners", "/usr/bin/ss -ltnp | head -8"),
        // The reply path. Packets demonstrably arrive (rx differential) and
        // nothing drops them (DROP counter 0), so if the guest cannot answer
        // 10.0.2.1 the reason is here: the route purged by the snapshot
        // link-down and not reinstated, or a neighbour entry it cannot
        // re-resolve. TX errors/dropped on eth0 would show the same thing from
        // the device's side.
        ("guest-routes", "PATH=/usr/sbin:/sbin:/usr/bin:/bin; ip route show"),
        ("guest-neigh", "PATH=/usr/sbin:/sbin:/usr/bin:/bin; ip neigh show"),
        (
            "guest-eth0-link",
            "PATH=/usr/sbin:/sbin:/usr/bin:/bin; ip -s link show eth0 | head -8",
        ),
        // Both sides of the DNAT, from inside the guest: 127.0.0.1 is where
        // the rule points, 10.0.2.100 is the address the outside world uses.
        // Answers on loopback but not on eth0 -> the ingress path; silent on
        // both -> whatever is behind the published port.
        (
            "guest-http-loopback",
            "/usr/bin/curl -sS -o /dev/null -w 'connect=%{time_connect} code=%{http_code} exit=%{exitcode}\n' --max-time 4 http://127.0.0.1:80/",
        ),
        (
            "guest-http-eth0",
            "/usr/bin/curl -sS -o /dev/null -w 'connect=%{time_connect} code=%{http_code} exit=%{exitcode}\n' --max-time 4 http://10.0.2.100:80/",
        ),
    ] {
        probe(
            label,
            &[&fcvm, "exec", "--pid", &pid_s, "--vm", "--", "sh", "-c", cmd],
            left().min(Duration::from_secs(6)),
        )
        .await;
    }

    // Firecracker's device event loop starving its virtio queues after a
    // pause/resume is a documented failure mode (AGENTS.md, NV2 section): one
    // thread spins while every queue goes unserviced. Per-thread jiffies.
    probe(
        "firecracker-thread-cpu",
        &[
            "sh",
            "-c",
            &format!(
                "for t in /proc/$(pgrep -P {} -x firecracker | head -1)/task/*/stat; do \
                   [ -r \"$t\" ] || continue; \
                   awk '{{print $2, \"utime=\" $14, \"stime=\" $15}}' \"$t\"; \
                 done | head -8",
                pid
            ),
        ],
        left().min(Duration::from_secs(5)),
    )
    .await;

    // Conntrack DOES read back, straight out of /proc, no binary needed.
    probe(
        "guest-conntrack",
        &[
            &fcvm,
            "exec",
            "--pid",
            &pid_s,
            "--vm",
            "--",
            "sh",
            "-c",
            // 169.254.169.254 is fc-agent's MMDS polling and it drowns
            // everything else; the inbound published-port flow is what matters.
            "echo total=$(grep -c . /proc/net/nf_conntrack); grep -v 169.254.169.254 /proc/net/nf_conntrack | head -12",
        ],
        left().min(Duration::from_secs(5)),
    )
    .await;

    // 4. What does fcvm believe about this VM right now?
    probe(
        "fcvm-ls",
        &[&fcvm, "ls", "--json", "--pid", &pid_s],
        left().min(Duration::from_secs(3)),
    )
    .await;

    // 5. Host side: is anything still listening on the published address, and
    //    is there a conntrack entry pointing somewhere stale?
    probe(
        "host-listeners",
        &["ss", "-ltnp"],
        left().min(Duration::from_secs(3)),
    )
    .await;
    let dport = port.to_string();
    probe(
        "conntrack",
        &["conntrack", "-L", "-p", "tcp", "--dport", &dport],
        left().min(Duration::from_secs(3)),
    )
    .await;

    // 6. The pasta processes serving this VM carry their -t mappings in argv.
    probe(
        "pasta-argv",
        &["pgrep", "-a", "pasta"],
        left().min(Duration::from_secs(3)),
    )
    .await;

    // 7. Inside the VM namespace: addresses, neighbours, listeners.
    let holder = read_vm_state(pid)
        .await
        .ok()
        .and_then(|vms| vms.first().and_then(|v| v.vm.holder_pid));
    match holder {
        None => println!("  [namespace] no holder_pid in state — cannot enter the VM's netns"),
        Some(h) => {
            let ns = format!("--net=/proc/{}/ns/net", h);
            // THE differential, at TCP level.
            //
            // eth0's rx_packets was the wrong counter: ambient DNS, NTP and
            // MMDS traffic move it constantly, so a non-zero delta proved
            // nothing about OUR SYN. Tcp.PassiveOpens counts inbound
            // connections the guest's TCP actually accepted, and nothing else
            // in this VM generates those.
            //
            //   delta >= 1 -> the guest ACCEPTED it, so the reply is what is
            //                 lost (bridge/tap egress side)
            //   delta = 0  -> the SYN never reached the guest's TCP, and the
            //                 fault is in front of it: bridge FDB, tap, pasta
            let passive = [
                fcvm.as_str(),
                "exec",
                "--pid",
                &pid_s,
                "--vm",
                "--",
                "sh",
                "-c",
                "awk '/^Tcp:/{h=$0; getline; d=$0} END{n=split(h,H,\" \"); for(i=1;i<=n;i++) if(H[i]==\"PassiveOpens\"){split(d,D,\" \"); print D[i]}}' /proc/net/snmp",
            ];
            let before = capture(&passive, Duration::from_secs(5)).await;
            let _ = capture(
                &[
                    "nsenter",
                    ns.as_str(),
                    "curl",
                    "--noproxy",
                    "*",
                    "-sS",
                    "-o",
                    "/dev/null",
                    "--max-time",
                    "3",
                    "http://10.0.2.100:80/",
                ],
                Duration::from_secs(5),
            )
            .await;
            let after = capture(&passive, Duration::from_secs(5)).await;
            let parse = |v: &Option<String>| v.as_ref().and_then(|x| x.trim().parse::<u64>().ok());
            match (parse(&before), parse(&after)) {
                (Some(b), Some(a)) => println!(
                    "  [tcp-passiveopens-differential] before={} after={} delta={} ({})",
                    b,
                    a,
                    a.saturating_sub(b),
                    if a > b {
                        "guest ACCEPTED it — the REPLY is what is lost"
                    } else {
                        "SYN never reached guest TCP — bridge FDB / tap / pasta"
                    }
                ),
                _ => println!(
                    "  [tcp-passiveopens-differential] unreadable (before={:?} after={:?})",
                    before, after
                ),
            }

            // Observe the WIRE, not counters. Every counter says the packet is
            // neither delivered nor dropped, and a packet that is neither is
            // queued. tcpdump on the tap settles where it stops:
            //   SYN appears on the tap -> the bridge forwarded it and the
            //     virtio-net RX side is not consuming it (Firecracker)
            //   SYN absent from the tap -> it never left the bridge
            probe(
                "ns-tap-tcpdump",
                &[
                    "nsenter",
                    ns.as_str(),
                    "sh",
                    "-c",
                    "TAP=$(ip -o link show | sed -n 's/.*: \\(tap-[^:@]*\\).*/\\1/p' | head -1); \
                     echo \"tap=$TAP\"; \
                     ( timeout 4 tcpdump -i \"$TAP\" -e -n -c 8 'tcp port 80' 2>&1 | sed 's/^/    tap /' ) & \
                     ( timeout 4 tcpdump -i pasta0 -e -n -c 8 'tcp port 80' 2>&1 | sed 's/^/    pasta0 /' ) & \
                     ( timeout 4 tcpdump -i br0 -e -n -c 8 'tcp port 80' 2>&1 | sed 's/^/    br0 /' ) & \
                     sleep 0.7; \
                     curl -s -o /dev/null --max-time 2 http://10.0.2.100:80/ 2>/dev/null; \
                     wait",
                ],
                left().min(Duration::from_secs(10)),
            )
            .await;

            // Where the bridge thinks the guest's MAC lives. The pinned upstream
            // pasta includes the addr_seen fix because its forwarding
            // target could be retargeted by overheard bridge traffic; an FDB
            // entry pointing at pasta0 rather than the tap is that bug, visible.
            for (label, cmd) in [
                ("ns-bridge-fdb", "bridge fdb show"),
                ("ns-tap-stats", "ip -s link show"),
            ] {
                probe(
                    label,
                    &["nsenter", ns.as_str(), "sh", "-c", cmd],
                    left().min(Duration::from_secs(5)),
                )
                .await;
            }

            // THE discriminator between the two remaining suspects.
            //
            // `connect` to the published address only proves pasta accepted:
            // 127.0.0.2:<port> is pasta's own listening socket on the host
            // loopback, which is why a healthy-looking 113us connect can sit in
            // front of a connection that never returns a byte. Reaching the
            // guest from inside the VM's namespace bypasses pasta entirely:
            //   answers here      -> the guest is fine; pasta is not forwarding
            //   silent here too   -> the guest stopped answering on eth0, and
            //                        pasta is just relaying that silence
            let guest_url = format!("http://10.0.2.100:{}/", port);
            probe(
                "ns-curl-guest-direct",
                &[
                    "nsenter",
                    ns.as_str(),
                    "curl",
                    "--noproxy",
                    "*",
                    "-sS",
                    "-o",
                    "/dev/null",
                    "-w",
                    "connect=%{time_connect} starttransfer=%{time_starttransfer} code=%{http_code} exit=%{exitcode}\n",
                    "--max-time",
                    "4",
                    &guest_url,
                ],
                left().min(Duration::from_secs(6)),
            )
            .await;

            for (label, cmd) in [
                ("ns-addr", "ip -br addr"),
                ("ns-neigh", "ip neigh"),
                ("ns-listeners", "ss -ltnp"),
                // Untruncated: the -t mapping says which guest port pasta
                // forwards to, which the probe above has to match.
                ("ns-pasta-argv", "sh -c 'tr \\0 \\n </proc/self/cmdline'"),
            ] {
                let parts: Vec<&str> = cmd.split_whitespace().collect();
                let mut args = vec!["nsenter", ns.as_str()];
                args.extend(parts);
                probe(label, &args, left().min(Duration::from_secs(3))).await;
            }
        }
    }
    println!("FUZZ ===== end forensics =====");
}

/// How a seed ends ([`ending_for`]). The kill point comes from a stream of its
/// own (the seed XOR a constant), so adding it changed no seed's op schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// SIGTERM to fcvm, the shutdown every seed had before.
    Graceful,
    /// SIGKILL one companion of the running VM (#852).
    KillCompanion(Companion),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Companion {
    Pasta,
    NamespaceHolder,
}

impl Companion {
    /// The start of its `comm` under fcvm: pasta runs as `pasta-<sha>.bin`, and
    /// the holder is `fcvm __netns-agent`, which names itself
    /// `fcvm::network::netns_agent::COMM`.
    fn comm(self) -> &'static str {
        match self {
            Companion::Pasta => "pasta",
            Companion::NamespaceHolder => fcvm::network::netns_agent::COMM
                .to_str()
                .expect("the holder's comm is UTF-8"),
        }
    }

    /// The name fcvm reports it by.
    fn reported_as(self) -> &'static str {
        match self {
            Companion::Pasta => "pasta",
            Companion::NamespaceHolder => "namespace holder",
        }
    }
}

/// How seed `seed` ends, and the op after which a companion is killed (the
/// schedule stops there: every later op would only meet the VM's death). The
/// ending is `seed % 3`, so any three consecutive seeds cover all three, and
/// seed 1, the per-PR run, keeps the graceful shutdown; a draw from a stream
/// seeded with neighbouring seeds gave all of seeds 1 to 6 the same ending.
fn ending_for(seed: u64, total_ops: usize) -> (Ending, usize) {
    let mut stream = SmallRng::seed_from_u64(seed ^ 0x636f_6d70_616e_696f);
    let ending = match seed % 3 {
        1 => Ending::Graceful,
        2 => Ending::KillCompanion(Companion::Pasta),
        _ => Ending::KillCompanion(Companion::NamespaceHolder),
    };
    (ending, stream.random_range(0..=total_ops))
}

/// The attribution oracle for a companion death: SIGKILL the companion, and
/// require fcvm to exit with an error, within the shutdown budget, whose log
/// names that companion, its pid and the signal. A death reported as whatever
/// it broke next, or not reported at all, fails the seed.
async fn kill_companion_and_check_attribution(
    seed: u64,
    companion: Companion,
    child: &mut tokio::process::Child,
    pid: u32,
    log_path: &std::path::Path,
) -> Result<()> {
    let mut targets = Vec::new();
    for task in std::fs::read_dir(format!("/proc/{pid}/task"))?.flatten() {
        let children = std::fs::read_to_string(task.path().join("children")).unwrap_or_default();
        for c in children
            .split_whitespace()
            .filter_map(|c| c.parse::<u32>().ok())
        {
            let comm = std::fs::read_to_string(format!("/proc/{c}/comm")).unwrap_or_default();
            if comm.trim().starts_with(companion.comm()) {
                targets.push(c);
            }
        }
    }
    ensure!(
        targets.len() == 1,
        "seed {seed}: expected one {} child of fcvm {pid}, found {targets:?}",
        companion.comm()
    );
    let target = targets[0];
    println!("FUZZ seed={seed} killing {:?} (pid {target})", companion);
    unsafe { libc::kill(target as i32, libc::SIGKILL) };
    let status = match tokio::time::timeout(SHUTDOWN_TIMEOUT, child.wait()).await {
        Ok(waited) => waited.context("waiting for fcvm exit")?,
        Err(_) => bail!(
            "seed {seed}: fcvm (pid {pid}) still running {:?} after its {:?} (pid {target}) was killed",
            SHUTDOWN_TIMEOUT,
            companion
        ),
    };
    ensure!(
        !status.success(),
        "seed {seed}: fcvm exited cleanly after its {:?} died",
        companion
    );
    let expected = format!(
        "{} (pid {target}) exited: signal: 9",
        companion.reported_as()
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let text = tokio::fs::read_to_string(log_path)
            .await
            .unwrap_or_default();
        if let Some(line) = text.lines().find(|l| l.contains(&expected)) {
            // The report carries the companion's stderr, or says it printed none.
            let name = companion.reported_as();
            ensure!(
                line.contains(&format!("; last {name} stderr output:"))
                    || line.contains(&format!("; no stderr output captured from {name}")),
                "seed {seed}: the report of {name}'s death carries no stderr section: {line}"
            );
            println!("FUZZ seed={seed} attribution OK: {expected}");
            return Ok(());
        }
        if Instant::now() > deadline {
            bail!(
                "seed {seed}: fcvm's log does not name the dead companion as `{expected}` (log {})",
                log_path.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Execute one op. `draw` is the op's pre-drawn randomness (one u64 per op).
/// Returns a short human detail for the trace line.
#[allow(clippy::too_many_arguments)]
async fn apply_op(
    op: Op,
    draw: u64,
    seed: u64,
    op_idx: usize,
    pid: u32,
    serve_pid: u32,
    ip: &str,
    port: u16,
    snap_base: &str,
    nonces: &mut Vec<String>,
    snapshots: &mut Vec<String>,
) -> Result<String> {
    match op {
        Op::ExecNonce => {
            let nonce = format!("nonce-{}-{}-{:016x}", seed, op_idx, draw);
            common::exec_in_container(pid, &[&format!("echo {} >> {}", nonce, GUEST_NONCE_FILE)])
                .await
                .with_context(|| format!("appending nonce {}", nonce))?;
            nonces.push(nonce.clone());
            Ok(format!("nonce={}", nonce))
        }
        Op::ExecTty => {
            let token = format!("fuzz-tty-{}-{}", seed, op_idx);
            exec_tty_echo(pid, &token).await?;
            Ok(format!("token={}", token))
        }
        Op::CurlPort => curl_once(pid, ip, port).await,
        Op::StateRead => {
            let vms = read_vm_state(pid).await?;
            ensure!(
                !vms.is_empty(),
                "state read mid-run found no state for pid {}",
                pid
            );
            let status = vms[0].vm.health_status;
            if matches!(status, fcvm::state::HealthStatus::Healthy) {
                // Healthy⇒live oracle: a state file claiming Healthy must be
                // backed by a VM that actually serves traffic RIGHT NOW.
                let detail = curl_once(pid, ip, port)
                    .await
                    .context("state says Healthy but the forwarded port is dead")?;
                Ok(format!("status={:?} chained-curl {}", status, detail))
            } else {
                Ok(format!("status={:?} (no chained curl)", status))
            }
        }
        Op::SnapshotCreate => {
            let tag = format!("{}-{}", snap_base, op_idx);
            common::create_snapshot_by_pid(pid, &tag).await?;
            snapshots.push(tag.clone());
            Ok(format!("tag={}", tag))
        }
        Op::ConsoleFlood => {
            let out = common::exec_in_container(pid, &["seq 1 5000"]).await?;
            ensure!(
                out.lines().any(|l| l.trim() == "5000"),
                "console flood output truncated (no final '5000' line, got {} bytes)",
                out.len()
            );
            Ok(format!("{} bytes", out.len()))
        }
        Op::CloneRestore => {
            let clone_name = format!("{}-clone-{}", snap_base, op_idx);
            // No --publish here: `snapshot run` takes none, because a clone
            // INHERITS the snapshot's port mappings. In rootless mode each
            // clone gets its own loopback IP, so the inherited host port is
            // reached at that address (same shape as
            // test_clone_port_forward_rootless).
            let (mut clone_child, clone_pid) = common::spawn_fcvm(&[
                "snapshot",
                "run",
                "--pid",
                &serve_pid.to_string(),
                "--name",
                &clone_name,
            ])
            .await
            .with_context(|| format!("restoring clone via serve {}", serve_pid))?;
            register_clone(clone_pid);
            // Armed BEFORE the first await that can be cancelled, so no path
            // out of this op leaves the clone running.
            let guard = CloneGuard {
                pid: clone_pid,
                armed: true,
            };

            // fcvm only reports a clone up after its own post-restore
            // port-forward verification, so a curl that fails here means the
            // readiness contract was declared on something the data path does
            // not honour — the exact defect this op exists to catch.
            let verdict = async {
                common::poll_health_by_pid(clone_pid, 60)
                    .await
                    .context("restored clone never became healthy")?;
                let clone_ip = common::get_loopback_ip(clone_pid)
                    .await
                    .context("clone has no loopback IP after restore")?;
                curl_once(clone_pid, &clone_ip, port)
                    .await
                    .context("clone reported healthy but its inherited forwarded port is dead")
            }
            .await;

            common::kill_process(clone_pid).await;
            let _ = clone_child.wait().await;
            unregister_clone(clone_pid);
            guard.disarm();
            let detail = verdict?;
            Ok(format!("clone={} {}", clone_name, detail))
        }
        Op::JitterSleep => {
            let ms = draw % 401; // 0-400ms
            tokio::time::sleep(Duration::from_millis(ms)).await;
            Ok(format!("{}ms", ms))
        }
    }
}

// ---------------------------------------------------------------------------
// Per-seed run
// ---------------------------------------------------------------------------

async fn run_seed(seed: u64, total_ops: usize) -> Result<()> {
    let mut rng = SmallRng::seed_from_u64(seed);
    let (vm_name, _, snap_base, _) = common::unique_names(&format!("fuzz{}", seed));
    let scratch = PathBuf::from(format!("/tmp/fcvm-fuzz-{}-{}", std::process::id(), vm_name));
    let host_dir = scratch.join("host");
    std::fs::create_dir_all(&host_dir).context("creating scratch dir")?;

    let (_host_port_held, host_port) = common::test_ports::reserved_port_number();
    let map_arg = format!("{}:/mnt/fuzz", host_dir.display());
    let publish_arg = format!("{}:80", host_port);

    let (mut child, pid, log_path) = common::spawn_fcvm_with_log_path(
        &[
            "podman",
            "run",
            "--name",
            &vm_name,
            "--network",
            "rootless",
            "--map",
            &map_arg,
            "--publish",
            &publish_arg,
            "--health-check",
            "http://localhost/",
            common::TEST_IMAGE,
        ],
        &vm_name,
    )
    .await?;
    println!(
        "FUZZ seed={} vm={} pid={} port={} scratch={}",
        seed,
        vm_name,
        pid,
        host_port,
        scratch.display()
    );

    let mut nonces: Vec<String> = Vec::new();
    let mut snapshots: Vec<String> = Vec::new();
    // The UFFD serve is spawned deep inside the body (it needs a snapshot of a
    // healthy VM first), but it is OWNED here, because the body can bail from
    // any op and skip its own teardown. Handing the handle back out through
    // this slot is what makes "kill the serve" run on the failure path too.
    let mut serve: Option<(tokio::process::Child, u32)> = None;
    let body = run_seed_body(
        seed,
        total_ops,
        &log_path,
        &mut rng,
        &mut child,
        pid,
        &vm_name,
        &host_dir,
        host_port,
        &snap_base,
        &mut nonces,
        &mut snapshots,
        &mut serve,
    )
    .await;

    // Cleanup runs on both paths. On failure the VM may still be up — kill it
    // so a failing seed doesn't leak a VM into the rest of the suite.
    if body.is_err() {
        common::kill_process(pid).await;
        let _ = child.wait().await;
    }
    // Clones FIRST, then the serve. A serve with live clones refuses to exit,
    // so killing it first can block the wait below on exactly the condition
    // reaping clears -- the same unbounded-wait-behind-a-held-resource shape
    // that made a failing seed look like an 18-minute hang. Killing the pager
    // out from under a clone that is still faulting is the other half of it.
    //
    // Reaping also has to precede deleting snapshots: a leaked clone still
    // holds the snapshot it restored from, and deleting underneath it is how a
    // "cleanup" turns into the next seed's mystery.
    let reaped = reap_leaked_clones().await;
    if let Some((mut serve_child, serve_pid)) = serve.take() {
        common::kill_process(serve_pid).await;
        if tokio::time::timeout(CLEANUP_OP_TIMEOUT, serve_child.wait())
            .await
            .is_err()
        {
            eprintln!(
                "FUZZ seed={} serve {} did not exit within {:?} of SIGTERM",
                seed, serve_pid, CLEANUP_OP_TIMEOUT
            );
        }
    }
    if reaped > 0 {
        eprintln!(
            "FUZZ seed={} reaped {} clone(s) a dropped op left behind",
            seed, reaped
        );
    }
    // Bounded, and loud when it expires. An unbounded delete here is how a
    // 5-second op failure turned into an 18-minute wedge: the baseline
    // snapshot cannot be deleted while a serve still holds it, so a leaked
    // serve made cleanup block forever and the whole run looked hung.
    for tag in &snapshots {
        match tokio::time::timeout(CLEANUP_OP_TIMEOUT, common::delete_snapshot(tag)).await {
            Ok(_) => {}
            Err(_) => eprintln!(
                "FUZZ seed={} snapshot {} could not be deleted within {:?} \
                 (something still holds it); leaving it and continuing",
                seed, tag, CLEANUP_OP_TIMEOUT
            ),
        }
    }
    let _ = std::fs::remove_dir_all(&scratch);

    body
}

/// Boot-wait, op loop, graceful shutdown, oracles. Split out so `run_seed`
/// can guarantee cleanup around any failure.
#[allow(clippy::too_many_arguments)]
async fn run_seed_body(
    seed: u64,
    total_ops: usize,
    log_path: &std::path::Path,
    rng: &mut SmallRng,
    child: &mut tokio::process::Child,
    pid: u32,
    vm_name: &str,
    host_dir: &std::path::Path,
    host_port: u16,
    snap_base: &str,
    nonces: &mut Vec<String>,
    snapshots: &mut Vec<String>,
    serve_slot: &mut Option<(tokio::process::Child, u32)>,
) -> Result<()> {
    // -- Boot: bounded wait for first-healthy -------------------------------
    let boot_start = Instant::now();
    common::poll_health(child, HEALTHY_TIMEOUT_SECS)
        .await
        .with_context(|| format!("seed {}: VM never became healthy", seed))?;
    println!(
        "FUZZ seed={} healthy in {:.1}s",
        seed,
        boot_start.elapsed().as_secs_f64()
    );

    // One baseline snapshot BEFORE the op loop, so CloneRestore has something
    // to restore from its first draw. Without it most CloneRestore ops fall
    // through as "no snapshot yet" (5 of 6 in the first run of this rung), and
    // a defect that appears roughly once in 400 restores needs every restore
    // the budget allows. Taken outside the loop, so it consumes no rng draw
    // and the schedule stays a pure function of the seed.
    let baseline_tag = format!("{}-base", snap_base);
    // Bounded by the same budget a SnapshotCreate op gets: unbounded, a stalled
    // snapshot would sit here until nextest's two-hour test timeout instead of
    // failing the seed at the documented budget (review finding on #837).
    tokio::time::timeout(
        SNAPSHOT_OP_TIMEOUT,
        common::create_snapshot_by_pid(pid, &baseline_tag),
    )
    .await
    .map_err(|_| {
        anyhow::anyhow!(
            "seed {}: baseline snapshot did not finish within {:?}",
            seed,
            SNAPSHOT_OP_TIMEOUT
        )
    })?
    .with_context(|| format!("seed {}: baseline snapshot for clone restores", seed))?;
    snapshots.push(baseline_tag.clone());

    // Restore through a UFFD memory server, not the file backend.
    //
    // This is the path the request benchmark actually uses (BACKEND=uffd is
    // its default) and the path both 2026-08-15 failures came from. An earlier
    // version of this rung restored with `--snapshot`, i.e. the FILE backend,
    // and 351 clean restores said nothing about the failing path at all.
    let (serve_child, serve_pid) = common::spawn_fcvm(&["snapshot", "serve", &baseline_tag])
        .await
        .with_context(|| format!("seed {}: starting UFFD serve", seed))?;
    // Hand it to the caller BEFORE the first thing that can fail, so no early
    // return can strand it.
    *serve_slot = Some((serve_child, serve_pid));
    common::poll_serve_ready(&baseline_tag, serve_pid, 60)
        .await
        .with_context(|| format!("seed {}: UFFD serve never became ready", seed))?;

    let ip = common::get_loopback_ip(pid).await?;
    let vm_id = {
        let vms = read_vm_state(pid).await?;
        ensure!(
            !vms.is_empty(),
            "no state for freshly-healthy VM pid {}",
            pid
        );
        vms[0].vm.vm_id.clone()
    };

    // Capture the VM's firecracker/pasta processes NOW (pid + starttime), so
    // the post-shutdown leak oracle checks these exact processes.
    let mut tracked = find_descendants(pid, "firecracker", "firecracker").await;
    tracked.extend(find_descendants(pid, "pasta", "pasta").await);
    ensure!(
        tracked.iter().any(|t| t.label == "firecracker"),
        "found no firecracker descendant of fcvm pid {} — leak oracle would be vacuous",
        pid
    );
    println!(
        "FUZZ seed={} tracking {:?}",
        seed,
        tracked
            .iter()
            .map(|t| format!("{}={}", t.label, t.pid))
            .collect::<Vec<_>>()
    );

    // -- Op loop ------------------------------------------------------------
    let (ending, kill_after) = ending_for(seed, total_ops);
    if let Ending::KillCompanion(companion) = ending {
        println!("FUZZ seed={seed} ends by killing {companion:?} after op {kill_after}");
    }
    for i in 1..=total_ops {
        if matches!(ending, Ending::KillCompanion(_)) && i > kill_after {
            break;
        }
        let mut op = sample_op(rng);
        // One uniform draw per op keeps rng consumption identical whatever
        // the op does with it (nonce, jitter ms, or nothing).
        let draw: u64 = rng.random();
        if op == Op::SnapshotCreate && snapshots.len() >= MAX_SNAPSHOTS_PER_SEED {
            // Deterministic downgrade: pure function of the schedule so far.
            op = Op::JitterSleep;
        }
        println!("FUZZ seed={} op={}/{} {:?}", seed, i, total_ops, op);
        let timeout = match op {
            Op::SnapshotCreate => SNAPSHOT_OP_TIMEOUT,
            Op::CloneRestore => CLONE_OP_TIMEOUT,
            _ => OP_TIMEOUT,
        };
        let t0 = Instant::now();
        let outcome = tokio::time::timeout(
            timeout,
            apply_op(
                op, draw, seed, i, pid, serve_pid, &ip, host_port, snap_base, nonces, snapshots,
            ),
        )
        .await;
        let took = t0.elapsed().as_secs_f64();
        match outcome {
            Err(_) => bail!(
                "op {}/{} {:?} neither completed nor errored within {:?}",
                i,
                total_ops,
                op,
                timeout
            ),
            Ok(Err(e)) => bail!(
                "op {}/{} {:?} failed after {:.2}s: {:#}",
                i,
                total_ops,
                op,
                took,
                e
            ),
            Ok(Ok(detail)) => println!(
                "FUZZ seed={} op={}/{} {:?} -> OK in {:.2}s ({})",
                seed, i, total_ops, op, took, detail
            ),
        }
    }

    // A companion death is checked while the schedule's state (the serve
    // included) is still up, as it would be at that point of a real run.
    if let Ending::KillCompanion(companion) = ending {
        kill_companion_and_check_attribution(seed, companion, child, pid, log_path).await?;
    }

    // The UFFD serve goes first: it is an fcvm process this seed started, and
    // the leak oracles below (correctly) refuse to see stray fcvm/firecracker
    // processes after shutdown. Killing it here also proves the clones that
    // used it are already gone — a serve with live clones refuses to exit.
    if let Some((mut serve_child, serve_pid)) = serve_slot.take() {
        common::kill_process(serve_pid).await;
        let _ = serve_child.wait().await;
    }

    match ending {
        // -- Graceful shutdown ----------------------------------------------
        Ending::Graceful => {
            println!("FUZZ seed={} shutting down (SIGTERM to {})", seed, pid);
            let term = tokio::process::Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .output()
                .await
                .context("sending SIGTERM")?;
            ensure!(term.status.success(), "kill -TERM {} failed", pid);
            match tokio::time::timeout(SHUTDOWN_TIMEOUT, child.wait()).await {
                Ok(Ok(status)) => println!("FUZZ seed={} fcvm exited: {:?}", seed, status),
                Ok(Err(e)) => bail!("waiting for fcvm exit: {}", e),
                Err(_) => bail!(
                    "fcvm (pid {}) did not exit within {:?} of SIGTERM",
                    pid,
                    SHUTDOWN_TIMEOUT
                ),
            }
        }
        // -- A companion died: fcvm already exited, checked above -------------
        Ending::KillCompanion(_) => {}
    }

    // -- Oracles ------------------------------------------------------------
    // 1) Every ExecNonce nonce appears exactly once in the mapped file.
    let nonce_path = host_dir.join("nonces.txt");
    let content = std::fs::read_to_string(&nonce_path).unwrap_or_default();
    for nonce in nonces.iter() {
        let count = content.lines().filter(|l| l.trim() == nonce).count();
        ensure!(
            count == 1,
            "nonce {} appears {} times in {} (expected exactly once); file:\n{}",
            nonce,
            count,
            nonce_path.display(),
            content
        );
    }
    println!(
        "FUZZ seed={} nonce oracle OK ({} nonces, each exactly once)",
        seed,
        nonces.len()
    );

    // 2) No leaked firecracker/pasta for this VM. Cleanup finishes with fcvm's
    //    exit; poll briefly (bounded) for reaping, then assert hard.
    let deadline = Instant::now() + Duration::from_secs(10);
    while tracked.iter().any(TrackedProc::alive) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    for t in &tracked {
        ensure!(
            !t.alive(),
            "{} (pid {}) leaked: still running after fcvm exit",
            t.label,
            t.pid
        );
    }
    // Belt-and-braces: nothing left on the whole host referencing this VM's
    // name or id (fcvm itself, stray helpers holding the runtime dir, ...).
    for needle in [vm_name, vm_id.as_str()] {
        let out = tokio::process::Command::new("pgrep")
            .args(["-af", needle])
            .output()
            .await
            .context("pgrep leak scan")?;
        // pgrep: 0 = matches (leak), 1 = no matches (clean), 2/3 = pgrep itself
        // broke — which must fail the oracle rather than pass as "no leak".
        ensure!(
            out.status.code() == Some(1),
            "leak scan for {:?} did not come back clean (pgrep exit {:?}):\n{}",
            needle,
            out.status.code(),
            String::from_utf8_lossy(&out.stdout)
        );
    }
    println!("FUZZ seed={} process-leak oracle OK", seed);

    // 3) State file removed.
    let leftover = state_files_for_vm(vm_name);
    ensure!(
        leftover.is_empty(),
        "state file(s) not removed after graceful shutdown: {:?}",
        leftover
    );
    let listed = read_vm_state(pid).await?;
    ensure!(
        listed.is_empty(),
        "fcvm ls still reports pid {} after shutdown",
        pid
    );
    println!("FUZZ seed={} state-file oracle OK", seed);

    Ok(())
}

// ---------------------------------------------------------------------------
// Entry point — always runs (defaults keep it ~2-3 min: 1 seed, 10 ops)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_fuzz_lifecycle_chaos() {
    let seeds_spec = std::env::var("FCVM_FUZZ_SEEDS").unwrap_or_else(|_| "1".to_string());
    let ops: usize = std::env::var("FCVM_FUZZ_OPS")
        .map(|v| {
            v.trim()
                .parse()
                .unwrap_or_else(|_| panic!("FCVM_FUZZ_OPS: bad count {:?}", v))
        })
        .unwrap_or(10);
    let seeds = parse_seeds(&seeds_spec);
    println!(
        "FUZZ run: {} seed(s) {:?}, {} ops each",
        seeds.len(),
        seeds,
        ops
    );

    for &seed in &seeds {
        println!("FUZZ ===== seed {} starting ({} ops) =====", seed, ops);
        let t0 = Instant::now();
        if let Err(e) = run_seed(seed, ops).await {
            panic!(
                "FUZZ seed {} FAILED after {:.1}s: {:#}\n\
                 Replay: make fuzz SEEDS={}, OPS={}\n\
                 (trailing comma = literal seed list; same seed reproduces the same \
                 op schedule — see the FUZZ trace above for the failing interleaving, \
                 then pin it as a failpoint case in test_lifecycle_interleave.rs)",
                seed,
                t0.elapsed().as_secs_f64(),
                e,
                seed,
                ops
            );
        }
        println!(
            "FUZZ ===== seed {} PASSED in {:.1}s =====",
            seed,
            t0.elapsed().as_secs_f64()
        );
    }
    println!("FUZZ all {} seed(s) passed", seeds.len());
}

// ---------------------------------------------------------------------------
// CloneGuard: mechanism-level, no VMs, milliseconds.
//
// Written against the unfixed tree first. With the Drop impl removed (or armed
// left false), `child.wait()` below never returns and the 5s timeout fails the
// test — which is exactly the property under test: the clone dies even when no
// cleanup code runs.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_dropped_clone_guard_kills_the_clone_it_guards() {
    use std::os::unix::process::ExitStatusExt;

    let mut child = common::test_child::spawn_sleep(300);
    let pid = child.id().expect("child pid");
    register_clone(pid);

    {
        let _guard = CloneGuard { pid, armed: true };
        // No cleanup here on purpose: this models the op future being dropped
        // mid-await, where nothing async gets to run.
    }

    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("guard did not kill the clone: still running 5s after drop")
        .expect("waiting for the killed clone");
    assert_eq!(
        status.signal(),
        Some(libc::SIGKILL),
        "clone exited, but not from the guard's SIGKILL: {:?}",
        status
    );
    assert!(
        !LIVE_CLONES.lock().unwrap().contains(&pid),
        "guard killed the clone but left it in the live-clone registry"
    );
}

#[tokio::test]
async fn a_disarmed_clone_guard_leaves_the_process_alone() {
    // The normal path waits for the child itself, then disarms. Signalling
    // after a reap could hit an unrelated process that inherited the number,
    // so disarm must actually suppress the kill.
    let mut child = common::test_child::spawn_sleep(5);
    let pid = child.id().expect("child pid");
    register_clone(pid);

    // ARMED, then disarmed: constructing it already-disarmed would pass even if
    // the body of `disarm` were deleted, which is a test that cannot fail.
    CloneGuard { pid, armed: true }.disarm();

    // Still alive: a disarmed guard must not have signalled it.
    let early = tokio::time::timeout(Duration::from_millis(300), child.wait()).await;
    assert!(
        early.is_err(),
        "disarmed guard killed the process anyway: {:?}",
        early
    );
    unregister_clone(pid);
}
