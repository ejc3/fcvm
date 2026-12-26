//! `fcvm fleet agent`: runs one fcvm GPU VM per assigned slot on this host and reports
//! to the coordinator over newline-delimited JSON on stdin and stdout.

pub mod addr;
pub mod dial;
pub mod guest_reach;
pub mod inventory;
pub mod joinguard;
pub mod machine;
pub mod minecraft;
pub mod ports;
pub mod potato;
pub mod probe;
pub mod renders;
pub mod ring_cpus;
pub mod slot;
pub mod sni;
pub mod spot;
pub mod tls;
pub mod vm;
pub mod vmstats;
pub mod webproxy;
pub mod windows;

use crate::cli::FleetAgentArgs;
use crate::fleet::aggregate::{Layout, TileSpec};
use crate::fleet::lines::{spawn_writer, LineReader};
use anyhow::{Context, Result};
use fleet_core::protocol::{AgentMsg, AssignSlot, BudgetPlan, CoordMsg, SharedScene};
use fleet_core::state::Gpu;
use slot::{supervise, AgentCfg, Desired, SlotCtx};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, watch, Mutex};
use tokio::task::JoinHandle;

/// Starts mode's admission slots on a host, over all its stores: at 32 in one store a start
/// held its slot for 0.73 s on staging and the host verified 41 starts a second.
pub const STARTS_MAX_INFLIGHT: usize = 128;

/// The stores Starts mode spreads its clones over, each with its own namespace pool. Measured
/// on a 96-core arm64 host with 32 slots a store: one store without a pool 41.5 verified
/// starts a second, one with a pool 97.5, four with a pool each 147.9.
pub const STARTS_STORES: usize = 4;

/// Slots of each store's namespace pool: a store's admission slots plus as many again for the
/// VMs being torn down (`hand_to_reaping`), and room for the pool's own resets.
pub const STARTS_POOL_SLOTS: usize = 80;
const _: () = assert!(STARTS_POOL_SLOTS >= 2 * STARTS_MAX_INFLIGHT / STARTS_STORES);

