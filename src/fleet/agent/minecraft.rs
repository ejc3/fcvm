//! Minecraft mode (`--minecraft N`): N Pumpkin servers on a host, each an fcvm VM of the
//! `fleet/minecraft` image, restored from one gold snapshot of a server with its world loaded and
//! its bots joined (docs/fleet/minecraft.md). On a host with an IPv6 prefix each server runs in
//! routed mode at its own address; without one it runs in rootless mode, and its tile's port is
//! published on the host.
//!
//! The gold flow runs once per gold key when the agent starts, unless that snapshot is already
//! there: boot `mc-gold`, wait until its tile's `/health` is ready and the tick rate has read 20
//! for `steady` polls in a row, record how many times its bots had joined, and
//! `fcvm snapshot create --stop`. A server is `fcvm snapshot run` of that snapshot; it is up once
//! its bots have joined again (a restore retires the snapshot's sockets, so they rejoin) and
//! received a chunk.
//!
//! A fork (`AssignMinecraft::fork`) copies another server of this host while it runs: `fcvm
//! snapshot create` of the source's VM (which keeps running), the target's own VM stopped, and
//! the copy restored at the target's address. The snapshot is then the base of the next one of
//! either server, so it stays until neither needs it ([`ForkSnapshot`]).
//!
//! One task per server ([`supervise`]) alone starts, watches and stops its VM. Every VM child is
//! armed with `PR_SET_PDEATHSIG` ([`Vm::spawn_args`]), so a dead agent leaves no VM behind.

use super::slot::AgentCfg;
use super::vm::Vm;
use anyhow::{bail, Context, Result};
use fleet_core::protocol::{
    AgentMsg, AssignMinecraft, AssignSlot, ForkFrom, SharedScene, SlotReport,
};
use std::collections::{BTreeMap, HashMap};
use std::net::{Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch, Semaphore};
use tokio::task::JoinHandle;

/// The gold VM's name.
pub const GOLD_VM: &str = "mc-gold";
/// mctile's plain HTTP port in the VM (its `PORT`): the agent's `/health` and `/scene`.
pub const VIEW_PORT: u16 = 8080;
/// The tick rate a server must hold.
pub const HOLD_TPS: f64 = 19.5;
/// Bumped when the gold flow changes what the snapshot holds. 2: a gold made by an fc-agent
/// that keeps the guest's IPv4-mapped loopback connections across a restore, which is what
/// lets a restored tile count as up while its bots stay connected ([`Health::up`]).
pub const GOLD_FLOW: &str = "mc-gold-2";

#[derive(Debug, Clone)]
pub struct MinecraftCfg {
    pub count: u32,
    pub image: String,
    /// The image's id (`podman image inspect`), part of the gold key.
    pub image_id: String,
    /// The servers' name and version for the page (the image's labels).
    pub server: Option<String>,
    pub mem_mib: u32,
    pub cpus: u32,
    /// Bots in each tile (the image's `MCTILE_BOTS`).
    pub bots: u32,
    pub snapshot_dir: PathBuf,
    /// The certificate directory, when the agent has a certificate (`--tls-secret`).
    pub tls_dir: Option<PathBuf>,
    /// Whether every server publishes its view socket's TLS port (443 in the VM) on the host's
    /// IPv4 address: the agent has a certificate and `--tls-publish-base`. The gold VM then
    /// publishes guest port 443 too, because a restore from memory can move a published port
    /// but cannot add one (`fcvm snapshot run --publish`).
    pub publish_tls: bool,
    pub gold_deadline: Duration,
    /// A restore (or fork) to its bots' first chunk.
    pub ready_deadline: Duration,
    pub snapshot_deadline: Duration,
    pub poll: Duration,
    /// How long one `/health` attempt of a restore's wait may wait for its answer
    /// ([`UP_PROBE_TIMEOUT`]; a test sets it far above its own bound).
    pub up_attempt: Duration,
    /// Polls in a row the gold server must be ready at 20 ticks a second.
    pub steady: u32,
    /// The most restores (and forks) this host runs at once ([`restores_at_once`]).
    pub restores: usize,
    /// Whether the servers run in rootless mode: the host has no IPv6 prefix.
    pub rootless: bool,
    /// The tag of a gold snapshot made before (`--minecraft-snapshot`). The agent then makes
    /// none, and the image and the VM shape above are the snapshot's own.
    pub snapshot: Option<String>,
}

/// How many of a host's servers restore at once: one for every eight of its CPUs, and at least
/// four. The servers of a host all restore together once its gold snapshot is made, on a reset
/// of all, and 30 minutes after they last did (`fleet_core::minecraft::AUTO_RESET_MS`), beside
/// GPU slots that are drawing by then. A server waiting for its turn keeps its old VM.
pub fn restores_at_once(cpus: usize) -> usize {
    (cpus / 8).max(4)
}

impl MinecraftCfg {
    /// The gold snapshot's key: what it holds and the VM shape every clone inherits.
    pub fn gold_key(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        for part in [
            GOLD_FLOW,
            &self.image_id,
            &self.mem_mib.to_string(),
            &self.cpus.to_string(),
            &self.bots.to_string(),
            if self.tls_dir.is_some() {
                "tls"
            } else {
                "plain"
            },
            if self.publish_tls {
                "publish-443"
            } else {
                "unpublished"
            },
        ] {
            h.update(part.as_bytes());
            h.update([0]);
        }
        // A rootless gold publishes the tile's port, which its restores move. A routed gold does
        // not, and its key stays what it was before there was a rootless mode.
        if self.rootless {
            h.update(b"rootless");
            h.update([0]);
        }
        hex::encode(&h.finalize()[..6])
    }

    pub fn gold_tag(&self) -> String {
        match &self.snapshot {
            Some(tag) => tag.clone(),
            None => format!("mc-gold-{}", self.gold_key()),
        }
    }
}

/// Where a server lives on the host, by its index.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Place {
    /// Its routed address, or `None` when its VM runs in rootless mode.
    pub ipv6: Option<Ipv6Addr>,
    /// Where the agent reaches its tile's plain HTTP: the routed address, or in rootless mode the
    /// host port the tile is published on.
    pub http: SocketAddr,
    /// The host port its view socket's TLS (443 in the VM) listens on at the publish address
    /// (`--tls-publish-base` plus its offset in Minecraft's range of
    /// `fleet/published-ports.json` plus its index): the backend of its IPv4 path, for viewers
    /// with no IPv6. Viewers reach it only through the host's front on 443 (`sni.rs`); the
    /// range is not published, so a host runs as many servers as the range holds.
    pub tls_port: Option<u16>,
}

impl Place {
    pub fn routed(addr: Ipv6Addr, tls_port: Option<u16>) -> Place {
        Place {
            ipv6: Some(addr),
            http: SocketAddr::new(addr.into(), VIEW_PORT),
            tls_port,
        }
    }

    /// A server in rootless mode, its tile's plain HTTP published on the host at `http`'s port.
    pub fn rootless(http: SocketAddr, tls_port: Option<u16>) -> Place {
        Place {
            ipv6: None,
            http,
            tls_port,
        }
    }

    /// The view socket of server `id` as a browser opens it. A routed server is reached at its
    /// own address, on 443 by name. A rootless one is reached on the port the host publishes.
    fn frame_url(&self, id: &str, zone: Option<&str>, frame_host: &str) -> String {
        match zone {
            Some(zone) => match self.tls_port.filter(|_| self.ipv6.is_none()) {
                Some(p) => format!("wss://{id}.{zone}:{p}/view"),
                None => format!("wss://{id}.{zone}/view"),
            },
            None if self.ipv6.is_none() => {
                format!(
                    "ws://{}:{}/view",
                    super::bracket(frame_host),
                    self.http.port()
                )
            }
            None => format!("ws://{}/view", self.http),
        }
    }

    /// What a server reports of its IPv4 path: the host's one public address and this server's
    /// TLS listener port, which the front records as the route for the server's id and reports
    /// as 443. The coordinator names it `<label>-v4` and the page falls back to it when the
    /// viewer has no IPv6 (fleet/web/core/net.ts). Neither without both.
    pub fn v4_path(&self, public_ipv4: Option<&str>) -> (Option<String>, Option<u16>) {
        match (public_ipv4, self.tls_port) {
            (Some(ip), Some(port)) => (Some(ip.to_string()), Some(port)),
            _ => (None, None),
        }
    }
}

fn s(a: &[&str]) -> Vec<String> {
    a.iter().map(|x| x.to_string()).collect()
}

/// The arguments that put a server's VM at its place: its routed address, or its tile's port
/// published at `publish_ip`.
fn network_args(prefix: &str, place: &Place, publish_ip: &str) -> Vec<String> {
    match place.ipv6 {
        Some(a) => s(&["--ipv6-prefix", prefix, "--ipv6-address", &a.to_string()]),
        None => s(&[
            "--publish",
            &super::vm::publish_mapping(publish_ip, place.http.port(), VIEW_PORT),
        ]),
    }
}

/// `fcvm podman run` of the gold server.
pub fn gold_argv(cfg: &MinecraftCfg, prefix: &str, place: &Place) -> Vec<String> {
    let mode = if place.ipv6.is_some() {
        "routed"
    } else {
        "rootless"
    };
    let mut a = s(&["podman", "run", "--name", GOLD_VM, "--network", mode]);
    // The gold takes no viewers, so what it publishes is on loopback.
    a.extend(network_args(prefix, place, "127.0.0.1"));
    a.extend(s(&[
        "--mem",
        &cfg.mem_mib.to_string(),
        "--cpu",
        &cfg.cpus.to_string(),
        "--env",
        &format!("MCTILE_BOTS={}", cfg.bots),
    ]));
    if let Some(dir) = &cfg.tls_dir {
        a.extend(super::tls::vm_args(dir));
    }
    // Guest port 443 published, so that each server's restore can move it to its own port. The
    // gold runs alone, before any server, so it borrows the first server's port, on loopback.
    if let (true, Some(p)) = (cfg.publish_tls, place.tls_port) {
        a.extend(s(&[
            "--publish",
            &format!("127.0.0.1:{p}:{}", super::tls::PORT),
        ]));
    }
    a.push(cfg.image.clone());
    a
}

/// `fcvm snapshot run` of `tag` as server `name`.
/// The command the guest runs in the tile's container once a restore has retired the
/// snapshot's sockets and before the clone takes connections: the tile drops the scene it was
/// copied with (a fork's source borrower among it) until the agent gives it its own.
pub const RESTORE_HOOK: &str = "mctile restored";

pub fn restore_argv(
    tag: &str,
    name: &str,
    prefix: &str,
    place: &Place,
    publish_ip: &str,
) -> Vec<String> {
    let mut a = s(&["snapshot", "run", "--snapshot", tag, "--name", name]);
    a.extend(network_args(prefix, place, publish_ip));
    // A port a restore can bind: given here, not in the gold snapshot, so every server shares it.
    if let Some(p) = place.tls_port {
        a.extend(super::vm::tls_publish_args(publish_ip, p));
    }
    a.extend(s(&["--on-restore", RESTORE_HOOK]));
    a
}

/// A fork's snapshot, removed when its last holder drops it.
///
/// The fork's source and its copy both hold it ([`Up::base`]). `fcvm snapshot create` writes
/// only the memory a VM changed since its last snapshot (the one it was restored from, or the
/// last one made of it) when that snapshot still exists, and the VM's whole memory when it does
/// not. A server lets go of it when it is snapshotted again, restored from another snapshot, or
/// stopped.
struct ForkSnapshot {
    dir: PathBuf,
    tag: String,
    removals: Removals,
}

