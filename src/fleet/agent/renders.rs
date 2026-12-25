//! Pages mode in the fleet agent (`--renders`): runs pages mode's host module
//! (`crate::fleet::renders`, the one `fcvm fleet renders-bench` runs) while the coordinator's
//! order says run, and sends the host's summary (fleet/PROTOCOL.md, "Pages mode").
//!
//! One module runs at a time, as a future of this task (never spawned on its own): an order
//! to run starts one, and the module itself follows the order from then on (an overlay change
//! is applied by it, an order to stop ends it, and so does the end of the connection, when
//! `serve` drops the order's sender). Each module starts its own reaper before it makes
//! anything, so an agent killed outright leaves nothing of it behind.
//!
//! Nothing is sent before the coordinator's first order: a coordinator built before the mode
//! sends none, and closes the connection on a message it cannot parse. After it, a summary
//! goes about every [`REPORT_EVERY`]: the module's own while its loop runs (every fifth tick
//! of its one-second loop), and otherwise the agent's, with nothing in flight (stopped,
//! starting, sweeping after its loop, or `withheld` with the error of a module that failed). A
//! module that failed is started again after [`RETRY_AFTER`] while the order says run, or at
//! the next order; the agent and its connection go on.

use crate::cli::FleetRendersBenchArgs;
use crate::fleet::coord::admission::AdmitKey;
use crate::fleet::renders::frames::FrameKeys;
use crate::fleet::renders::{Bounds, Signals};
use anyhow::Context as _;
use fleet_core::protocol::AgentMsg;
use fleet_core::renders::{RendersHost, RendersOrder, RendersReport};
use fleet_core::renders_search::SearchParams;
use fleet_core::renders_wall::Wall;
use futures_util::future::BoxFuture;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

/// The module under the agent registers no signal handler: one stays registered for the life
/// of the process, and the agent's SIGTERM must end the agent (the reaper then removes what the
/// module made).
pub const AGENT_SIGNALS: Signals = Signals::LeaveToTheProcess;

/// What a module keeps of its records under the agent, which runs for as long as its host:
/// `renders.jsonl` rotated at 64 MiB and `samples.jsonl` at 16 MiB, each with its previous
/// file, and the newest 50 failed clones' logs.
pub const AGENT_BOUNDS: Bounds = Bounds {
    renders_bytes: 64 << 20,
    samples_bytes: 16 << 20,
    failed_clone_logs: 50,
};

/// The memory limit (`memory.max`, no swap) of the agent's own cgroup, the unit's
/// `DelegateSubgroup`, on a renders host that serves viewers: the agent process (its IPv4
/// front among it) and the module's reaper, never the module's cgroups beside it. What the
/// front can hold:
///
/// - [`super::sni::MAX_RENDERS_RELAYED`] (2048) relays to the frame socket, each with two sockets of
///   fixed buffers, 2 x (128 + 16 + 16 + 128) KiB as the kernel doubles what is set, two
///   16 KiB relay buffers, a ClientHello buffer of up to 32 KiB, and what the viewer sent past
///   its hello before the buffers were fixed (the name is known only once the hello is read),
///   up to the kernel's default receive buffer, 128 KiB: 768 KiB, 1536 MiB in all;
/// - the rest of its [`super::sni::MAX_CONNECTIONS`] (6144) in their ClientHello, each with the
///   kernel's default receive buffer (the middle value of `net.ipv4.tcp_rmem`, 128 KiB, which
///   does not grow while the front reads only the hello) and the hello's 32 KiB: 960 MiB.
///
/// That is 2496 MiB. The agent's own working set is not measured yet: 256 MiB is assumed for
/// the agent process and the reaper (`renders_agent_check.py` records the cgroup's
/// `memory.peak` on a host). 3072 MiB leaves 320 MiB over the sum. It holds because such an
/// agent relays nothing but the frame socket ([`relays_only_the_frame_socket`]). Hosts that run
/// GPU places (`fleet/ami/host`) set no limit.
pub const AGENT_MEMORY_MAX: u64 = 3072 << 20;

/// Confine the agent's own cgroup (the unit's `DelegateSubgroup`) to the harness's CPUs
/// (`--cpus-harness`), so the IPv4 front's relay tasks never schedule on either measured
/// rendering side's CPUs. The measured sides live in sibling cgroups under `unit`, so confining
/// `unit.own()` leaves their CPU sets untouched.
pub fn confine_agent_cpus(
    unit: &crate::fleet::cpuset::Unit,
    harness_cpus: &[u32],
) -> anyhow::Result<crate::fleet::cpuset::CpuCgroup> {
    let dir = unit.dir().join(unit.own());
    let uid = nix::unistd::geteuid();
    crate::fleet::cpuset::CpuCgroup::create(unit, unit.own(), harness_cpus).map_err(|e| {
        anyhow::anyhow!(
            "confining the agent's CPUs in {} as uid {uid}: {e}",
            dir.display()
        )
    })
}

/// Turn the memory controller on for the unit's children and give the agent's own cgroup
/// [`AGENT_MEMORY_MAX`]. Returns that cgroup. An error names the cgroup, this process's uid and
/// the OS error.
pub fn limit_agent_memory(unit: &crate::fleet::cpuset::Unit) -> anyhow::Result<PathBuf> {
    let dir = unit.dir().join(unit.own());
    let uid = nix::unistd::geteuid();
    unit.enable("memory").map_err(|e| {
        anyhow::anyhow!(
            "limiting the agent's memory in {} as uid {uid}: {e}",
            dir.display()
        )
    })?;
    crate::fleet::renders::feed::limit_memory(&dir, AGENT_MEMORY_MAX).with_context(|| {
        format!(
            "limiting the agent's memory in {} as uid {uid} (an agent subgroup left from a stop that did not finish may belong to another user)",
            dir.display()
        )
    })?;
    Ok(dir)
}

/// What a renders agent that serves viewers may run beside the module: nothing its IPv4 front
/// would relay to, since [`AGENT_MEMORY_MAX`] counts only the frame socket's relays.
pub fn relays_only_the_frame_socket(
    gpu_slots: usize,
    phones: usize,
    windows: bool,
    minecraft: bool,
    aggregator: bool,
) -> anyhow::Result<()> {
    let others: Vec<&str> = [
        (gpu_slots > 0, "GPU slots"),
        (phones > 0, "phones"),
        (windows, "Windows sandboxes"),
        (minecraft, "Minecraft servers"),
        (aggregator, "an aggregator"),
    ]
    .into_iter()
    .filter_map(|(on, what)| on.then_some(what))
    .collect();
    anyhow::ensure!(
        others.is_empty(),
        "--renders with a certificate runs only pages mode, whose agent's memory limit counts only the frame socket's relays; this agent was also given {}",
        others.join(", ")
    );
    Ok(())
}