/// The `fcvm fleet starts-demo` command the agent runs (`--listen` and the TLS arguments are
/// added by the caller).
fn starts_argv(
    fcvm: &std::path::Path,
    image: &str,
    rate: u32,
    memory_dir: &std::path::Path,
    data_dir: &std::path::Path,
) -> anyhow::Result<Vec<String>> {
    // `--stores` is one comma-separated value: a comma in the path would split it into more
    // stores, outside the data directory, each with its own admission slots.
    anyhow::ensure!(
        !data_dir.to_string_lossy().contains(','),
        "Starts mode cannot use a data directory whose path has a comma: {}",
        data_dir.display()
    );
    let stores: Vec<String> = (0..STARTS_STORES)
        .map(|i| {
            data_dir
                .join("starts")
                .join(format!("store-{i}"))
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let mut argv = vec![
        fcvm.to_string_lossy().into_owned(),
        "fleet".into(),
        "starts-demo".into(),
        "--idle-pause".into(),
        "--image".into(),
        image.to_string(),
        "--rate".into(),
        rate.to_string(),
        "--stores".into(),
        stores.join(","),
        "--max-inflight-per-store".into(),
        (STARTS_MAX_INFLIGHT / STARTS_STORES).to_string(),
        "--netpool-slots".into(),
        STARTS_POOL_SLOTS.to_string(),
    ];
    if !memory_dir.as_os_str().is_empty() {
        argv.push("--remember-memory-dir".into());
        argv.push(memory_dir.to_string_lossy().into_owned());
    }
    Ok(argv)
}

/// The CPUs for everything the agent runs but the potato ring, where the host plays one: those
/// off the ring's cores, since work on a ring CPU, or on the other thread of its core, slows
/// the ring's pace. None, for every CPU, where the host plays no ring, and, with a line in the
/// log, where the ring is not confined or too few CPUs are left.
fn cpus_beside_the_ring(
    ring: Option<Option<&ring_cpus::RingCgroup>>,
    cpu_root: &std::path::Path,
) -> Option<Vec<u32>> {
    let chosen = ring?
        .ok_or_else(|| "the ring is not confined to CPUs".to_string())
        .and_then(|ring| ring.beside(cpu_root));
    chosen
        .map_err(|reason| {
            tracing::warn!(%reason, "potato: the ring's cores are not kept free of the host's other work");
        })
        .ok()
}

/// Keep this process, and so everything it starts from here on, off the ring's cores
/// ([`cpus_beside_the_ring`]). The ring's own commands move to its CPUs as they start
/// ([`ring_cpus::RingCgroup::confine`]).
fn keep_off_the_ring(ring: Option<Option<&ring_cpus::RingCgroup>>) {
    let cpu_root = std::path::Path::new(crate::fleet::cpuset::CPU_SYSFS);
    let Some(cpus) = cpus_beside_the_ring(ring, cpu_root) else {
        return;
    };
    let list = crate::fleet::cpuset::cpu_list(&cpus);
    match crate::fleet::cpuset::pin_this_process(&cpus) {
        Ok(()) => {
            tracing::info!(cpus = %list, "potato: the host's other work is kept off the ring's cores")
        }
        Err(reason) => {
            tracing::warn!(cpus = %list, %reason, "potato: the ring's cores are not kept free of the host's other work")
        }
    }
}

pub struct Agent {
    pub host: String,
    pub gpus: Vec<Gpu>,
    /// Phones mode: the GPUs this host runs phones on (after `gpus` in the inventory).
    pub phones: Vec<Gpu>,
    pub capacity: usize,
    pub base_port: u16,
    pub cfg: AgentCfg,
    pub spot_notice_url: Option<String>,
    /// How often the spot notice URL is polled.
    pub spot_poll: Duration,
    /// Run an aggregator for this host's band.
    pub aggregate: Option<AggregateCfg>,
    /// Run the Starts split-flap showcase (`fcvm fleet starts-demo`) on this host.
    pub starts: Option<StartsCfg>,
    /// A file the host's boot writes once its store is mounted; its modification time is
    /// reported in the hello.
    pub store_ready_file: Option<std::path::PathBuf>,
    /// The host's boot times, sent in every hello ([`boot_times`]).
    pub boot: BTreeMap<String, u64>,
    /// Potato mode: the host's player VMs.
    pub potato: Option<potato::PotatoCfg>,
    /// Windows mode: the host's Windows sandboxes.
    pub windows: Option<windows::WindowsCfg>,
    /// Minecraft mode: the host's Minecraft servers.
    pub minecraft: Option<minecraft::MinecraftCfg>,
    /// Pages mode: the renders module, run while the coordinator orders it.
    pub renders: Option<renders::RendersCfg>,
    /// The IPv4 front on 443 (`sni.rs`): every place's IPv4 path is reported on its port.
    pub ipv4_front: Option<Arc<sni::Front>>,
    /// The host's facts and load, reported every few seconds; none reports nothing.
    pub machine: Option<machine::MachineCfg>,
}

/// The host's aggregator.
#[derive(Debug, Clone)]
pub struct AggregateCfg {
    /// Its plain listener's port on loopback (`--listen`): the layout, the stats, and the
    /// stream for readers on this host.
    pub port: u16,
    /// The command (`fcvm fleet aggregate ...`; `--listen` and the TLS arguments are added).
    pub argv: Vec<String>,
    /// Serving browsers with TLS.
    pub public: Option<AggregatePublic>,
}

/// Where the aggregator serves browsers, and what the agent reports of it.
#[derive(Debug, Clone)]
pub struct AggregatePublic {
    /// The certificate file (the renderers' `tls.json`).
    pub tls_file: std::path::PathBuf,
    /// The IPv4 port, on the publish address.
    pub v4_port: u16,
    /// The host's public IPv4 address, reported with `v4_port`.
    pub ipv4: Option<String>,
    /// Its own IPv6 address, served on 443 (the host must hold it).
    pub ipv6: Option<std::net::Ipv6Addr>,
}

impl AggregateCfg {
    /// The aggregator's command with its listeners: the plain one on loopback, those that serve
    /// browsers (TLS) on `publish_ip` and its own IPv6 address.
    pub fn command(&self, publish_ip: &str) -> (Vec<String>, String) {
        let listen = crate::fleet::plain::listen_addr(publish_ip, self.port);
        let mut argv = self.argv.clone();
        if let Some(p) = &self.public {
            argv.push("--tls-file".into());
            argv.push(p.tls_file.to_string_lossy().into_owned());
            argv.push("--tls-listen".into());
            argv.push(format!("{}:{}", bracket(publish_ip), p.v4_port));
            if let Some(a) = p.ipv6 {
                argv.push("--tls-listen".into());
                argv.push(format!("[{a}]:{}", tls::PORT));
            }
        }
        (argv, listen)
    }

    /// The message that reports it serving.
    pub fn report(&self, frame_url: String) -> AgentMsg {
        let p = self.public.as_ref();
        let ipv4 = p.and_then(|p| p.ipv4.clone());
        AgentMsg::Aggregate {
            frame_url,
            ipv6: p.and_then(|p| p.ipv6).map(|a| a.to_string()),
            v4_port: ipv4.as_ref().and(p.map(|p| p.v4_port)),
            ipv4,
        }
    }
}

/// The host's Starts split-flap showcase (`fcvm fleet starts-demo`).
#[derive(Debug, Clone)]
pub struct StartsCfg {
    /// The host runs nothing else (`--starts-only`), and its hello says so.
    pub only: bool,
    /// Its plain listener's port on loopback (`--listen`): `/healthz` and readers on this host.
    pub port: u16,
    /// The command (`fcvm fleet starts-demo ...`; `--listen` and the TLS arguments are added).
    pub argv: Vec<String>,
    /// The starts a second in `argv`, which the report states.
    pub rate: u32,
    /// Serving browsers with TLS (same wildcard cert and dual-stack model as the aggregator).
    pub public: Option<AggregatePublic>,
}

impl StartsCfg {
    /// The starts-demo command with its listeners, as [`AggregateCfg::command`]'s.
    pub fn command(&self, publish_ip: &str) -> (Vec<String>, String) {
        let listen = crate::fleet::plain::listen_addr(publish_ip, self.port);
        let mut argv = self.argv.clone();
        if let Some(p) = &self.public {
            argv.push("--tls-file".into());
            argv.push(p.tls_file.to_string_lossy().into_owned());
            argv.push("--tls-listen".into());
            argv.push(format!("{}:{}", bracket(publish_ip), p.v4_port));
            if let Some(a) = p.ipv6 {
                argv.push("--tls-listen".into());
                argv.push(format!("[{a}]:{}", tls::PORT));
            }
        }
        (argv, listen)
    }

    /// The message that reports it serving.
    pub fn report(&self, stream_url: String) -> AgentMsg {
        let p = self.public.as_ref();
        let ipv4 = p.and_then(|p| p.ipv4.clone());
        AgentMsg::Starts {
            stream_url,
            ipv6: p.and_then(|p| p.ipv6).map(|a| a.to_string()),
            v4_port: ipv4.as_ref().and(p.map(|p| p.v4_port)),
            ipv4,
            rate: Some(self.rate),
        }
    }
}

/// Post the admission keys to the demo at `base`, or say why it did not take them.
async fn post_admit_keys(
    http: &reqwest::Client,
    base: &str,
    token: &str,
    keys: &[String],
) -> Result<(), String> {
    let r = http
        .post(format!("{base}/admit-keys"))
        .bearer_auth(token)
        .json(&keys)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = r.status();
    if status.is_success() {
        return Ok(());
    }
    Err(format!("{status}: {}", r.text().await.unwrap_or_default()))
}

/// The keys to give the demo for a scene's `keys`: a list with no usable one gives way to the last
/// that had one (`held`), so a demo started again admits the viewers the one before it did.
fn demo_keys(held: &mut Vec<String>, keys: Vec<String>) -> Vec<String> {
    if crate::fleet::coord::admission::AdmitKey::any_in(&keys) {
        held.clone_from(&keys);
    }
    if held.is_empty() {
        keys
    } else {
        held.clone()
    }
}

/// The first wait before admission keys the demo did not take are posted again; it doubles up to
/// [`KEYS_RETRY_MOST`] until it takes them or a scene brings others.
const KEYS_RETRY: Duration = Duration::from_millis(250);
const KEYS_RETRY_MOST: Duration = Duration::from_secs(30);

/// Keep `argv` (`fcvm fleet starts-demo ...`; `--listen <listen>` is added) running, push the
/// coordinator's admission keys from `scene_rx` whenever the child starts or the scene rotates,
/// call `on_ready` when it has taken them, and call `on_stopped` whenever a previously ready
/// child exits or fails to restart so the coordinator retracts stale endpoints. A ready child
/// that refuses a later list stays ready: it keeps the keys it has and the viewers they admit.
async fn supervise_starts(
    argv: Vec<String>,
    listen: String,
    mut scene_rx: watch::Receiver<Option<SharedScene>>,
    on_ready: impl Fn() + Send + 'static,
    on_stopped: impl Fn() + Send + 'static,
) {
    let http = crate::tls_provider::client_builder()
        .no_proxy()
        .build()
        .expect("an HTTP client");
    let base = format!("http://{listen}");
    let token = uuid::Uuid::new_v4().simple().to_string();
    let mut backoff = Duration::from_secs(1);
    let mut reported_ready = false;
    let mut held = Vec::new();
    loop {
        let started = std::time::Instant::now();
        let mut cmd = tokio::process::Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .args(["--listen", &listen])
            .env(crate::fleet::starts::ADMIT_TOKEN_ENV, &token)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit())
            .kill_on_drop(true);
        crate::fleet::aggregate::child::arm_pdeathsig(cmd.as_std_mut());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(cmd = ?argv, error = %e, "cannot start starts-demo");
                if reported_ready {
                    on_stopped();
                    reported_ready = false;
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(30));
                continue;
            }
        };
        // First boot creates the base snapshot (~5-15 s on NVMe); allow up to 120 s before
        // giving up on startup, exiting immediately if the child dies early.
        let mut ready = false;
        for _ in 0..1200 {
            if http
                .get(format!("{base}/healthz"))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                ready = true;
                break;
            }
            if child.try_wait().ok().flatten().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if ready {
            let mut pending_keys = scene_rx
                .borrow_and_update()
                .as_ref()
                .map(|s| demo_keys(&mut held, s.admit_keys.clone()));
            let mut initial_keys_delivered = false;
            let mut retry_after: Option<tokio::time::Instant> = None;
            let mut wait = KEYS_RETRY;
            // Why the last post failed: logged once until it changes.
            let mut refused: Option<String> = None;
            loop {
                if retry_after.is_none() {
                    if let Some(keys) = pending_keys.clone() {
                        match post_admit_keys(&http, &base, &token, &keys).await {
                            Ok(()) => {
                                pending_keys = None;
                                refused = None;
                                wait = KEYS_RETRY;
                                initial_keys_delivered = true;
                                if !reported_ready {
                                    on_ready();
                                    reported_ready = true;
                                }
                            }
                            Err(e) => {
                                if refused.as_ref() != Some(&e) {
                                    tracing::warn!(
                                        error = %e,
                                        "starts-demo did not take the admission keys; retrying"
                                    );
                                    refused = Some(e);
                                }
                                retry_after = Some(tokio::time::Instant::now() + wait);
                                wait = (wait * 2).min(KEYS_RETRY_MOST);
                            }
                        }
                    }
                }
                tokio::select! {
                    status = child.wait() => {
                        tracing::warn!(?status, "starts-demo exited");
                        break;
                    }
                    changed = scene_rx.changed() => {
                        if changed.is_err() {
                            let _ = child.kill().await;
                            if reported_ready {
                                on_stopped();
                            }
                            return;
                        }
                        if let Some(keys) = scene_rx
                            .borrow_and_update()
                            .as_ref()
                            .map(|s| demo_keys(&mut held, s.admit_keys.clone()))
                        {
                            // A scene comes for other reasons too: the same keys wait their turn.
                            if pending_keys.as_ref() != Some(&keys) {
                                pending_keys = Some(keys);
                                retry_after = None;
                                wait = KEYS_RETRY;
                            }
                        }
                    }
                    _ = async {
                        match retry_after {
                            Some(deadline) => tokio::time::sleep_until(deadline).await,
                            None => std::future::pending().await,
                        }
                    } => {
                        retry_after = None;
                    }
                }
                let _ = initial_keys_delivered;
            }
            if reported_ready {
                on_stopped();
                reported_ready = false;
            }
        } else {
            let _ = child.kill().await;
            if reported_ready {
                on_stopped();
                reported_ready = false;
            }
        }
        if started.elapsed() >= Duration::from_secs(60) {
            backoff = Duration::from_secs(1);
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

/// An IPv6 literal in brackets, for `<address>:<port>`.
fn bracket(ip: &str) -> String {
    if ip.contains(':') && !ip.starts_with('[') {
        format!("[{ip}]")
    } else {
        ip.to_string()
    }
}

/// The modification time of `path` in Unix milliseconds, if it exists.
fn mtime_ms(path: &std::path::Path) -> Option<u64> {
    let t = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as u64)
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The host's boot times for the hello (`AgentMsg::Hello::boot`), Unix milliseconds:
/// `kernel_started_at` from `uptime` (the first field of `/proc/uptime`) read at `now`,
/// `agent_started_at`, and every `*_at` number in the store-ready file, a JSON object the
/// host's store unit writes (`fleet/ami/host/store.sh`: `store_started_at`,
/// `store_mounted_at`). A file that is not such an object adds nothing.
pub fn boot_times(
    uptime: Option<&str>,
    now: u64,
    agent_started_at: u64,
    store_ready: Option<&str>,
) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    if let Some(up) = uptime
        .and_then(|u| u.split_whitespace().next())
        .and_then(|u| u.parse::<f64>().ok())
        .filter(|u| u.is_finite() && *u >= 0.0)
    {
        out.insert(
            "kernel_started_at".into(),
            now.saturating_sub((up * 1000.0) as u64),
        );
    }
    out.insert("agent_started_at".into(), agent_started_at);
    if let Some(serde_json::Value::Object(o)) =
        store_ready.and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok())
    {
        for (k, v) in o {
            if let (true, Some(t)) = (k.ends_with("_at"), v.as_u64()) {
                out.insert(k, t);
            }
        }
    }
    out
}

