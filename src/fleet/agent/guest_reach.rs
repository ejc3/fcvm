//! What the fleet's routed VMs reach on their host and among themselves: what their mode needs.
//!
//! An agent that runs VMs at addresses of its IPv6 prefix loads one nftables table for all of
//! them before its first VM. The rules go by the host's end of a VM's link, whose name fcvm
//! gives it, so no launch adds or removes one, and by a packet's flags and destination: none
//! needs connection tracking, which every viewer's packet would otherwise pass through.
//!
//! The table is the fleet's, not routed networking's: `fcvm podman run --network routed` on its
//! own leaves its VMs free to reach each other.

use super::addr::Prefix;
use crate::network::routed::HOST_LINK_PREFIX;
use anyhow::{bail, Context, Result};
use tokio::io::AsyncWriteExt;

/// The agent's table. It belongs to one agent: a host runs one.
const TABLE: &str = "inet fcvm_fleet_guests";

/// The table's rules. `players`: the potato players' addresses, when the host runs a ring.
///
/// To the host's own addresses a VM sends neighbour discovery for its link, pings and the errors
/// a path needs, and its answers to connections the agent and the aggregator open. TCP that is
/// not an opening SYN is let through for those; without a connection the host resets it.
/// IPv4 has no use there: a routed VM's IPv4 ends in its own namespace.
fn table(players: Option<&str>) -> String {
    let link = format!("\"{HOST_LINK_PREFIX}*\"");
    let ring = players.map_or(String::new(), |players| {
        let port = fleet_potato::BALL_PORT;
        format!(
            "    ip6 saddr {players} ip6 daddr {players} tcp dport {port} accept
    ip6 saddr {players} ip6 daddr {players} tcp sport {port} tcp flags & (syn | ack) != syn accept
"
        )
    });
    format!(
        "table {TABLE} {{
  chain to_host {{
    type filter hook input priority filter; policy accept;
    iifname != {link} accept
    icmpv6 type {{ nd-neighbor-solicit, nd-neighbor-advert, echo-request, echo-reply, destination-unreachable, packet-too-big, time-exceeded, parameter-problem }} accept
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
pub fn load_script(players: Option<&str>) -> String {
    format!(
        "add table {TABLE}\ndelete table {TABLE}\n{}",
        table(players)
    )
}

/// The table while the agent runs its VMs.
pub struct GuestReach(());

impl GuestReach {
    /// Load the table for the VMs of `prefix`, `ring` when potato players are among them.
    pub async fn load(prefix: &Prefix, ring: bool) -> Result<GuestReach> {
        let players = ring.then(|| prefix.players()).transpose()?;
        nft(&load_script(players.as_deref())).await.context(
            "loading the rules for what the host's VMs reach; the agent runs none without them",
        )?;
        tracing::info!(ring, "each VM reaches what its mode needs on this host");
        Ok(GuestReach(()))
    }

    /// Remove the table, once the last VM has stopped, when the agent ends with its connection.
    /// An agent that ends by a signal, systemd's stop included, leaves it: no VM outlives the
    /// agent, and the next one replaces it.
    pub async fn remove(self) {
        if let Err(e) = nft(&format!("delete table {TABLE}\n")).await {
            tracing::warn!(error = %format!("{e:#}"), "the VMs' rules were not removed; the next agent replaces them");
        }
    }
}

/// Run `script` as one nftables transaction.
async fn nft(script: &str) -> Result<()> {
    let mut child = crate::utils::helper_command("nft")
        .args(["-f", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("running nft (the nftables package)")?;
    let mut stdin = child.stdin.take().context("nft's input")?;
    stdin.write_all(script.as_bytes()).await?;
    drop(stdin);
    let out = child.wait_with_output().await?;
    if !out.status.success() {
        bail!(
            "nft: {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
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
