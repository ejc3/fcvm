//! Host-side evidence for a VM that stops making progress (#2476).
//!
//! `arm` starts a task that does nothing until `after` has passed. If the caller is still
//! waiting by then, it writes one report to `/tmp/fcvm-test-logs` (which CI uploads), and a
//! second one `after` later. Each report covers a 3 s window:
//!
//! - every thread of each VMM under the fcvm process: user, system and guest ticks, and its
//!   most frequent kernel stacks from `/proc/<tid>/stack`;
//! - tracefs histograms on a private trace instance: KVM exits by exception class, guest
//!   faults by IPA, timer emulation, trapped (by ESR) and forwarded system registers, nested ERETs
//!   and injected exceptions, MMIO and vGIC injections, all restricted to the VMM's
//!   threads, and the host's MMU notifier invalidations of any VM by task;
//! - the host's `/proc/vmstat` deltas for reclaim, compaction and migration, its load and
//!   pressure;
//! - the guest's own view through `fcvm exec --vm`: load, CPU split, memory and its busiest
//!   threads.
//!
//! A part that cannot be collected says why in the report rather than being left out.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(3);
const STACK_SAMPLE_EVERY: Duration = Duration::from_millis(50);
const LOG_DIR: &str = "/tmp/fcvm-test-logs";

/// Each histogram: the event under `events/kvm`, its keys, and whether it runs in the
/// context of the VMM's vCPU threads (and so is filtered to them).
const HISTOGRAMS: &[(&str, &str, bool)] = &[
    ("kvm_exit", "common_pid,esr_ec,ret", true),
    ("kvm_guest_fault", "ipa.hex", true),
    (
        "kvm_timer_emulate",
        "common_pid,timer_idx,should_fire",
        true,
    ),
    ("kvm_handle_sys_reg", "hsr.hex", true),
    ("kvm_forward_sysreg_trap", "sysreg,is_read", true),
    ("kvm_inject_nested_exception", "common_pid,type", true),
    ("kvm_nested_eret", "common_pid", true),
    ("kvm_wfx_arm64", "common_pid,is_wfe", true),
    ("kvm_mmio", "gpa.hex", true),
    ("kvm_userspace_exit", "common_pid,reason", true),
    ("vgic_update_irq_pending", "irq,level", true),
    ("kvm_unmap_hva_range", "common_pid.execname", false),
    ("kvm_unmap_hva_range", "common_stacktrace", false),
];

/// Disarms on drop.
pub struct StallProbe {
    task: tokio::task::JoinHandle<()>,
}

