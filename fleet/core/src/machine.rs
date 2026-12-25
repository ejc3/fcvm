//! What each host is and how busy it is, for the page's machine panel (fleet/PROTOCOL.md,
//! "Machine reports"). Every agent sends a [`MachineReport`] every [`REPORT_EVERY_MS`] in a
//! health report whose `id` is [`REPORT_ID`]; an older coordinator ignores it, because the id
//! names no slot and the field is unknown to it. The coordinator keeps the latest report of
//! each connected host in a [`Board`] and sends `/live` pages a `machines` message.
//!
//! The board is a rebuildable cache: it is memory only, it is no part of the fleet's state
//! (it moves no version and is never stored), and a coordinator that restarts has it again
//! after each agent's next report.

use crate::state::State;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The `id` of the health report that carries a [`MachineReport`].
pub const REPORT_ID: &str = "machine";
/// How often an agent reports, and how often the coordinator sends pages what it holds.
pub const REPORT_EVERY_MS: u64 = 5_000;
/// A reading older than this is sent to no page.
pub const EXPIRE_MS: u64 = 20_000;

/// The longest string a report may carry; a longer one is left out.
const MAX_TEXT: usize = 80;
const MAX_CPUS: u32 = 4096;
const MAX_MEM_MIB: u64 = 64 << 20; // 64 TiB
const MAX_GPUS: u32 = 64;
const MAX_LOAD: f64 = 100_000.0;
const MAX_BYTES_PER_SEC: f64 = 1e12;

/// A host's facts, which do not change while it runs, and its latest reading. Every field is
/// left out when the agent could not read it: nothing is guessed.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MachineReport {
    /// The EC2 instance type; absent off EC2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_total_mib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    /// GPUs the host runs on, and the first one's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpus: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_name: Option<String>,
    /// The host kernel's release (`/proc/sys/kernel/osrelease`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel: Option<String>,
    /// CPU busy over the last interval, 0 to 100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_pct: Option<f64>,
    /// `MemTotal` less `MemAvailable`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_used_mib: Option<u64>,
    /// The 1-minute load average.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load1: Option<f64>,
    /// Bytes a second on the default interface over the last interval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_rx_bps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_tx_bps: Option<f64>,
}

/// Whether `s` has an IPv4 address in it: four dot-separated numbers of up to 255.
fn has_ipv4(s: &str) -> bool {
    s.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .any(|run| {
            let parts: Vec<&str> = run.split('.').collect();
            parts.windows(4).any(|w| {
                w.iter()
                    .all(|p| !p.is_empty() && p.len() <= 3 && p.parse::<u8>().is_ok())
            })
        })
}

/// Whether `s` has something shaped like an EC2 id (`i-` and at least eight hex digits).
fn has_instance_id(s: &str) -> bool {
    s.match_indices("i-")
        .any(|(i, _)| s[i + 2..].bytes().take_while(u8::is_ascii_hexdigit).count() >= 8)
}

/// A string as a viewer may see it, or none: short, plain ASCII, and naming no host, no
/// address and no instance. A colon is not allowed, which keeps IPv6 addresses out.
fn text(s: &Option<String>, host: &str) -> Option<String> {
    let t = s.as_deref()?.trim();
    let plain = t
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b" ._()+@-/".contains(&b));
    let names_host = !host.is_empty() && t.to_lowercase().contains(&host.to_lowercase());
    (!t.is_empty()
        && t.len() <= MAX_TEXT
        && plain
        && !names_host
        && !has_ipv4(t)
        && !has_instance_id(t))
    .then(|| t.to_string())
}

/// `v` when it is a finite number from 0 to `max`.
fn number(v: Option<f64>, max: f64) -> Option<f64> {
    v.filter(|v| v.is_finite() && *v >= 0.0 && *v <= max)
}

