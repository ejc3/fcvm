//! Agent connections. Each is newline-delimited JSON over a byte stream: a child process's
//! stdin and stdout (`fcvm fleet agent --stdio` locally, or the same through `ssh <host>`), or
//! the `/agent` WebSocket a GPU host's agent dials.
//!
//! A dialed agent names its host in its hello, and the coordinator checks that name
//! ([`AgentIdentity`]): with host templates configured, it must be an EC2 instance of this
//! fleet's hosts (`Purpose=fcvm-fleet-host`, `Purpose=fcvm-fleet-renders` for pages mode's
//! host or `Purpose=fcvm-fleet-starts` for the Starts host, and `Fleet=<--fleet-name>`,
//! pending or running), and the connection must come from that instance (its public IPv4 address, or one of its IPv6
//! addresses or delegated prefixes, as `CF-Connecting-IP` names it). A host of another fleet
//! cannot join, and a machine holding a stolen agent token cannot pass for a host by naming
//! its instance id, which snapshots show. A refusal is logged at warn with
//! `marker=fleet-agent-refused`.

use super::hosts::{HelloListingFailures, HostClass, HostDriver};
use super::{Cmd, Handle};
use crate::fleet::lines::{spawn_writer, LineReader};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use fleet_core::protocol::{AgentMsg, CoordMsg};
use std::net::IpAddr;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{oneshot, watch};

static NEXT_CONN: AtomicU64 = AtomicU64::new(1);

/// The log marker of an agent the coordinator refused (its Access token, or the host its hello
/// names), for an alarm.
pub const AGENT_REFUSED_MARKER: &str = "fleet-agent-refused";

/// Whether the host an agent's hello names may join this fleet.
#[async_trait]
pub trait AgentIdentity: Send + Sync {
    /// The class of the instance `host` is, or why it may not join over a connection from
    /// `source` (`None`: unknown).
    async fn check(
        &self,
        host: &str,
        source: Option<IpAddr>,
    ) -> std::result::Result<HostClass, String>;
}

/// Whether a hello fits the class of the instance its agent runs on: pages mode's host says
/// it runs the mode and offers nothing of the wall's, and a GPU host does not say it runs the
/// mode. The Starts host says it runs only that demo and offers nothing of the wall's, and no
/// other host says so. `Err` names the class and what the hello said.
pub fn hello_fits(class: HostClass, hello: &AgentMsg) -> std::result::Result<(), String> {
    let AgentMsg::Hello {
        host,
        renders,
        starts_only,
        ..
    } = hello
    else {
        return Err("not a hello".into());
    };
    let wall = wall_offers(hello);
    let and_wall =
        |role: &str| (!wall.is_empty()).then(|| format!("{role} and {}", wall.join(", ")));
    let said = match (class, renders.is_some(), *starts_only) {
        (HostClass::Gpu, false, false) => None,
        (HostClass::Renders, true, false) => and_wall("renders"),
        (HostClass::Starts, false, true) => and_wall("Starts only"),
        (HostClass::Renders, false, false) => Some("no renders".to_string()),
        (HostClass::Starts, _, false) => Some("not Starts only".to_string()),
        (HostClass::Starts, true, true) => Some("Starts only and renders".to_string()),
        (_, _, true) => Some("Starts only".to_string()),
        (HostClass::Gpu, true, false) => Some("renders".to_string()),
    };
    match said {
        None => Ok(()),
        Some(said) => Err(format!(
            "instance {host} is a {} (Purpose={}), and its hello says {said}",
            class.noun(),
            class.purpose()
        )),
    }
}