/// Have the module serve its frame socket with TLS (`tls_file`, the renderers' certificate),
/// and say where in the hello: on port 443 of `ipv6` (the host's address in its prefix), and on
/// `v4_port` of `publish_ip`, whose public address is `ipv4`. The hello carries `ipv4` and
/// `v4_port` only together; the IPv4 front reports the port as its own (`sni.rs`).
pub fn serve_frames(
    module: &mut FleetRendersBenchArgs,
    host: &mut RendersHost,
    tls_file: PathBuf,
    ipv6: Option<std::net::Ipv6Addr>,
    publish_ip: &str,
    v4_port: Option<u16>,
    ipv4: Option<String>,
) {
    if let Some(a) = ipv6 {
        module
            .frames_tls_listen
            .push(format!("[{a}]:{}", super::tls::PORT));
        host.ipv6 = Some(a.to_string());
    }
    if let Some(port) = v4_port {
        module
            .frames_proxied_listen
            .push(format!("{}:{port}", super::bracket(publish_ip)));
        if let Some(ip) = ipv4 {
            host.ipv4 = Some(ip);
            host.v4_port = Some(port);
        }
    }
    if !module.frames_tls_listen.is_empty() || !module.frames_proxied_listen.is_empty() {
        module.frames_tls_file = Some(tls_file);
    }
}

/// The time between two of the agent's own summaries.
pub const REPORT_EVERY: Duration = Duration::from_secs(5);
/// How long after a module that failed the next one starts, while the order says run.
pub const RETRY_AFTER: Duration = Duration::from_secs(60);

/// Starts one module: it renders while the order says run and sends its reports, and returns
/// once the order says stop or the order's sender is gone (`Ok`), or on an error.
pub type StartModule = Arc<
    dyn Fn(
            watch::Receiver<Option<RendersOrder>>,
            mpsc::UnboundedSender<RendersReport>,
        ) -> BoxFuture<'static, anyhow::Result<()>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct RendersCfg {
    /// What the hello says of the mode.
    pub host: RendersHost,
    /// The trailing window of the summaries.
    pub window_ms: u64,
    pub start: StartModule,
    pub report_every: Duration,
    pub retry_after: Duration,
    /// The coordinator's admission keys, which every scene brings, for the module's frame socket.
    pub keys: Arc<watch::Sender<FrameKeys>>,
}

impl RendersCfg {
    /// The module run with `args` (renders-bench's options) and the fcvm binary `exe`, with no
    /// signal handler: the agent's SIGTERM must end the agent, and the reaper then removes
    /// what the module made.
    pub fn module(mut args: FleetRendersBenchArgs, exe: PathBuf, host: RendersHost) -> Self {
        let window_ms = u64::from(args.window_s) * 1000;
        let (keys, given) = watch::channel(FrameKeys::default());
        args.frames_keys = Some(given);
        let args = Arc::new(args);
        let start: StartModule = Arc::new(move |orders, reports| {
            let (args, exe) = (args.clone(), exe.clone());
            Box::pin(async move {
                let (outcome, reaped) = crate::fleet::renders::session(
                    &args,
                    &exe,
                    orders,
                    Some(reports),
                    AGENT_SIGNALS,
                    Some(AGENT_BOUNDS),
                )
                .await?;
                outcome?;
                anyhow::ensure!(
                    reaped.clean(),
                    "the module left something behind: {reaped:?}"
                );
                Ok(())
            })
        });
        RendersCfg {
            host,
            window_ms,
            start,
            report_every: REPORT_EVERY,
            retry_after: RETRY_AFTER,
            keys: Arc::new(keys),
        }
    }

    /// Take a scene's admission keys. A module that runs is given them at once. A list with no
    /// usable key changes nothing, so a frame process started again has the keys the last had.
    pub fn admit_keys(&self, keys: &[String]) {
        if !AdmitKey::any_in(keys) {
            return;
        }
        self.keys.send_if_modified(|held| {
            let changed = held.0 != keys;
            if changed {
                *held = FrameKeys(keys.to_vec());
            }
            changed
        });
    }

    /// The summary while no module renders: every page waiting, nothing in flight, and why
    /// when a module failed.
    fn idle_report(&self, withheld: Option<&str>) -> RendersReport {
        let now = crate::fleet::now_ms();
        let mut wall = Wall::new(
            self.host.pages.clone(),
            SearchParams::default(),
            self.window_ms,
            now,
        );
        wall.withhold(withheld.map(str::to_string));
        let mut report = wall.report(now, None, None);
        // No module runs, so no frame process: a host whose hello names its frame socket says
        // it is not serving, and the coordinator publishes none of its frame names until a
        // module's report says it serves (#2193). One whose hello names none says nothing.
        if self.host.ipv6.is_some() || self.host.ipv4.is_some() {
            report.serving = Some(false);
        }
        report
    }
}