pub async fn run(args: FleetAgentArgs) -> Result<()> {
    let started_at = unix_ms();
    if args.renders {
        crate::fleet::renders::refuse_root()?;
    }
    ports::check_aggregate(args.tls_publish_base, args.aggregate_tls_port)?;
    let host = match args.host {
        Some(h) => h,
        None if args.host_from_imds => crate::fleet::coord::aws::imds("instance-id")
            .await
            .context("reading the instance id")?,
        None => std::fs::read_to_string("/proc/sys/kernel/hostname")
            .context("reading the host name")?
            .trim()
            .to_string(),
    };
    let mut gpus = match &args.gpus {
        Some(spec) => inventory::parse_gpus(spec)?,
        None => inventory::vfio_gpus(&args.sysfs_root)?,
    };
    // Pages mode's host and a Starts-only host offer nothing of the wall's: the coordinator
    // refuses a hello that says both (`hello_fits`), so say so here, before anything starts.
    let not_the_walls = if args.renders {
        Some("--renders runs pages mode")
    } else if args.starts_only {
        Some("--starts-only runs only the Starts demo")
    } else {
        None
    };
    if let Some(role) = not_the_walls {
        if let Some(conflict) = wall_conflict(
            gpus.len(),
            args.phones,
            args.windows,
            args.minecraft,
            args.potato_players,
        ) {
            anyhow::bail!("{role} and offers nothing of the wall's, but this agent has {conflict}");
        }
    }
    // Phones mode: the last --phones GPUs run phones, the rest the wall.
    anyhow::ensure!(
        args.phones <= gpus.len(),
        "--phones {} but this host has {} GPUs",
        args.phones,
        gpus.len()
    );
    let phones = gpus.split_off(gpus.len() - args.phones);
    let phone = match (
        &args.phone_image,
        &args.phone_aosp,
        &args.phone_emulator,
        &args.phone_apk,
    ) {
        (Some(image), Some(aosp), Some(emulator), Some(apk)) if args.phones > 0 => {
            Some(vm::PhoneCfg {
                image: image.clone(),
                aosp: aosp.clone(),
                emulator: emulator.clone(),
                apk: apk.clone(),
                snapshot: args.phone_snapshot.clone(),
                browser_apk: args.phone_browser_apk.clone(),
            })
        }
        _ => None,
    };
    // The phones' browser reaches the web only through this proxy (webproxy.rs): it runs as
    // long as the agent does, and a phone VM forwards its port to it.
    if let Some(p) = phone.as_ref().filter(|p| p.browser_apk.is_some()) {
        vm::check_browser_apk(p)?;
        let addr = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, webproxy::PORT));
        drop(webproxy::spawn(addr).await?);
    }
    if gpus.is_empty() {
        tracing::warn!("no NVIDIA GPU is bound to vfio-pci; this host will run no slot");
    }
    // The renderers' certificate: fetched once before any VM starts, then kept current.
    let mut fcvm_args = args.fcvm_args.clone();
    let scene_token = crate::fleet::coord::scene_token::SceneToken::default();
    let tls_source = match (&args.tls_secret, &args.tls_file) {
        (Some(secret), _) => {
            let region = match &args.secret_region {
                Some(r) => r.clone(),
                None => crate::fleet::coord::aws::imds("placement/region")
                    .await
                    .context("reading the instance's region (or pass --secret-region)")?,
            };
            let secrets = crate::fleet::coord::secrets::Secrets::new(&region)?;
            Some(tls::Source::Secret(secrets, secret.clone()))
        }
        (None, Some(file)) => Some(tls::Source::File(file.clone())),
        (None, None) => None,
    };
    let tls_on = tls_source.is_some();
    if let Some(source) = tls_source {
        tls::refresh(&source, &args.tls_dir, &scene_token).await?;
        fcvm_args.extend(tls::vm_args(&args.tls_dir));
        tokio::spawn(tls::run(source, args.tls_dir.clone(), scene_token.clone()));
    }
    let ipv6_prefix = match (&args.ipv6_prefix, args.ipv6_prefix_from_imds) {
        (Some(p), _) => Some(addr::Prefix::parse(p)?),
        (None, true) => Some(addr::from_imds().await?),
        (None, false) => None,
    };
    addr::check_routed_user(ipv6_prefix.is_some(), nix::unistd::geteuid().is_root())?;
    let public_ipv4 = if args.public_ipv4_from_imds {
        Some(
            crate::fleet::coord::aws::imds("public-ipv4")
                .await
                .context("reading the host's public IPv4 address")?,
        )
    } else {
        None
    };
    // Only a host that reads its instance id from the metadata service is on EC2; it tells
    // viewers its region, never the id. A host the service does not answer for shows none.
    let place = if args.host_from_imds {
        match crate::fleet::coord::aws::imds("placement/region").await {
            Ok(region) => fleet_core::protocol::place_label(region.trim()),
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "cannot read the host's region; its tiles show no place");
                None
            }
        }
    } else {
        None
    };
    // A host that publishes an IPv4 path publishes it on the front's port, by server name.
    let ipv4_front = match (&public_ipv4, args.tls_publish_base) {
        (Some(_), Some(_)) => {
            let ip: std::net::Ipv4Addr = args.publish_ip.parse().with_context(|| {
                format!(
                    "the IPv4 front listens on --publish-ip, which must be an IPv4 address, not {}",
                    args.publish_ip
                )
            })?;
            let port = ports::declared().gpu_host_ipv4.sni_port;
            Some(
                sni::Front::bind_with_starts(
                    (ip, port).into(),
                    port,
                    fleet_core::state::aggregate_id(&host),
                    fleet_core::state::starts_id(&host),
                )
                .await?,
            )
        }
        _ => None,
    };
    let fcvm = match args.fcvm {
        Some(p) => p,
        None => std::env::current_exe().context("locating this fcvm binary")?,
    };
    let potato = if args.potato_players > 0 {
        let net = match &ipv6_prefix {
            Some(prefix) => {
                prefix.player_address(args.potato_players - 1)?;
                potato::Net::Routed(prefix.clone())
            }
            // The host ports after every other place's: the GPUs' and the phones', the
            // sandboxes', the Minecraft servers' and their gold VM's.
            None => {
                let before = gpus.len()
                    + phones.len()
                    + args.windows as usize
                    + args.minecraft as usize
                    + usize::from(args.minecraft > 0);
                potato::Net::Rootless {
                    ports_from: u16::try_from(before)
                        .ok()
                        .and_then(|n| args.base_port.checked_add(n))
                        .context("--base-port leaves no port for the potato players")?,
                    players: args.potato_players,
                }
            }
        };
        net.host_ports()?;
        let cpus = ring_cpus::allotment(args.potato_cpus)?;
        let cgroup = match ring_cpus::RingCgroup::for_this_agent(cpus) {
            Ok(cgroup) => {
                tracing::info!(cpus = ?cgroup.cpus(), "potato: the ring is confined to these CPUs");
                Some(Arc::new(cgroup))
            }
            Err(reason) => {
                tracing::warn!(cpus, %reason, "potato: the ring is not confined to host CPUs; the allotment only caps the machines not asleep");
                None
            }
        };
        Some(potato::PotatoCfg {
            fcvm: fcvm.clone(),
            image: args.potato_image.clone(),
            players: args.potato_players,
            net,
            mem_mib: args.potato_mem,
            sleep_memory_dir: Some(args.potato_sleep_memory_dir.clone())
                .filter(|dir| !dir.as_os_str().is_empty()),
            sleep_memory_cap_mib: match args.potato_sleep_memory_cap_mib {
                0 => 2 * u64::from(args.potato_players) * u64::from(args.potato_mem),
                cap => cap,
            },
            cpus,
            cgroup,
        })
    } else {
        None
    };
    let windows = match &args.windows_image {
        Some(dir) if args.windows > 0 => {
            let manifest = windows::Manifest::read(dir)?;
            for f in ["disk.raw", "CLOUDHV.fd", "sandbox-password"] {
                anyhow::ensure!(
                    dir.join(f).is_file(),
                    "--windows-image {} has no {f}",
                    dir.display()
                );
            }
            anyhow::ensure!(
                args.windows_idle_cpu > 0.0 && args.windows_idle_cpu < 1.0,
                "--windows-idle-cpu {} is not a share of one core between 0 and 1",
                args.windows_idle_cpu
            );
            // The build every sandbox of this agent runs on: the agent's fcvm commands
            // resolve it the same way, from the same config and environment.
            let ch = crate::commands::common::find_cloud_hypervisor()
                .context("the Windows sandboxes run on Cloud Hypervisor")?;
            let vmm = crate::commands::common::cloud_hypervisor_version(&ch)
                .with_context(|| format!("{} failed `--version`", ch.display()))?;
            Some(windows::WindowsCfg {
                gold_key: windows::gold_key(dir, &manifest, &vmm)?,
                image_check: Duration::from_secs(60),
                bridge_stop: Duration::from_secs(10),
                count: args.windows,
                image_dir: dir.clone(),
                manifest,
                bridge_image: args.windows_bridge_image.clone(),
                podman: args.windows_podman.clone(),
                state_dir: args.windows_state_dir.clone(),
                snapshot_dir: args.windows_snapshot_dir.clone(),
                proc_root: "/proc".into(),
                idle_cpu: args.windows_idle_cpu,
                idle_for: windows::IDLE_WINDOW,
                gold_healthy_deadline: Duration::from_secs(600),
                logon_deadline: Duration::from_secs(300),
                idle_deadline: Duration::from_secs(300),
                snapshot_deadline: Duration::from_secs(600),
                start_timeout: Duration::from_secs(args.start_timeout_secs),
                poll: Duration::from_millis(100),
                tls_dir: tls_on.then(|| args.tls_dir.clone()),
            })
        }
        _ => None,
    };
    let minecraft = if args.minecraft > 0 {
        // The neighbour tables bound routed servers only, and a rootless agent may run where the
        // limits cannot be read (docs/fleet/minecraft.md, "Without an IPv6 prefix").
        if ipv6_prefix.is_some() {
            // Everything else this agent may run shares the host's neighbour tables: a wall tile
            // for each place, the phones, the potato players and the sandboxes. They refuse
            // nothing and are only warned about.
            let other_vms = args.capacity.unwrap_or(gpus.len())
                + phones.len()
                + args.potato_players as usize
                + args.windows as usize;
            for warning in minecraft::check_neighbour_room(
                args.minecraft,
                u32::try_from(other_vms).unwrap_or(u32::MAX),
                &minecraft::read_neighbour_limit(std::path::Path::new(minecraft::NEIGH_LIMIT))?,
                &minecraft::read_neighbour_limit(std::path::Path::new(minecraft::NEIGH_LIMIT_V4))?,
            )? {
                tracing::warn!(target: "fcvm::fleet::minecraft", "{warning}");
            }
        }
        let rootless = ipv6_prefix.is_none();
        let publish_tls = tls_on && args.tls_publish_base.is_some();
        let tls_dir = tls_on.then(|| args.tls_dir.clone());
        // What the fcvm this agent runs uses, from the same environment, unless told otherwise.
        let snapshot_dir = args
            .minecraft_snapshot_dir
            .clone()
            .unwrap_or_else(crate::paths::snapshot_dir);
        let image = match &args.minecraft_snapshot {
            Some(tag) => {
                let record = minecraft::given_gold(
                    &snapshot_dir,
                    tag,
                    rootless,
                    tls_dir.as_deref(),
                    publish_tls,
                )?;
                minecraft::Image {
                    run: args.minecraft_image.clone(),
                    id: String::new(),
                    server: record.server,
                }
            }
            None => {
                let (podman, cache) = (&args.windows_podman, crate::paths::image_cache_dir());
                minecraft::inspect_image(podman, &args.minecraft_image, &cache).await?
            }
        };
        Some(minecraft::MinecraftCfg {
            count: args.minecraft,
            image: image.run,
            image_id: image.id,
            server: image.server,
            mem_mib: args.minecraft_mem,
            cpus: args.minecraft_cpus,
            bots: args.minecraft_bots,
            snapshot_dir,
            tls_dir,
            publish_tls,
            gold_deadline: Duration::from_secs(300),
            ready_deadline: Duration::from_secs(60),
            snapshot_deadline: Duration::from_secs(120),
            poll: Duration::from_millis(20),
            up_attempt: minecraft::UP_PROBE_TIMEOUT,
            steady: 5,
            restores: minecraft::restores_at_once(
                std::thread::available_parallelism().map_or(1, |n| n.get()),
            ),
            host_cpus: std::thread::available_parallelism()
                .ok()
                .map(|n| n.get() as u32),
            rootless,
            snapshot: args.minecraft_snapshot.clone(),
        })
    } else {
        None
    };
    // Only a host that reads its instance id from the metadata service is on EC2.
    let instance_type = if args.host_from_imds {
        match crate::fleet::coord::aws::imds("instance-type").await {
            Ok(t) => Some(t.trim().to_string()),
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "cannot read the instance type; the hello and the machine report leave it out");
                None
            }
        }
    } else {
        None
    };
    let mut renders_harness_cpus: Vec<u32> = Vec::new();
    let mut frames_probe: Vec<std::net::SocketAddr> = Vec::new();
    let renders = if args.renders {
        let mut module = crate::fleet::renders::agent_args(&args.renders_args)?;
        renders_harness_cpus = crate::fleet::renders::harness_cpus(&module)?;
        let mut host = crate::fleet::renders::this_host(&module, instance_type.as_deref())?;
        // With a certificate the module serves its frame socket to viewers: on port 443 of the
        // IPv6 address a root unit put on the host (the agent only binds it), and on the
        // declared IPv4 port behind the front.
        if tls_on {
            let ipv6 = match (args.frames_ipv6, args.frames_ipv6_from_imds) {
                (Some(a), _) => Some(a),
                (None, true) => Some(addr::from_imds().await?.aggregator_address()),
                (None, false) => None,
            };
            let v4_port = args
                .tls_publish_base
                .map(|b| ports::port(b, ports::Mode::Renders, 0))
                .transpose()?;
            renders::serve_frames(
                &mut module,
                &mut host,
                args.tls_dir.join(tls::FILE),
                ipv6,
                &args.publish_ip,
                v4_port,
                public_ipv4.clone(),
            );
            // The proxied listener takes only headers carrying the front's token. With no
            // front, nothing relays to it, and a token nobody holds refuses every header.
            module.frames_front_token = Some(
                ipv4_front
                    .as_ref()
                    .map_or_else(crate::fleet::renders::wire::FrontToken::random, |f| {
                        f.frame_token()
                    }),
            );
            frames_probe = module
                .frames_tls_listen
                .iter()
                .chain(&module.frames_proxied_listen)
                .map(|a| {
                    a.parse::<std::net::SocketAddr>()
                        .with_context(|| format!("the frame socket's listener {a}"))
                })
                .collect::<Result<_>>()?;
        }
        // The module runs this binary, as `fcvm fleet renders-bench` does: its reaper is
        // `fleet renders-reap` of the same build.
        let exe = std::env::current_exe().context("locating this fcvm binary")?;
        Some(renders::RendersCfg::module(module, exe, host))
    } else {
        None
    };
    // A renders host that serves viewers confines the agent's own cgroup, which holds the IPv4
    // front's connections, to the harness's CPUs (`--cpus-harness`) and [`renders::AGENT_MEMORY_MAX`].
    if args.renders && tls_on {
        renders::relays_only_the_frame_socket(
            gpus.len(),
            phones.len(),
            windows.is_some(),
            minecraft.is_some(),
            args.aggregate_port.is_some(),
        )?;
        let unit = crate::fleet::cpuset::Unit::for_this_process()
            .map_err(anyhow::Error::msg)
            .context("the renders agent's limits need its delegated unit")?;
        let cpus = renders::confine_agent_cpus(&unit, &renders_harness_cpus)?;
        let cgroup = renders::limit_agent_memory(&unit)?;
        tracing::info!(
            cgroup = %cgroup.display(),
            cpus = ?cpus.cpus(),
            memory_max = renders::AGENT_MEMORY_MAX,
            "the agent's own cgroup is confined to the harness CPUs and its memory limit"
        );
    }
    // after what counted the host's CPUs above, and before anything is started
    keep_off_the_ring(potato.as_ref().map(|p| p.cgroup.as_deref()));
    let starts = if !args.renders {
        if let (Some(image), Some(rate)) = (args.starts_image.as_ref(), args.starts_rate) {
            let argv = starts_argv(
                &fcvm,
                image,
                rate,
                &args.starts_memory_dir,
                &crate::paths::data_dir(),
            )?;
            let v4_port = if tls_on {
                args.tls_publish_base
                    .and_then(|b| ports::port(b, ports::Mode::Starts, 0).ok())
            } else {
                None
            };
            let ipv6 = ipv6_prefix
                .as_ref()
                .map(addr::Prefix::starts_address)
                .transpose()?;
            let public = v4_port.map(|v4_port| AggregatePublic {
                tls_file: args.tls_dir.join(tls::FILE),
                v4_port,
                ipv4: public_ipv4.clone(),
                ipv6,
            });
            Some(StartsCfg {
                only: args.starts_only,
                port: args.starts_port,
                argv,
                rate,
                public,
            })
        } else {
            None
        }
    } else {
        None
    };
    let agent = Agent {
        renders,
        ipv4_front,
        machine: Some(machine::MachineCfg::host(instance_type)),
        minecraft,
        windows,
        potato,
        starts,
        host,
        capacity: args.capacity.unwrap_or(gpus.len()),
        gpus,
        phones,
        base_port: args.base_port,
        cfg: AgentCfg {
            fcvm,
            image: args.image,
            extra_args: fcvm_args,
            frame_host: args.frame_host.unwrap_or_else(|| args.publish_ip.clone()),
            ipv6_prefix: ipv6_prefix.clone(),
            frame_zone: args.frame_zone,
            tls_publish_base: args.tls_publish_base,
            public_ipv4: public_ipv4.clone(),
            place,
            publish_ip: args.publish_ip,
            sysfs_root: args.sysfs_root,
            start_timeout: Duration::from_secs(args.start_timeout_secs),
            stop_grace: Duration::from_secs(30),
            scene_token,
            gpu_free_timeout: Duration::from_secs(30),
            health_interval: Duration::from_secs(1),
            backoff_min: Duration::from_secs(1),
            backoff_max: Duration::from_secs(30),
            stable_after: Duration::from_secs(60),
            scrub: args.scrub,
            scrub_timeout: Duration::from_secs(120),
            quarantine_after: 3,
            gone_for: slot::GONE_FOR,
            phone,
        },
        spot_notice_url: args.spot_notice_url,
        spot_poll: Duration::from_secs(5),
        store_ready_file: args.store_ready_file.clone(),
        boot: boot_times(
            std::fs::read_to_string("/proc/uptime").ok().as_deref(),
            unix_ms(),
            started_at,
            args.store_ready_file
                .as_deref()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .as_deref(),
        ),
        aggregate: args.aggregate_port.map(|port| {
            let mut argv = vec![
                std::env::current_exe()
                    .map(|e| e.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| "fcvm".into()),
                "fleet".into(),
                "aggregate".into(),
            ];
            argv.extend(args.aggregate_args.iter().cloned());
            AggregateCfg {
                port,
                argv,
                public: args.aggregate_tls_port.map(|v4_port| AggregatePublic {
                    tls_file: args.tls_dir.join(tls::FILE),
                    v4_port,
                    ipv4: public_ipv4.clone(),
                    ipv6: ipv6_prefix.as_ref().map(addr::Prefix::aggregator_address),
                }),
            }
        }),
    };
    // The aggregator listens on its own IPv6 address, so the host must hold it first.
    if let Some(a) = agent
        .aggregate
        .as_ref()
        .and_then(|a| a.public.as_ref())
        .and_then(|p| p.ipv6)
    {
        addr::add_host_address(a).await?;
    }
    // Every address and port the frame socket listens on, bound once before anything starts,
    // so an agent that could not serve viewers says so at its start.
    for a in &frames_probe {
        addr::probe_listen(*a)?;
    }
    // The starts server listens on its own IPv6 address, so the host must hold it first.
    if let Some(a) = agent
        .starts
        .as_ref()
        .and_then(|s| s.public.as_ref())
        .and_then(|p| p.ipv6)
    {
        addr::add_host_address(a).await?;
    }
    // Before the first VM. A host whose modes are all rootless has no VM the rules are for.
    let routed_vms = !agent.gpus.is_empty()
        || !agent.phones.is_empty()
        || agent.minecraft.is_some()
        || agent.potato.is_some();
    let reach = match &agent.cfg.ipv6_prefix {
        Some(prefix) if routed_vms => {
            Some(guest_reach::GuestReach::load(prefix, agent.potato.is_some()).await?)
        }
        _ => None,
    };
    let served = connect(agent, args.dial, &args.access_secret, &args.secret_region).await;
    if let Some(reach) = reach {
        reach.remove().await;
    }
    served
}