/// What a hello offers of the wall's (GPUs, phones, sandboxes, servers, potato players), as
/// counts in words; empty for a hello that offers none, or that is not a hello.
fn wall_offers(hello: &AgentMsg) -> Vec<String> {
    let AgentMsg::Hello {
        gpus,
        phones,
        potato_players,
        windows,
        minecraft,
        ..
    } = hello
    else {
        return Vec::new();
    };
    [
        (gpus.len(), "GPU", "GPUs"),
        (phones.len(), "phone", "phones"),
        (*windows as usize, "Windows sandbox", "Windows sandboxes"),
        (*minecraft as usize, "Minecraft server", "Minecraft servers"),
        (*potato_players as usize, "potato player", "potato players"),
    ]
    .into_iter()
    .filter(|(n, _, _)| *n > 0)
    .map(|(n, one, many)| format!("{n} {}", if n == 1 { one } else { many }))
    .collect()
}

/// What the hello of a host that is not one of the wall's (it says pages mode, or Starts
/// only) offers of the wall's, which the coordinator ignores; `None` for any other hello.
/// Said in the log when no host class is checked (no launch templates), where `hello_fits`
/// does not refuse it.
fn ignored_wall_offers(hello: &AgentMsg) -> Option<String> {
    let AgentMsg::Hello {
        renders,
        starts_only,
        ..
    } = hello
    else {
        return None;
    };
    if renders.is_none() && !starts_only {
        return None;
    }
    let wall = wall_offers(hello);
    (!wall.is_empty()).then(|| wall.join(", "))
}

/// One host group an agent's host may belong to: its class, driver and regions.
pub struct FleetGroup {
    pub class: HostClass,
    pub driver: Arc<dyn HostDriver>,
    pub regions: Vec<String>,
    /// Where a failed listing of one of the group's regions is reported, without waiting: the
    /// group's launcher then spares that region's hosts whose hello it may have refused
    /// (`hosts::HelloListingFailures`).
    pub failures: Option<HelloListingFailures>,
}

/// An agent's host must be one of this fleet's hosts: an EC2 instance, pending or running,
/// that a group's driver lists in one of the group's regions (`Purpose=fcvm-fleet-host` for
/// the GPU hosts, `Purpose=fcvm-fleet-renders` for pages mode's host,
/// `Purpose=fcvm-fleet-starts` for the Starts host, and `Fleet=<fleet>`). Every group's
/// regions are listed at once, and the first listing that
/// names the host decides, so a hello waits for its own region's listing, not the slowest. A
/// region whose listing fails is passed over and reported to its group's launcher; a host
/// found nowhere is refused once every listing has answered, naming the failed listings, and
/// dials again. So a listing failure refuses only hosts that may be in that region.
///
/// A name in `fixed` is a host the coordinator does not launch (`--fixed-host`): it is no
/// instance, so no listing is asked and only its name is checked, and its hello must fit a GPU
/// host's.
pub struct FleetHosts {
    pub groups: Vec<FleetGroup>,
    pub fixed: Vec<String>,
    /// For the refusal's text.
    pub fleet: String,
}