impl Drop for StallProbe {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Report on the VMMs under `fcvm_pid` if the caller still holds the probe after `after`,
/// and again after `2 * after`.
pub fn arm(label: &str, fcvm_pid: u32, after: Duration) -> StallProbe {
    let label = label.to_string();
    let task = tokio::spawn(async move {
        for round in 1..=2u32 {
            tokio::time::sleep(after).await;
            let elapsed = after * round;
            let label = label.clone();
            let written =
                tokio::task::spawn_blocking(move || write_report(&label, fcvm_pid, elapsed)).await;
            match written {
                Ok(Ok(path)) => println!(
                    "   stall probe: still waiting after {}s; host evidence in {}",
                    elapsed.as_secs(),
                    path.display()
                ),
                Ok(Err(e)) => println!("   stall probe: could not write a report: {e:#}"),
                Err(e) => println!("   stall probe: collector task failed: {e}"),
            }
        }
    });
    StallProbe { task }
}

fn write_report(label: &str, fcvm_pid: u32, elapsed: Duration) -> anyhow::Result<PathBuf> {
    std::fs::create_dir_all(LOG_DIR)?;
    let path = Path::new(LOG_DIR).join(format!("{label}-stall-{}s.log", elapsed.as_secs()));
    let report = collect(fcvm_pid, elapsed);
    std::fs::write(&path, report)?;
    Ok(path)
}

fn collect(fcvm_pid: u32, elapsed: Duration) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "stall probe for fcvm pid {fcvm_pid}, {}s after arming",
        elapsed.as_secs()
    );
    if !nix::unistd::geteuid().is_root() {
        let _ = writeln!(out, "not root: tracefs, /proc/<tid>/stack and exec skipped");
    }

    let descendants = descendants(fcvm_pid);
    let vmms: Vec<u32> = descendants
        .iter()
        .filter(|(_, comm)| comm.starts_with("firecracker") || comm.starts_with("cloud-hyperv"))
        .map(|(pid, _)| *pid)
        .collect();
    let _ = writeln!(out, "descendants: {descendants:?}");
    let _ = writeln!(out, "vmm pids: {vmms:?}");
    // (pid, tid): a thread's own counters are under /proc/<pid>/task/<tid>; /proc/<tid>/stat
    // reports the whole thread group.
    let tasks: Vec<(u32, u32)> = vmms
        .iter()
        .flat_map(|p| threads(*p).into_iter().map(move |t| (*p, t)))
        .collect();
    let tids: Vec<u32> = tasks.iter().map(|(_, t)| *t).collect();

    let vmstat_before = vmstat();
    let ticks_before: HashMap<u32, ThreadTicks> = tasks
        .iter()
        .filter_map(|(p, t)| thread_ticks(*p, *t).map(|x| (*t, x)))
        .collect();
    let instance = TraceInstance::start(fcvm_pid, &tids);
    let mut stacks: HashMap<u32, BTreeMap<String, u32>> = HashMap::new();
    let started = Instant::now();
    while started.elapsed() < WINDOW {
        for (pid, tid) in &tasks {
            if let Ok(s) = std::fs::read_to_string(format!("/proc/{pid}/task/{tid}/stack")) {
                let s = if s.trim().is_empty() {
                    "(empty: running in guest or user mode)".to_string()
                } else {
                    s.lines()
                        // "[<0>] do_epoll_wait+0x3fc/0x648"
                        .map(|l| l.split_once("] ").map_or(l, |(_, frame)| frame))
                        .collect::<Vec<_>>()
                        .join(" <- ")
                };
                *stacks.entry(*tid).or_default().entry(s).or_default() += 1;
            }
        }
        std::thread::sleep(STACK_SAMPLE_EVERY);
    }
    let window = started.elapsed();
    let histograms = instance.finish();
    let vmstat_after = vmstat();

    let _ = writeln!(
        out,
        "\n== VMM threads over {:.1}s (ticks of 10 ms: user, system, guest)",
        window.as_secs_f64()
    );
    for (pid, tid) in &tasks {
        let Some(before) = ticks_before.get(tid) else {
            continue;
        };
        let Some(after) = thread_ticks(*pid, *tid) else {
            continue;
        };
        let _ = writeln!(
            out,
            "{tid} {:<16} state={} user={} system={} guest={} wchan={}",
            after.comm,
            after.state,
            after.utime.saturating_sub(before.utime),
            after.stime.saturating_sub(before.stime),
            after.guest.saturating_sub(before.guest),
            std::fs::read_to_string(format!("/proc/{pid}/task/{tid}/wchan")).unwrap_or_default()
        );
        if let Some(s) = stacks.get(tid) {
            let mut v: Vec<_> = s.iter().collect();
            v.sort_by(|a, b| b.1.cmp(a.1));
            for (stack, n) in v.into_iter().take(3) {
                let _ = writeln!(out, "    {n:>3}x {stack}");
            }
        }
    }

    let _ = writeln!(out, "\n== tracefs histograms over the same window");
    out.push_str(&histograms);

    let _ = writeln!(
        out,
        "\n== host vmstat deltas (reclaim, compaction, migration)"
    );
    for (k, after) in &vmstat_after {
        let interesting = [
            "pgmigrate",
            "compact",
            "thp_",
            "pgscan",
            "pgsteal",
            "kswapd",
            "numa_",
            "pgfault",
            "pgmajfault",
        ]
        .iter()
        .any(|p| k.starts_with(p));
        let delta = after.saturating_sub(*vmstat_before.get(k).unwrap_or(after));
        if interesting && delta > 0 {
            let _ = writeln!(out, "{k} {delta}");
        }
    }
    for f in [
        "/proc/loadavg",
        "/proc/pressure/cpu",
        "/proc/pressure/memory",
        "/proc/pressure/io",
    ] {
        let _ = writeln!(
            out,
            "{f}: {}",
            std::fs::read_to_string(f)
                .unwrap_or_else(|e| e.to_string())
                .trim()
        );
    }

    let _ = writeln!(out, "\n== the guest's view (fcvm exec --vm)");
    out.push_str(&guest_view(fcvm_pid));
    out
}