impl Drop for ForkSnapshot {
    fn drop(&mut self) {
        let (dir, tag) = (std::mem::take(&mut self.dir), std::mem::take(&mut self.tag));
        self.removals.start(dir, tag);
    }
}

/// The removals of fork snapshots under way. Each waits for its snapshot's generation lock
/// (another fork's create can hold it while it reads the snapshot as its base), so each is a
/// task of its own.
#[derive(Clone, Default)]
struct Removals(Arc<Mutex<tokio::task::JoinSet<()>>>);

impl Removals {
    fn start(&self, dir: PathBuf, tag: String) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let mut tasks = self.0.lock().unwrap();
        while tasks.try_join_next().is_some() {}
        tasks.spawn_on(async move { remove_snapshot(&dir, &tag).await }, &rt);
    }

    /// Wait for every removal that has started.
    async fn finish(&self) {
        let mut tasks = std::mem::take(&mut *self.0.lock().unwrap());
        while tasks.join_next().await.is_some() {}
    }
}

/// Remove every fork snapshot, and the lock files. Called while no server of this agent runs, so
/// no fork of it can hold or wait on one of those locks: when the agent starts, for what an
/// agent that died left, and when it has stopped its servers.
pub async fn sweep_fork_snapshots(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut tags: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("mc-fork-"))
        .map(|n| {
            n.trim_end_matches(".stage-lock")
                .trim_end_matches(".lock")
                .to_string()
        })
        .collect();
    tags.sort();
    tags.dedup();
    for tag in tags {
        remove_snapshot(dir, &tag).await;
        let lock = dir.join(format!("{tag}.lock"));
        // Unlinked while held, and only here: a create that outlived its agent (never killed)
        // finishes before the removal above gets the lock, and no server runs that could fork.
        if let Ok(_held) =
            crate::commands::common::acquire_snapshot_dir_lock(&dir.join(&tag), true).await
        {
            if !dir.join(&tag).exists() {
                let _ = std::fs::remove_file(dir.join(format!("{tag}.stage-lock")));
                let _ = std::fs::remove_file(&lock);
            }
        }
    }
}

/// How long a server's `snapshot create` waits for that server's own restore to be recorded
/// as acknowledged (`--await-restore`). A server is up when its bots have a chunk, which its
/// guest can serve a few milliseconds before `snapshot run` has the acknowledgement, and a
/// fork asked for in between is refused without the wait.
const RESTORE_ACKNOWLEDGEMENT_WAIT_SECS: u64 = 10;

/// Why a server that asked for a copy of `slot` restores the gold snapshot when `slot` has
/// no running server on this host.
fn source_not_running(slot: &str) -> String {
    format!("{slot} does not run on this host")
}

/// `fcvm snapshot create` of a running server; `stop` for the gold VM only.
pub fn snapshot_argv(pid: u32, tag: &str, stop: bool) -> Vec<String> {
    let mut a = s(&[
        "snapshot",
        "create",
        "--pid",
        &pid.to_string(),
        "--tag",
        tag,
        "--await-restore",
        &RESTORE_ACKNOWLEDGEMENT_WAIT_SECS.to_string(),
    ]);
    if stop {
        a.push("--stop".into());
    }
    a
}

/// The fields of a tile's `/health` the agent reads.
#[derive(Debug, Clone, PartialEq, Default, serde::Deserialize)]
pub struct Health {
    #[serde(default)]
    pub ready: bool,
    #[serde(default)]
    pub tps: Option<f64>,
    #[serde(default)]
    pub sessions: u64,
    #[serde(default)]
    pub chunks: u64,
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub tile: String,
    #[serde(default)]
    pub bots: Option<BotCount>,
    /// Players on the server, the bots among them.
    #[serde(default)]
    pub players: Option<u64>,
}

/// A tile's bots: connected, and how many it runs.
#[derive(Debug, Clone, PartialEq, Default, serde::Deserialize)]
pub struct BotCount {
    #[serde(default)]
    pub online: u64,
    #[serde(default)]
    pub wanted: u64,
}

impl Health {
    /// A restored tile is up once it answers with its map, a chunk and every bot connected. The
    /// restore keeps the guest's loopback connections, the bots' to Pumpkin among them (fc-agent's
    /// snapshot network boundary), so a tile restored from a [`GOLD_FLOW`] 2 snapshot is up as
    /// soon as it answers; a bot the restore did disconnect is waited for. (Before, the restore
    /// reset Pumpkin's end of each bot connection, and the tile waited about a second for the
    /// rejoin.)
    pub fn up(&self) -> bool {
        self.ready && self.chunks > 0 && self.bots.as_ref().is_some_and(|b| b.online >= b.wanted)
    }

    pub fn steady(&self) -> bool {
        self.ready && self.tps.is_some_and(|t| t >= HOLD_TPS)
    }
}

/// What a server should be running.
#[derive(Debug, Clone, PartialEq)]
pub struct Desired {
    pub generation: u64,
    pub clicked_at: Option<u64>,
    pub fork: Option<ForkFrom>,
    pub driver: Option<String>,
    pub driver_until: Option<u64>,
}

impl Desired {
    pub fn of(generation: u64, m: &AssignMinecraft) -> Desired {
        Desired {
            generation,
            clicked_at: m.clicked_at,
            fork: m.fork.clone(),
            driver: m.driver.clone(),
            driver_until: m.driver_until,
        }
    }
}

/// The scene a tile is given (`POST /scene`).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct TileScene {
    pub tile: String,
    pub generation: u64,
    pub admit_keys: Vec<String>,
    pub driver: Option<String>,
    pub driver_until: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum GoldState {
    Building,
    /// The snapshot's tag, and how many times its bots had joined.
    Ready(String, u64),
    Failed(String),
}

/// The running servers, by index: what a fork snapshots.
type Running = Arc<Mutex<Servers>>;

#[derive(Default)]
struct Servers {
    up: HashMap<u32, Up>,
    /// How many fork snapshots this agent has named. The count is part of each one's tag: a
    /// tag used again would name another VM's memory than the one its holders were given.
    forks: u64,
    removals: Removals,
}

struct Up {
    /// The server's fcvm process.
    pid: u32,
    place: Place,
    /// The fork snapshot the server's next one is written against. None for a server whose
    /// last snapshot is the gold one, which stays.
    base: Option<Arc<ForkSnapshot>>,
    /// Held from before a snapshot of this server is made until `base` names it. Two servers
    /// can ask for a copy of this one at once, and `base` has to be the snapshot fcvm made
    /// last, not the one whose create returned last.
    snapshots: Arc<tokio::sync::Mutex<()>>,
}

impl Servers {
    fn fork_tag(&mut self, target: &str, generation: u64) -> String {
        self.forks += 1;
        format!("mc-fork-{target}-{generation}-{}", self.forks)
    }

    /// `snapshot` was made of server `index` while process `pid` ran it.
    fn snapshotted(&mut self, index: u32, pid: u32, snapshot: &Arc<ForkSnapshot>) {
        if let Some(up) = self.up.get_mut(&index).filter(|up| up.pid == pid) {
            up.base = Some(snapshot.clone());
        }
    }
}

/// What each server (by its place on the host) last reported, for the host's status rows.
type Board = Arc<Mutex<BTreeMap<u32, Seen>>>;

#[derive(Debug, Clone, PartialEq, Default)]
struct Seen {
    phase: String,
    /// When this launch's bots got their first chunk (Unix ms), with `running`.
    first_chunk_at: Option<u64>,
    /// The launch's time to that chunk (`first_chunk_ms`).
    launch_ms: Option<u64>,
}

/// How often the host reads its servers for the status rows (`MinecraftStatus`).
const STATUS_EVERY: Duration = Duration::from_millis(fleet_core::minecraft::STATUS_EVERY_MS);
/// How many tiles are asked at once, and how long one may take: a tile that does not answer in
/// time has no tick rate in that second's row.
const STATUS_PARALLEL: usize = 64;
const STATUS_TIMEOUT: Duration = Duration::from_millis(400);

/// The time the host's CPUs were busy, from `/proc/stat`'s first line, in ticks.
fn cpu_busy_ticks(stat: &str) -> Option<u64> {
    let mut f = stat.lines().next()?.split_ascii_whitespace();
    if f.next()? != "cpu" {
        return None;
    }
    let v: Vec<u64> = f.take(8).filter_map(|x| x.parse().ok()).collect();
    if v.len() < 5 {
        return None;
    }
    // idle and iowait are the time nothing ran
    Some(v.iter().sum::<u64>() - v[3] - v[4])
}

/// `MemTotal` and what is in use (`MemTotal` less `MemAvailable`) from `/proc/meminfo`, in MiB.
fn mem_mib(meminfo: &str) -> Option<(u64, u64)> {
    let kb = |key: &str| {
        meminfo.lines().find_map(|l| {
            l.strip_prefix(key)?
                .split_ascii_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
        })
    };
    let (total, available) = (kb("MemTotal:")?, kb("MemAvailable:")?);
    Some((total / 1024, total.saturating_sub(available) / 1024))
}

/// The memory a cgroup uses, from its `memory.current` and `memory.stat`, in MiB: without the
/// page cache, which the kernel gives back when it needs to (`MemAvailable` counts a host's so).
fn cgroup_mem_mib(current: &str, stat: &str) -> Option<u64> {
    let of = |key: &str| {
        stat.lines()
            .find_map(|l| l.strip_prefix(key)?.trim().parse::<u64>().ok())
    };
    let cache = of("active_file ")? + of("inactive_file ")?;
    Some(current.trim().parse::<u64>().ok()?.saturating_sub(cache) >> 20)
}

/// The CPU time a cgroup has used, from its `cpu.stat`, in microseconds.
fn cgroup_cpu_usec(stat: &str) -> Option<u64> {
    stat.lines()
        .find_map(|l| l.strip_prefix("usage_usec ")?.parse().ok())
}

/// A container's own cgroup, as its cgroup namespace shows it.
const CGROUP: &str = "/sys/fs/cgroup";

fn cgroup_file(name: &str) -> Option<String> {
    std::fs::read_to_string(Path::new(CGROUP).join(name)).ok()
}

/// What this agent's servers run on: its container when it runs in one, because the rest of that
/// machine is somebody else's, and otherwise the whole host.
struct Machine {
    container: bool,
    cpus: Option<u32>,
    /// The last CPU reading: the time every CPU was busy, in microseconds, and when it was read.
    cpu: Option<(u64, Instant)>,
}

impl Machine {
    fn new() -> Machine {
        // The root cgroup of a host has no `memory.current`; every other cgroup has one.
        let container = Path::new(CGROUP).join("memory.current").exists();
        let mut m = Machine {
            container,
            // what a cgroup's `cpu.max` allows, where one does
            cpus: std::thread::available_parallelism()
                .map(|n| n.get() as u32)
                .ok(),
            cpu: None,
        };
        m.busy();
        m
    }

    fn cpu_usec(&self) -> Option<u64> {
        if self.container {
            return cgroup_cpu_usec(&cgroup_file("cpu.stat")?);
        }
        let ticks = cpu_busy_ticks(&std::fs::read_to_string("/proc/stat").ok()?)?;
        let hz = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok()?;
        Some(ticks * 1_000_000 / hz.max(1))
    }