/// The report as it may be published: every value checked and bounded, what fails left out.
pub fn clean(r: &MachineReport, host: &str) -> MachineReport {
    let mem_total_mib = r.mem_total_mib.filter(|m| (1..=MAX_MEM_MIB).contains(m));
    MachineReport {
        instance_type: text(&r.instance_type, host).filter(|t| {
            t.len() <= 32
                && t.contains('.')
                && t.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".-".contains(&b))
        }),
        cpu_model: text(&r.cpu_model, host),
        cpus: r.cpus.filter(|c| (1..=MAX_CPUS).contains(c)),
        mem_total_mib,
        arch: text(&r.arch, host).filter(|a| a.len() <= 16),
        gpus: r.gpus.filter(|g| *g <= MAX_GPUS),
        gpu_name: text(&r.gpu_name, host),
        kernel: text(&r.kernel, host),
        cpu_pct: number(r.cpu_pct, 100.0),
        mem_used_mib: r
            .mem_used_mib
            .filter(|u| mem_total_mib.is_some_and(|t| *u <= t)),
        load1: number(r.load1, MAX_LOAD),
        net_rx_bps: number(r.net_rx_bps, MAX_BYTES_PER_SEC),
        net_tx_bps: number(r.net_tx_bps, MAX_BYTES_PER_SEC),
    }
}

/// One mode's share of a host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModeVms {
    /// `wall`, `phones`, `windows`, `minecraft`, `potato`, `pages` or `starts`.
    pub mode: String,
    /// The mode's running VMs on the host, when the fleet's state says; absent for pages and
    /// Starts mode, whose VMs the state does not count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vms: Option<u32>,
}

/// What the fleet's state says of one host: which modes are on it and how busy its GPUs are.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Placed {
    pub modes: Vec<ModeVms>,
    /// The use of the host's GPUs that reported, summed: a GPU's share is 0 to 100.
    pub gpu_sum: Option<f64>,
}

/// Every host's [`Placed`], by host name, at coordinator time `now`.
pub fn placement(state: &State, now: u64) -> BTreeMap<String, Placed> {
    let f = &state.fleet;
    let mut out: BTreeMap<String, Placed> = BTreeMap::new();
    let mut add = |host: &str, mode: &str, vms: Option<u32>| {
        out.entry(host.to_string())
            .or_default()
            .modes
            .push(ModeVms {
                mode: mode.to_string(),
                vms,
            });
    };
    let running = |slots: &BTreeMap<u32, crate::state::Slot>, host: &str| {
        let on = slots.values().filter(|s| s.host.as_deref() == Some(host));
        let (mut all, mut up) = (0u32, 0u32);
        for s in on {
            all += 1;
            up += u32::from(s.observed.phase == "running");
        }
        (all > 0).then_some(up)
    };
    for (name, h) in &f.hosts {
        let wall = running(&f.slots, name);
        if wall.is_some() || h.capacity > 0 {
            add(name, "wall", Some(wall.unwrap_or(0)));
        }
        for (mode, slots) in [
            ("phones", &f.phones),
            ("windows", &f.windows),
            ("minecraft", &f.minecraft),
        ] {
            if let Some(n) = running(slots, name) {
                add(name, mode, Some(n));
            }
        }
        if f.potato.host.as_deref() == Some(name.as_str()) {
            add(name, "potato", Some(f.potato.players.len() as u32));
        }
    }
    // Every host that serves the Starts board: a page may be served by any of them, and names
    // the one it is served by (the `key` of its entry in `starts.hosts`).
    if let Some(v) = crate::view::starts_view(state) {
        for h in &v.hosts {
            add(&h.host, "starts", None);
        }
    }
    for name in f.renders.hosts.keys() {
        add(name, "pages", None);
    }
    // Each host's GPUs' use, from the renderers' and phones' health reports of the last
    // EXPIRE_MS: one value for a GPU, however many slots it has, summed. `Board::hosts`
    // divides by the GPUs a page is shown, so one with no report counts as idle.
    let mut used: BTreeMap<&str, BTreeMap<&str, (f64, u32)>> = BTreeMap::new();
    for s in f.slots.values().chain(f.phones.values()) {
        let (Some(host), Some(gpu), Some(stats)) = (
            s.host.as_deref(),
            s.gpu.as_ref(),
            s.observed.gpu_stats.as_ref(),
        ) else {
            continue;
        };
        let fresh = stats
            .get("at")
            .and_then(|v| v.as_u64())
            .is_some_and(|at| now.saturating_sub(at) <= EXPIRE_MS);
        if let Some(pct) = number(stats.get("util_pct").and_then(|v| v.as_f64()), 100.0) {
            if fresh {
                let e = used.entry(host).or_default();
                let e = e.entry(gpu.sbdf.as_str()).or_default();
                e.0 += pct;
                e.1 += 1;
            }
        }
    }
    for (host, gpus) in used {
        if let Some(p) = out.get_mut(host) {
            p.gpu_sum = Some(gpus.values().map(|(sum, n)| sum / f64::from(*n)).sum());
        }
    }
    out
}

