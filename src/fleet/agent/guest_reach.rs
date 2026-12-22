//! What the fleet's routed VMs reach on their host and among themselves: what their mode needs.
//!
//! An agent that runs VMs at addresses of its IPv6 prefix loads one nftables table for all of
//! them before its first VM. The rules go by the host's end of a VM's link, whose name fcvm
//! gives it, so no launch adds or removes one, and by a packet's flags and destination: none
//! needs connection tracking, which every viewer's packet would otherwise pass through.
//!
//! They cover routed VMs: what one sends to the host's own addresses and to other routed VMs on
//! the same host. They do not cover rootless VMs, whose traffic leaves through a process of the
//! host, or VMs on another host, which are part of the internet here.
//!
//! An agent that cannot load the table at its start runs no VM. One that cannot load it again
//! while it runs logs that and keeps its VMs, as the join limits' keeper does (`joinguard`).
//!
//! The table is the fleet's, not routed networking's: `fcvm podman run --network routed` loads
//! none. On a host where an agent has loaded it, it holds for every routed VM, also one run by
//! hand, until it is removed or the host reboots.

use super::addr::Prefix;
use crate::network::routed::HOST_LINK_PREFIX;
use anyhow::{bail, Context, Result};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::oneshot;

/// The agent's table. A host runs one agent. If there are two, a table with the same rules serves
/// both; with different rules (one has a ring) each replaces the other's at its next check, and
/// both say so every [`SAY_EVERY`].
const TABLE: &str = "inet fcvm_fleet_guests";

/// The table's rules. `players`: the potato players' addresses, when the host runs a ring.
///
/// To the host's own addresses a VM sends neighbour discovery for its link, pings and the errors
/// a path needs, and its answers to connections the agent and the aggregator open. TCP that is
/// not an opening SYN is let through for those; without a connection the host resets it. Router
/// solicitations and multicast group reports, which every kernel sends when a link comes up, get
/// no answer and are let through so that the counters count refusals only.
/// IPv4 has no use there: a routed VM's IPv4 ends in its own namespace.
///
/// A player's address counts only on the link the host routes it to (`fib`).
fn table(players: Option<&str>) -> String {
    let link = format!("\"{HOST_LINK_PREFIX}*\"");
    let ring = players.map_or(String::new(), |players| {
        let port = fleet_potato::BALL_PORT;
        format!(
            "    ip6 saddr {players} ip6 daddr {players} tcp dport {port} fib saddr . iif oif exists accept
    ip6 saddr {players} ip6 daddr {players} tcp sport {port} tcp flags & (syn | ack) != syn fib saddr . iif oif exists accept
"
        )
    });
    format!(
        "table {TABLE} {{
  chain to_host {{
    type filter hook input priority filter; policy accept;
    iifname != {link} accept
    icmpv6 type {{ nd-neighbor-solicit, nd-neighbor-advert, echo-request, echo-reply, destination-unreachable, packet-too-big, time-exceeded, parameter-problem }} accept
    icmpv6 type {{ nd-router-solicit, mld-listener-report, mld-listener-done, mld2-listener-report }} accept
    meta nfproto ipv6 tcp flags & (syn | ack) != syn accept
    counter drop
  }}
  chain to_guest {{
    type filter hook forward priority filter; policy accept;
    iifname != {link} accept
    oifname != {link} accept
{ring}    counter drop
  }}
}}
"
    )
}

/// The commands that put the table in place whatever was there: one transaction, so an agent
/// that starts after one that was killed replaces its table and leaves no moment without one.
fn load_script(players: Option<&str>) -> String {
    format!(
        "add table {TABLE}\ndelete table {TABLE}\n{}",
        table(players)
    )
}

/// What an agent loads for the VMs of `prefix`, `ring` when potato players are among them. `fcvm
/// fleet guest-rules` prints it for the host image's checks (fleet/ami/pipeline_guest.py).
pub fn rules_for(prefix: &Prefix, ring: bool) -> Result<String> {
    let players = ring.then(|| prefix.players()).transpose()?;
    Ok(load_script(players.as_deref()))
}

/// How often the agent checks that its rules are in place, as `joinguard::KEEP_EVERY`.
const KEEP_EVERY: Duration = Duration::from_secs(2);
/// How often the log says that they were not, while it goes on.
const SAY_EVERY: Duration = Duration::from_secs(60);
/// How long one `nft` may take before it counts as failed.
const NFT_LIMIT: Duration = Duration::from_secs(30);

