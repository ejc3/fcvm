//! What the proxy has its machine's kernel do: carry the VMs' packets between the proxy's TUN
//! device and the network, and keep the VMs off the machine itself.
//!
//! The VMs' addresses are routed in a table of their own, which every packet is looked up in that
//! does not come from a VM. There each VM has a route to the TUN, whose metric says how good this
//! proxy's way to the VM is ([`metric`]): a routing daemon announces it with that. Under the VMs'
//! routes lies one that drops the whole prefix. It and the rules stay when the proxy ends, so
//! while it is restarted its VMs' peers hear nothing, rather than that a VM is unreachable.

use std::net::Ipv4Addr;
use std::os::fd::OwnedFd;

use anyhow::{Context, Result};

use super::Network;
use crate::network::rtnl::{add_tun, link_index, LinkChange, Rtnl};
use crate::network::{PortMapping, Protocol};

/// Before the main table's (32766) and after the local one's (0).
const RULE_PRIORITY: u32 = 5400;
/// The metric of the route that drops what has no better one.
const WORST: u32 = u32::MAX;

/// Turns from here on count alike, and so do epochs.
const TURNS: u32 = 1 << 12;
const EPOCHS: u32 = 1 << 20;

/// The metric of a VM's route, the lower the better: with no tunnel the worst, and of tunnels
/// that of the newest epoch and then of the last the VM's host turned to. `offer` of
/// `verify/MoveVerify/Route.lean`, upside down.
pub fn metric(tunnel: Option<(u64, u32)>) -> u32 {
    let offer = tunnel.map_or(0, |(epoch, turn)| {
        // The last one of all would be no better than the worst.
        let epoch = u32::try_from(epoch).unwrap_or(u32::MAX).min(EPOCHS - 2);
        TURNS * epoch + turn.min(TURNS - 1)
    });
    WORST - 1 - offer
}

#[derive(Debug, Clone)]
pub struct Config {
    /// The name of the TUN device.
    pub device: String,
    pub network: Network,
    pub table: u8,
    pub mtu: u32,
    /// The name server the VMs' questions go to.
    pub resolver: Ipv4Addr,
    /// The VMs go out from this machine's address, and their published ports are on it.
    pub nat: bool,
}

pub struct Kernel {
    config: Config,
    rtnl: Rtnl,
    index: u32,
    rules: String,
}

impl Kernel {
    /// Set the machine up. The device and the routes to it last as long as the descriptor.
    pub fn take(config: Config) -> Result<(Self, OwnedFd)> {
        let forwards = std::fs::read_to_string("/proc/sys/net/ipv4/ip_forward")
            .context("asking whether this machine forwards packets")?;
        anyhow::ensure!(
            forwards.trim() == "1",
            "this machine does not forward packets: sysctl -w net.ipv4.ip_forward=1"
        );
        let mut rtnl = Rtnl::open().context("opening a netlink socket")?;
        let tun = add_tun(&config.device).with_context(|| {
            format!(
                "creating the TUN device {} (which needs CAP_NET_ADMIN, and one proxy to a device)",
                config.device
            )
        })?;
        let index = link_index(&config.device).context("finding the TUN device")?;
        let mut kernel = Self {
            config,
            rtnl,
            index,
            rules: String::new(),
        };
        // Before the device is up, so that no packet passes without them.
        kernel.publish(&[])?;
        let Config {
            device,
            network,
            table,
            ..
        } = kernel.config.clone();
        let there_already = |made: std::io::Result<()>| match made {
            Err(error) if error.raw_os_error() == Some(libc::EEXIST) => Ok(()),
            made => made,
        };
        rtnl = kernel.rtnl;
        there_already(rtnl.change_table_route(true, network.parts(), None, WORST, table))
            .context("dropping what is for a VM that is not here")?;
        there_already(rtnl.add_not_from_rule(&device, table, RULE_PRIORITY))
            .with_context(|| format!("looking up the VMs' addresses in table {table}"))?;
        if kernel.config.nat {
            // For this machine's own clients of a port published on 127.0.0.1.
            let setting = format!("/proc/sys/net/ipv4/conf/{device}/route_localnet");
            std::fs::write(&setting, "1").with_context(|| format!("setting {setting}"))?;
        }
        let up = LinkChange {
            mtu: Some(kernel.config.mtu),
            master: None,
            up: true,
            no_ipv6_link_local: true,
        };
        rtnl.set_link(index, &up)
            .context("bringing the TUN device up")?;
        kernel.rtnl = rtnl;
        Ok((kernel, tun))
    }

    /// Have the route to `address` change its metric, or begin, or end.
    pub fn announce(
        &mut self,
        address: Ipv4Addr,
        was: Option<u32>,
        now: Option<u32>,
    ) -> std::io::Result<()> {
        if was == now {
            return Ok(());
        }
        // The new one first, so that there always is one.
        let changes = [(true, libc::EEXIST, now), (false, libc::ESRCH, was)];
        for (add, done_already, metric) in changes {
            let Some(metric) = metric else { continue };
            let (to, index, table) = ((address, 32), Some(self.index), self.config.table);
            match self.rtnl.change_table_route(add, to, index, metric, table) {
                Err(error) if error.raw_os_error() != Some(done_already) => return Err(error),
                _ => {}
            }
        }
        Ok(())
    }

    /// Load the rules for these VMs' published ports.
    pub fn publish(&mut self, vms: &[(Ipv4Addr, Vec<PortMapping>)]) -> Result<()> {
        let rules = rules(&self.config, vms);
        if rules != self.rules {
            crate::network::tcp_forward::start_loading_table(&rules)?
                .finish()
                .context("loading the proxy's packet filter rules")?;
            self.rules = rules;
        }
        Ok(())
    }
}