/// A reading as a page gets it: what changes, with when the coordinator received it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MachineReading {
    pub at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_used_mib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load1: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_rx_bps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_tx_bps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_pct: Option<f64>,
}

/// One host in a `machines` message. `key` is [`crate::minecraft::host_key`] of its name,
/// which names no machine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MachineHost {
    pub key: String,
    pub modes: Vec<ModeVms>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_total_mib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpus: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel: Option<String>,
    /// Absent once the host's last report is older than [`EXPIRE_MS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reading: Option<MachineReading>,
}

#[derive(Debug, Clone, Default)]
struct Entry {
    /// The host's current agent connection: only it reports, and its close forgets the host.
    conn: u64,
    /// The latest report, cleaned, and when it came.
    last: Option<(MachineReport, u64)>,
}

/// The latest report of each connected host, by host name.
#[derive(Debug, Clone, Default)]
pub struct Board {
    hosts: BTreeMap<String, Entry>,
    /// The last report of each host whose connection closed lately, for when it comes back.
    gone: BTreeMap<String, (MachineReport, u64)>,
}

impl Board {
    /// The coordinator accepted connection `conn`'s hello for `host`.
    pub fn claim(&mut self, host: &str, conn: u64, now: u64) {
        // A connection that replaces another takes over its report. A host whose connection
        // closed first is off the page until this hello: its last report comes back with it,
        // unless it is older than a reading lasts.
        let gone = self
            .gone
            .remove(host)
            .filter(|(_, at)| now.saturating_sub(*at) <= EXPIRE_MS);
        let last = self.hosts.remove(host).and_then(|e| e.last).or(gone);
        self.hosts.insert(host.to_string(), Entry { conn, last });
    }

    /// A report over connection `conn`, received at `now`. Dropped unless `conn` is the
    /// host's current connection.
    pub fn publish(&mut self, host: &str, conn: u64, report: &MachineReport, now: u64) -> bool {
        match self.hosts.get_mut(host).filter(|e| e.conn == conn) {
            Some(e) => {
                e.last = Some((clean(report, host), now));
                true
            }
            None => false,
        }
    }

    /// Connection `conn` closed.
    pub fn forget(&mut self, host: &str, conn: u64) {
        if self.hosts.get(host).is_some_and(|e| e.conn == conn) {
            if let Some(last) = self.hosts.remove(host).and_then(|e| e.last) {
                let now = last.1;
                self.gone.retain(|_, (_, at)| *at + EXPIRE_MS >= now);
                self.gone.insert(host.to_string(), last);
            }
        }
    }

    /// The hosts a page is told of at `now`: those that have reported (an agent built before
    /// the report has none, and is left out), in key order.
    pub fn hosts(&self, placed: &BTreeMap<String, Placed>, now: u64) -> Vec<MachineHost> {
        let mut out: Vec<MachineHost> = self
            .hosts
            .iter()
            .filter_map(|(name, e)| {
                let (r, at) = e.last.as_ref()?;
                let p = placed.get(name).cloned().unwrap_or_default();
                let reading = (now.saturating_sub(*at) <= EXPIRE_MS).then_some(MachineReading {
                    at: *at,
                    cpu_pct: r.cpu_pct,
                    mem_used_mib: r.mem_used_mib,
                    load1: r.load1,
                    net_rx_bps: r.net_rx_bps,
                    net_tx_bps: r.net_tx_bps,
                    gpu_pct: p
                        .gpu_sum
                        .zip(r.gpus.filter(|n| *n > 0))
                        .map(|(sum, n)| (sum / f64::from(n)).round().min(100.0)),
                });
                Some(MachineHost {
                    key: crate::minecraft::host_key(name),
                    modes: p.modes,
                    instance_type: r.instance_type.clone(),
                    cpu_model: r.cpu_model.clone(),
                    cpus: r.cpus,
                    mem_total_mib: r.mem_total_mib,
                    arch: r.arch.clone(),
                    gpus: r.gpus,
                    gpu_name: r.gpu_name.clone(),
                    kernel: r.kernel.clone(),
                    reading,
                })
            })
            .collect();
        out.sort_by(|a, b| a.key.cmp(&b.key));
        out
    }
}