/// A table this agent has loaded.
struct Loaded {
    /// The kernel's number for it: every load makes a new one, so it names no other agent's table.
    handle: u64,
    /// Its rules, without counters, as `nft` lists them.
    rules: String,
}

impl Loaded {
    async fn new(script: &str) -> Result<Loaded> {
        let handle = table_handle(&nft(&["-a", "-e"], script).await?)?;
        Ok(Loaded {
            handle,
            rules: rules_now()
                .await?
                .context("the table just loaded is gone")?,
        })
    }
}

/// The table's rules as they are now, without counters; none when there is no table.
async fn rules_now() -> Result<Option<String>> {
    match nft(&["-s"], &format!("list table {TABLE}\n")).await {
        Ok(rules) => Ok(Some(rules)),
        // nft's own words. An nft that is not there is another error, whose first line says so.
        Err(e) if e.to_string().contains("No such file or directory") => Ok(None),
        Err(e) => Err(e),
    }
}

/// The handle of the table a load made, from what `nft -a -e` echoes: the script adds the table
/// twice, first to have one to delete.
fn table_handle(echo: &str) -> Result<u64> {
    echo.lines()
        .rev()
        .find_map(|l| l.strip_prefix(&format!("add table {TABLE} # handle ")))
        .and_then(|h| h.trim().parse().ok())
        .with_context(|| format!("no handle for the table in nft's answer: {echo}"))
}

/// The table while the agent runs its VMs. A task checks it every [`KEEP_EVERY`] and loads it
/// again if it is gone or changed; no launch does.
pub struct GuestReach {
    stop: oneshot::Sender<()>,
    keeper: tokio::task::JoinHandle<Loaded>,
}

impl GuestReach {
    /// Load the table for the VMs of `prefix`, `ring` when potato players are among them.
    pub async fn load(prefix: &Prefix, ring: bool) -> Result<GuestReach> {
        let script = rules_for(prefix, ring)?;
        let loaded = match Loaded::new(&script).await {
            Ok(loaded) => loaded,
            Err(e) => {
                tracing::error!(error = %format!("{e:#}"), "could not load the rules for what the host's VMs reach (needs nft, of the nftables package); the agent runs no VM without them");
                return Err(e.context("loading the rules for what the host's VMs reach"));
            }
        };
        tracing::info!(ring, "each VM reaches what its mode needs on this host");
        let (stop, stopped) = oneshot::channel();
        let keeper = tokio::spawn(keep(loaded, script, stopped));
        Ok(GuestReach { stop, keeper })
    }

    /// Remove the table, once the last VM has stopped, when the agent ends with its connection.
    /// It goes by its handle, so another agent's table stays. An agent that ends by a signal,
    /// systemd's stop included, leaves its table: no VM outlives the agent, and the next one
    /// replaces it.
    pub async fn remove(self) {
        let _ = self.stop.send(());
        let removed = async {
            let handle = self.keeper.await.context("the task that kept them")?.handle;
            nft(&[], &format!("delete table inet handle {handle}\n")).await
        };
        if let Err(e) = removed.await {
            tracing::warn!(error = %format!("{e:#}"), "the agent's rules for its VMs were not there to remove; the next agent replaces any that are");
        }
    }
}

/// The times the rules were not in place that the log has not said yet.
#[derive(Default)]
struct Losses {
    count: u32,
    said: Option<Instant>,
}

impl Losses {
    /// How many to say at `now`: the first at once, those after it together once [`SAY_EVERY`]
    /// has passed since the last line.
    fn due(&mut self, now: Instant) -> Option<u32> {
        if self.count == 0 || self.said.is_some_and(|said| now - said < SAY_EVERY) {
            return None;
        }
        self.said = Some(now);
        Some(std::mem::take(&mut self.count))
    }
}