/// Serve the coordinator until its connection ends: the one at `dial`, reached with the
/// credentials in `access_secret`, or the one on this process's standard input and output.
async fn connect(
    agent: Agent,
    dial: Option<String>,
    access_secret: &Option<String>,
    secret_region: &Option<String>,
) -> Result<()> {
    let Some(url) = dial else {
        return serve(agent, tokio::io::stdin(), tokio::io::stdout()).await;
    };
    let mut headers = Vec::new();
    if let Some(secret) = access_secret {
        let region = match secret_region {
            Some(r) => r.clone(),
            None => crate::fleet::coord::aws::imds("placement/region")
                .await
                .context("reading the instance's region (or pass --secret-region)")?,
        };
        let v: serde_json::Value = serde_json::from_str(
            &crate::fleet::coord::secrets::Secrets::new(&region)?
                .get(secret)
                .await?,
        )
        .with_context(|| format!("secret {secret} is not JSON"))?;
        let field = |k: &str| {
            v.get(k)
                .and_then(|x| x.as_str())
                .map(str::to_string)
                .with_context(|| format!("secret {secret} has no {k}"))
        };
        headers.push(("CF-Access-Client-Id".to_string(), field("client_id")?));
        headers.push((
            "CF-Access-Client-Secret".to_string(),
            field("client_secret")?,
        ));
    }
    dial::run(agent, dial::DialCfg::new(url, headers)).await
}