struct ThreadTicks {
    comm: String,
    state: String,
    utime: u64,
    stime: u64,
    guest: u64,
}

fn thread_ticks(pid: u32, tid: u32) -> Option<ThreadTicks> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/task/{tid}/stat")).ok()?;
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    let comm = stat[open + 1..close].to_string();
    // Fields after the comm start at field 3 (state); utime is 14, stime 15, guest_time 43.
    let f: Vec<&str> = stat[close + 2..].split_whitespace().collect();
    Some(ThreadTicks {
        comm,
        state: f.first()?.to_string(),
        utime: f.get(11)?.parse().ok()?,
        stime: f.get(12)?.parse().ok()?,
        guest: f.get(40)?.parse().ok()?,
    })
}

fn threads(pid: u32) -> Vec<u32> {
    std::fs::read_dir(format!("/proc/{pid}/task"))
        .map(|d| {
            d.filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Every process under `root`, with its comm.
fn descendants(root: u32) -> Vec<(u32, String)> {
    let mut parent_of: Vec<(u32, u32, String)> = Vec::new();
    if let Ok(dir) = std::fs::read_dir("/proc") {
        for e in dir.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                continue;
            };
            let (Some(open), Some(close)) = (stat.find('('), stat.rfind(')')) else {
                continue;
            };
            let ppid = stat[close + 2..]
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            parent_of.push((pid, ppid, stat[open + 1..close].to_string()));
        }
    }
    let mut found = vec![root];
    let mut out = Vec::new();
    let mut i = 0;
    while i < found.len() {
        let p = found[i];
        for (pid, ppid, comm) in &parent_of {
            if *ppid == p && !found.contains(pid) {
                found.push(*pid);
                out.push((*pid, comm.clone()));
            }
        }
        i += 1;
    }
    out
}

fn vmstat() -> BTreeMap<String, u64> {
    std::fs::read_to_string("/proc/vmstat")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let (k, v) = l.split_once(' ')?;
            Some((k.to_string(), v.trim().parse().ok()?))
        })
        .collect()
}

/// A private tracefs instance holding the histogram triggers for one window, so nothing
/// another test has enabled on the global buffer is touched.
struct TraceInstance {
    dir: Option<PathBuf>,
    triggers: Vec<(PathBuf, String)>,
    notes: String,
}