fn rules(config: &Config, vms: &[(Ipv4Addr, Vec<PortMapping>)]) -> String {
    let Config {
        device,
        network,
        resolver,
        ..
    } = config;
    // To this machine itself a VM may only answer. With several proxies a connection's two
    // directions need not pass the same one, so only a lone one may follow connections.
    let input = match config.nat {
        true => format!("iifname \"{device}\" ct direction original drop\n"),
        false => format!(
            "iifname \"{device}\" tcp flags & (syn | ack) != syn accept\n\
             iifname \"{device}\" icmp type echo-reply accept\n\
             iifname \"{device}\" drop\n"
        ),
    };
    let mut forward = format!(
        "iifname \"{device}\" ip daddr {resolver} meta l4proto {{ tcp, udp }} th dport 53 accept\n\
         iifname \"{device}\" ip daddr {{ 127.0.0.0/8, 169.254.0.0/16 }} drop\n"
    );
    let chain = |name: &str, hook: &str, rules: &str| match hook {
        "" => format!("chain {name} {{\n{rules}}}\n"),
        hook => format!("chain {name} {{\ntype {hook}; policy accept;\n{rules}}}\n"),
    };
    let mut nat = String::new();
    if config.nat {
        // The VMs' addresses are this machine's business alone. What is for one that is away has
        // no other proxy to go to.
        // And what comes for one that is here has answers in it, or came to a published port: a
        // neighbour that sends to the VM's address itself goes past where the port is published.
        forward += &format!(
            "iifname \"{device}\" ip daddr {network} drop\n\
             oifname \"{device}\" ct direction reply accept\n\
             oifname \"{device}\" ct status dnat accept\n\
             oifname \"{device}\" drop\n"
        );
        let mut published = String::new();
        for (address, mappings) in vms {
            for mapping in mappings {
                let proto = match mapping.proto {
                    Protocol::Tcp => "tcp",
                    Protocol::Udp => "udp",
                };
                let on = match mapping.host_ip.as_deref() {
                    None => "ip daddr 127.0.0.1".to_string(),
                    Some("0.0.0.0") => "fib daddr type local".to_string(),
                    Some(ip) => format!("ip daddr {ip}"),
                };
                published += &format!(
                    "{on} {proto} dport {} dnat to {address}:{}\n",
                    mapping.host_port, mapping.guest_port
                );
            }
        }
        nat = [
            chain("published", "", &published),
            chain(
                "prerouting",
                "nat hook prerouting priority -100",
                &format!("iifname != \"{device}\" jump published\n"),
            ),
            chain(
                "output",
                "nat hook output priority -100",
                "jump published\n",
            ),
            chain(
                "postrouting",
                "nat hook postrouting priority 100",
                &format!(
                    "ip saddr {network} oifname != \"{device}\" masquerade\n\
                     ip saddr 127.0.0.0/8 oifname \"{device}\" masquerade\n"
                ),
            ),
        ]
        .concat();
    }
    let input = chain("input", "filter hook input priority 0", &input);
    let forward = chain("forward", "filter hook forward priority 0", &forward);
    format!(
        "table ip {device} {{\n}}\ndelete table ip {device}\n\
         table ip {device} {{\n{input}{forward}{nat}}}\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Route.reached` and `Route.symmetric` rest on this order.
    #[test]
    fn a_newer_epoch_is_better_than_any_turn_and_any_tunnel_than_none() {
        let better_first = [
            Some((u64::MAX, u32::MAX)),
            Some((1 << 40, 0)),
            Some((3, u32::MAX)),
            Some((3, 1)),
            Some((3, 0)),
            Some((2, 4000)),
            Some((1, 0)),
            None,
        ];
        let metrics = better_first.map(metric);
        assert!(metrics.is_sorted_by(|a, b| a < b), "{metrics:?}");
        assert!(metrics[7] < WORST);
    }

    #[test]
    fn a_published_port_is_on_the_address_it_was_given_or_on_loopback() {
        let config = Config {
            device: "fcvm-proxy".to_string(),
            network: "10.118.0.0/16".parse().unwrap(),
            table: 54,
            mtu: 1500,
            resolver: Ipv4Addr::new(169, 254, 169, 253),
            nat: true,
        };
        let mapping = |host_ip: Option<&str>, proto| PortMapping {
            host_ip: host_ip.map(str::to_string),
            host_port: 8080,
            guest_port: 80,
            proto,
            loopback_client: false,
        };
        let vms = [(
            Ipv4Addr::new(10, 118, 3, 7),
            vec![
                mapping(None, Protocol::Tcp),
                mapping(Some("0.0.0.0"), Protocol::Udp),
                mapping(Some("192.0.2.1"), Protocol::Tcp),
            ],
        )];
        let text = rules(&config, &vms);
        for rule in [
            "ip daddr 127.0.0.1 tcp dport 8080 dnat to 10.118.3.7:80\n",
            "fib daddr type local udp dport 8080 dnat to 10.118.3.7:80\n",
            "ip daddr 192.0.2.1 tcp dport 8080 dnat to 10.118.3.7:80\n",
        ] {
            assert!(text.contains(rule), "{rule}{text}");
        }
        let without = rules(
            &Config {
                nat: false,
                ..config
            },
            &vms,
        );
        assert!(!without.contains("nat"), "{without}");
    }
}