struct SlotHandle {
    sbdf: String,
    desired: watch::Sender<Desired>,
    task: JoinHandle<()>,
}

/// Run the agent over one connection until the coordinator closes it, then stop every VM.
pub async fn serve<R, W>(agent: Agent, input: R, output: W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut ports = HashMap::new();
    // Ports and addresses by inventory index, the wall's GPUs first, then the phones'.
    let all: Vec<Gpu> = agent.gpus.iter().chain(&agent.phones).cloned().collect();
    // The TLS host ports, from fleet/published-ports.json: each mode in its own range.
    let tls = ports::allocate(
        agent.cfg.tls_publish_base,
        all.len(),
        agent.windows.as_ref().map_or(0, |w| w.count) as usize,
        agent.minecraft.as_ref().map_or(0, |m| m.count) as usize,
    )?;
    // Every host port this agent and its VMs listen on, checked before anything starts.
    let mut listeners: Vec<(String, u16)> = Vec::new();
    let tls_listener = |what: &str, port: Option<u16>| port.map(|p| (format!("{what} (TLS)"), p));
    for (i, g) in all.iter().enumerate() {
        let port = u16::try_from(i)
            .ok()
            .and_then(|i| agent.base_port.checked_add(i))
            .with_context(|| {
                format!("--base-port {} leaves no port for GPU {i}", agent.base_port)
            })?;
        let addr = match &agent.cfg.ipv6_prefix {
            Some(p) => Some(p.slot_address(i)?),
            None => None,
        };
        listeners.push((format!("GPU {i}"), port));
        listeners.extend(tls_listener(&format!("GPU {i}"), tls.slots[i]));
        ports.insert(g.sbdf.clone(), (port, addr, tls.slots[i]));
    }
    // Windows sandboxes take the ports and addresses after every GPU's, by their index.
    let mut places = Vec::new();
    let window_count = agent.windows.as_ref().map_or(0, |w| w.count) as usize;
    for (k, &tls_port) in tls.windows[..window_count].iter().enumerate() {
        let i = all.len() + k;
        let port = u16::try_from(i)
            .ok()
            .and_then(|i| agent.base_port.checked_add(i))
            .with_context(|| {
                format!(
                    "--base-port {} leaves no port for sandbox {k}",
                    agent.base_port
                )
            })?;
        listeners.push((format!("sandbox {k}"), port));
        listeners.extend(tls_listener(&format!("sandbox {k}"), tls_port));
        places.push(windows::Place {
            port,
            ipv6: match &agent.cfg.ipv6_prefix {
                Some(p) => Some(p.slot_address(i)?),
                None => None,
            },
            tls_port,
        });
    }
    // Minecraft servers take the addresses, or without a prefix the host ports, after the
    // sandboxes', and the gold VM the one after the last server's.
    let base = all.len() + agent.windows.as_ref().map_or(0, |w| w.count) as usize;
    let mut mc_places = Vec::new();
    let mut mc_gold = None;
    if let Some(m) = &agent.minecraft {
        let place = |k: usize, host: &str, tls_port: Option<u16>| -> Result<minecraft::Place> {
            let i = base + k;
            if let Some(prefix) = &agent.cfg.ipv6_prefix {
                return Ok(minecraft::Place::routed(prefix.slot_address(i)?, tls_port));
            }
            let port = u16::try_from(i)
                .ok()
                .and_then(|i| agent.base_port.checked_add(i))
                .with_context(|| {
                    format!(
                        "--base-port {} leaves no port for Minecraft server {k}",
                        agent.base_port
                    )
                })?;
            let http = format!("{host}:{port}").parse().with_context(|| {
                format!("--publish-ip {} is not an IP address", agent.cfg.publish_ip)
            })?;
            Ok(minecraft::Place::rootless(http, tls_port))
        };
        let host = agent.cfg.health_host();
        // The view sockets' IPv4 path, in the servers' declared range, when the servers have a
        // certificate to serve it with.
        for (k, tls_port) in tls.minecraft[..m.count as usize].iter().enumerate() {
            let p = place(k, &host, tls_port.filter(|_| m.publish_tls))?;
            let what = format!("Minecraft server {k}");
            if p.ipv6.is_none() {
                listeners.push((what.clone(), p.http.port()));
            }
            listeners.extend(tls_listener(&what, p.tls_port));
            mc_places.push(p);
        }
        // The gold takes no viewers, so what it publishes is on loopback. It publishes guest port
        // 443 at the first server's port (it runs before any server) so that every restore can
        // move it. An agent given a gold snapshot starts no such VM.
        if m.snapshot.is_none() {
            let gold = place(
                m.count as usize,
                "127.0.0.1",
                mc_places.first().and_then(|p| p.tls_port),
            )?;
            if gold.ipv6.is_none() {
                listeners.push(("the Minecraft gold VM".into(), gold.http.port()));
            }
            mc_gold = Some(gold);
        }
    }
    if let Some(a) = &agent.aggregate {
        listeners.push(("the aggregator".into(), a.port));
        listeners.extend(tls_listener(
            "the aggregator",
            a.public.as_ref().map(|p| p.v4_port),
        ));
    }
    if let Some(s) = &agent.starts {
        listeners.push(("the starts demo".into(), s.port));
        listeners.extend(tls_listener(
            "the starts demo",
            s.public.as_ref().map(|p| p.v4_port),
        ));
    }
    if agent.ipv4_front.is_some() {
        let port = ports::declared().gpu_host_ipv4.sni_port;
        listeners.push(("the IPv4 front".into(), port));
    }
    if (agent.cfg.phone.as_ref()).is_some_and(|p| p.browser_apk.is_some()) {
        listeners.push(("the phones' web proxy".into(), webproxy::PORT));
    }
    if let Some(p) = &agent.potato {
        listeners.extend(p.net.host_ports()?);
        listeners.push(("the potato ring's reports".into(), potato::REPORT_PORT));
    }
    ports::check_distinct(&listeners)?;
    if let Some(m) = &agent.minecraft {
        if !m.rootless {
            // The servers take public joins (TCP 25565 over IPv6, routed through this host): no
            // server starts without the per-source limits in place (joinguard.rs). A rootless
            // server's game port is not published, so nothing outside its VM can join.
            joinguard::install("FORWARD", joinguard::JOIN_PORT)
                .context("installing the public join limits for Minecraft mode")?;
            // Netavark puts its own FORWARD jump first when the Windows bridge containers start.
            tokio::spawn(joinguard::keep_first("FORWARD", joinguard::JOIN_PORT));
        }
    }
    let (out, writer) = spawn_writer::<AgentMsg, _>(output, "coordinator");
    // Every report passes the front, which reports each place's IPv4 path on its own port.
    let out = match &agent.ipv4_front {
        Some(front) => front.forward(out),
        None => out,
    };
    out.send(AgentMsg::Hello {
        host: agent.host.clone(),
        arch: std::env::consts::ARCH.to_string(),
        gpus: agent.gpus.clone(),
        capacity: agent.capacity,
        store_ready_at: agent.store_ready_file.as_deref().and_then(mtime_ms),
        boot: agent.boot.clone(),
        phones: agent.phones.clone(),
        phone_actions: vm::phone_actions(agent.cfg.phone.as_ref()),
        potato_players: agent.potato.as_ref().map_or(0, |p| p.players),
        potato_cpus: agent.potato.as_ref().map_or(0, |p| p.cpus),
        potato_confined: agent.potato.as_ref().is_some_and(|p| p.cgroup.is_some()),
        windows: agent.windows.as_ref().map_or(0, |w| w.count),
        windows_actions: agent
            .windows
            .as_ref()
            .map(|_| windows::actions())
            .unwrap_or_default(),
        minecraft: agent.minecraft.as_ref().map_or(0, |m| m.count),
        minecraft_server: agent.minecraft.as_ref().and_then(|m| m.server.clone()),
        renders: agent.renders.as_ref().map(|r| r.host.clone()),
        starts_only: agent.starts.as_ref().is_some_and(|s| s.only),
    })
    .ok();
    let machine_task = agent.machine.as_ref().map(|cfg| {
        let gpus: Vec<String> = (agent.gpus.iter().chain(&agent.phones))
            .map(|g| g.name.clone())
            .collect();
        tokio::spawn(machine::report_loop(
            machine::Sampler::new(cfg, &gpus),
            out.clone(),
        ))
    });
    let (renders_tx, renders_rx) = watch::channel(None);
    let renders = agent.renders.clone();
    let renders_task = renders.clone().map(|cfg| {
        let out = out.clone();
        tokio::spawn(renders::run(cfg, renders_rx, out))
    });
    let (potato_tx, potato_rx) = watch::channel(potato::Order::default());
    let potato_task = agent.potato.clone().map(|cfg| {
        let out = out.clone();
        tokio::spawn(async move {
            if let Err(e) = potato::run(Arc::new(cfg), potato_rx, out).await {
                tracing::error!(error = %format!("{e:#}"), "potato mode stopped");
            }
        })
    });
    let http = crate::tls_provider::client_builder()
        .no_proxy()
        .build()
        .context("building the HTTP client")?;
    let spot_poll = agent.spot_poll;
    let spot = agent.spot_notice_url.clone().map(|url| {
        let out = out.clone();
        let http = http.clone();
        tokio::spawn(async move {
            let body = spot::wait_for_notice(&http, &url, spot_poll).await;
            tracing::warn!(notice = %body, "spot interruption notice");
            let _ = out.send(AgentMsg::Draining {
                reason: format!("spot interruption notice: {}", body.trim()),
            });
        })
    });

    let cfg = Arc::new(agent.cfg);
    let (scene_tx, scene_rx) = watch::channel::<Option<SharedScene>>(None);
    let mut sandboxes = agent.windows.map(|w| {
        windows::Windows::start(
            Arc::new(w),
            cfg.clone(),
            places,
            out.clone(),
            http.clone(),
            scene_rx.clone(),
        )
    });
    let mut servers = match agent.minecraft {
        Some(m) => Some(
            minecraft::Minecraft::start(
                Arc::new(m),
                cfg.clone(),
                cfg.ipv6_prefix
                    .as_ref()
                    .map(|p| p.to_string())
                    .unwrap_or_default(),
                mc_places,
                mc_gold,
                out.clone(),
                http.clone(),
                scene_rx.clone(),
            )
            .await,
        ),
        _ => None,
    };
    let (budget_tx, budget_rx) = watch::channel::<Option<BudgetPlan>>(None);
    // The aggregator's layout follows the assignment and the scene.
    let (layout_tx, layout_rx) = watch::channel::<Option<Layout>>(None);
    let aggregator = agent.aggregate.clone().map(|a| {
        let (argv, listen) = a.command(&cfg.publish_ip);
        let report = a.report(format!("ws://{listen}/frames"));
        let out = out.clone();
        tokio::spawn(crate::fleet::aggregate::child::supervise(
            argv,
            listen,
            layout_rx,
            move || {
                let _ = out.send(report.clone());
            },
        ))
    });
    let starts_task = agent.starts.clone().map(|s| {
        let (argv, listen) = s.command(&cfg.publish_ip);
        let report = s.report(format!("ws://{listen}/starts/v1"));
        let out_ready = out.clone();
        let out_stopped = out.clone();
        tokio::spawn(supervise_starts(
            argv,
            listen,
            scene_rx.clone(),
            move || {
                let _ = out_ready.send(report.clone());
            },
            move || {
                let _ = out_stopped.send(AgentMsg::StartsStopped);
            },
        ))
    });
    let mut region: Option<fleet_core::tiling::Rect> = None;
    let mut placed: Vec<AssignSlot> = Vec::new();
    let gpu_locks: HashMap<String, Arc<Mutex<()>>> = all
        .iter()
        .map(|g| (g.sbdf.clone(), Arc::new(Mutex::new(()))))
        .collect();
    let mut slots: BTreeMap<String, SlotHandle> = BTreeMap::new();
    let mut retired: Vec<JoinHandle<()>> = Vec::new();
    let mut reader = LineReader::new(input, "coordinator");

    loop {
        let msg = match reader.next::<CoordMsg>().await {
            Ok(Some(m)) => m,
            Ok(None) => break,
            Err(e) => {
                tracing::warn!(error = %e, "coordinator connection failed");
                break;
            }
        };
        match msg {
            CoordMsg::Scene(s) => {
                if let Some(r) = &renders {
                    r.admit_keys(&s.admit_keys);
                }
                scene_tx.send_replace(Some(s));
            }
            CoordMsg::Budget(b) => {
                budget_tx.send_replace(Some(b));
            }
            // The dialing connection keeps the replay (dial.rs); nothing to do here.
            CoordMsg::QuarantineStored { .. } => {}
            CoordMsg::Renders { order } => {
                if renders_task.is_none() {
                    tracing::warn!(
                        "ordered to render pages, but this agent runs no pages mode (--renders)"
                    );
                }
                renders_tx.send_replace(Some(order));
            }
            CoordMsg::Potato {
                round,
                snapshot_steps,
            } => {
                potato_tx.send_replace(potato::Order {
                    round,
                    snapshot_steps,
                });
            }
            CoordMsg::Assign {
                slots: list,
                region: r,
            } => {
                region = r;
                // The Windows sandboxes are the Windows mode's to run; they have no GPU.
                let (sandbox_list, list): (Vec<AssignSlot>, Vec<AssignSlot>) =
                    list.into_iter().partition(|a| a.windows.is_some());
                // So are the Minecraft servers.
                let (server_list, list): (Vec<AssignSlot>, Vec<AssignSlot>) =
                    list.into_iter().partition(|a| a.minecraft.is_some());
                match &mut servers {
                    Some(m) => m.assign(&server_list),
                    None if !server_list.is_empty() => {
                        tracing::warn!(
                            servers = server_list.len(),
                            "assigned Minecraft servers, but this agent runs none (--minecraft)"
                        )
                    }
                    None => {}
                }
                match &mut sandboxes {
                    Some(w) => w.assign(&sandbox_list),
                    None if !sandbox_list.is_empty() => {
                        tracing::warn!(
                            sandboxes = sandbox_list.len(),
                            "assigned Windows sandboxes, but this agent runs none (--windows)"
                        )
                    }
                    None => {}
                }
                // The aggregator joins the wall's tiles; a phone's rect is of the phones' image.
                placed = list
                    .iter()
                    .filter(|a| a.rect.is_some() && a.phone.is_none())
                    .cloned()
                    .collect();
                assign(
                    &list,
                    &mut slots,
                    &mut retired,
                    &ports,
                    &gpu_locks,
                    &cfg,
                    &out,
                    &http,
                    &scene_rx,
                    &budget_rx,
                );
                tracing::debug!(slots = list.len(), "assignment applied");
            }
        }
        let layout = match (region, scene_rx.borrow().as_ref()) {
            (Some(region), Some(scene)) => Some(Layout {
                epoch_unix_ms: scene.epoch_unix_ms,
                image_aspect: scene.image_aspect,
                region,
                tiles: placed
                    .iter()
                    .filter_map(|a| {
                        Some(TileSpec {
                            id: a.id.clone(),
                            rect: a.rect?,
                            url: ports
                                .get(&a.sbdf)
                                .map(|(p, _, _)| format!("ws://{}:{p}/frames", cfg.health_host())),
                        })
                    })
                    .collect(),
                generation: placed
                    .iter()
                    .map(|a| a.layout_generation)
                    .max()
                    .unwrap_or(0),
                from_frame: placed
                    .iter()
                    .max_by_key(|a| a.layout_generation)
                    .map_or(0, |a| a.rect_from_frame),
                admit_keys: scene.admit_keys.clone(),
            }),
            _ => None,
        };
        layout_tx.send_if_modified(|cur| {
            let changed = *cur != layout;
            *cur = layout.clone();
            changed
        });
    }
    if let Some(a) = aggregator {
        a.abort();
    }
    if let Some(s) = starts_task {
        s.abort();
    }
    if let Some(t) = machine_task {
        t.abort();
    }
    // The ring is told to stop here and waited for below, with the slots, the sandboxes and
    // the servers. Its own wait (SIGTERM, then SIGKILL: `potato::run`) used to run first, and
    // came out of the time the wall's and phones' VMs have to stop in before systemd kills
    // them.
    drop(potato_tx);
    // The pages module ends at its next step, and its reaper removes what it made.
    drop(renders_tx);

    tracing::info!(
        slots = slots.len(),
        "coordinator closed the connection; stopping every VM"
    );
    if let Some(s) = spot {
        s.abort();
    }
    for (_, h) in std::mem::take(&mut slots) {
        drop(h.desired);
        retired.push(h.task);
    }
    // Every mode stops at once, each within its own time. Waited for one after the other,
    // the sandboxes and the servers were told to stop only when the slots and the ring had
    // gone, with what was left of the time systemd gives the unit.
    let slots_stopped = async {
        for t in retired {
            let _ = t.await;
        }
    };
    let ring_stopped = async {
        if let Some(t) = potato_task {
            let _ = t.await;
        }
    };
    let sandboxes_stopped = async {
        if let Some(w) = sandboxes {
            w.stop().await;
        }
    };
    let servers_stopped = async {
        if let Some(m) = servers {
            m.stop().await;
        }
    };
    let pages_stopped = async {
        if let Some(t) = renders_task {
            let _ = t.await;
        }
    };
    tokio::join!(
        slots_stopped,
        ring_stopped,
        sandboxes_stopped,
        servers_stopped,
        pages_stopped
    );
    drop(out);
    let _ = writer.await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn assign(
    list: &[AssignSlot],
    slots: &mut BTreeMap<String, SlotHandle>,
    retired: &mut Vec<JoinHandle<()>>,
    ports: &HashMap<String, (u16, Option<std::net::Ipv6Addr>, Option<u16>)>,
    gpu_locks: &HashMap<String, Arc<Mutex<()>>>,
    cfg: &Arc<AgentCfg>,
    out: &mpsc::UnboundedSender<AgentMsg>,
    http: &reqwest::Client,
    scene_rx: &watch::Receiver<Option<SharedScene>>,
    budget_rx: &watch::Receiver<Option<BudgetPlan>>,
) {
    // Slots no longer listed, or moved to another GPU, are torn down by their tasks.
    let keep: HashMap<&str, &str> = list
        .iter()
        .map(|a| (a.id.as_str(), a.sbdf.as_str()))
        .collect();
    let gone: Vec<String> = slots
        .iter()
        .filter(|(id, h)| keep.get(id.as_str()) != Some(&h.sbdf.as_str()))
        .map(|(id, _)| id.clone())
        .collect();
    for id in gone {
        let h = slots.remove(&id).unwrap();
        drop(h.desired);
        retired.push(h.task);
    }
    retired.retain(|t| !t.is_finished());
    for a in list {
        let want = Desired {
            generation: a.generation,
            rect: a.rect,
            private_camera: a.private_camera.clone(),
            standby: a.standby,
            warm: a.warm,
            layout_generation: a.layout_generation,
            rect_from_frame: a.rect_from_frame,
            previous_rect: a.previous_rect,
            phone: a.phone.clone(),
        };
        if let Some(h) = slots.get(&a.id) {
            h.desired.send_if_modified(|d| {
                // Generations only grow; an older assignment never moves a slot back.
                let next = Desired {
                    generation: d.generation.max(want.generation),
                    rect: want.rect,
                    private_camera: want.private_camera.clone(),
                    standby: want.standby,
                    warm: want.warm,
                    layout_generation: want.layout_generation,
                    rect_from_frame: want.rect_from_frame,
                    previous_rect: want.previous_rect,
                    phone: want.phone.clone(),
                };
                let changed = *d != next;
                *d = next;
                changed
            });
            continue;
        }
        let (Some(&(port, ipv6, tls_port)), Some(lock)) =
            (ports.get(&a.sbdf), gpu_locks.get(&a.sbdf))
        else {
            tracing::warn!(slot = %a.id, sbdf = %a.sbdf, "assigned a GPU this host does not have");
            let _ = out.send(AgentMsg::Slot(fleet_core::protocol::SlotReport {
                id: a.id.clone(),
                phase: "failed".into(),
                generation: a.generation,
                vm: None,
                frame_url: None,
                timings: Default::default(),
                error: Some(format!("GPU {} is not on this host", a.sbdf)),
                retry_in_ms: None,
                ipv6: None,
                ipv4: None,
                v4_port: None,
                place: cfg.place.clone(),
                desktop_at: None,
                first_chunk_at: None,
            }));
            continue;
        };
        let (tx, rx) = watch::channel(want);
        let ctx = SlotCtx {
            id: a.id.clone(),
            sbdf: a.sbdf.clone(),
            port,
            ipv6,
            tls_port,
            cfg: cfg.clone(),
            out: out.clone(),
            gpu_lock: lock.clone(),
            http: http.clone(),
        };
        let task = tokio::spawn(supervise(ctx, rx, scene_rx.clone(), budget_rx.clone()));
        slots.insert(
            a.id.clone(),
            SlotHandle {
                sbdf: a.sbdf.clone(),
                desired: tx,
                task,
            },
        );
    }
}

/// What an agent started with `--renders` or `--starts-only` also has of the wall's (the GPUs
/// the host binds to vfio-pci, or another mode's count), as the coordinator's `hello_fits`
/// words it.
fn wall_conflict(
    gpus: usize,
    phones: usize,
    windows: u32,
    minecraft: u32,
    potato_players: u32,
) -> Option<String> {
    let found: Vec<String> = [
        (gpus, "GPUs bound to vfio-pci"),
        (phones, "phones"),
        (windows as usize, "Windows sandboxes"),
        (minecraft as usize, "Minecraft servers"),
        (potato_players as usize, "potato players"),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, what)| format!("{n} {what}"))
    .collect();
    (!found.is_empty()).then(|| found.join(", "))
}