#[async_trait]
impl AgentIdentity for FleetHosts {
    async fn check(
        &self,
        host: &str,
        source: Option<IpAddr>,
    ) -> std::result::Result<HostClass, String> {
        if self.fixed.iter().any(|f| f == host) {
            return Ok(HostClass::Gpu);
        }
        let source = source.ok_or("the connection's source address is unknown")?;
        use futures_util::StreamExt;
        // (pair index, why) of each failed listing, put in the pairs' order for the refusal.
        let mut failed: Vec<(usize, String)> = Vec::new();
        let mut lists: futures_util::stream::FuturesUnordered<_> = self
            .groups
            .iter()
            .flat_map(|g| g.regions.iter().map(move |r| (g, r)))
            .enumerate()
            .map(|(i, (g, region))| async move { (i, g, region, g.driver.hosts(region).await) })
            .collect();
        // An instance is in one region and has one class, so the first listing that names it
        // decides; the others are dropped unanswered.
        while let Some((i, g, region, listed)) = lists.next().await {
            let hosts = match listed {
                Ok(hosts) => hosts,
                Err(e) => {
                    if let Some(f) = &g.failures {
                        f.report(region.clone(), tokio::time::Instant::now());
                    }
                    failed.push((
                        i,
                        format!(
                            "listing this fleet's {}s in {region}: {e:#}",
                            g.class.noun()
                        ),
                    ));
                    continue;
                }
            };
            if let Some(h) = hosts.iter().find(|h| h.id == host) {
                if !h.live() {
                    return Err(format!("instance {host} is {}", h.state));
                }
                return if h.sources.iter().any(|s| owns(s, source)) {
                    Ok(g.class)
                } else {
                    Err(format!(
                        "the connection comes from {source}, not from instance {host}"
                    ))
                };
            }
        }
        failed.sort();
        let failed: Vec<String> = failed.into_iter().map(|(_, why)| why).collect();
        if !failed.is_empty() {
            return Err(failed.join("; "));
        }
        let tags: Vec<String> = self
            .groups
            .iter()
            .map(|g| format!("Purpose={} in {}", g.class.purpose(), g.regions.join(", ")))
            .collect();
        Err(format!(
            "{host} is not an instance tagged Fleet={} and {}, nor a --fixed-host",
            self.fleet,
            tags.join(" or ")
        ))
    }
}

/// Whether `source` is `address` or inside the prefix `address/length`.
fn owns(address: &str, source: IpAddr) -> bool {
    let (addr, len) = match address.split_once('/') {
        Some((a, l)) => (a, l.parse::<u32>().ok()),
        None => (address, None),
    };
    let Ok(addr) = addr.parse::<IpAddr>() else {
        return false;
    };
    match (addr.to_canonical(), source.to_canonical(), len) {
        (a, s, None) => a == s,
        (IpAddr::V6(a), IpAddr::V6(s), Some(l)) if l <= 128 => {
            let mask = u128::MAX.checked_shl(128 - l).unwrap_or(0);
            u128::from(a) & mask == u128::from(s) & mask
        }
        (IpAddr::V4(a), IpAddr::V4(s), Some(l)) if l <= 32 => {
            let mask = u32::MAX.checked_shl(32 - l).unwrap_or(0);
            u32::from(a) & mask == u32::from(s) & mask
        }
        _ => false,
    }
}

/// Serve one agent connection until it closes. The first message must be a hello, and the
/// actor must accept the host it names.
pub async fn serve_connection<R, W>(input: R, output: W, handle: &Handle) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    serve_checked(input, output, handle, None, None).await
}