/// The mode's task. Returns once the order's sender is gone and the module it ran has ended.
pub async fn run(
    cfg: RendersCfg,
    mut orders: watch::Receiver<Option<RendersOrder>>,
    out: mpsc::UnboundedSender<AgentMsg>,
) {
    loop {
        if orders.borrow_and_update().is_some() {
            break;
        }
        if orders.changed().await.is_err() {
            return;
        }
    }
    let send = |report: RendersReport| {
        let _ = out.send(AgentMsg::Renders(report));
    };
    let mut withheld: Option<String> = None;
    let mut retry_at: Option<Instant> = None;
    let mut next_report = Instant::now();
    loop {
        let run = orders.borrow_and_update().as_ref().is_some_and(|o| o.run);
        if !run {
            // Stopped is not withheld: a failed module's error goes with the order to stop.
            withheld = None;
            retry_at = None;
        }
        if run && retry_at.is_none_or(|t| Instant::now() >= t) {
            // An order followed at once by the end of the connection starts nothing.
            if orders.has_changed().is_err() {
                return;
            }
            let (tx, mut rx) = mpsc::unbounded_channel();
            let module = (cfg.start)(orders.clone(), tx);
            tokio::pin!(module);
            next_report = Instant::now() + cfg.report_every;
            // The module reports from its first report until its loop ends, when it drops its
            // sender. Before (it is starting) and after (its reaper sweeps) the agent reports.
            let mut reporting = false;
            let mut open = true;
            let ended = loop {
                tokio::select! {
                    ended = &mut module => break ended,
                    report = rx.recv(), if open => match report {
                        Some(report) => {
                            send(report);
                            reporting = true;
                            next_report = Instant::now() + cfg.report_every;
                        }
                        None => {
                            open = false;
                            reporting = false;
                        }
                    },
                    _ = tokio::time::sleep_until(next_report), if !reporting => {
                        send(cfg.idle_report(None));
                        next_report = Instant::now() + cfg.report_every;
                    }
                }
            };
            while let Ok(report) = rx.try_recv() {
                send(report);
            }
            match ended {
                Ok(()) => {
                    withheld = None;
                    retry_at = None;
                }
                Err(e) => {
                    let why = format!("{e:#}");
                    tracing::error!(target: "fcvm::fleet::renders", error = %why, retry_in = ?cfg.retry_after, "pages mode: the module ended on an error");
                    withheld = Some(why);
                    retry_at = Some(Instant::now() + cfg.retry_after);
                }
            }
            // The stopped or failed state at once, not at the next tick.
            next_report = Instant::now();
            if orders.has_changed().is_err() {
                return;
            }
            continue;
        }
        tokio::select! {
            _ = tokio::time::sleep_until(next_report) => {
                send(cfg.idle_report(withheld.as_deref()));
                next_report = Instant::now() + cfg.report_every;
            }
            changed = orders.changed() => {
                if changed.is_err() {
                    return;
                }
                // Any new order ends a failed module's wait: a stop and a run that arrive
                // together read as one change.
                retry_at = None;
            }
            _ = tokio::time::sleep_until(retry_at.unwrap_or(next_report)), if retry_at.is_some() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    /// The agent's own cgroup gets the stated limit and no swap, on a renders host that serves
    /// viewers only; the limit covers what the front can hold and the assumed working set.
    #[test]
    fn the_agents_own_cgroup_is_limited_on_a_renders_host_that_serves_viewers() {
        use crate::fleet::agent::sni;
        use crate::fleet::cpuset::{tests::tree, tests::OWN, Unit};
        let root = tree("cpuset cpu memory\n", "0-95\n", &[]);
        let leaf = root.path().join(OWN);
        std::fs::write(leaf.join("memory.max"), "max").unwrap();
        std::fs::write(leaf.join("memory.swap.max"), "max").unwrap();
        let unit = Unit::open(root.path(), std::path::Path::new(OWN), &|_| true).unwrap();
        assert_eq!(limit_agent_memory(&unit).unwrap(), leaf);
        assert_eq!(
            std::fs::read_to_string(leaf.join("memory.max")).unwrap(),
            (3072u64 << 20).to_string()
        );
        assert_eq!(
            std::fs::read_to_string(leaf.join("memory.swap.max")).unwrap(),
            "0"
        );
        assert!(
            std::fs::read_to_string(unit.dir().join("cgroup.subtree_control"))
                .unwrap()
                .contains("+memory")
        );
        // the arithmetic of the doc comment, from the constants
        let (v, p) = (sni::RENDERS_VIEWER_BUFFERS, sni::RENDERS_PLACE_BUFFERS);
        // a relay: its fixed buffers, its relay buffers, its hello, and what the viewer sent
        // past the hello at the kernel's default receive buffer before the buffers were fixed
        let relay = 2 * (v.0 + v.1 + p.0 + p.1) + 2 * sni::RELAY_BUFFER + (32 << 10) + (128 << 10);
        assert_eq!(relay, 768 << 10);
        let hello = (128 << 10) + (32 << 10);
        let front = sni::MAX_RENDERS_RELAYED * relay
            + (sni::MAX_CONNECTIONS - sni::MAX_RENDERS_RELAYED) * hello;
        assert_eq!(front, 2496 << 20);
        assert_eq!(AGENT_MEMORY_MAX as usize - front - (256 << 20), 320 << 20);
        // set only where the agent runs pages mode with a certificate
        let agent = include_str!("mod.rs");
        let at = agent.find("renders::limit_agent_memory(&unit)").unwrap();
        let guard = &agent[..at];
        assert!(guard[guard.rfind("if ").unwrap()..].starts_with("if args.renders && tls_on {"));
        assert_eq!(agent.matches("limit_agent_memory").count(), 1);
        // and only for an agent that relays nothing else
        let checked = agent
            .find("renders::relays_only_the_frame_socket(")
            .unwrap();
        assert!(guard.rfind("if args.renders && tls_on {").unwrap() < checked && checked < at);
    }

    /// On a renders host that serves viewers, the agent's own cgroup (which runs the IPv4
    /// front's relay tasks) is confined to the harness CPUs (`--cpus-harness`), never the
    /// measured rendering sides' CPUs, while the sibling side cgroups keep their own CPUs.
    #[test]
    fn the_agents_own_cgroup_is_confined_to_the_harness_cpus_on_a_renders_host() {
        use crate::fleet::cpuset::{
            cpu_list, parse_cpu_list, tests::tree, tests::OWN, CpuCgroup, Unit,
        };
        let harness = parse_cpu_list("80-95").unwrap();
        let fcvm = parse_cpu_list("0-39").unwrap();
        let engines = parse_cpu_list("40-79").unwrap();
        let root = tree(
            "cpuset cpu memory\n",
            "0-95\n",
            &[("renders-fcvm", "0-39\n"), ("renders-engines", "40-79\n")],
        );
        let leaf = root.path().join(OWN);
        std::fs::write(leaf.join("cpuset.cpus.effective"), "80-95\n").unwrap();
        let unit = Unit::open(root.path(), std::path::Path::new(OWN), &|_| true).unwrap();
        let confined = confine_agent_cpus(&unit, &harness).unwrap();
        assert_eq!(confined.dir(), leaf);
        assert_eq!(confined.cpus(), &harness[..]);
        assert_eq!(
            std::fs::read_to_string(leaf.join("cpuset.cpus")).unwrap(),
            cpu_list(&harness)
        );
        // Sibling cgroups for the measured rendering sides still take their own CPUs.
        assert_eq!(
            CpuCgroup::create(&unit, "renders-fcvm", &fcvm)
                .unwrap()
                .cpus(),
            &fcvm[..]
        );
        assert_eq!(
            CpuCgroup::create(&unit, "renders-engines", &engines)
                .unwrap()
                .cpus(),
            &engines[..]
        );

        // Refused when the kernel leaves the agent subgroup on other CPUs, naming cgroup and uid.
        let root = tree("cpuset\n", "0-95\n", &[]);
        std::fs::write(
            root.path().join(OWN).join("cpuset.cpus.effective"),
            "0-95\n",
        )
        .unwrap();
        let unit = Unit::open(root.path(), std::path::Path::new(OWN), &|_| true).unwrap();
        let e = format!("{:#}", confine_agent_cpus(&unit, &harness).unwrap_err());
        assert!(
            e.contains(&root.path().join(OWN).display().to_string()),
            "{e}"
        );
        assert!(
            e.contains(&format!("uid {}", nix::unistd::geteuid())),
            "{e}"
        );
        assert!(e.contains("asked for"), "{e}");

        // Wired in agent::run under `if args.renders && tls_on`, after verifying the host
        // relays only the frame socket.
        let agent = include_str!("mod.rs");
        let at = agent
            .find("renders::confine_agent_cpus(&unit")
            .expect("agent::run must confine the renders agent's own cgroup to the harness CPUs");
        let guard = &agent[..at];
        assert!(guard[guard.rfind("if ").unwrap()..].starts_with("if args.renders && tls_on {"));
        let checked = agent
            .find("renders::relays_only_the_frame_socket(")
            .unwrap();
        assert!(guard.rfind("if args.renders && tls_on {").unwrap() < checked && checked < at);
        assert_eq!(agent.matches("confine_agent_cpus").count(), 1);
    }

    /// A renders agent with a certificate refuses to run anything else its front would relay.
    #[test]
    fn a_renders_agent_relays_nothing_but_the_frame_socket() {
        relays_only_the_frame_socket(0, 0, false, false, false).unwrap();
        for (args, what) in [
            ((1, 0, false, false, false), "GPU slots"),
            ((0, 1, false, false, false), "phones"),
            ((0, 0, true, false, false), "Windows sandboxes"),
            ((0, 0, false, true, false), "Minecraft servers"),
            ((0, 0, false, false, true), "an aggregator"),
        ] {
            let e = relays_only_the_frame_socket(args.0, args.1, args.2, args.3, args.4)
                .unwrap_err()
                .to_string();
            assert!(e.contains(what), "{e}");
        }
    }

    /// A limit that cannot be written names the cgroup, the uid and the OS error.
    #[test]
    fn a_limit_that_cannot_be_written_names_the_cgroup_the_uid_and_the_error() {
        use crate::fleet::cpuset::{tests::tree, tests::OWN, Unit};
        let root = tree("cpuset cpu memory\n", "0-95\n", &[]);
        let leaf = root.path().join(OWN);
        // a directory where the file is: no write can succeed
        std::fs::create_dir(leaf.join("memory.max")).unwrap();
        let unit = Unit::open(root.path(), std::path::Path::new(OWN), &|_| true).unwrap();
        let e = format!("{:#}", limit_agent_memory(&unit).unwrap_err());
        assert!(e.contains(&leaf.display().to_string()), "{e}");
        assert!(
            e.contains(&format!("uid {}", nix::unistd::geteuid())),
            "{e}"
        );
        assert!(e.contains("os error"), "{e}");
    }

    use super::*;
    use fleet_core::renders::{OrderOverlay, RendersPage};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    fn host() -> RendersHost {
        RendersHost {
            pages: vec![RendersPage {
                id: "a.test".into(),
                url: "https://a.test/".into(),
            }],
            cpus: 40,
            confined: true,
            build: Default::default(),
            ipv6: None,
            ipv4: None,
            v4_port: None,
        }
    }

    fn order(run: bool, seq: Option<u64>) -> Option<RendersOrder> {
        Some(RendersOrder {
            run,
            overlay: seq.map(|seq| OrderOverlay {
                text: Some("hi".into()),
                transform: None,
                chromium_only: false,
                seq,
            }),
        })
    }

    /// A module as the agent sees one: it sends one report (`at` is 1000 plus its start's
    /// number), records every order it is given, and ends as the module does, at an order to
    /// stop or when the sender is gone. The first `fail` starts fail at once.
    struct Fake {
        starts: Arc<AtomicUsize>,
        running: Arc<AtomicUsize>,
        seen: Arc<Mutex<Vec<Option<RendersOrder>>>>,
    }

    fn fake(fail: usize) -> (Fake, RendersCfg) {
        let f = Fake {
            starts: Default::default(),
            running: Default::default(),
            seen: Default::default(),
        };
        let (starts, running, seen) = (f.starts.clone(), f.running.clone(), f.seen.clone());
        let start: StartModule = Arc::new(move |mut orders, reports| {
            let n = starts.fetch_add(1, Ordering::SeqCst);
            let (running, seen) = (running.clone(), seen.clone());
            Box::pin(async move {
                if n < fail {
                    anyhow::bail!("kernel test-1 lacks the bridge teardown fix");
                }
                running.fetch_add(1, Ordering::SeqCst);
                let _ = reports.send(RendersReport {
                    at: 1000 + n as u64,
                    ..Default::default()
                });
                loop {
                    let order = orders.borrow_and_update().clone();
                    seen.lock().unwrap().push(order.clone());
                    if !order.is_some_and(|o| o.run) {
                        break;
                    }
                    if orders.changed().await.is_err() {
                        break;
                    }
                }
                running.fetch_sub(1, Ordering::SeqCst);
                Ok(())
            })
        });
        let cfg = RendersCfg {
            host: host(),
            window_ms: 30_000,
            start,
            report_every: REPORT_EVERY,
            retry_after: RETRY_AFTER,
            keys: Arc::new(watch::channel(FrameKeys::default()).0),
        };
        (f, cfg)
    }

    /// The next report that `want` accepts, skipping the ones before it.
    async fn until(
        rx: &mut mpsc::UnboundedReceiver<AgentMsg>,
        want: impl Fn(&RendersReport) -> bool,
    ) -> RendersReport {
        loop {
            let r = next(rx).await;
            if want(&r) {
                return r;
            }
        }
    }

    async fn next(rx: &mut mpsc::UnboundedReceiver<AgentMsg>) -> RendersReport {
        match tokio::time::timeout(Duration::from_secs(30), rx.recv()).await {
            Ok(Some(AgentMsg::Renders(r))) => r,
            other => panic!("no report: {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_is_reported_before_the_first_order() {
        let (f, cfg) = fake(0);
        let (tx, rx) = watch::channel(None);
        let (out, mut msgs) = mpsc::unbounded_channel();
        let task = tokio::spawn(run(cfg, rx, out));
        tokio::time::sleep(Duration::from_secs(120)).await;
        assert!(msgs.try_recv().is_err(), "a report before any order");
        assert_eq!(f.starts.load(Ordering::SeqCst), 0);
        // An order to stop is an order: the host says it is stopped, and starts nothing.
        tx.send_replace(order(false, None));
        let r = next(&mut msgs).await;
        assert_eq!(r.withheld, None);
        assert_eq!(r.tiles.len(), 2);
        assert!(r.tiles.iter().all(|t| t.state == "waiting"));
        assert_eq!(f.starts.load(Ordering::SeqCst), 0);
        tx.send_replace(order(true, None));
        until(&mut msgs, |r| r.at == 1000).await;
        assert_eq!(f.starts.load(Ordering::SeqCst), 1);
        drop(tx);
        task.await.unwrap();
    }

    /// The module follows the order itself: an overlay change reaches it without a new
    /// start, an order to stop ends it, and the host then reports every few seconds that
    /// nothing is in flight. An order to run starts the next module.
    #[tokio::test(start_paused = true)]
    async fn an_order_to_stop_ends_the_module_and_one_to_run_starts_the_next() {
        let (f, cfg) = fake(0);
        let (tx, rx) = watch::channel(order(true, None));
        let (out, mut msgs) = mpsc::unbounded_channel();
        let task = tokio::spawn(run(cfg, rx, out));
        assert_eq!(next(&mut msgs).await.at, 1000);
        tx.send_replace(order(true, Some(4)));
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(f.starts.load(Ordering::SeqCst), 1);
        assert_eq!(f.running.load(Ordering::SeqCst), 1);
        assert!(f.seen.lock().unwrap().contains(&order(true, Some(4))));

        tx.send_replace(order(false, Some(4)));
        let stopped = next(&mut msgs).await;
        assert_eq!(f.running.load(Ordering::SeqCst), 0);
        assert_eq!(stopped.withheld, None);
        assert!(stopped.sides.values().all(|s| s.search.in_flight == 0));
        let t0 = Instant::now();
        next(&mut msgs).await;
        assert_eq!(Instant::now() - t0, REPORT_EVERY);

        tx.send_replace(order(true, Some(4)));
        until(&mut msgs, |r| r.at == 1001).await;
        assert_eq!(f.starts.load(Ordering::SeqCst), 2);
        assert!(!task.is_finished());
        drop(tx);
        task.await.unwrap();
        assert_eq!(f.running.load(Ordering::SeqCst), 0);
    }

    /// A module that fails leaves the agent up: the host reports why it renders nothing
    /// (`withheld`) every few seconds, and starts the module again after the retry time, or
    /// at once after an order to stop and one to run.
    #[tokio::test(start_paused = true)]
    async fn a_module_that_fails_is_reported_withheld_and_started_again() {
        let (f, cfg) = fake(2);
        let (tx, rx) = watch::channel(order(true, None));
        let (out, mut msgs) = mpsc::unbounded_channel();
        let task = tokio::spawn(run(cfg, rx, out));
        let failed = next(&mut msgs).await;
        let why = failed.withheld.expect("the error is reported");
        assert!(why.contains("bridge teardown fix"), "{why}");
        let t0 = Instant::now();
        let again = next(&mut msgs).await;
        assert_eq!(Instant::now() - t0, REPORT_EVERY);
        assert!(again.withheld.is_some());
        assert_eq!(f.starts.load(Ordering::SeqCst), 1);
        assert!(!task.is_finished());
        // the retry time: the second start fails too
        while f.starts.load(Ordering::SeqCst) < 2 {
            next(&mut msgs).await;
        }
        assert!(Instant::now() - t0 >= RETRY_AFTER - REPORT_EVERY);
        // stop and run: no wait for the retry time
        tx.send_replace(order(false, None));
        until(&mut msgs, |r| r.withheld.is_none()).await;
        let t1 = Instant::now();
        tx.send_replace(order(true, None));
        until(&mut msgs, |r| r.at == 1002).await;
        assert!(Instant::now() - t1 < REPORT_EVERY);
        assert_eq!(f.running.load(Ordering::SeqCst), 1);
        drop(tx);
        task.await.unwrap();
        assert_eq!(f.running.load(Ordering::SeqCst), 0);
    }

    /// While no module runs there is no frame process, and every report the agent makes then
    /// says the frame socket is not serving: before the first module, after an order to stop
    /// and after a module that failed (#2193). The module's own reports are passed on as
    /// they are. An agent whose hello names no frame socket says nothing of one.
    #[tokio::test(start_paused = true)]
    async fn the_agents_own_reports_say_the_frame_socket_is_not_serving() {
        let (_f, cfg) = fake(0);
        assert_eq!(cfg.idle_report(None).serving, None);
        let (_f, mut cfg) = fake(1);
        cfg.host.ipv6 = Some("2001:db8::1".into());
        let (tx, rx) = watch::channel(order(false, None));
        let (out, mut msgs) = mpsc::unbounded_channel();
        let task = tokio::spawn(run(cfg, rx, out));
        assert_eq!(next(&mut msgs).await.serving, Some(false), "stopped");
        tx.send_replace(order(true, None));
        let failed = until(&mut msgs, |r| r.withheld.is_some()).await;
        assert_eq!(failed.serving, Some(false), "failed");
        let module = until(&mut msgs, |r| r.at == 1001).await;
        assert_eq!(module.serving, None, "the module's report");
        drop(tx);
        task.await.unwrap();
    }

    /// A module that has ended its renders sends nothing while its reaper sweeps (it drops its
    /// report sender with its loop): the agent reports at the cadence meanwhile.
    #[tokio::test(start_paused = true)]
    async fn a_module_ending_its_sweep_is_reported_at_the_cadence() {
        let sweeping = Arc::new(AtomicUsize::new(0));
        let s = sweeping.clone();
        let start: StartModule = Arc::new(move |mut orders, reports| {
            let s = s.clone();
            Box::pin(async move {
                let _ = reports.send(RendersReport {
                    at: 1000,
                    ..Default::default()
                });
                while orders.borrow_and_update().as_ref().is_some_and(|o| o.run) {
                    if orders.changed().await.is_err() {
                        break;
                    }
                }
                drop(reports);
                s.store(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(12)).await;
                s.store(2, Ordering::SeqCst);
                Ok(())
            })
        });
        let cfg = RendersCfg { start, ..fake(0).1 };
        let (tx, rx) = watch::channel(order(true, None));
        let (out, mut msgs) = mpsc::unbounded_channel();
        let task = tokio::spawn(run(cfg, rx, out));
        until(&mut msgs, |r| r.at == 1000).await;
        tx.send_replace(order(false, None));
        let t0 = Instant::now();
        next(&mut msgs).await;
        assert_eq!(Instant::now() - t0, REPORT_EVERY);
        assert_eq!(sweeping.load(Ordering::SeqCst), 1, "still sweeping");
        next(&mut msgs).await;
        assert_eq!(Instant::now() - t0, 2 * REPORT_EVERY);
        drop(tx);
        task.await.unwrap();
    }

    /// An order followed at once by the end of the connection starts no module.
    #[tokio::test(start_paused = true)]
    async fn an_order_on_a_connection_already_ended_starts_nothing() {
        let (f, cfg) = fake(0);
        let (tx, rx) = watch::channel(order(true, None));
        drop(tx);
        let (out, _msgs) = mpsc::unbounded_channel();
        run(cfg, rx, out).await;
        assert_eq!(f.starts.load(Ordering::SeqCst), 0);
    }

    /// A stop and a run that arrive together while a failed module waits for its retry still
    /// start the module at once: any new order ends the wait.
    #[tokio::test(start_paused = true)]
    async fn a_new_order_ends_the_wait_after_a_failure() {
        let (_f, cfg) = fake(1);
        let (tx, rx) = watch::channel(order(true, None));
        let (out, mut msgs) = mpsc::unbounded_channel();
        let task = tokio::spawn(run(cfg, rx, out));
        assert!(next(&mut msgs).await.withheld.is_some());
        let t0 = Instant::now();
        tx.send_replace(order(false, None));
        tx.send_replace(order(true, None));
        until(&mut msgs, |r| r.at == 1001).await;
        assert!(Instant::now() - t0 < REPORT_EVERY);
        drop(tx);
        task.await.unwrap();
    }

    /// A module that is still starting has no report of its own: the host says it renders
    /// nothing yet, at the same cadence.
    #[tokio::test(start_paused = true)]
    async fn a_module_still_starting_is_reported_at_the_cadence() {
        let started = Arc::new(AtomicUsize::new(0));
        let s = started.clone();
        let start: StartModule = Arc::new(move |mut orders, _reports| {
            s.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                while orders.changed().await.is_ok() {}
                Ok(())
            })
        });
        let cfg = RendersCfg { start, ..fake(0).1 };
        let (tx, rx) = watch::channel(order(true, None));
        let (out, mut msgs) = mpsc::unbounded_channel();
        let task = tokio::spawn(run(cfg, rx, out));
        let first = next(&mut msgs).await;
        assert!(first.sides.values().all(|s| s.search.in_flight == 0));
        let t0 = Instant::now();
        next(&mut msgs).await;
        assert_eq!(Instant::now() - t0, REPORT_EVERY);
        assert_eq!(started.load(Ordering::SeqCst), 1);
        drop(tx);
        task.await.unwrap();
    }

    /// The messages `bench/chromium/renders_agent_check.py` reads and sends, in the file its
    /// own test drives a stand-in agent with: the hello and a report are this build's
    /// serialisation, and the orders are what this build parses.
    #[test]
    fn the_host_checks_recorded_messages_are_this_builds() {
        use fleet_core::protocol::CoordMsg;
        use fleet_core::renders_wall::Completed;
        let args = crate::fleet::renders::agent_args(
            &[
                "--out=o",
                "--run-dir=r",
                "--bench=b",
                "--corpus=c",
                "--urls=https://example.com/,https://news.example.org/front",
                "--snapshot-tag=t",
            ]
            .map(String::from),
        )
        .unwrap();
        let all: Vec<u32> = (0..96).collect();
        let host = crate::fleet::renders::hello(
            &args,
            &crate::fleet::renders::HostFacts {
                unit_cpus: Some(&all),
                kernel: "7.3.3-fcvm-test",
                instance_type: None,
                snapshot: None,
                bundle_sha256: Some("feed".into()),
            },
        )
        .unwrap();
        let hello = AgentMsg::Hello {
            host: "renders-agent-check".into(),
            arch: "aarch64".into(),
            gpus: vec![],
            capacity: 0,
            store_ready_at: None,
            boot: Default::default(),
            phones: vec![],
            phone_actions: vec![],
            potato_players: 0,
            potato_cpus: 0,
            potato_confined: false,
            windows: 0,
            windows_actions: vec![],
            minecraft: 0,
            minecraft_server: None,
            renders: Some(host.clone()),
            starts_only: false,
        };
        let mut wall = Wall::new(host.pages.clone(), SearchParams::default(), 30_000, 1_000);
        wall.order(
            &RendersOrder {
                run: true,
                overlay: None,
            },
            1_000,
        );
        wall.serving(Some(1));
        for side in 0..2 {
            wall.render(&Completed {
                side,
                page: 0,
                at: 2_000,
                ms: 300.0,
                level: 1,
                epoch: 0,
                error: None,
            });
        }
        let report = AgentMsg::Renders(wall.report(3_000, None, None));
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/bench/chromium/renders_agent_protocol.jsonl"
        );
        let recorded = std::fs::read_to_string(path).unwrap();
        let lines: Vec<serde_json::Value> = recorded
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let ours = [
            serde_json::to_value(&hello).unwrap(),
            serde_json::to_value(&report).unwrap(),
        ];
        assert_eq!(
            lines[..2],
            ours,
            "{path} is not this build's; its first two lines are:\n{}\n{}",
            ours[0],
            ours[1]
        );
        assert!(lines.len() > 2, "the orders follow");
        for order in &lines[2..] {
            let parsed: CoordMsg = serde_json::from_value(order.clone()).unwrap();
            assert!(matches!(parsed, CoordMsg::Renders { .. }), "{order}");
        }
    }

    /// With a certificate the module serves its frame socket on the host's IPv6 address and the
    /// declared IPv4 port, and the hello names the addresses the coordinator mints the names
    /// for; without an address the hello names none.
    #[test]
    fn the_agent_serves_frames_where_its_hello_says() {
        let argv = [
            "--out=o",
            "--run-dir=r",
            "--bench=b",
            "--corpus=c",
            "--urls=https://a.test/",
            "--snapshot-tag=t",
        ]
        .map(String::from);
        let mut module = crate::fleet::renders::agent_args(&argv).unwrap();
        let mut h = host();
        serve_frames(
            &mut module,
            &mut h,
            "/run/x/tls.json".into(),
            Some("2001:db8:1:2:3::1".parse().unwrap()),
            "0.0.0.0",
            Some(20217),
            Some("192.0.2.10".into()),
        );
        assert_eq!(module.frames_tls_listen, ["[2001:db8:1:2:3::1]:443"]);
        // the IPv4 port is the front's: its connections carry PROXY headers
        assert_eq!(module.frames_proxied_listen, ["0.0.0.0:20217"]);
        assert_eq!(module.frames_tls_file, Some("/run/x/tls.json".into()));
        assert!(crate::fleet::renders::serves_frames(&module));
        assert_eq!(h.ipv6.as_deref(), Some("2001:db8:1:2:3::1"));
        assert_eq!(
            (h.ipv4.as_deref(), h.v4_port),
            (Some("192.0.2.10"), Some(20217))
        );
        // no public IPv4 address: the port is served, the hello names no IPv4 path
        let mut module = crate::fleet::renders::agent_args(&argv).unwrap();
        let mut h = host();
        serve_frames(
            &mut module,
            &mut h,
            "f".into(),
            None,
            "0.0.0.0",
            Some(20217),
            None,
        );
        assert_eq!(module.frames_proxied_listen, ["0.0.0.0:20217"]);
        assert!(module.frames_tls_listen.is_empty());
        assert_eq!((h.ipv6, h.ipv4, h.v4_port), (None, None, None));
        // no address at all: no frame socket
        let mut module = crate::fleet::renders::agent_args(&argv).unwrap();
        let mut h = host();
        serve_frames(&mut module, &mut h, "f".into(), None, "0.0.0.0", None, None);
        assert!(!crate::fleet::renders::serves_frames(&module));
        assert_eq!(module.frames_tls_file, None);
        assert_eq!(h, host());
    }

    /// The agent's module leaves SIGTERM and SIGINT to the process (the session's source
    /// test pins that the agent passes this constant).
    #[test]
    fn the_agents_module_registers_no_signal_handler() {
        assert_eq!(AGENT_SIGNALS, Signals::LeaveToTheProcess);
    }

    /// The agent's module keeps bounded records (the sizes the docs state).
    #[test]
    fn the_agents_module_keeps_bounded_records() {
        assert_eq!(
            AGENT_BOUNDS,
            Bounds {
                renders_bytes: 64 << 20,
                samples_bytes: 16 << 20,
                failed_clone_logs: 50,
            }
        );
    }

    /// `--renders` turns the mode on and takes renders-bench's options through
    /// `--renders-arg`, which the module then parses as renders-bench does; neither goes
    /// without the other, and an agent started without them has no mode.
    #[test]
    fn the_agent_takes_the_mode_and_its_options_together() {
        use clap::Parser;
        let parse = |extra: &[&str]| {
            let base = [
                "fcvm",
                "fleet",
                "agent",
                "--stdio",
                "--image=x",
                "--base-port=1",
            ];
            let cli = crate::cli::Cli::try_parse_from(base.iter().chain(extra))?;
            let crate::cli::Commands::Fleet(fleet) = cli.cmd else {
                panic!("not the fleet command");
            };
            let crate::cli::FleetCommand::Agent(args) = fleet.cmd else {
                panic!("not the agent");
            };
            Ok::<_, clap::Error>(args)
        };
        let args = parse(&[]).unwrap();
        assert!(!args.renders && args.renders_args.is_empty());
        let args = parse(&[
            "--renders",
            "--renders-arg=--out=o",
            "--renders-arg=--run-dir=r",
            "--renders-arg",
            "--bench=b",
            "--renders-arg=--corpus=c",
            "--renders-arg=--urls=https://a.test/",
            "--renders-arg=--snapshot-tag=t",
            "--renders-arg=--max-engines=36",
        ])
        .unwrap();
        assert!(args.renders);
        let module = crate::fleet::renders::agent_args(&args.renders_args).unwrap();
        assert_eq!(module.max_engines, 36);
        assert_eq!(module.bench, PathBuf::from("b"));
        assert!(parse(&["--renders"]).is_err());
        assert!(parse(&["--renders-arg=--out=o"]).is_err());
        // the frame socket's address as a root unit put it there: no prefix, no root
        let mode = [
            "--renders",
            "--renders-arg=--out=o",
            "--tls-file=/run/x/tls.json",
        ];
        let with = |extra: &[&str]| parse(&[&mode[..], extra].concat());
        let args = with(&["--frames-ipv6=2001:db8::1"]).unwrap();
        assert_eq!(args.frames_ipv6, Some("2001:db8::1".parse().unwrap()));
        assert!(
            with(&["--frames-ipv6-from-imds"])
                .unwrap()
                .frames_ipv6_from_imds
        );
        for refused in [
            &["--frames-ipv6=2001:db8::1", "--frames-ipv6-from-imds"][..],
            &["--frames-ipv6-from-imds", "--ipv6-prefix-from-imds"],
            &["--frames-ipv6=2001:db8::1", "--ipv6-prefix=2001:db8::/80"],
        ] {
            assert!(with(refused).is_err(), "{refused:?}");
        }
        assert!(
            parse(&["--frames-ipv6-from-imds"]).is_err(),
            "without --renders"
        );
        // an agent with a prefix runs as root, and pages mode does not
        for prefix in ["--ipv6-prefix=2001:db8::/80", "--ipv6-prefix-from-imds"] {
            assert!(with(&[prefix]).is_err(), "{prefix}");
        }
        // without a certificate there is no frame socket to give an address
        for alone in ["--frames-ipv6=2001:db8::1", "--frames-ipv6-from-imds"] {
            let e = parse(&["--renders", "--renders-arg=--out=o", alone])
                .expect_err("refused without a certificate")
                .to_string();
            assert!(e.contains("--tls"), "{alone}: {e}");
        }
    }

    /// The renders image's unit gives the agent the user data's words, then renders.env's
    /// (RENDERS_AGENT_ARGS, RENDERS_FRAME_ARGS from renders.conf), then the address unit's
    /// (RENDERS_ADDRESS_ARGS): together they parse, with the frame socket's options as the
    /// image means them, and an option given twice is refused.
    #[test]
    fn the_renders_images_agent_words_parse_together() {
        use clap::Parser;
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fleet/ami/renders");
        let conf = std::fs::read_to_string(root.join("renders.conf")).unwrap();
        let frame = conf
            .lines()
            .find_map(|l| l.strip_prefix("RENDERS_FRAME_ARGS=\""))
            .and_then(|l| l.strip_suffix('"'))
            .expect("renders.conf sets RENDERS_FRAME_ARGS");
        let script = std::fs::read_to_string(root.join("renders-address.sh")).unwrap();
        let template = script
            .split("RENDERS_ADDRESS_ARGS=\"")
            .nth(1)
            .and_then(|t| t.split('"').next())
            .expect("renders-address.sh writes RENDERS_ADDRESS_ARGS");
        let address = template
            .replacen("%s", "192.0.2.5", 1)
            .replacen("%s", "2001:db8::1", 1);
        // the user data's words, in the shape the infrastructure writes them
        let user_data =
            "--dial wss://coord.example.test/agent --access-secret example/agent-token \
            --tls-secret example/tls --secret-region example-region \
            --spot-notice-url http://169.254.169.254 \
            --store-ready-file /var/lib/fcvm-fleet/store-ready";
        let agent =
            "--renders --image unused --base-port 1 --host-from-imds --renders-arg=--out=o \
                     --renders-arg=--run-dir=r --renders-arg=--bench=b --renders-arg=--corpus=c \
                     --renders-arg=--urls=https://a.test/ --renders-arg=--snapshot-tag=t";
        let words = |extra: &str| {
            let line = format!("fcvm fleet agent {user_data} {agent} {frame} {address} {extra}");
            crate::cli::Cli::try_parse_from(line.split_whitespace().collect::<Vec<_>>())
        };
        let cli = words("").unwrap();
        let crate::cli::Commands::Fleet(fleet) = cli.cmd else {
            panic!("not the fleet command");
        };
        let crate::cli::FleetCommand::Agent(args) = fleet.cmd else {
            panic!("not the agent");
        };
        assert_eq!(args.tls_dir, PathBuf::from("/run/fcvm-fleet-tls"));
        assert_eq!(args.tls_publish_base, Some(20200));
        assert_eq!(args.publish_ip, "192.0.2.5");
        assert!(args.public_ipv4_from_imds && args.renders);
        assert_eq!(args.frames_ipv6, Some("2001:db8::1".parse().unwrap()));
        assert!(
            args.ipv6_prefix.is_none() && !args.ipv6_prefix_from_imds,
            "no root needed"
        );
        assert!(words("--tls-dir /x").is_err(), "an option given twice");
    }

    /// The agent over one connection: the hello says the host runs the mode, the order
    /// reaches the module, the module's report reaches the coordinator, and the end of the
    /// connection ends the module before `serve` returns.
    #[tokio::test]
    async fn the_agent_says_it_runs_the_mode_and_passes_orders_and_reports() {
        use crate::fleet::lines::{spawn_writer, LineReader};
        use fleet_core::protocol::CoordMsg;
        let (f, cfg) = fake(0);
        let keys = cfg.keys.subscribe();
        let held = vec!["5b".repeat(32)];
        for list in [held.clone(), vec![], vec!["zz".into()]] {
            cfg.admit_keys(&list);
            assert_eq!(keys.borrow().0, held, "after {list:?}");
        }
        let agent = super::super::Agent {
            host: "renders-host".into(),
            gpus: vec![],
            phones: vec![],
            capacity: 0,
            base_port: 20000,
            cfg: super::super::slot::AgentCfg {
                fcvm: "/nonexistent/fcvm".into(),
                image: "unused".into(),
                extra_args: vec![],
                publish_ip: "127.0.0.1".into(),
                frame_host: "127.0.0.1".into(),
                ipv6_prefix: None,
                frame_zone: None,
                tls_publish_base: None,
                public_ipv4: None,
                place: None,
                sysfs_root: "/nonexistent-sysfs".into(),
                start_timeout: Duration::from_secs(1),
                stop_grace: Duration::from_secs(1),
                gpu_free_timeout: Duration::from_secs(1),
                health_interval: Duration::from_secs(1),
                backoff_min: Duration::from_secs(1),
                backoff_max: Duration::from_secs(1),
                stable_after: Duration::from_secs(1),
                scrub: false,
                scrub_timeout: Duration::from_secs(1),
                quarantine_after: 3,
                gone_for: super::super::slot::GONE_FOR,
                phone: None,
                scene_token: Default::default(),
            },
            spot_notice_url: None,
            spot_poll: Duration::from_secs(5),
            aggregate: None,
            starts: None,
            store_ready_file: None,
            boot: Default::default(),
            potato: None,
            windows: None,
            minecraft: None,
            renders: Some(cfg),
            ipv4_front: None,
            machine: None,
        };
        let (coord, agent_side) = tokio::io::duplex(1 << 16);
        let (agent_in, agent_out) = tokio::io::split(agent_side);
        let (coord_in, coord_out) = tokio::io::split(coord);
        let serving = tokio::spawn(super::super::serve(agent, agent_in, agent_out));
        let (to_agent, writer) = spawn_writer::<CoordMsg, _>(coord_out, "agent");
        let mut from_agent = LineReader::new(coord_in, "agent");
        async fn recv<R: tokio::io::AsyncRead + Unpin>(from: &mut LineReader<R>) -> AgentMsg {
            tokio::time::timeout(Duration::from_secs(10), from.next::<AgentMsg>())
                .await
                .expect("a message within 10 s")
                .unwrap()
                .expect("the connection is open")
        }
        let AgentMsg::Hello { renders, .. } = recv(&mut from_agent).await else {
            panic!("the hello first");
        };
        assert_eq!(renders, Some(host()));
        // The scene's admission keys go to the module's frame socket. An order after it on the
        // same connection shows when it was read.
        let mut scene = fleet_core::protocol::SharedScene::new(
            &fleet_core::scene::Scene::new(1_000),
            16.0 / 9.0,
        );
        scene.admit_keys = vec!["5a".repeat(32)];
        to_agent.send(CoordMsg::Scene(scene.clone())).unwrap();
        to_agent
            .send(CoordMsg::Renders {
                order: order(true, Some(2)).unwrap(),
            })
            .unwrap();
        let mut first = true;
        loop {
            if let AgentMsg::Renders(r) = recv(&mut from_agent).await {
                if std::mem::take(&mut first) {
                    assert_eq!(keys.borrow().0, scene.admit_keys);
                }
                assert_eq!(r.at, 1000);
                break;
            }
        }
        assert!(f.seen.lock().unwrap().contains(&order(true, Some(2))));
        assert_eq!(f.running.load(Ordering::SeqCst), 1);
        drop(to_agent);
        let _ = writer.await;
        tokio::time::timeout(Duration::from_secs(10), serving)
            .await
            .expect("serve returns once its input closes")
            .unwrap()
            .unwrap();
        assert_eq!(
            f.running.load(Ordering::SeqCst),
            0,
            "the module ended first"
        );
    }
}