#[cfg(test)]
mod tests {
    /// Without a ring nothing changes; with a ring the host cannot confine, nothing is kept
    /// off it.
    #[test]
    fn nothing_is_moved_without_a_confined_ring() {
        let none = std::path::Path::new("/nonexistent");
        assert_eq!(super::cpus_beside_the_ring(None, none), None);
        assert_eq!(super::cpus_beside_the_ring(Some(None), none), None);
    }

    /// The pin covers what the agent starts afterwards, so it comes before any start, and
    /// after what sizes itself from the host's CPUs.
    #[test]
    fn the_agent_keeps_off_the_ring_after_counting_cpus_and_before_it_starts_anything() {
        let src = include_str!("mod.rs");
        let body = &src[src.find("\npub async fn run(").unwrap()..];
        let at = |what: &str| body.find(what).unwrap_or_else(|| panic!("no {what}"));
        let pinned = at("\n    keep_off_the_ring(");
        assert!(at("restores_at_once(") < pinned && at("host_cpus:") < pinned);
        assert!(
            pinned < at("let agent = Agent {") && pinned < at("tokio::spawn(supervise_starts(")
        );
    }

    #[test]
    fn starts_runs_four_pooled_stores_sharing_128_slots() {
        use crate::fleet::agent::starts_argv;
        let argv = starts_argv(
            std::path::Path::new("/usr/local/bin/fcvm"),
            "localhost/fcvm-starts:fleet",
            200,
            std::path::Path::new("/dev/shm/fcvm-starts"),
            std::path::Path::new("/data"),
        )
        .unwrap();
        let value = |flag: &str| {
            let i = argv
                .iter()
                .position(|a| a == flag)
                .unwrap_or_else(|| panic!("{flag} missing"));
            argv[i + 1].clone()
        };
        assert_eq!(
            value("--stores"),
            "/data/starts/store-0,/data/starts/store-1,/data/starts/store-2,/data/starts/store-3"
        );
        assert_eq!(value("--max-inflight-per-store"), "32");
        assert_eq!(value("--netpool-slots"), "80");
        assert_eq!(value("--rate"), "200");
        assert_eq!(value("--remember-memory-dir"), "/dev/shm/fcvm-starts");
        let comma = starts_argv(
            std::path::Path::new("/usr/local/bin/fcvm"),
            "localhost/fcvm-starts:fleet",
            200,
            std::path::Path::new(""),
            std::path::Path::new("/mnt/data,fast"),
        );
        assert!(comma.is_err(), "a comma would split --stores: {comma:?}");
    }