    /// CPUs busy since the last call, to a tenth.
    fn busy(&mut self) -> Option<f64> {
        let next = self.cpu_usec().map(|used| (used, Instant::now()));
        let last = std::mem::replace(&mut self.cpu, next);
        let ((u0, t0), (u1, t1)) = (last?, next?);
        let passed = (t1 - t0).as_micros() as f64;
        (passed > 0.0).then(|| (u1.saturating_sub(u0) as f64 / passed * 10.0).round() / 10.0)
    }

    /// Memory there is and memory in use, in MiB.
    fn mem_mib(&self) -> Option<(u64, u64)> {
        let (total, used) = mem_mib(&std::fs::read_to_string("/proc/meminfo").ok()?)?;
        if !self.container {
            return Some((total, used));
        }
        let used = cgroup_mem_mib(
            &cgroup_file("memory.current")?,
            &cgroup_file("memory.stat")?,
        )?;
        let limit = cgroup_file("memory.max").and_then(|m| m.trim().parse::<u64>().ok());
        Some((limit.map_or(total, |l| total.min(l >> 20)), used))
    }
}

/// One second's status rows: a row per place, from what each server last reported and what
/// its tile answered (only a running one is asked).
fn status_rows(
    places: usize,
    seen: &BTreeMap<u32, Seen>,
    healths: &[Option<Health>],
    now: u64,
) -> Vec<u8> {
    let mut rows = Vec::with_capacity(places * fleet_core::minecraft::STATUS_ROW_BYTES);
    for i in 0..places {
        let s = seen.get(&(i as u32));
        let h = healths.get(i).and_then(Option::as_ref);
        let running = s.is_some_and(|s| s.phase == "running");
        rows.extend(fleet_core::minecraft::status_row(
            s.map_or("", |s| s.phase.as_str()),
            h.and_then(|h| h.tps),
            h.and_then(|h| h.players.or(h.bots.as_ref().map(|b| b.online))),
            s.filter(|_| running)
                .and_then(|s| s.first_chunk_at)
                .map(|t| now.saturating_sub(t) / 1000),
            s.and_then(|s| s.launch_ms),
        ));
    }
    rows
}

/// Read every server once a second and send the host's status rows. The coordinator passes
/// them to the pages that show Minecraft mode; nothing else depends on them.
async fn status_loop(
    places: Vec<Place>,
    board: Board,
    out: mpsc::UnboundedSender<AgentMsg>,
    http: reqwest::Client,
    stop: watch::Receiver<bool>,
) {
    use futures_util::StreamExt;
    let mut tick = tokio::time::interval(STATUS_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut machine = Machine::new();
    // Whether the last report named a server: when the board then empties, one more report
    // says so (every row empty), and after that the host is silent.
    let mut reporting = false;
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = stopping(stop.clone()) => return,
        }
        let seen = board.lock().unwrap().clone();
        if seen.is_empty() && !reporting {
            continue;
        }
        reporting = !seen.is_empty();
        let mut asks = Vec::with_capacity(places.len());
        for (i, place) in places.iter().enumerate() {
            let running = seen.get(&(i as u32)).is_some_and(|s| s.phase == "running");
            let (http, place) = (http.clone(), *place);
            asks.push(async move {
                if running {
                    health_within(&http, &place, STATUS_TIMEOUT).await
                } else {
                    None
                }
            });
        }
        let healths: Vec<Option<Health>> = futures_util::stream::iter(asks)
            .buffered(STATUS_PARALLEL)
            .collect()
            .await;
        let now = unix_ms();
        let mem = machine.mem_mib();
        let status = fleet_core::minecraft::MinecraftStatus {
            t: now,
            rows: fleet_core::minecraft::base64(&status_rows(places.len(), &seen, &healths, now)),
            cpus: machine.cpus,
            busy: machine.busy(),
            mem_total_mib: mem.map(|m| m.0),
            mem_used_mib: mem.map(|m| m.1),
        };
        let report = fleet_core::protocol::HealthReport {
            id: fleet_core::minecraft::STATUS_ID.to_string(),
            fps: 0.0,
            gpu: serde_json::Value::Null,
            budget_fit: None,
            t: None,
            render_ms_max: None,
            budget_every_pixel: None,
            boot_id: None,
            minecraft: Some(status),
            vm_stats: None,
        };
        if out.send(AgentMsg::Health(report)).is_err() {
            return;
        }
    }
}

struct Handle {
    index: u32,
    desired: watch::Sender<Desired>,
    task: JoinHandle<()>,
}

/// The host's servers: the gold flow and one task per assigned server.
pub struct Minecraft {
    cfg: Arc<MinecraftCfg>,
    agent: Arc<AgentCfg>,
    prefix: String,
    places: Vec<Place>,
    gold_place: Option<Place>,
    out: mpsc::UnboundedSender<AgentMsg>,
    http: reqwest::Client,
    gold: watch::Receiver<GoldState>,
    scene: watch::Receiver<Option<SharedScene>>,
    running: Running,
    /// A turn to restore: [`MinecraftCfg::restores`] of them for the host.
    restores: Arc<Semaphore>,
    board: Board,
    servers: BTreeMap<String, Handle>,
    retired: Vec<(u32, JoinHandle<()>)>,
    stop: watch::Sender<bool>,
    flow: JoinHandle<()>,
    status: JoinHandle<()>,
}