/// Keep the rules of `loaded` in place until `stopped`, one `nft` at a time.
async fn keep(mut loaded: Loaded, script: String, mut stopped: oneshot::Receiver<()>) -> Loaded {
    let mut tick = tokio::time::interval(KEEP_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut losses = Losses::default();
    let mut last = String::new();
    loop {
        tokio::select! {
            biased;
            _ = &mut stopped => return loaded,
            _ = tick.tick() => {}
        }
        let found = match rules_now().await {
            Ok(Some(now)) if now == loaded.rules => None,
            Ok(Some(_)) => Some("were changed".to_string()),
            Ok(None) => Some("were gone".to_string()),
            Err(e) => Some(format!("could not be read ({e:#})")),
        };
        if let Some(found) = found {
            let then = match Loaded::new(&script).await {
                Ok(again) => {
                    loaded = again;
                    "loaded them again".to_string()
                }
                Err(e) => format!("could not load them again, and the VMs keep running ({e:#})"),
            };
            losses.count += 1;
            last = format!("the rules for what the host's VMs reach {found}; {then}");
        }
        if let Some(times) = losses.due(Instant::now()) {
            tracing::error!(times, "{last}");
        }
    }
}

/// Run `script` with `nft` as one transaction, and return what it prints.
async fn nft(args: &[&str], script: &str) -> Result<String> {
    let mut child = crate::utils::helper_command("nft")
        .args(args)
        .args(["-f", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("running nft (the nftables package)")?;
    let mut stdin = child.stdin.take().context("nft's input")?;
    let ran = async {
        stdin.write_all(script.as_bytes()).await?;
        drop(stdin);
        child.wait_with_output().await
    };
    let out = tokio::time::timeout(NFT_LIMIT, ran)
        .await
        .with_context(|| format!("nft took over {NFT_LIMIT:?}"))??;
    if !out.status.success() {
        bail!(
            "nft: {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_host_with_a_ring_opens_the_ball_port_and_only_among_its_players() {
        let prefix = Prefix::parse("2001:db8:1:2:3::/80").unwrap();
        let players = prefix.players().unwrap();
        let with = load_script(Some(&players));
        let without = load_script(None);
        let opened: Vec<&str> = with.lines().filter(|l| !without.contains(*l)).collect();
        assert_eq!(opened.len(), 2, "{opened:?}");
        for l in &opened {
            assert!(
                l.contains(&format!("ip6 saddr {players} ip6 daddr {players} "))
                    && l.contains(&format!("port {} ", fleet_potato::BALL_PORT)),
                "{l}"
            );
        }
    }

    #[test]
    fn a_load_is_known_by_the_handle_of_the_table_it_made() {
        let echo = "add table inet fcvm_fleet_guests # handle 3
add table inet fcvm_fleet_guests # handle 4
add chain inet fcvm_fleet_guests to_host { type filter hook input priority filter; policy accept; } # handle 1
# new generation 2 by process 7 (nft)
";
        assert_eq!(table_handle(echo).unwrap(), 4);
        assert!(table_handle("").is_err());
    }

    /// Two agents with different rules replace each other's table at every check: the log says the
    /// first loss at once and the rest once a minute, with their number, for as long as it goes on.
    #[test]
    fn losses_that_go_on_are_said_every_minute_with_their_number() {
        let start = Instant::now();
        let mut losses = Losses::default();
        assert_eq!(losses.due(start), None);
        let said: Vec<(u64, u32)> = (0..=120)
            .step_by(2)
            .filter_map(|s| {
                losses.count += 1;
                Some((s, losses.due(start + Duration::from_secs(s))?))
            })
            .collect();
        assert_eq!(said, [(0, 1), (60, 30), (120, 30)]);
        // One more, and then none: it is said when its minute comes.
        losses.count += 1;
        assert_eq!(losses.due(start + Duration::from_secs(130)), None);
        assert_eq!(losses.due(start + Duration::from_secs(180)), Some(1));
        assert_eq!(losses.due(start + Duration::from_secs(240)), None);
    }

    /// Nothing a launch runs touches the table: it is loaded once, before the first VM, and
    /// removed after the last.
    #[test]
    fn the_table_is_loaded_once_by_the_agents_start() {
        let source = include_str!("mod.rs");
        let run = &source[source
            .find("pub async fn run(args: FleetAgentArgs)")
            .unwrap()..];
        let run = &run[..run.find("\n}\n").unwrap()];
        let load = run.find("GuestReach::load(").unwrap();
        assert!(load < run.find("connect(agent,").unwrap());
        assert!(!run.contains("serve(agent,") && !run.contains("dial::run("));
        assert_eq!(source.matches("GuestReach::load(").count(), 1);
        for vm in ["vm.rs", "slot.rs", "potato.rs", "minecraft.rs"] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("src/fleet/agent")
                .join(vm);
            assert!(
                !std::fs::read_to_string(path)
                    .unwrap()
                    .contains("guest_reach"),
                "{vm}"
            );
        }
    }
}