/// [`serve_connection`], with the hello's host checked by `identity` first against the
/// connection's `source` address.
pub async fn serve_checked<R, W>(
    input: R,
    output: W,
    handle: &Handle,
    identity: Option<&dyn AgentIdentity>,
    source: Option<IpAddr>,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let conn = NEXT_CONN.fetch_add(1, Ordering::Relaxed);
    let mut reader = LineReader::new(input, "agent");
    let hello = match reader.next::<AgentMsg>().await? {
        Some(m @ AgentMsg::Hello { .. }) => m,
        Some(other) => bail!("agent spoke before its hello: {other:?}"),
        None => bail!("agent closed before its hello"),
    };
    if let (Some(identity), AgentMsg::Hello { host, .. }) = (identity, &hello) {
        if let Err(why) = identity
            .check(host, source)
            .await
            .and_then(|class| hello_fits(class, &hello))
        {
            tracing::warn!(
                marker = AGENT_REFUSED_MARKER,
                host = %host,
                reason = %why,
                "refusing an agent: its host is not one of this fleet's, or its hello does not fit the host's class"
            );
            bail!("refused the agent for {host}: {why}");
        }
    } else if let (AgentMsg::Hello { host, .. }, Some(ignored)) =
        (&hello, ignored_wall_offers(&hello))
    {
        tracing::warn!(
            host = %host,
            "the hello says pages mode or Starts only and also offers {ignored}: the wall's are ignored, and no host class is checked here"
        );
    }
    let (host_name, minecraft_servers) = match &hello {
        AgentMsg::Hello {
            host, minecraft, ..
        } => (host.clone(), *minecraft),
        _ => unreachable!("the first message is a hello"),
    };
    let (tx, writer) = spawn_writer::<CoordMsg, _>(output, "agent");
    // It holds the agent's input, so it ends with this call, a cancelled one included.
    let _writer = AbortOnDrop(writer);
    let (reply, accepted) = oneshot::channel();
    handle
        .cmds
        .send(Cmd::AgentHello {
            conn,
            msg: hello,
            tx,
            reply,
        })
        .await
        .ok()
        .context("the coordinator stopped")?;
    if !accepted.await.unwrap_or(false) {
        bail!("the coordinator refused the agent's hello (it names another host than this connection)");
    }
    // This connection is the host's from now on: a connection it replaced, still open, no
    // longer publishes the host's Minecraft status rows or takes them away when it closes.
    handle
        .minecraft_status
        .claim(&host_name, conn, minecraft_servers);
    handle.machines.claim(&host_name, conn);
    let result = loop {
        match reader.next::<AgentMsg>().await {
            // A host's Minecraft status rows go straight to the pages that asked: they are no
            // part of the state, so the actor never sees them.
            Ok(Some(AgentMsg::Health(fleet_core::protocol::HealthReport {
                minecraft: Some(status),
                ..
            }))) => handle.minecraft_status.publish(&host_name, conn, status),
            // A machine report too.
            Ok(Some(AgentMsg::Health(fleet_core::protocol::HealthReport {
                machine: Some(report),
                ..
            }))) => handle.machines.publish(&host_name, conn, report),
            Ok(Some(msg)) => {
                if handle.cmds.send(Cmd::AgentMsg { conn, msg }).await.is_err() {
                    break Ok(());
                }
            }
            Ok(None) => break Ok(()),
            Err(e) => break Err(e),
        }
    };
    let _ = handle.cmds.send(Cmd::AgentClosed { conn }).await;
    handle.minecraft_status.forget(&host_name, conn);
    handle.machines.forget(&host_name, conn);
    result
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// How long an agent command may take to exit once its input has closed: the agent stops its
/// VMs in that time, each within a grace of its own.
const EXIT_WITHIN: Duration = Duration::from_secs(90);

/// The coordinator's agent commands (`--agent-cmd`).
pub struct Commands {
    stopping: watch::Sender<bool>,
    tasks: tokio::task::JoinSet<()>,
}

impl Default for Commands {
    fn default() -> Self {
        Self {
            stopping: watch::channel(false).0,
            tasks: Default::default(),
        }
    }
}

impl Commands {
    pub fn start(&mut self, argv: Vec<String>, handle: Handle) {
        let stopping = self.stopping.subscribe();
        self.tasks.spawn(run_command(argv, handle, stopping));
    }

    /// Close every agent's input and wait until all have exited or, after [`EXIT_WITHIN`],
    /// been killed. An agent whose input closes stops its VMs and removes what it loaded on
    /// its host (the guests' nftables table), which a killed one leaves behind.
    pub async fn stop(mut self) {
        self.stopping.send_replace(true);
        while self.tasks.join_next().await.is_some() {}
    }
}

async fn stopped(stopping: &mut watch::Receiver<bool>) {
    let _ = stopping.wait_for(|stop| *stop).await;
}

/// Keep one agent command running: start it, serve its connection, and when it ends,
/// start it again after a backoff of 1 s doubling to 30 s (reset after a minute up).
async fn run_command(argv: Vec<String>, handle: Handle, mut stopping: watch::Receiver<bool>) {
    let mut backoff = Duration::from_secs(1);
    while !*stopping.borrow() {
        let started = Instant::now();
        match run_once(&argv, &handle, &mut stopping).await {
            Ok(()) => tracing::warn!(cmd = ?argv, "agent connection ended"),
            Err(e) => {
                tracing::warn!(cmd = ?argv, error = %format!("{e:#}"), "agent connection failed")
            }
        }
        if started.elapsed() >= Duration::from_secs(60) {
            backoff = Duration::from_secs(1);
        }
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = stopped(&mut stopping) => {}
        }
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

async fn run_once(
    argv: &[String],
    handle: &Handle,
    stopping: &mut watch::Receiver<bool>,
) -> Result<()> {
    let mut cmd = tokio::process::Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    arm_pdeathsig(cmd.as_std_mut());
    let mut child = cmd.spawn().with_context(|| format!("starting {argv:?}"))?;
    let stdin = child.stdin.take().context("agent stdin")?;
    let stdout = child.stdout.take().context("agent stdout")?;
    let result = tokio::select! {
        result = serve_connection(stdout, stdin, handle) => result,
        _ = stopped(stopping) => Ok(()),
    };
    // The writer task held the agent's stdin and is gone, so the agent reads EOF and stops
    // its VMs; give it time to, then make sure it is gone.
    match tokio::time::timeout(EXIT_WITHIN, child.wait()).await {
        Ok(status) => tracing::info!(cmd = ?argv, status = ?status, "agent exited"),
        Err(_) => {
            tracing::warn!(cmd = ?argv, "agent did not exit within {EXIT_WITHIN:?} of its input closing; killing it");
            let _ = child.kill().await;
        }
    }
    result
}

/// The agents of a coordinator that is killed die with it (one that stops closes their input,
/// [`Commands::stop`]): a local agent then tears its VMs down, and an
/// ssh client's exit closes the remote agent's input, which does the same.
fn arm_pdeathsig(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    let coord = std::process::id() as libc::pid_t;
    // SAFETY: two async-signal-safe calls in the forked child; no allocation.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != coord {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    /// `owns` over IPv4, IPv6, IPv4-mapped sources and prefix lengths 0, 64, 80 and 128
    /// (#1968): a host's source is its address or a prefix it was given, and nothing else.
    #[test]
    fn owns_matches_an_address_or_its_prefix_and_nothing_else() {
        // exact addresses
        assert!(owns("203.0.113.5", ip("203.0.113.5")));
        assert!(!owns("203.0.113.5", ip("203.0.113.6")));
        assert!(owns("2001:db8:7:7::1", ip("2001:db8:7:7::1")));
        assert!(!owns("2001:db8:7:7::1", ip("2001:db8:7:7::2")));
        // an IPv4-mapped IPv6 source is the IPv4 address, in either direction
        assert!(owns("203.0.113.5", ip("::ffff:203.0.113.5")));
        assert!(owns("::ffff:203.0.113.5", ip("203.0.113.5")));
        assert!(!owns("203.0.113.5", ip("::ffff:203.0.113.6")));
        // an IPv4 prefix
        assert!(owns("203.0.113.0/24", ip("203.0.113.200")));
        assert!(owns("203.0.113.0/24", ip("::ffff:203.0.113.200")));
        assert!(!owns("203.0.113.0/24", ip("203.0.114.1")));
        assert!(owns("203.0.113.5/32", ip("203.0.113.5")));
        assert!(!owns("203.0.113.5/32", ip("203.0.113.4")));
        // IPv6 prefixes: 0 matches every IPv6 source, 64 and 80 the bits they name, 128 one
        assert!(owns("2001:db8:7:7::/0", ip("fd00::1")));
        assert!(!owns("2001:db8:7:7::/0", ip("203.0.113.5")));
        assert!(owns(
            "2001:db8:7:7::/64",
            ip("2001:db8:7:7:ffff:ffff:ffff:ffff")
        ));
        assert!(!owns("2001:db8:7:7::/64", ip("2001:db8:7:8::1")));
        assert!(owns("2001:db8:7:7::/80", ip("2001:db8:7:7:0:ffff:1:2")));
        assert!(!owns("2001:db8:7:7::/80", ip("2001:db8:7:7:1::1")));
        assert!(owns("2001:db8:7:7::1/128", ip("2001:db8:7:7::1")));
        assert!(!owns("2001:db8:7:7::1/128", ip("2001:db8:7:7::2")));
        // a prefix of one family never matches a source of the other
        assert!(!owns("2001:db8:7:7::/64", ip("203.0.113.5")));
        assert!(!owns("203.0.113.0/24", ip("2001:db8:7:7::1")));
        // refused input: a length past the family's width, no length, no address
        assert!(!owns("2001:db8:7:7::/129", ip("2001:db8:7:7::1")));
        assert!(!owns("203.0.113.0/33", ip("203.0.113.1")));
        assert!(!owns("203.0.113.0/x", ip("203.0.113.1")));
        assert!(!owns("not-an-address/24", ip("203.0.113.1")));
        assert!(!owns("", ip("203.0.113.1")));
    }

    fn hello(v: serde_json::Value) -> AgentMsg {
        let mut base = serde_json::json!({"type": "hello", "host": "i-0123456789abcdef0",
            "arch": "aarch64", "capacity": 0, "gpus": []});
        for (k, x) in v.as_object().unwrap() {
            base[k] = x.clone();
        }
        serde_json::from_value(base).unwrap()
    }

    /// With no host class to check (no launch templates), a pages-mode hello that also offers
    /// the wall's GPUs has them ignored by the state, and the log says so.
    #[test]
    fn a_pages_hello_with_gpus_is_named_when_no_class_refuses_it() {
        let pages = serde_json::json!({"cpus": 40, "pages": []});
        let t4 = serde_json::json!([{"sbdf": "0000:01:00.0", "name": "Tesla T4"}]);
        assert_eq!(
            ignored_wall_offers(&hello(serde_json::json!({"renders": pages, "gpus": t4}))),
            Some("1 GPU".to_string())
        );
        assert_eq!(
            ignored_wall_offers(&hello(serde_json::json!({"renders": pages}))),
            None
        );
        assert_eq!(
            ignored_wall_offers(&hello(serde_json::json!({"starts_only": true, "gpus": t4}))),
            Some("1 GPU".to_string())
        );
        assert_eq!(
            ignored_wall_offers(&hello(serde_json::json!({"gpus": t4}))),
            None
        );
        let source = include_str!("agents.rs");
        let source = &source[..source.find("#[cfg(test)]").unwrap()];
        assert!(source.contains("ignored_wall_offers(&hello)"));
    }

    /// The class of the instance an agent runs on decides what its hello may say. Pages
    /// mode's host carries `renders` and nothing of the wall's (no GPU, phone, sandbox,
    /// server or potato player); a GPU host carries no `renders`; the Starts host, and no
    /// other, carries `starts_only`, and nothing of the wall's. The refusal names the class
    /// and what the hello said.
    #[test]
    fn a_hello_must_fit_its_instance_class() {
        let pages = serde_json::json!({"cpus": 40, "pages": []});
        let t4 = serde_json::json!([{"sbdf": "0000:01:00.0", "name": "Tesla T4"}]);
        assert!(hello_fits(
            HostClass::Renders,
            &hello(serde_json::json!({"renders": pages}))
        )
        .is_ok());
        assert!(hello_fits(HostClass::Gpu, &hello(serde_json::json!({"gpus": t4}))).is_ok());
        assert!(hello_fits(
            HostClass::Starts,
            &hello(serde_json::json!({"starts_only": true}))
        )
        .is_ok());
        for (class, h, said) in [
            (HostClass::Renders, serde_json::json!({}), "no renders"),
            (
                HostClass::Renders,
                serde_json::json!({"renders": pages, "gpus": t4}),
                "1 GPU",
            ),
            (
                HostClass::Renders,
                serde_json::json!({"renders": pages, "minecraft": 2}),
                "2 Minecraft servers",
            ),
            (
                HostClass::Renders,
                serde_json::json!({"renders": pages, "windows": 1}),
                "1 Windows sandbox",
            ),
            (
                HostClass::Renders,
                serde_json::json!({"renders": pages, "potato_players": 4}),
                "4 potato players",
            ),
            (
                HostClass::Gpu,
                serde_json::json!({"renders": pages}),
                "renders",
            ),
            (
                HostClass::Gpu,
                serde_json::json!({"starts_only": true}),
                "Starts only",
            ),
            (
                HostClass::Renders,
                serde_json::json!({"renders": pages, "starts_only": true}),
                "Starts only",
            ),
            (HostClass::Starts, serde_json::json!({}), "not Starts only"),
            (
                HostClass::Starts,
                serde_json::json!({"renders": pages}),
                "not Starts only",
            ),
            (
                HostClass::Starts,
                serde_json::json!({"starts_only": true, "renders": pages}),
                "renders",
            ),
            (
                HostClass::Starts,
                serde_json::json!({"starts_only": true, "gpus": t4, "minecraft": 2}),
                "1 GPU, 2 Minecraft servers",
            ),
        ] {
            let e = hello_fits(class, &hello(h.clone())).expect_err(&h.to_string());
            assert!(e.contains(class.purpose()), "{e}");
            assert!(e.contains(said), "{said}: {e}");
        }
    }

    /// A region whose listing fails refuses only hosts that may be in it: a host found in
    /// another region is checked there, and one found nowhere is refused for the listing.
    #[tokio::test]
    async fn a_failed_listing_refuses_only_a_host_found_nowhere() {
        use crate::fleet::coord::hosts::{FakeHosts, Host, Market};
        let gpu = Arc::new(FakeHosts::default());
        gpu.fail_lists.lock().unwrap().insert("a".into(), u32::MAX);
        let renders = Arc::new(FakeHosts::default());
        renders.hosts.lock().unwrap().insert(
            "b".into(),
            vec![Host {
                id: "i-b".into(),
                state: "running".into(),
                market: Market::OnDemand,
                sources: vec!["203.0.113.7".into()],
                zone: None,
            }],
        );
        let fleet = FleetHosts {
            groups: vec![
                FleetGroup {
                    class: HostClass::Gpu,
                    driver: gpu,
                    regions: vec!["a".into()],
                    failures: None,
                },
                FleetGroup {
                    class: HostClass::Renders,
                    driver: renders,
                    regions: vec!["b".into()],
                    failures: None,
                },
            ],
            fixed: Vec::new(),
            fleet: "test".into(),
        };
        let found = fleet.check("i-b", Some(ip("203.0.113.7"))).await;
        assert_eq!(found, Ok(HostClass::Renders));
        let nowhere = fleet
            .check("i-x", Some(ip("203.0.113.7")))
            .await
            .unwrap_err();
        assert!(nowhere.contains("listing this fleet's"), "{nowhere}");
    }

    /// A fixed host dials a coordinator that also launches hosts of any class: its name, given
    /// as `--fixed-host`, admits it with no listing, as a host of the wall and nothing else,
    /// and any other name that is no instance stays refused.
    #[tokio::test]
    async fn a_named_fixed_host_is_admitted_beside_any_host_group() {
        use crate::fleet::coord::hosts::FakeHosts;
        for class in HostClass::ALL {
            let driver = Arc::new(FakeHosts::default());
            let fleet = FleetHosts {
                groups: vec![FleetGroup {
                    class,
                    driver: driver.clone(),
                    regions: vec!["a".into()],
                    failures: None,
                }],
                fixed: vec!["lab-box".into()],
                fleet: "test".into(),
            };
            let from = Some(ip("203.0.113.7"));
            let admitted = fleet.check("lab-box", from).await.unwrap();
            assert!(driver.calls().is_empty(), "{class:?}: {:?}", driver.calls());
            let t4 = serde_json::json!([{"sbdf": "0000:01:00.0", "name": "Tesla T4"}]);
            assert!(hello_fits(admitted, &hello(serde_json::json!({"gpus": t4}))).is_ok());
            let pages = serde_json::json!({"renders": {"cpus": 40, "pages": []}});
            for other in [pages, serde_json::json!({"starts_only": true})] {
                assert!(hello_fits(admitted, &hello(other)).is_err(), "{class:?}");
            }
            let why = fleet.check("other-box", from).await.unwrap_err();
            assert!(why.contains("nor a --fixed-host"), "{class:?}: {why}");
        }
    }

    /// Two GPU regions, `a` and `c`, whose listings take a 20 s request timeout and fail
    /// (each reported to `failures`), listed before a pages-mode region `b` holding `i-b`.
    fn two_hanging_regions(failures: Option<HelloListingFailures>) -> FleetHosts {
        use crate::fleet::coord::hosts::{FakeHosts, Host, Market};
        let gpu = Arc::new(FakeHosts::default());
        for r in ["a", "c"] {
            gpu.fail_lists.lock().unwrap().insert(r.into(), u32::MAX);
            gpu.list_delay
                .lock()
                .unwrap()
                .insert(r.into(), Duration::from_secs(20));
        }
        let renders = Arc::new(FakeHosts::default());
        renders.hosts.lock().unwrap().insert(
            "b".into(),
            vec![Host {
                id: "i-b".into(),
                state: "running".into(),
                market: Market::OnDemand,
                sources: vec!["203.0.113.7".into()],
                zone: None,
            }],
        );
        FleetHosts {
            groups: vec![
                FleetGroup {
                    class: HostClass::Gpu,
                    driver: gpu,
                    regions: vec!["a".into(), "c".into()],
                    failures,
                },
                FleetGroup {
                    class: HostClass::Renders,
                    driver: renders,
                    regions: vec!["b".into()],
                    failures: None,
                },
            ],
            fixed: Vec::new(),
            fleet: "test".into(),
        }
    }

    /// A host in a region that lists at once is accepted at once, while the listings of the
    /// regions ahead of it still hang (#2420).
    #[tokio::test(start_paused = true)]
    async fn a_hello_from_a_listed_region_does_not_wait_for_a_hanging_one() {
        let fleet = two_hanging_regions(None);
        let start = tokio::time::Instant::now();
        let found = fleet.check("i-b", Some(ip("203.0.113.7"))).await;
        assert_eq!(found, Ok(HostClass::Renders));
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    /// A host found nowhere is refused once every listing has answered: after one request
    /// timeout, not one per failing region, naming each failed listing in order, and each
    /// failure is reported to its group's launcher.
    #[tokio::test(start_paused = true)]
    async fn a_host_found_nowhere_is_refused_after_one_timeout() {
        let failures = HelloListingFailures::default();
        let fleet = two_hanging_regions(Some(failures.reporter()));
        let start = tokio::time::Instant::now();
        let nowhere = fleet
            .check("i-x", Some(ip("203.0.113.7")))
            .await
            .unwrap_err();
        assert_eq!(start.elapsed(), Duration::from_secs(20));
        let (a, c) = (
            nowhere.find("in a:").expect(&nowhere),
            nowhere.find("in c:").expect(&nowhere),
        );
        assert!(a < c, "{nowhere}");
        let mut failed = std::collections::HashMap::new();
        failures.drain_into(&mut failed);
        let mut reported = Vec::new();
        for (region, at) in failed {
            assert_eq!(at, start + Duration::from_secs(20));
            reported.push(region);
        }
        reported.sort();
        assert_eq!(reported, ["a", "c"]);
    }
}