    use super::wall_conflict;

    #[test]
    fn an_agent_off_the_wall_refuses_the_walls_gpus_and_other_modes_at_its_start() {
        assert_eq!(wall_conflict(0, 0, 0, 0, 0), None);
        assert_eq!(
            wall_conflict(2, 0, 0, 0, 0).as_deref(),
            Some("2 GPUs bound to vfio-pci")
        );
        assert_eq!(
            wall_conflict(0, 1, 3, 0, 4).as_deref(),
            Some("1 phones, 3 Windows sandboxes, 4 potato players")
        );
        let source = include_str!("mod.rs");
        let source = &source[..source.find("#[cfg(test)]").unwrap()];
        let refuse = source
            .find("if let Some(conflict) = wall_conflict(")
            .unwrap();
        let phones = source.find("let phones = gpus.split_off").unwrap();
        assert!(refuse < phones, "refused before the GPUs are split");
    }

    /// The aggregator's and starts-demo's plain listeners are on loopback whatever the host
    /// publishes on, and their TLS ones on the publish address and their own IPv6 address.
    #[test]
    fn the_plain_listeners_are_on_loopback() {
        let public = super::AggregatePublic {
            tls_file: "/run/tls.json".into(),
            v4_port: 20216,
            ipv4: Some("192.0.2.7".into()),
            ipv6: Some("2001:db8::1".parse().unwrap()),
        };
        for publish_ip in ["0.0.0.0", "192.0.2.7", "::"] {
            let aggregate = super::AggregateCfg {
                port: 20300,
                argv: vec!["fcvm".into()],
                public: Some(public.clone()),
            }
            .command(publish_ip);
            let starts = super::StartsCfg {
                only: false,
                port: 20310,
                argv: vec!["fcvm".into()],
                rate: 200,
                public: Some(public.clone()),
            }
            .command(publish_ip);
            for ((argv, listen), port) in [(aggregate, 20300), (starts, 20310)] {
                assert_eq!(listen, format!("127.0.0.1:{port}"), "{publish_ip}");
                assert!(!argv.contains(&"--listen".to_string()), "{argv:?}");
                let tls: Vec<&String> = argv
                    .iter()
                    .zip(argv.iter().skip(1))
                    .filter(|(a, _)| *a == "--tls-listen")
                    .map(|(_, v)| v)
                    .collect();
                assert_eq!(
                    tls,
                    [
                        &format!("{}:20216", super::bracket(publish_ip)),
                        &"[2001:db8::1]:443".to_string()
                    ]
                );
            }
        }
    }

    /// A Python stand-in for starts-demo in `dir`: its command, and a file that keeps it alive.
    /// It exits when that file is closed, by the test or by the kernel when the test dies.
    ///
    /// The parent-death signal and the kill in [`super::supervise_starts`] reach only the
    /// process it starts. `python3` can be a launcher that runs the interpreter as a child of
    /// its own, and then the server outlived the test. The command goes through a shell that
    /// stays the interpreter's parent, so every host has such a launcher.
    fn python_stand_in(dir: &std::path::Path, server: &str) -> (Vec<String>, std::fs::File) {
        let alive = dir.join("alive");
        nix::unistd::mkfifo(&alive, nix::sys::stat::Mode::S_IRWXU).unwrap();
        // Read and write, so that the open does not wait for the reader.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&alive)
            .unwrap();
        let script = dir.join("starts.py");
        std::fs::write(
            &script,
            format!(
                r#"import os, threading
alive = os.open({alive:?}, os.O_RDONLY | os.O_NONBLOCK)
os.set_blocking(alive, True)
def exit_with_the_test():
    os.read(alive, 1)
    os._exit(0)
threading.Thread(target=exit_with_the_test, daemon=True).start()
{server}"#
            ),
        )
        .unwrap();
        let command = ["sh", "-c", r#"python3 "$@"; exit $?"#, "launcher"]
            .into_iter()
            .chain(script.to_str())
            .map(String::from)
            .collect();
        (command, held)
    }

    /// Fails unless the stand-in at `listen` stops answering once its supervisor is gone.
    async fn assert_no_server_is_left(listen: std::net::SocketAddrV4) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::net::TcpStream::connect(listen).await.is_ok() {
            assert!(
                std::time::Instant::now() < deadline,
                "the server at {listen} outlives its supervisor"
            );
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }

    #[tokio::test]
    async fn supervise_starts_pushes_admit_keys_and_retracts_on_exit() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Reserve a dedicated loopback address+port that no other parallel test can steal.
        let (_held, listen_addr) = crate::test_ports::reserved_port();

        let dir = tempfile::tempdir().unwrap();
        let keys_file = dir.path().join("admit-keys.txt");
        let (command, alive) = python_stand_in(
            dir.path(),
            &format!(
                r#"import http.server, os, sys, threading
listen = sys.argv[sys.argv.index("--listen") + 1]
host, port = listen.rsplit(":", 1)
expected = "Bearer " + os.environ["FCVM_STARTS_ADMIT_TOKEN"]
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self):
        self.send_response(200); self.end_headers(); self.wfile.write(b"ok")
    def do_POST(self):
        n = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(n).decode()
        if self.headers.get("Authorization") != expected:
            self.send_response(403); self.end_headers(); return
        with open({keys_file:?}, "w") as f: f.write(body)
        self.send_response(200); self.end_headers()
        threading.Timer(0.15, lambda: os._exit(0)).start()
http.server.HTTPServer((host, int(port)), H).serve_forever()
"#,
                keys_file = keys_file.to_string_lossy()
            ),
        );