impl TraceInstance {
    fn start(fcvm_pid: u32, tids: &[u32]) -> Self {
        let mut me = TraceInstance {
            dir: None,
            triggers: Vec::new(),
            notes: String::new(),
        };
        let Some(root) = ["/sys/kernel/tracing", "/sys/kernel/debug/tracing"]
            .iter()
            .map(PathBuf::from)
            .find(|p| p.join("instances").is_dir())
        else {
            me.notes
                .push_str("no tracefs with instances: histograms skipped\n");
            return me;
        };
        if tids.is_empty() {
            me.notes.push_str("no VMM threads: histograms skipped\n");
            return me;
        }
        let dir = root
            .join("instances")
            .join(format!("fcvm-stall-{fcvm_pid}-{}", std::process::id()));
        if let Err(e) = std::fs::create_dir(&dir) {
            let _ = writeln!(
                me.notes,
                "creating {}: {e}: histograms skipped",
                dir.display()
            );
            return me;
        }
        let filter = tids
            .iter()
            .map(|t| format!("common_pid == {t}"))
            .collect::<Vec<_>>()
            .join(" || ");
        for (event, keys, vcpu_context) in HISTOGRAMS {
            let file = dir.join("events/kvm").join(event).join("trigger");
            let mut spec =
                format!("hist:keys={keys}:vals=hitcount:sort=hitcount.descending:size=8192");
            if *vcpu_context {
                let _ = write!(spec, " if {filter}");
            }
            match std::fs::write(&file, &spec) {
                Ok(()) => me.triggers.push((file, spec)),
                Err(e) => {
                    let _ = writeln!(me.notes, "{event} [{keys}]: trigger refused: {e}");
                }
            }
        }
        me.dir = Some(dir);
        me
    }

    /// Read every histogram, then remove the triggers and the instance.
    fn finish(mut self) -> String {
        let mut out = std::mem::take(&mut self.notes);
        for (file, spec) in &self.triggers {
            let hist = file.with_file_name("hist");
            let text = std::fs::read_to_string(&hist).unwrap_or_else(|e| format!("reading: {e}\n"));
            let event = file
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("?");
            let keys = spec.split(':').nth(1).unwrap_or("");
            let _ = writeln!(out, "-- {event} [{keys}]");
            // The histogram lists its entries sorted by hits; keep the largest 25 and the totals.
            let mut entries = 0;
            for line in text
                .lines()
                .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
            {
                let is_total = line.starts_with("Totals:")
                    || line.trim_start().starts_with("Hits:")
                    || line.trim_start().starts_with("Entries:")
                    || line.trim_start().starts_with("Dropped:");
                if is_total || entries < 25 {
                    let _ = writeln!(
                        out,
                        "{}",
                        line.split_whitespace().collect::<Vec<_>>().join(" ")
                    );
                }
                if !is_total && line.starts_with('{') {
                    entries += 1;
                }
            }
        }
        self.cleanup();
        out
    }

    fn cleanup(&mut self) {
        for (file, spec) in self.triggers.drain(..) {
            let _ = std::fs::write(&file, format!("!{spec}"));
        }
        if let Some(dir) = self.dir.take() {
            let _ = std::fs::remove_dir(&dir);
        }
    }
}

impl Drop for TraceInstance {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// The guest's load, CPU split over 3 s, memory and busiest threads, through `fcvm exec`.
/// A guest that cannot answer within 30 s is reported as such.
fn guest_view(fcvm_pid: u32) -> String {
    let fcvm = match super::find_fcvm_binary() {
        Ok(p) => p,
        Err(e) => return format!("no fcvm binary: {e:#}\n"),
    };
    let script = "cat /proc/loadavg; head -1 /proc/stat; sleep 3; head -1 /proc/stat; \
                  grep -E '^(MemFree|MemAvailable|Dirty|Writeback):' /proc/meminfo; \
                  cat /proc/pressure/memory /proc/pressure/io 2>/dev/null; \
                  ps -eLo stat,pcpu,comm,wchan:32 --sort=-pcpu | head -25";
    let out = std::process::Command::new("timeout")
        .args([
            "30",
            &fcvm.to_string_lossy(),
            "exec",
            "--pid",
            &fcvm_pid.to_string(),
            "--vm",
            "--",
            "sh",
            "-c",
            script,
        ])
        .output();
    match out {
        Ok(o) => format!(
            "exit {:?}\n{}{}",
            o.status.code(),
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
                .lines()
                .filter(|l| !l.contains(" INFO ") && !l.contains(" DEBUG "))
                .map(|l| format!("{l}\n"))
                .collect::<String>()
        ),
        Err(e) => format!("running fcvm exec: {e}\n"),
    }
}