async fn stopping(mut stop: watch::Receiver<bool>) {
    while !*stop.borrow_and_update() {
        if stop.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

impl Minecraft {
    #[allow(clippy::too_many_arguments)]
    pub async fn start(
        cfg: Arc<MinecraftCfg>,
        agent: Arc<AgentCfg>,
        prefix: String,
        places: Vec<Place>,
        // Where the gold VM runs; none when the agent was given a gold snapshot.
        gold_place: Option<Place>,
        out: mpsc::UnboundedSender<AgentMsg>,
        http: reqwest::Client,
        scene: watch::Receiver<Option<SharedScene>>,
    ) -> Minecraft {
        sweep_fork_snapshots(&cfg.snapshot_dir).await;
        let restores = Arc::new(Semaphore::new(cfg.restores));
        let (gold_tx, gold) = watch::channel(GoldState::Building);
        let (stop, stop_rx) = watch::channel(false);
        let flow = {
            let (cfg, agent, prefix, http) =
                (cfg.clone(), agent.clone(), prefix.clone(), http.clone());
            tokio::spawn(async move {
                loop {
                    let place = gold_place.as_ref();
                    let r = gold_flow(&cfg, &agent, &prefix, place, &http, stop_rx.clone()).await;
                    match r {
                        Ok((tag, sessions)) => {
                            tracing::info!(target: "fcvm::fleet::minecraft", %tag, sessions, "the gold snapshot is ready");
                            gold_tx.send_replace(GoldState::Ready(tag, sessions));
                            break;
                        }
                        Err(e) => {
                            let e = format!("{e:#}");
                            tracing::error!(target: "fcvm::fleet::minecraft", error = %e, "the gold flow failed; trying again in 60 s");
                            gold_tx.send_replace(GoldState::Failed(e));
                        }
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(60)) => {}
                        _ = stopping(stop_rx.clone()) => return,
                    }
                }
                tokio::select! {
                    _ = gold_tx.closed() => {}
                    _ = stopping(stop_rx) => {}
                }
            })
        };
        let board = Board::default();
        let status = tokio::spawn(status_loop(
            places.clone(),
            board.clone(),
            out.clone(),
            http.clone(),
            stop.subscribe(),
        ));
        Minecraft {
            cfg,
            agent,
            prefix,
            places,
            gold_place,
            out,
            http,
            gold,
            scene,
            running: Arc::default(),
            restores,
            board,
            servers: BTreeMap::new(),
            retired: Vec::new(),
            stop,
            flow,
            status,
        }
    }

    /// Reconcile to the assignment's servers: start the new ones, tell the others what they
    /// should run, stop those no longer listed.
    pub fn assign(&mut self, list: &[AssignSlot]) {
        let keep: HashMap<&str, u32> = list
            .iter()
            .filter_map(|a| Some((a.id.as_str(), a.minecraft.as_ref()?.index)))
            .collect();
        let gone: Vec<String> = self
            .servers
            .iter()
            .filter(|(id, h)| keep.get(id.as_str()) != Some(&h.index))
            .map(|(id, _)| id.clone())
            .collect();
        for id in gone {
            let h = self.servers.remove(&id).unwrap();
            self.board.lock().unwrap().remove(&h.index);
            drop(h.desired);
            self.retired.push((h.index, h.task));
        }
        self.retired.retain(|(_, t)| !t.is_finished());
        for a in list {
            let Some(m) = &a.minecraft else { continue };
            let want = Desired::of(a.generation, m);
            if let Some(h) = self.servers.get(&a.id) {
                h.desired.send_if_modified(|d| {
                    // Generations only grow; an older assignment never moves a server back.
                    let next = if want.generation >= d.generation {
                        want.clone()
                    } else {
                        Desired {
                            generation: d.generation,
                            ..want.clone()
                        }
                    };
                    let changed = *d != next;
                    *d = next;
                    changed
                });
                continue;
            }
            let Some(place) = self.places.get(m.index as usize).copied() else {
                tracing::warn!(server = %a.id, index = m.index, "assigned a Minecraft server this host does not run");
                continue;
            };
            let (tx, rx) = watch::channel(want);
            let ctx = Server {
                id: a.id.clone(),
                index: m.index,
                place,
                prefix: self.prefix.clone(),
                cfg: self.cfg.clone(),
                agent: self.agent.clone(),
                out: self.out.clone(),
                http: self.http.clone(),
                scene: self.scene.clone(),
                running: self.running.clone(),
                restores: self.restores.clone(),
                board: self.board.clone(),
            };
            let (before, kept) = std::mem::take(&mut self.retired)
                .into_iter()
                .partition(|(i, _)| *i == m.index);
            self.retired = kept;
            let before = before.into_iter().map(|(_, t)| t).collect();
            let task = tokio::spawn(supervise(ctx, rx, self.gold.clone(), before));
            self.servers.insert(
                a.id.clone(),
                Handle {
                    index: m.index,
                    desired: tx,
                    task,
                },
            );
        }
    }

    /// Stop every server and the gold flow, and wait until each VM has exited.
    pub async fn stop(mut self) {
        self.stop.send_replace(true);
        self.status.abort();
        for (_, h) in std::mem::take(&mut self.servers) {
            drop(h.desired);
            self.retired.push((h.index, h.task));
        }
        for (_, t) in self.retired {
            let _ = t.await;
        }
        let _ = self.gold_place;
        let mut flow = self.flow;
        if tokio::time::timeout(self.agent.stop_grace * 2, &mut flow)
            .await
            .is_err()
        {
            flow.abort();
            let _ = flow.await;
        }
        // The removals first: one that ran after the sweep would make its lock file again.
        // Bounded: a snapshot create past its deadline still holds its lock, and the next
        // agent's start removes what it leaves.
        let removals = self.running.lock().unwrap().removals.clone();
        let _ = tokio::time::timeout(self.agent.stop_grace, async {
            removals.finish().await;
            sweep_fork_snapshots(&self.cfg.snapshot_dir).await;
        })
        .await;
    }
}

/// A child that is not a VM (`fcvm snapshot create`), armed as every VM is.
fn child(program: &Path) -> tokio::process::Command {
    let mut c = std::process::Command::new(program);
    c.stdin(std::process::Stdio::null());
    super::vm::arm_pdeathsig(&mut c);
    let mut c = tokio::process::Command::from(c);
    c.kill_on_drop(true);
    c
}

async fn health(http: &reqwest::Client, place: &Place) -> Option<Health> {
    health_within(http, place, Duration::from_secs(2)).await
}

/// How long a `/health` attempt of a restore's wait that has reached the tile may wait for
/// its answer, and the longest its connect may take once the wait has run past its first
/// second (see [`super::probe`]).
pub const UP_PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// How long the connect of one `/health` attempt may take in the first second of a restore's
/// wait. The first attempts go out while the clone is still being restored, and a SYN sent
/// then is lost (nothing reads the tap yet): each such connect is over within this, and the
/// next is already on its way.
pub const UP_PROBE_FAST_CONNECT: Duration = Duration::from_millis(30);

/// One `/health` attempt of a restore's wait: the connect first, on its own, because the
/// HTTP client does not say when its connect completes, then the request.
async fn probe_health(
    http: &reqwest::Client,
    place: &Place,
    budget: super::probe::Budget,
    connected: super::probe::Connected,
) -> Option<Health> {
    if !super::probe::reach(place.http, budget, &connected).await {
        return None;
    }
    health_within(http, place, budget.answer).await
}

async fn health_within(http: &reqwest::Client, place: &Place, timeout: Duration) -> Option<Health> {
    let url = format!("http://{}/health", place.http);
    let r = http.get(url).timeout(timeout).send().await.ok()?;
    if !r.status().is_success() {
        return None;
    }
    r.json().await.ok()
}

/// `fcvm snapshot create`. Its process is never killed, not past the deadline and not when the
/// caller gives up on it (a relaunch dropped by an unassignment): killed after it paused the
/// source, it would leave a running server paused for good. Past the deadline it finishes on
/// its own and is reaped; a fork's snapshot it leaves is swept at the next agent start.
async fn snapshot(fcvm: &Path, pid: u32, tag: &str, stop: bool, deadline: Duration) -> Result<()> {
    let mut c = child(fcvm);
    c.kill_on_drop(false);
    let run = c.args(snapshot_argv(pid, tag, stop)).output();
    let out = tokio::time::timeout(deadline, run)
        .await
        .with_context(|| format!("fcvm snapshot create took over {} s", deadline.as_secs()))?
        .context("running fcvm snapshot create")?;
    if !out.status.success() {
        bail!(
            "fcvm snapshot create failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

fn snapshot_made(dir: &Path, tag: &str) -> bool {
    dir.join(tag).join("config.json").is_file()
}

/// What the agent keeps beside a gold snapshot, in `<tag>.minecraft.json`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct GoldRecord {
    /// The sessions count the snapshot was taken at.
    pub sessions: u64,
    /// The server's name, from the image's label.
    pub server: Option<String>,
    pub rootless: bool,
    /// The host directory the gold's tile reads its certificate from ([`MinecraftCfg::tls_dir`]).
    /// A tile started without one listens on no TLS port, and every restore maps this one.
    pub tls_dir: Option<PathBuf>,
    /// Whether the gold published guest port 443 ([`MinecraftCfg::publish_tls`]).
    pub publish_tls: bool,
}

fn record_file(dir: &Path, tag: &str) -> PathBuf {
    dir.join(format!("{tag}.minecraft.json"))
}

/// The record of gold snapshot `tag`, or `None` when the snapshot or its record is missing.
fn gold_record(dir: &Path, tag: &str) -> Option<GoldRecord> {
    if !snapshot_made(dir, tag) {
        return None;
    }
    serde_json::from_slice(&std::fs::read(record_file(dir, tag)).ok()?).ok()
}

/// The record of the gold snapshot `--minecraft-snapshot` names, checked against how this agent
/// runs its servers: a restore keeps its snapshot's network mode, and moves a published port but
/// cannot add one.
pub fn given_gold(
    dir: &Path,
    tag: &str,
    rootless: bool,
    tls_dir: Option<&Path>,
    publish_tls: bool,
) -> Result<GoldRecord> {
    let record = gold_record(dir, tag).with_context(|| {
        format!(
            "--minecraft-snapshot {tag}: {} or {} is missing or unreadable",
            dir.join(tag).join("config.json").display(),
            record_file(dir, tag).display()
        )
    })?;
    let mode = |rootless: bool| if rootless { "rootless" } else { "routed" };
    if record.rootless != rootless {
        bail!(
            "--minecraft-snapshot {tag} is of a {} server, and this agent runs {} ones \
             (rootless without an IPv6 prefix, routed with one)",
            mode(record.rootless),
            mode(rootless)
        );
    }
    if record.tls_dir.as_deref() != tls_dir {
        let cert = |dir: Option<&Path>| match dir {
            Some(dir) => format!("its TLS certificate in {}", dir.display()),
            None => "no TLS certificate".to_string(),
        };
        bail!(
            "--minecraft-snapshot {tag} is of a server with {}, and this agent has {}",
            cert(record.tls_dir.as_deref()),
            cert(tls_dir)
        );
    }
    // A restore given no TLS port keeps the gold's: every server would take the same one.
    if record.publish_tls != publish_tls {
        bail!(
            "--minecraft-snapshot {tag} publishes {} TLS port, and this agent has {} \
             --tls-publish-base for its servers",
            if record.publish_tls { "a" } else { "no" },
            if publish_tls { "a" } else { "no" }
        );
    }
    Ok(record)
}

/// Remove a fork's snapshot as `fcvm snapshots delete` does: under its generation lock, which a
/// create holds while it reads the snapshot as its diff parent (a second fork of the same
/// source), so the removal waits for that create. The lock file stays: unlinked while held, the
/// next locker would lock a different file.
pub async fn remove_snapshot(dir: &Path, tag: &str) {
    if let Err(e) = crate::storage::snapshot::SnapshotManager::new(dir.to_path_buf())
        .delete_snapshot(tag)
        .await
    {
        tracing::warn!(target: "fcvm::fleet::minecraft", %tag, error = %format!("{e:#}"), "could not remove a fork's snapshot");
    }
}

/// Make (or reuse) the gold snapshot; its tag and the sessions count it was taken at. Every way
/// out stops the gold VM.
async fn gold_flow(
    cfg: &MinecraftCfg,
    agent: &AgentCfg,
    prefix: &str,
    place: Option<&Place>,
    http: &reqwest::Client,
    stop: watch::Receiver<bool>,
) -> Result<(String, u64)> {
    let tag = cfg.gold_tag();
    if let Some(record) = gold_record(&cfg.snapshot_dir, &tag) {
        tracing::info!(target: "fcvm::fleet::minecraft", %tag, "reusing the gold snapshot");
        return Ok((tag, record.sessions));
    }
    let Some(place) = place else {
        bail!("gold snapshot {tag} is gone, and --minecraft-snapshot makes none");
    };
    let t0 = Instant::now();
    tracing::info!(target: "fcvm::fleet::minecraft", %tag, image = %cfg.image, "making the gold snapshot");
    let mut vm = Vm::spawn_args(&agent.fcvm, &gold_argv(cfg, prefix, place), GOLD_VM)?;
    let r = tokio::select! {
        r = gold_steps(cfg, agent, &tag, place, http, &mut vm) => r,
        _ = stopping(stop) => Err(anyhow::anyhow!("the agent is stopping")),
    };
    vm.stop(agent.stop_grace).await;
    let sessions = r?;
    if !snapshot_made(&cfg.snapshot_dir, &tag) {
        bail!(
            "fcvm snapshot create succeeded but {} has no config.json",
            cfg.snapshot_dir.join(&tag).display()
        );
    }
    let record = GoldRecord {
        sessions,
        server: cfg.server.clone(),
        rootless: cfg.rootless,
        tls_dir: cfg.tls_dir.clone(),
        publish_tls: cfg.publish_tls,
    };
    std::fs::write(
        record_file(&cfg.snapshot_dir, &tag),
        serde_json::to_vec(&record)?,
    )?;
    tracing::info!(target: "fcvm::fleet::minecraft", %tag, secs = t0.elapsed().as_secs(), "gold snapshot made");
    Ok((tag, sessions))
}

async fn gold_steps(
    cfg: &MinecraftCfg,
    agent: &AgentCfg,
    tag: &str,
    place: &Place,
    http: &reqwest::Client,
    vm: &mut Vm,
) -> Result<u64> {
    let until = tokio::time::sleep(cfg.gold_deadline);
    tokio::pin!(until);
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut steady = 0;
    let mut last = None;
    let sessions = loop {
        tokio::select! {
            _ = tick.tick() => {
                let h = health(http, place).await;
                steady = if h.as_ref().is_some_and(Health::steady) { steady + 1 } else { 0 };
                if steady >= cfg.steady {
                    break h.map(|h| h.sessions).unwrap_or(0);
                }
                last = h;
            }
            status = vm.exited() => bail!("fcvm exited ({status}) before the gold server was ready; fcvm said: {}", vm.tail()),
            _ = &mut until => bail!("the gold server was not ready at 20 TPS within {} s (last health {last:?}); fcvm said: {}", cfg.gold_deadline.as_secs(), vm.tail()),
        }
    };
    snapshot(&agent.fcvm, vm.pid, tag, true, cfg.snapshot_deadline).await?;
    Ok(sessions)
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

struct Server {
    id: String,
    index: u32,
    place: Place,
    prefix: String,
    cfg: Arc<MinecraftCfg>,
    agent: Arc<AgentCfg>,
    out: mpsc::UnboundedSender<AgentMsg>,
    http: reqwest::Client,
    scene: watch::Receiver<Option<SharedScene>>,
    running: Running,
    /// A turn to restore: [`MinecraftCfg::restores`] of them for the host.
    restores: Arc<Semaphore>,
    board: Board,
}

struct Live {
    vm: Vm,
    generation: u64,
    started: Instant,
    /// The scene the tile holds.
    scene: Option<TileScene>,
}

impl Server {
    fn frame_url(&self) -> String {
        self.place.frame_url(
            &self.id,
            self.agent.frame_zone.as_deref(),
            &self.agent.frame_host,
        )
    }

    fn report(
        &self,
        phase: &str,
        generation: u64,
        timings: BTreeMap<String, u64>,
        error: Option<String>,
        retry_in: Option<Duration>,
        first_chunk_at: Option<u64>,
    ) {
        self.board.lock().unwrap().insert(
            self.index,
            Seen {
                phase: phase.to_string(),
                first_chunk_at,
                launch_ms: timings.get("first_chunk_ms").copied(),
            },
        );
        let (ipv4, v4_port) = self.place.v4_path(self.agent.public_ipv4.as_deref());
        let _ = self.out.send(AgentMsg::Slot(SlotReport {
            id: self.id.clone(),
            phase: phase.into(),
            generation,
            vm: Some(self.id.clone()),
            frame_url: Some(self.frame_url()),
            timings,
            error,
            retry_in_ms: retry_in.map(|d| d.as_millis() as u64),
            ipv6: self.place.ipv6.map(|a| a.to_string()),
            ipv4,
            v4_port,
            place: self.agent.place.clone(),
            first_chunk_at,
            ..Default::default()
        }));
    }

    fn scene_for(&self, want: &Desired, generation: u64) -> TileScene {
        TileScene {
            tile: self.id.clone(),
            generation,
            admit_keys: self
                .scene
                .borrow()
                .as_ref()
                .map(tile_admit_keys)
                .unwrap_or_default(),
            driver: want.driver.clone(),
            driver_until: want.driver_until,
        }
    }

    /// Give the tile the scene when it holds another; what it holds afterwards.
    async fn sync_scene(&self, held: Option<TileScene>, want: TileScene) -> Option<TileScene> {
        if held.as_ref() == Some(&want) {
            return held;
        }
        let sent = self
            .agent
            .scene_token
            .authorize(self.http.post(format!("http://{}/scene", self.place.http)))
            .timeout(Duration::from_secs(5))
            .json(&want)
            .send()
            .await;
        match sent {
            Ok(r) if r.status().is_success() => Some(want),
            Ok(r) => {
                tracing::warn!(target: "fcvm::fleet::minecraft", server = %self.id, status = %r.status(), "the tile refused the scene");
                held
            }
            Err(e) => {
                tracing::debug!(target: "fcvm::fleet::minecraft", server = %self.id, error = %e, "the scene did not reach the tile");
                held
            }
        }
    }

    async fn stop(&self, live: &mut Live) {
        self.running.lock().unwrap().up.remove(&self.index);
        live.vm.stop(self.agent.stop_grace).await;
    }

    /// Wait until the restored tile is up: its bots joined after the snapshot and got a chunk.
    async fn wait_up(&self, vm: &mut Vm) -> std::result::Result<(), String> {
        let until = tokio::time::sleep(self.cfg.ready_deadline);
        tokio::pin!(until);
        let pace = super::probe::Pace {
            every: self.cfg.poll,
            fast_connect: UP_PROBE_FAST_CONNECT,
            answer: self.cfg.up_attempt,
        };
        // Answers are read in the order their attempts were sent, so `last` is the newest.
        let mut probes = super::probe::Probes::new(pace, |budget, connected| {
            probe_health(&self.http, &self.place, budget, connected)
        });
        let mut last = None;
        loop {
            tokio::select! {
                h = probes.next() => {
                    if h.as_ref().is_some_and(Health::up) {
                        return Ok(());
                    }
                    last = h;
                }
                status = vm.exited() => return Err(format!("fcvm exited ({status}) before the server was up; fcvm said: {}", vm.tail())),
                _ = &mut until => return Err(format!("the server was not up {} s after its restore (last health {last:?}); fcvm said: {}", self.cfg.ready_deadline.as_secs(), vm.tail())),
            }
        }
    }

    /// Stop what runs and start `want`: a fork of another server when it asks for one and that
    /// server runs, else the gold snapshot.
    /// Stop what runs and start `want`: a copy of another server when it asks for a fork,
    /// no copy of this generation failed yet and that server runs here, else the gold
    /// snapshot.
    ///
    /// `no_copy` is why this generation gets no copy any more, when an earlier attempt
    /// settled that (the copy failed, or its source did not run here): the server then
    /// restores from the gold snapshot. Every gold restore that stands in for a copy says
    /// so in its reports, with the reason, so a tile that shows the gold world where a copy
    /// was asked for says why in its state. `copying` is set when this attempt is a copy,
    /// so the caller can tell a failed copy from a failed gold restore.
    async fn relaunch(
        &self,
        live: &mut Option<Live>,
        gold: &str,
        want: &Desired,
        no_copy: Option<&str>,
        copying: &mut bool,
    ) -> std::result::Result<Live, String> {
        let fork_ok = no_copy.is_none();
        let generation = want.generation;
        let t0 = Instant::now();
        let mut timings = BTreeMap::new();
        let source = want
            .fork
            .as_ref()
            .filter(|f| fork_ok && f.index != self.index)
            .and_then(|f| {
                self.running
                    .lock()
                    .unwrap()
                    .up
                    .get(&f.index)
                    .map(|up| (f.clone(), up.pid, up.place, up.snapshots.clone()))
            });
        *copying = source.is_some();
        // What the reports of a gold restore that stands in for a copy carry.
        let instead_of_copy = match &want.fork {
            Some(f) if source.is_none() && f.index != self.index => Some(format!(
                "restored from the gold snapshot, not copied from {}: {}",
                f.slot,
                no_copy
                    .map(str::to_string)
                    .unwrap_or_else(|| source_not_running(&f.slot))
            )),
            _ => None,
        };
        // What the copy was restored from: its base once it runs, dropped when it does not.
        let mut base = None;
        let tag = match source {
            Some((f, pid, place, snapshots)) => {
                self.report("forking", generation, BTreeMap::new(), None, None, None);
                let _one_at_a_time = snapshots.lock().await;
                let before = health(&self.http, &place).await.map(|h| h.sessions);
                let tag = self.running.lock().unwrap().fork_tag(&self.id, generation);
                let ts = Instant::now();
                snapshot(
                    &self.agent.fcvm,
                    pid,
                    &tag,
                    false,
                    self.cfg.snapshot_deadline,
                )
                .await
                .map_err(|e| format!("snapshotting {} for the fork: {e:#}", f.slot))?;
                let mut servers = self.running.lock().unwrap();
                let made = Arc::new(ForkSnapshot {
                    dir: self.cfg.snapshot_dir.clone(),
                    tag: tag.clone(),
                    removals: servers.removals.clone(),
                });
                servers.snapshotted(f.index, pid, &made);
                drop(servers);
                base = Some(made);
                timings.insert("snapshot_ms".to_string(), ts.elapsed().as_millis() as u64);
                tracing::info!(target: "fcvm::fleet::minecraft", server = %self.id, from = %f.slot, snapshot_ms = timings["snapshot_ms"], "forking");
                before.ok_or_else(|| format!("{} did not answer before its fork", f.slot))?;
                tag
            }
            None => {
                if want.fork.is_some() {
                    tracing::warn!(target: "fcvm::fleet::minecraft", server = %self.id, fork_ok, "no copy of the fork's source this time; restoring from the gold snapshot");
                }
                self.report(
                    "restoring",
                    generation,
                    BTreeMap::new(),
                    instead_of_copy.clone(),
                    None,
                    None,
                );
                gold.to_string()
            }
        };
        if let Some(mut old) = live.take() {
            self.stop(&mut old).await;
        }
        let tr = Instant::now();
        let argv = restore_argv(
            &tag,
            &self.id,
            &self.prefix,
            &self.place,
            &self.agent.publish_ip,
        );
        let mut vm =
            Vm::spawn_args(&self.agent.fcvm, &argv, &self.id).map_err(|e| format!("{e:#}"))?;
        // The tile's scene as soon as it answers, posted beside the wait for its first chunk so
        // that neither holds up the other.
        let want_scene = self.scene_for(want, generation);
        let poster = async {
            loop {
                if let Some(h) = self.sync_scene(None, want_scene.clone()).await {
                    return (h, tr.elapsed().as_millis() as u64);
                }
                tokio::time::sleep(self.cfg.poll).await;
            }
        };
        let mut held = None;
        let up = {
            let wait = self.wait_up(&mut vm);
            tokio::pin!(wait);
            tokio::pin!(poster);
            loop {
                tokio::select! {
                    r = &mut wait => break r,
                    (h, ms) = &mut poster, if held.is_none() => {
                        held = Some(h);
                        timings.insert("restore_ms".to_string(), ms);
                    }
                }
            }
        };
        let first_chunk_at = unix_ms();
        if let Err(e) = up {
            vm.stop(self.agent.stop_grace).await;
            return Err(e);
        }
        let attempt_ms = tr.elapsed().as_millis() as u64;
        timings
            .entry("restore_ms".to_string())
            .or_insert(attempt_ms);
        timings.insert("first_chunk_ms".to_string(), attempt_ms);
        // From the click when there was one (the coordinator's clock, which NTP keeps near the
        // host's), else from the start of this launch.
        let total = want
            .clicked_at
            .map(|c| first_chunk_at.saturating_sub(c))
            .filter(|t| *t < 600_000)
            .unwrap_or(t0.elapsed().as_millis() as u64);
        timings.insert("total_ms".to_string(), total);
        if held.is_none() {
            held = self.sync_scene(None, want_scene).await;
        }
        self.running.lock().unwrap().up.insert(
            self.index,
            Up {
                pid: vm.pid,
                place: self.place,
                base,
                snapshots: Arc::default(),
            },
        );
        tracing::info!(target: "fcvm::fleet::minecraft", server = %self.id, generation, forked = timings.contains_key("snapshot_ms"), ?timings, "server up");
        self.report(
            "running",
            generation,
            timings,
            instead_of_copy,
            None,
            Some(first_chunk_at),
        );
        Ok(Live {
            vm,
            generation,
            started: tr,
            scene: held,
        })
    }
}

/// Resolves when the server's desired-state sender is dropped (it was unassigned).
async fn removed(desired: &mut watch::Receiver<Desired>) {
    while desired.changed().await.is_ok() {}
}

async fn supervise(
    ctx: Server,
    mut desired: watch::Receiver<Desired>,
    mut gold: watch::Receiver<GoldState>,
    before: Vec<JoinHandle<()>>,
) {
    for mut old in before {
        if tokio::time::timeout(ctx.agent.stop_grace * 2, &mut old)
            .await
            .is_err()
        {
            old.abort();
            let _ = old.await;
        }
    }
    // A task this one replaces may have reported after `assign` took its entry away (or been
    // aborted above): nothing of it is on the board when this server starts its own reports.
    ctx.board.lock().unwrap().remove(&ctx.index);
    let mut live: Option<Live> = None;
    // The generation whose fork failed once: its next attempt restores the gold snapshot.
    // With why it gets no copy.
    let mut fork_failed: Option<(u64, String)> = None;
    let mut backoff = ctx.agent.backoff_min;
    let mut retry_after: Option<Duration> = None;
    let mut health_tick = tokio::time::interval(ctx.agent.health_interval);
    health_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut scene = ctx.scene.clone();
    let mut scene_open = true;
    loop {
        let want = desired.borrow_and_update().clone();
        if live.as_ref().is_none_or(|l| l.generation < want.generation) {
            let g = loop {
                let g = gold.borrow_and_update().clone();
                match &g {
                    GoldState::Ready(..) => break Some(g),
                    GoldState::Failed(e) => ctx.report(
                        "failed",
                        want.generation,
                        BTreeMap::new(),
                        Some(format!("no gold snapshot: {e}")),
                        None,
                        None,
                    ),
                    GoldState::Building => {}
                }
                tokio::select! {
                    r = gold.changed() => if r.is_err() { break None },
                    _ = removed(&mut desired) => break None,
                }
            };
            let Some(GoldState::Ready(tag, _)) = g else {
                break;
            };
            if let Some(delay) = retry_after.take() {
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = removed(&mut desired) => break,
                }
            }
            let _turn = tokio::select! {
                turn = ctx.restores.acquire() => turn.expect("the restores' semaphore is never closed"),
                _ = removed(&mut desired) => break,
            };
            let want = desired.borrow_and_update().clone();
            let no_copy = fork_failed
                .as_ref()
                .filter(|(generation, _)| *generation == want.generation)
                .map(|(_, why)| why.as_str());
            let settled_before = no_copy.is_some();
            let mut copying = false;
            let r = tokio::select! {
                r = ctx.relaunch(&mut live, &tag, &want, no_copy, &mut copying) => Some(r),
                _ = removed(&mut desired) => None,
            };
            match r {
                None => break,
                Some(Ok(l)) => live = Some(l),
                Some(Err(e)) => {
                    tracing::warn!(target: "fcvm::fleet::minecraft", server = %ctx.id, generation = want.generation, error = %e, "relaunch failed");
                    // One failed attempt settles that this generation gets no copy. The
                    // reason kept is why there is no copy: the copy's own failure, or that
                    // its source did not run here. A gold restore's failure is neither.
                    if let (Some(f), false) = (&want.fork, settled_before) {
                        let why = if copying {
                            e.clone()
                        } else {
                            source_not_running(&f.slot)
                        };
                        fork_failed = Some((want.generation, why));
                    }
                    let delay = backoff;
                    backoff = (backoff * 2).min(ctx.agent.backoff_max);
                    ctx.report(
                        "failed",
                        want.generation,
                        BTreeMap::new(),
                        Some(e),
                        Some(delay),
                        None,
                    );
                    retry_after = Some(delay);
                }
            }
            continue;
        }
        let l = live.as_mut().expect("not behind, so a server runs");
        let died = tokio::select! {
            changed = desired.changed() => {
                if changed.is_err() {
                    break;
                }
                let want = desired.borrow().clone();
                if want.generation <= l.generation {
                    // The driver changed: the tile takes it at once.
                    l.scene = ctx.sync_scene(l.scene.take(), ctx.scene_for(&want, l.generation)).await;
                }
                None
            }
            status = l.vm.exited() => Some(format!("fcvm exited ({status}): {}", l.vm.tail())),
            _ = health_tick.tick() => {
                // A scene the tile did not take, or a VM that came back without one, is offered again.
                let want = desired.borrow().clone();
                l.scene = ctx.sync_scene(l.scene.take(), ctx.scene_for(&want, l.generation)).await;
                None
            }
            changed = scene.changed(), if scene_open => {
                if changed.is_ok() {
                    scene.borrow_and_update();
                    let want = desired.borrow().clone();
                    l.scene = ctx.sync_scene(l.scene.take(), ctx.scene_for(&want, l.generation)).await;
                } else {
                    scene_open = false;
                }
                None
            }
        };
        if let Some(error) = died {
            let mut l = live.take().unwrap();
            let ran = l.started.elapsed();
            tracing::warn!(target: "fcvm::fleet::minecraft", server = %ctx.id, %error, "server died");
            ctx.stop(&mut l).await;
            if ran >= ctx.agent.stable_after {
                backoff = ctx.agent.backoff_min;
            }
            let delay = backoff;
            backoff = (backoff * 2).min(ctx.agent.backoff_max);
            ctx.report(
                "failed",
                l.generation,
                BTreeMap::new(),
                Some(error),
                Some(delay),
                None,
            );
            retry_after = Some(delay);
        }
    }
    if let Some(mut l) = live.take() {
        ctx.stop(&mut l).await;
    }
    // No longer supervised: a launch that was in flight when `assign` took the entry away
    // reported after it, and the status rows must say nothing of a server that is gone. A
    // replacement at this index reports only after this task has ended.
    ctx.board.lock().unwrap().remove(&ctx.index);
}

/// The kernel's hard limits on neighbour entries, IPv6 and IPv4: one table of each for every
/// network namespace on the host. At a limit the kernel drops packets ("neighbour: ndisc_cache:
/// neighbor table overflow!"). The files exist only in the host's initial network namespace.
pub const NEIGH_LIMIT: &str = "/proc/sys/net/ipv6/neigh/default/gc_thresh3";
pub const NEIGH_LIMIT_V4: &str = "/proc/sys/net/ipv4/neigh/default/gc_thresh3";
/// Neighbour entries a limit must leave room for, for each Minecraft VM (a server, or the gold
/// VM they are restored from). Routed Minecraft servers held 16.2 to 16.6 IPv6 entries and 2.0
/// IPv4 entries a server, counted by the kernel over every namespace (docs/fleet/minecraft.md,
/// "What the host needs for hundreds of servers"; the records are under
/// fleet/minecraft/bench/results/2026-11-24-neighbour-entries-c8g-metal-48xl/).
pub const NEIGH_PER_VM: u64 = 24;
pub const NEIGH_PER_VM_V4: u64 = 4;
/// And for the host itself, whatever it runs: an idle host held 25 IPv6 entries and 4 IPv4
/// ones in those records.
pub const NEIGH_HOST: u64 = 64;
// The allowances stay above what 512 servers were counted holding: 8,513 and 1,026 entries.
const _: () = assert!(512 * NEIGH_PER_VM > 8513 && 512 * NEIGH_PER_VM_V4 > 1026);

/// A neighbour limit's text. It can be read only in the host's initial network namespace: in
/// any other the kernel shows no `neigh/default/gc_thresh3` at all.
pub fn read_neighbour_limit(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).with_context(|| {
        format!(
            "reading {}, the host's neighbour limit, which --minecraft checks. The kernel shows \
             it only in the host's initial network namespace: run the agent there",
            path.display()
        )
    })
}

/// Refuse a Minecraft fleet the host's neighbour tables have no room for: `servers` servers and
/// their gold VM, at [`NEIGH_PER_VM`] IPv6 and [`NEIGH_PER_VM_V4`] IPv4 entries each, and
/// [`NEIGH_HOST`] for the host. `limit` and `limit_v4` are [`NEIGH_LIMIT`]'s and
/// [`NEIGH_LIMIT_V4`]'s text. At the kernel's default of 1024 IPv6 entries, 512 servers did
/// not all start (docs/fleet/minecraft.md, "Many servers on one host").
///
/// Only the Minecraft fleet's own need refuses. The host's `other_vms` (wall tiles, phones,
/// potato players, Windows sandboxes) refuse nothing: a routed VM that stays up was counted
/// holding less than a Minecraft server (15.2 IPv6 and 2.0 IPv4 entries), a potato ring's
/// entries rise with its wakes and not with its players, and phones and sandboxes were not
/// counted (docs/fleet/minecraft.md, "What the host needs for hundreds of servers"). If each of
/// them held what a Minecraft server is allowed and a table would then be over its limit, a
/// warning says so, and the agent starts. The warnings are returned for the caller to log.
pub fn check_neighbour_room(
    servers: u32,
    other_vms: u32,
    limit: &str,
    limit_v4: &str,
) -> Result<Vec<String>> {
    let own = u64::from(servers) + 1;
    let mut warnings = Vec::new();
    for (family, key, path, per, text) in [
        ("IPv6", "net.ipv6", NEIGH_LIMIT, NEIGH_PER_VM, limit),
        (
            "IPv4",
            "net.ipv4",
            NEIGH_LIMIT_V4,
            NEIGH_PER_VM_V4,
            limit_v4,
        ),
    ] {
        let limit: u64 = text
            .trim()
            .parse()
            .with_context(|| format!("{path} holds {text:?}, not a number"))?;
        let need = own * per + NEIGH_HOST;
        anyhow::ensure!(
            limit >= need,
            "--minecraft {servers} needs room for {need} {family} neighbour entries ({per} for \
             each server and their gold VM, {NEIGH_HOST} for the host) and the host's limit is \
             {limit}. Set {key}.neigh.default.gc_thresh3 to {need} or more, with gc_thresh2 and \
             gc_thresh1 no higher than it (in /etc/sysctl.d/ to keep them)"
        );
        let with_others = need + u64::from(other_vms) * per;
        if with_others > limit {
            warnings.push(format!(
                "this host may run {other_vms} other VMs beside its {servers} Minecraft servers. \
                 At a Minecraft server's {per} {family} neighbour entries each the table would \
                 need {with_others} and the limit ({key}.neigh.default.gc_thresh3) is {limit}. \
                 A potato ring's entries rise with its wakes and can pass that. Watch the kernel \
                 log for \"neighbor table overflow\""
            ));
        }
    }
    Ok(warnings)
}

/// The label that names the servers of an image.
const SERVER_LABEL: &str = "fcvm.minecraft.server";

/// The image the servers run.
#[derive(Debug)]
pub struct Image {
    /// What to give `fcvm podman run`. An image given as a file is its copy in the image cache,
    /// so what runs is what `id` names, also when the file is replaced later.
    pub run: String,
    pub id: String,
    /// The servers' name, from the image's labels.
    pub server: Option<String>,
}

/// Look the image up in podman, or, when it is given as a file, take it into the image cache;
/// the copy's digest is then its id.
pub async fn inspect_image(podman: &Path, image: &str, image_cache_dir: &Path) -> Result<Image> {
    if let Some(given) = crate::image_archive::path_of(image) {
        let cache = image_cache_dir.to_path_buf();
        return tokio::task::spawn_blocking(move || {
            let archive = crate::commands::podman::cached_image_archive(&given, &cache)?;
            let mut labels = crate::image_archive::read(&archive)?.labels;
            Ok(Image {
                run: crate::image_archive::name_of(&archive)?,
                id: crate::utils::image_disk_digest(&archive)?,
                server: labels.remove(SERVER_LABEL),
            })
        })
        .await
        .context("reading the image's archive")?;
    }
    let out = child(podman)
        .args([
            "image",
            "inspect",
            "--format",
            &format!("{{{{.Id}}}}\t{{{{index .Labels \"{SERVER_LABEL}\"}}}}"),
            image,
        ])
        .output()
        .await
        .with_context(|| format!("running {} image inspect", podman.display()))?;
    if !out.status.success() {
        bail!(
            "{image} is not in podman's store: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let (id, label) = text.trim().split_once('\t').unwrap_or((text.trim(), ""));
    let label = label.trim();
    Ok(Image {
        run: image.to_string(),
        id: id.to_string(),
        server: (!label.is_empty() && label != "<no value>").then(|| label.to_string()),
    })
}

/// The keys a server checks its view sockets' direct tokens with. A fleet tile admits only a
/// direct token (it names the viewer a take-over drives for), so it needs keys even from a
/// scene whose `admit_keys` is empty (a coordinator from before it sent them without a
/// broadcast): the coordinator's own key, which every seated viewer's direct token is made
/// with, also comes as `mirror_keys`. With an empty list the tile would admit nobody.
pub fn tile_admit_keys(scene: &SharedScene) -> Vec<String> {
    if scene.admit_keys.is_empty() {
        scene.mirror_keys.clone()
    } else {
        scene.admit_keys.clone()
    }
}

#[cfg(test)]
mod tests {
    /// Minecraft mode on a host without podman: the image's id and the servers' name come from
    /// the file. The id is part of the gold key, so another image at the same path is another,
    /// and what the gold runs is still the image with that id.
    #[tokio::test]
    async fn an_image_given_as_a_file_is_inspected_without_podman() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.tar");
        let cache = dir.path().join("cache");
        let image = format!("docker-archive:{}", path.display());
        let mut images: Vec<Image> = vec![];
        for server in ["Pumpkin 1", "Pumpkin 2"] {
            crate::image_archive::tests::write(
                &path,
                r#"[{"Config":"config.json","RepoTags":["localhost/mc:gold"]}]"#,
                &format!(r#"{{"config":{{"Labels":{{"fcvm.minecraft.server":"{server}"}}}}}}"#),
            );
            let no_podman = Path::new("/nonexistent/podman");
            let given = inspect_image(no_podman, &image, &cache).await.unwrap();
            assert_eq!(given.server.as_deref(), Some(server));
            images.push(given);
        }
        assert_ne!(images[0].id, images[1].id);
        for image in &images {
            let runs = crate::image_archive::path_of(&image.run).unwrap();
            assert_eq!(crate::utils::image_disk_digest(&runs).unwrap(), image.id);
        }
        // Both were read from copies nothing rewrites.
        let copies = std::fs::read_dir(&cache)
            .unwrap()
            .map(|it| it.unwrap().path());
        // Each has the lock of its image beside it.
        let copies = copies.filter(|path| path.extension() != Some("lock".as_ref()));
        assert_eq!(copies.count(), 2);
    }

    /// A coordinator without a broadcast checks no direct stream (`admit_keys` empty), and a
    /// fleet Minecraft tile with no keys refuses every view socket. Found by the host-image
    /// viewer-path acceptance (fleet/tools/viewer-acceptance.sh): every view socket closed with
    /// 1008 on a coordinator with no broadcast.
    #[test]
    fn a_server_gets_the_coordinators_key_without_a_broadcast() {
        let mut scene = SharedScene::new(&fleet_core::scene::Scene::new(1_000), 1.0);
        scene.mirror_keys = vec!["aa".repeat(32)];
        assert_eq!(tile_admit_keys(&scene), vec!["aa".repeat(32)]);
        scene.admit_keys = vec!["bb".repeat(32)];
        assert_eq!(tile_admit_keys(&scene), vec!["bb".repeat(32)]);
    }

    use super::*;

    #[test]
    fn a_minecraft_fleet_is_refused_when_a_neighbour_table_has_no_room_for_it() {
        let quiet = |r: Result<Vec<String>>| r.unwrap().is_empty();
        // The kernel's default limits hold today's fleets and not hundreds of servers.
        assert!(quiet(check_neighbour_room(4, 0, "1024\n", "1024\n")));
        let err = check_neighbour_room(512, 9, "1024\n", "16384\n")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(
                "--minecraft 512 needs room for 12376 IPv6 neighbour entries (24 for each \
                 server and their gold VM, 64 for the host) and the host's limit is 1024"
            ) && err.contains("net.ipv6.neigh.default.gc_thresh3 to 12376 or more"),
            "{err}"
        );
        // The value the message names is one the check then takes: it does not send an operator
        // to a limit that is still too low.
        assert!(quiet(check_neighbour_room(512, 0, "12376", "16384")));
        assert!(check_neighbour_room(512, 0, "12375", "16384").is_err());
        // It is above what 512 servers were counted holding (8,513 IPv6 entries), which the
        // limit this check once passed (4,096) was not.
        assert!(check_neighbour_room(512, 0, "4096", "16384").is_err());
        assert!(check_neighbour_room(512, 0, "8513", "16384").is_err());
        // The IPv4 table is counted too: 512 servers held 1,026 entries, over the kernel's 1024.
        let v4 = check_neighbour_room(512, 0, "32768", "1024")
            .unwrap_err()
            .to_string();
        assert!(
            v4.contains("needs room for 2116 IPv4 neighbour entries (4 for each")
                && v4.contains("net.ipv4.neigh.default.gc_thresh3 to 2116 or more"),
            "{v4}"
        );
        // the fleet host image's limits (fleet/ami/host/build.sh) hold 512 servers and more
        assert!(quiet(check_neighbour_room(512, 64, "32768\n", "32768\n")));
        assert!(quiet(check_neighbour_room(1300, 0, "32768", "32768")));
        assert!(check_neighbour_room(1400, 0, "32768", "32768").is_err());
        // a limit that is not a number is not room
        assert!(check_neighbour_room(8, 0, "", "16384").is_err());
        assert!(check_neighbour_room(8, 0, "16384", "x").is_err());
    }

    /// Only the Minecraft fleet's own need refuses. A host with 4 servers beside 64 potato
    /// players on the kernel's limits must still start its agent, with a warning.
    #[test]
    fn the_hosts_other_vms_are_warned_about_and_refuse_nothing() {
        let warnings = check_neighbour_room(4, 64, "1024", "1024").unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("64 other VMs beside its 4 Minecraft servers")
                && warnings[0].contains("IPv6")
                && warnings[0].contains("the table would need 1720")
                && warnings[0].contains("is 1024")
                && warnings[0].contains("A potato ring's entries rise with its wakes"),
            "{warnings:?}"
        );
        // however many: a warning for each table it could fill, never a refusal
        let many = check_neighbour_room(4, 1000, "1024", "1024").unwrap();
        assert_eq!(many.len(), 2, "{many:?}");
        assert!(many[1].contains("IPv4"), "{many:?}");
        // and none when the estimate fits
        assert!(check_neighbour_room(4, 30, "1024", "1024")
            .unwrap()
            .is_empty());
        assert!(check_neighbour_room(4, 64, "32768", "32768")
            .unwrap()
            .is_empty());
        // the Minecraft fleet's own need still refuses, whatever else runs
        assert!(check_neighbour_room(64, 0, "1024", "1024").is_err());
    }

    #[test]
    fn a_neighbour_limit_that_cannot_be_read_says_where_it_can_be() {
        let dir = tempfile::tempdir().unwrap();
        let there = dir.path().join("gc_thresh3");
        std::fs::write(&there, "16384\n").unwrap();
        assert_eq!(read_neighbour_limit(&there).unwrap(), "16384\n");
        // In a network namespace other than the host's first the file does not exist.
        let err = format!(
            "{:#}",
            read_neighbour_limit(&dir.path().join("absent")).unwrap_err()
        );
        assert!(
            err.contains("only in the host's initial network namespace") && err.contains("absent"),
            "{err}"
        );
    }

    fn cfg() -> MinecraftCfg {
        MinecraftCfg {
            count: 2,
            image: "localhost/fcvm-minecraft:fleet".into(),
            image_id: "abc".into(),
            server: None,
            mem_mib: 1024,
            cpus: 1,
            bots: 3,
            snapshot_dir: "/s".into(),
            tls_dir: Some("/run/fcvm-fleet/tls".into()),
            publish_tls: false,
            gold_deadline: Duration::from_secs(300),
            ready_deadline: Duration::from_secs(60),
            snapshot_deadline: Duration::from_secs(120),
            poll: Duration::from_millis(20),
            up_attempt: UP_PROBE_TIMEOUT,
            steady: 5,
            restores: 4,
            rootless: false,
            snapshot: None,
        }
    }

    #[test]
    fn the_gold_key_follows_the_image_and_the_vm_shape() {
        let a = cfg();
        let mut b = cfg();
        assert_eq!(a.gold_key(), b.gold_key());
        b.image_id = "abd".into();
        assert_ne!(a.gold_key(), b.gold_key());
        let mut c = cfg();
        c.mem_mib = 2048;
        assert_ne!(a.gold_key(), c.gold_key());
        // A gold that publishes guest port 443 is a different snapshot from one that does not.
        let mut d = cfg();
        d.publish_tls = true;
        assert_ne!(a.gold_key(), d.gold_key());
        assert!(
            a.gold_tag().starts_with("mc-gold-") && a.gold_tag().len() == "mc-gold-".len() + 12
        );
    }

    #[test]
    fn the_gold_boots_routed_with_its_bots_and_the_certificate() {
        let p = Place::routed("2001:db8::1:2".parse().unwrap(), None);
        let a = gold_argv(&cfg(), "2001:db8::/64", &p).join(" ");
        assert!(a.starts_with("podman run --name mc-gold --network routed --ipv6-prefix 2001:db8::/64 --ipv6-address 2001:db8::1:2"), "{a}");
        assert!(a.contains("--mem 1024 --cpu 1 --env MCTILE_BOTS=3"), "{a}");
        assert!(
            a.contains("--map /run/fcvm-fleet/tls:/run/fleet-tls:ro"),
            "{a}"
        );
        assert!(a.ends_with(" localhost/fcvm-minecraft:fleet"), "{a}");
    }

    #[test]
    fn a_server_restores_at_its_address_and_only_the_gold_snapshot_stops_its_source() {
        let p = Place::routed("2001:db8::7".parse().unwrap(), None);
        assert_eq!(
            restore_argv("mc-gold-x", "mc-3", "2001:db8::/64", &p, "0.0.0.0"),
            s(&[
                "snapshot",
                "run",
                "--snapshot",
                "mc-gold-x",
                "--name",
                "mc-3",
                "--ipv6-prefix",
                "2001:db8::/64",
                "--ipv6-address",
                "2001:db8::7",
                "--on-restore",
                RESTORE_HOOK
            ])
        );
        assert_eq!(
            snapshot_argv(42, "mc-gold-x", true)
                .last()
                .map(String::as_str),
            Some("--stop")
        );
        // A fork's snapshot never stops the source it copies.
        let fork = snapshot_argv(42, "mc-fork-mc-2-5", false);
        assert!(!fork.iter().any(|a| a == "--stop"));
        // It waits for a source whose own restore fcvm has not recorded as acknowledged yet.
        assert!(
            fork.windows(2).any(|w| w == ["--await-restore", "10"]),
            "{fork:?}"
        );
    }

    /// The guest ports a `--publish` list names.
    fn published_guest_ports(argv: &[String]) -> Vec<String> {
        argv.windows(2)
            .filter(|w| w[0] == "--publish")
            .map(|w| w[1].rsplit(':').next().unwrap().to_string())
            .collect()
    }

    #[test]
    fn every_port_a_restore_publishes_is_one_the_gold_published() {
        // `fcvm snapshot run --publish` moves a port the snapshot published and refuses any
        // other: a server publishing 443 from a gold that did not would never restore.
        let mut c = cfg();
        c.publish_tls = true;
        let gold = Place::routed("2001:db8::9".parse().unwrap(), Some(20212));
        let g = gold_argv(&c, "2001:db8::/64", &gold);
        assert_eq!(published_guest_ports(&g), vec!["443"]);
        // on loopback: the gold takes no viewers
        assert!(
            g.join(" ").contains("--publish 127.0.0.1:20212:443"),
            "{g:?}"
        );
        for (k, port) in [(0u16, 20212u16), (3, 20215)] {
            let p = Place::routed(format!("2001:db8::{}", 7 + k).parse().unwrap(), Some(port));
            let r = restore_argv("mc-gold-x", "mc-1", "2001:db8::/64", &p, "0.0.0.0");
            for port in published_guest_ports(&r) {
                assert!(
                    published_guest_ports(&g).contains(&port),
                    "{r:?} publishes {port}, the gold did not"
                );
            }
        }
        // Without the IPv4 path neither publishes.
        let plain = Place::routed("2001:db8::9".parse().unwrap(), None);
        assert!(published_guest_ports(&gold_argv(&cfg(), "2001:db8::/64", &plain)).is_empty());
    }

    #[test]
    fn a_rootless_servers_url_names_the_port_the_host_publishes() {
        let routed = Place::routed("2001:db8::2".parse().unwrap(), Some(21503));
        let rootless = Place::rootless("127.0.0.1:21001".parse().unwrap(), Some(21503));
        let url = |p: &Place, zone, host: &str| p.frame_url("mc-1", zone, host);
        assert_eq!(url(&routed, Some("z.test"), "h"), "wss://mc-1.z.test/view");
        assert_eq!(url(&routed, None, "h"), "ws://[2001:db8::2]:8080/view");
        assert_eq!(
            url(&rootless, Some("z.test"), "h"),
            "wss://mc-1.z.test:21503/view"
        );
        assert_eq!(url(&rootless, None, "h"), "ws://h:21001/view");
        assert_eq!(url(&rootless, None, "::1"), "ws://[::1]:21001/view");
    }

    #[test]
    fn a_rootless_server_publishes_the_tile_port_its_gold_published() {
        let mut c = cfg();
        c.rootless = true;
        c.tls_dir = None;
        let gold = Place::rootless("127.0.0.1:21004".parse().unwrap(), None);
        let g = gold_argv(&c, "", &gold);
        assert!(
            g.join(" ").starts_with(
                "podman run --name mc-gold --network rootless --publish 127.0.0.1:21004:8080 --mem"
            ),
            "{g:?}"
        );
        let p = Place::rootless("127.0.0.1:21001".parse().unwrap(), None);
        assert_eq!(
            restore_argv("mc-gold-x", "mc-1", "", &p, "0.0.0.0"),
            s(&[
                "snapshot",
                "run",
                "--snapshot",
                "mc-gold-x",
                "--name",
                "mc-1",
                "--publish",
                "0.0.0.0:21001:8080",
                "--on-restore",
                RESTORE_HOOK
            ])
        );
        // Given on IPv6, the address is bracketed, which is the form fcvm accepts.
        let six = restore_argv("mc-gold-x", "mc-1", "", &p, "::");
        assert!(six.contains(&"[::]:21001:8080".to_string()), "{six:?}");
        crate::network::types::PortMapping::parse("[::]:21001:8080").unwrap();
        // A restore moves a port its snapshot published, so a rootless server never restores a
        // routed gold, and a routed gold keeps the key it had before there was a rootless mode.
        assert_ne!(c.gold_key(), {
            let mut routed = c.clone();
            routed.rootless = false;
            routed.gold_key()
        });
    }

    #[test]
    fn a_server_publishes_its_view_socket_for_ipv4_viewers() {
        // A viewer with no IPv6 (an IPv4-only home network) cannot resolve or reach the tile's
        // own address; the host's public IPv4 at the server's TLS port is its way in.
        let p = Place::routed("2001:db8::7".parse().unwrap(), Some(20212));
        let a = restore_argv("mc-gold-x", "mc-3", "2001:db8::/64", &p, "0.0.0.0");
        let at = a
            .iter()
            .position(|x| x == "--publish")
            .expect("no --publish");
        assert_eq!(a[at + 1], "0.0.0.0:20212:443");
        assert_eq!(
            p.v4_path(Some("192.0.2.4")),
            (Some("192.0.2.4".to_string()), Some(20212))
        );
        // No public address, or no published port: no IPv4 path is reported.
        assert_eq!(p.v4_path(None), (None, None));
        let q = Place::routed("2001:db8::7".parse().unwrap(), None);
        assert_eq!(q.v4_path(Some("192.0.2.4")), (None, None));
        assert!(
            !restore_argv("mc-gold-x", "mc-3", "2001:db8::/64", &q, "0.0.0.0")
                .iter()
                .any(|x| x == "--publish")
        );
    }

    #[test]
    fn a_restored_tile_is_up_once_it_answers_with_a_chunk_and_every_bot() {
        let h = |ready, chunks, online| Health {
            ready,
            chunks,
            bots: Some(BotCount { online, wanted: 3 }),
            ..Default::default()
        };
        assert!(h(true, 10, 3).up());
        assert!(
            !h(true, 10, 2).up(),
            "a bot the restore disconnected is waited for"
        );
        assert!(!h(true, 0, 3).up());
        assert!(!h(false, 10, 3).up());
        assert!(
            !Health {
                ready: true,
                chunks: 10,
                ..Default::default()
            }
            .up(),
            "a tile that names no bots"
        );
    }

    /// A retired server's task can report after `assign` took its entry off the board (its
    /// launch's last report and the removal can fall in one poll of its `select!`), and a task
    /// its replacement aborts never reaches its own end: the status rows would go on calling a
    /// stopped server running. `supervise` clears the entry at both ends. The interleaving has
    /// no deterministic runtime test, so the two places are pinned in the source.
    #[test]
    fn supervise_clears_its_board_entry_at_both_ends() {
        let src = include_str!("minecraft.rs");
        let body = &src[src.find("async fn supervise(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        let clear = "ctx.board.lock().unwrap().remove(&ctx.index);";
        let first = body.find(clear).expect("cleared before its own reports");
        let last = body.rfind(clear).unwrap();
        assert!(first < last, "cleared at both ends");
        // before any report of its own, once the tasks it replaces have ended
        assert!(body.find("let _ = old.await;").unwrap() < first);
        assert!(first < body.find("ctx.report(").unwrap());
        // and last of all, after its VM is stopped
        assert!(body.rfind("ctx.stop(&mut l).await;").unwrap() < last);
        assert_eq!(body[last + clear.len()..].trim(), "");
    }

    /// A removal that began before the agent's stop ends before the sweep: one that ran after it
    /// would find no snapshot, and leave the lock file it made to look.
    ///
    /// RED BEFORE THE FIX: the stop did not wait for removals; here the snapshot was still there.
    #[tokio::test]
    async fn the_stop_waits_for_removals_and_then_sweeps() {
        let d = tempfile::tempdir().unwrap();
        let snap = d.path().join("mc-fork-mc-2-3-1");
        std::fs::create_dir_all(&snap).unwrap();
        std::fs::write(snap.join("config.json"), "{}").unwrap();
        let removals = Removals::default();
        drop(ForkSnapshot {
            dir: d.path().to_path_buf(),
            tag: "mc-fork-mc-2-3-1".into(),
            removals: removals.clone(),
        });
        // this runtime has one thread, and nothing has yielded to the removal yet
        assert!(snap.exists());
        removals.finish().await;
        assert!(!snap.exists());
        let src = include_str!("minecraft.rs");
        let stop = &src[src.find("pub async fn stop(mut self)").unwrap()..];
        let stop = &stop[..stop.find("\n    }\n").unwrap()];
        let last_server = stop.find("in self.retired").unwrap();
        let finish = stop.find("removals.finish()").unwrap();
        assert!(last_server < finish && finish < stop.find("sweep_fork_snapshots(").unwrap());
    }

    #[test]
    fn the_host_readings_come_from_proc() {
        let stat = "cpu  100 0 50 800 50 0 0 0 0 0\ncpu0 1 2 3 4 5 6 7 8 9 10\n";
        assert_eq!(cpu_busy_ticks(stat), Some(150));
        assert_eq!(cpu_busy_ticks("intr 1 2 3"), None);
        assert_eq!(cpu_busy_ticks(""), None);
        let meminfo =
            "MemTotal:       395264000 kB\nMemFree:        1000 kB\nMemAvailable:   374784000 kB\n";
        assert_eq!(mem_mib(meminfo), Some((386000, 20000)));
        assert_eq!(mem_mib("MemTotal: 1 kB\n"), None);
    }

    /// In a container the figures are its cgroup's: `/proc` shows the whole machine, which other
    /// containers share, and memory per server read from that was 2.5 GiB for a 95 MiB server.
    #[test]
    fn a_containers_readings_come_from_its_cgroup() {
        let stat = "anon 1887436800\nfile 3650722201\ninactive_file 3435973836\nactive_file 214748365\nslab 5\n";
        assert_eq!(cgroup_mem_mib("5760000000\n", stat), Some(2011));
        assert_eq!(cgroup_mem_mib("5760000000\n", "anon 1\n"), None);
        assert_eq!(cgroup_mem_mib("max\n", stat), None);
        assert_eq!(
            cgroup_cpu_usec("usage_usec 184792099\nuser_usec 164453117\n"),
            Some(184792099)
        );
        assert_eq!(cgroup_cpu_usec("user_usec 1\n"), None);
    }

    #[test]
    fn a_status_row_says_only_what_was_read() {
        let seen: BTreeMap<u32, Seen> = [
            (
                0,
                Seen {
                    phase: "running".into(),
                    first_chunk_at: Some(100_000),
                    launch_ms: Some(412),
                },
            ),
            (
                1,
                Seen {
                    phase: "restoring".into(),
                    first_chunk_at: None,
                    launch_ms: None,
                },
            ),
            // running, but its tile did not answer this second
            (
                3,
                Seen {
                    phase: "running".into(),
                    first_chunk_at: Some(90_000),
                    launch_ms: Some(700),
                },
            ),
        ]
        .into();
        let answered = Health {
            ready: true,
            tps: Some(20.0),
            players: Some(3),
            ..Default::default()
        };
        let rows = status_rows(4, &seen, &[Some(answered), None, None, None], 225_000);
        assert_eq!(rows.len(), 4 * fleet_core::minecraft::STATUS_ROW_BYTES);
        assert_eq!(rows[..8], [3, 200, 3, 0, 125, 0, 156, 1]);
        // restoring: no tick rate, no players, no age
        assert_eq!(rows[8..16], [1, 255, 255, 0, 255, 255, 255, 255]);
        // a place whose server has reported nothing
        assert_eq!(rows[16..24], [0, 255, 255, 0, 255, 255, 255, 255]);
        // no answer is no tick rate, not zero; its age and launch time are the agent's own
        assert_eq!(rows[24..32], [3, 255, 255, 0, 135, 0, 188, 2]);
    }

    #[test]
    fn the_gold_must_hold_the_tick_rate() {
        let h = |ready, tps| Health {
            ready,
            tps,
            ..Default::default()
        };
        assert!(h(true, Some(19.9)).steady());
        assert!(!h(true, Some(19.0)).steady());
        assert!(!h(true, None).steady());
        assert!(!h(false, Some(20.0)).steady());
    }

    /// The sweep removes a dead agent's fork snapshot with its generation lock and the stage
    /// lock a create took on it as a parent, and reads neither lock file as a tag.
    #[tokio::test]
    async fn the_sweep_removes_a_forks_lock_files() {
        let d = tempfile::tempdir().unwrap();
        let snap = d.path().join("mc-fork-mc-2-3");
        std::fs::create_dir_all(&snap).unwrap();
        std::fs::write(snap.join("config.json"), "{}").unwrap();
        std::fs::write(d.path().join("mc-fork-mc-2-3.lock"), "").unwrap();
        std::fs::write(d.path().join("mc-fork-mc-2-3.stage-lock"), "").unwrap();
        sweep_fork_snapshots(d.path()).await;
        let left: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(left.is_empty(), "the sweep left {left:?}");
    }

    /// A fork's snapshot is removed under its generation lock: while a create holds it (reading
    /// the snapshot as a second fork's parent) the removal waits, and the lock file stays.
    #[tokio::test]
    async fn removing_a_fork_snapshot_waits_for_its_generation_lock() {
        let d = tempfile::tempdir().unwrap();
        let snap = d.path().join("mc-fork-mc-2-3");
        std::fs::create_dir_all(snap.join("disk")).unwrap();
        std::fs::write(snap.join("config.json"), "{}").unwrap();
        let held = crate::commands::common::acquire_snapshot_dir_lock(&snap, false)
            .await
            .unwrap();
        let dir = d.path().to_path_buf();
        let removal = tokio::spawn(async move { remove_snapshot(&dir, "mc-fork-mc-2-3").await });
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(snap.exists(), "removed while a create held its lock");
        drop(held);
        tokio::time::timeout(Duration::from_secs(10), removal)
            .await
            .unwrap()
            .unwrap();
        assert!(!snap.exists());
        assert!(d.path().join("mc-fork-mc-2-3.lock").exists());
        // Removing again is quiet.
        remove_snapshot(d.path(), "mc-fork-mc-2-3").await;
    }
}