        let scene = fleet_core::protocol::SharedScene {
            epoch_unix_ms: 0,
            image_aspect: 16.0 / 9.0,
            camera: vec![],
            time_of_day: 0.5,
            words: vec![],
            lights: vec![],
            admit_keys: vec!["01020304".into()],
            weather: vec![],
            mirror_keys: vec![],
        };
        let (scene_tx, scene_rx) = tokio::sync::watch::channel(Some(scene));
        let ready_count = std::sync::Arc::new(AtomicUsize::new(0));
        let stopped_count = std::sync::Arc::new(AtomicUsize::new(0));
        let r_c = ready_count.clone();
        let s_c = stopped_count.clone();

        let sup = tokio::spawn(super::supervise_starts(
            command,
            listen_addr.to_string(),
            scene_rx,
            move || {
                r_c.fetch_add(1, Ordering::SeqCst);
            },
            move || {
                s_c.fetch_add(1, Ordering::SeqCst);
            },
        ));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while stopped_count.load(Ordering::SeqCst) == 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        sup.abort();
        drop((scene_tx, alive));

        assert!(ready_count.load(Ordering::SeqCst) >= 1, "expected on_ready");
        assert!(
            stopped_count.load(Ordering::SeqCst) >= 1,
            "expected on_stopped retraction when child exited"
        );
        let posted = std::fs::read_to_string(&keys_file).unwrap_or_default();
        assert!(
            posted.contains("01020304"),
            "expected admit_keys posted, got {posted:?}"
        );
        assert_no_server_is_left(listen_addr).await;
    }

    /// A demo started again is given the last usable keys, not a later list with none.
    #[tokio::test]
    async fn a_starts_demo_started_again_gets_the_last_usable_keys() {
        let (_held, listen_addr) = crate::test_ports::reserved_port();
        let dir = tempfile::tempdir().unwrap();
        let posts = dir.path().join("posts");
        let (command, alive) = python_stand_in(
            dir.path(),
            &format!(
                r#"import http.server, os, sys
listen = sys.argv[sys.argv.index("--listen") + 1]
host, port = listen.rsplit(":", 1)
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self):
        if self.path == "/exit": os._exit(0)
        self.send_response(200); self.end_headers(); self.wfile.write(b"ok")
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", "0"))).decode()
        with open({posts:?}, "a") as f: f.write(str(os.getpid()) + " " + body + "\n")
        self.send_response(200); self.end_headers()
http.server.HTTPServer((host, int(port)), H).serve_forever()
"#,
                posts = posts.to_string_lossy()
            ),
        );
        let mut scene =
            fleet_core::protocol::SharedScene::new(&fleet_core::scene::Scene::new(0), 16.0 / 9.0);
        let usable = "5a".repeat(32);
        scene.admit_keys = vec![usable.clone()];
        let (scene_tx, scene_rx) = tokio::sync::watch::channel(Some(scene.clone()));
        let sup = tokio::spawn(super::supervise_starts(
            command,
            listen_addr.to_string(),
            scene_rx,
            || {},
            || {},
        ));
        // The first list each demo was posted, by its process id.
        let firsts = || -> Vec<(String, String)> {
            let mut seen: Vec<(String, String)> = Vec::new();
            for l in std::fs::read_to_string(&posts).unwrap_or_default().lines() {
                let (pid, body) = l.split_once(' ').unwrap();
                if seen.iter().all(|(p, _)| p != pid) {
                    seen.push((pid.into(), body.into()));
                }
            }
            seen
        };
        let demos = |n: usize| {
            let firsts = &firsts;
            async move {
                tokio::time::timeout(std::time::Duration::from_secs(120), async {
                    while firsts().len() < n {
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                })
                .await
                .expect("a demo that was given keys");
            }
        };
        demos(1).await;
        scene.admit_keys = vec!["zz".into()];
        scene_tx.send_replace(Some(scene));
        let http = crate::tls_provider::client_builder()
            .no_proxy()
            .build()
            .unwrap();
        let _ = http.get(format!("http://{listen_addr}/exit")).send().await;
        demos(2).await;
        sup.abort();
        drop((scene_tx, alive));
        assert_no_server_is_left(listen_addr).await;
        assert!(firsts()[1].1.contains(&usable), "{:?}", firsts());
    }

    /// Keys the demo refuses are posted again after waits that double, not four times a second.
    /// The waits are measured where they can only be too short: a sleep is never early.
    #[tokio::test]
    async fn supervise_starts_backs_off_while_the_keys_are_refused() {
        let (_held, listen_addr) = crate::test_ports::reserved_port();
        let dir = tempfile::tempdir().unwrap();
        let times = dir.path().join("posts");
        let (command, alive) = python_stand_in(
            dir.path(),
            &format!(
                r#"import http.server, sys, time
listen = sys.argv[sys.argv.index("--listen") + 1]
host, port = listen.rsplit(":", 1)
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self):
        self.send_response(200); self.end_headers(); self.wfile.write(b"ok")
    def do_POST(self):
        self.rfile.read(int(self.headers.get("Content-Length", "0")))
        with open({times:?}, "a") as f: f.write(str(time.monotonic()) + "\n")
        self.send_response(422); self.end_headers()
http.server.HTTPServer((host, int(port)), H).serve_forever()
"#,
                times = times.to_string_lossy()
            ),
        );
        let mut scene =
            fleet_core::protocol::SharedScene::new(&fleet_core::scene::Scene::new(0), 16.0 / 9.0);
        scene.admit_keys = vec!["zz".into()];
        let (scene_tx, scene_rx) = tokio::sync::watch::channel(Some(scene));
        let sup = tokio::spawn(super::supervise_starts(
            command,
            listen_addr.to_string(),
            scene_rx,
            || panic!("ready without keys"),
            || {},
        ));
        let posts = || -> Vec<f64> {
            std::fs::read_to_string(&times)
                .unwrap_or_default()
                .lines()
                .map(|l| l.parse().unwrap())
                .collect()
        };
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            while posts().len() < 5 {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("five posts");
        assert!(!sup.is_finished());
        sup.abort();
        drop((scene_tx, alive));
        assert_no_server_is_left(listen_addr).await;
        let p = posts();
        let waits: Vec<f64> = p.windows(2).map(|w| w[1] - w[0]).collect();
        for (wait, least) in waits.iter().zip([0.25, 0.5, 1.0, 2.0]) {
            assert!(*wait >= least * 0.99, "{waits:?}");
        }
    }

    #[tokio::test]
    async fn supervise_starts_retries_failed_admit_key_post_before_reporting_ready() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (_held, listen_addr) = crate::test_ports::reserved_port();
        let dir = tempfile::tempdir().unwrap();
        let count_file = dir.path().join("post-count.txt");
        // Fails the first POST /admit-keys with HTTP 500, then succeeds on attempt 2 (and any
        // later scene update).
        let (command, alive) = python_stand_in(
            dir.path(),
            &format!(
                r#"import http.server, os, sys
listen = sys.argv[sys.argv.index("--listen") + 1]
host, port = listen.rsplit(":", 1)
expected = "Bearer " + os.environ["FCVM_STARTS_ADMIT_TOKEN"]
posts = 0
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self):
        self.send_response(200); self.end_headers(); self.wfile.write(b"ok")
    def do_POST(self):
        global posts
        n = int(self.headers.get("Content-Length", "0"))
        _ = self.rfile.read(n)
        if self.headers.get("Authorization") != expected:
            self.send_response(403); self.end_headers(); return
        posts += 1
        with open({count_file:?}, "w") as f: f.write(str(posts))
        if posts == 1:
            self.send_response(500); self.end_headers(); return
        self.send_response(200); self.end_headers()
http.server.HTTPServer((host, int(port)), H).serve_forever()
"#,
                count_file = count_file.to_string_lossy()
            ),
        );

        let scene = fleet_core::protocol::SharedScene {
            epoch_unix_ms: 0,
            image_aspect: 16.0 / 9.0,
            camera: vec![],
            time_of_day: 0.5,
            words: vec![],
            lights: vec![],
            admit_keys: vec!["aabbccdd".into()],
            weather: vec![],
            mirror_keys: vec![],
        };
        let (scene_tx, scene_rx) = tokio::sync::watch::channel(Some(scene));
        let ready_post_count = std::sync::Arc::new(AtomicUsize::new(0));
        let ready_flag = std::sync::Arc::new(AtomicUsize::new(0));
        let r_cnt = ready_post_count.clone();
        let r_flg = ready_flag.clone();
        let cf_for_cb = count_file.clone();

        let sup = tokio::spawn(super::supervise_starts(
            command,
            listen_addr.to_string(),
            scene_rx,
            move || {
                let n = std::fs::read_to_string(&cf_for_cb)
                    .ok()
                    .and_then(|s| s.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                r_cnt.store(n, Ordering::SeqCst);
                r_flg.fetch_add(1, Ordering::SeqCst);
            },
            || {},
        ));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while ready_flag.load(Ordering::SeqCst) == 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        sup.abort();
        drop((scene_tx, alive));
        assert_no_server_is_left(listen_addr).await;

        assert!(
            ready_flag.load(Ordering::SeqCst) >= 1,
            "expected on_ready after admit-key retry succeeded"
        );
        assert!(
            ready_post_count.load(Ordering::SeqCst) >= 2,
            "on_ready fired after failed POST #1 (count={}) instead of retrying until 200",
            ready_post_count.load(Ordering::SeqCst)
        );
    }
}
