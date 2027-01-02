//! `--host-loopback-ports`: the ports of this host a rootless guest may reach.
//!
//! On the TUN stack every packet a guest sends beyond its namespace becomes a host socket
//! that this process opens: guest TCP in the namespace's relays ([`super::tcp_forward`]) or
//! the egress proxy ([`super::egress_proxy`]), which dial alike, and UDP and ICMP echo in the
//! TUN forwarder ([`super::tun_forward`], which resets any TCP segment that reaches it). All
//! ask [`HostLoopbackPorts::check`] before they open one, so a guest whose
//! root sends its own packets, or its own frames to the proxy's vsock port, meets the same
//! rule. pasta opens its sockets itself and takes no such rule, and the bridged and routed
//! modes hand the guest's packets to the host's kernel, so [`require_enforceable`] refuses a
//! limit there.
//!
//! `--allow-host-metadata`: without it, the egress proxy and the TUN stack's TCP relays refuse
//! a guest's connection to the host's instance metadata service ([`HostReach`]).

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use super::pasta::{GUEST_GATEWAY_V4, GUEST_GATEWAY_V6};
use super::rtnl::{Rtnl, RTN_LOCAL, RTN_UNICAST};
use crate::cli::RootlessStack;
use crate::firecracker::FcNetworkMode;

/// The addresses at which a cloud instance reaches its metadata service, which hands out the
/// credentials of the instance's role. A guest that connects through this host is the instance
/// to that service.
const HOST_METADATA: [IpAddr; 2] = [
    IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
    IpAddr::V6(Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254)),
];

/// What of the host a guest's TCP connections that fcvm dials may reach. The default
/// limits no port and refuses the metadata service.
#[derive(Debug, Clone, Default)]
pub struct HostReach {
    /// `--host-loopback-ports`.
    pub loopback_ports: Option<HostLoopbackPorts>,
    /// `--allow-host-metadata`.
    pub metadata: bool,
    /// `--proxy`: the VM's traffic leaves from its proxy, and nothing is dialed here.
    pub elsewhere: bool,
}

impl HostReach {
    /// Whether a connection to `dest`, the address about to be dialed, may be opened. The guest
    /// has resolved any name by now, so a name that stands for a refused address is refused.
    pub fn check(&self, dest: IpAddr, port: u16) -> Result<()> {
        if self.elsewhere {
            bail!("this VM's connections are made by its proxy, not by its host");
        }
        // A socket connected to ::ffff:a.b.c.d sends IPv4 to a.b.c.d.
        if !self.metadata && HOST_METADATA.contains(&dest.to_canonical()) {
            bail!("the host's instance metadata service is refused without --allow-host-metadata");
        }
        match &self.loopback_ports {
            Some(limit) => limit
                .check(dest, Some(port))
                .map_err(|why| anyhow::anyhow!("refused by --host-loopback-ports: {why}")),
            None => Ok(()),
        }
    }
}

/// The host loopback ports a guest may reach, TCP and UDP, through its gateway (10.0.2.2,
/// fd00::2). With a limit in force, whatever the list holds, every other address that is
/// this host's own, in the network namespace fcvm runs in, is refused.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostLoopbackPorts(BTreeSet<u16>);

/// Why a destination was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// The gateway, on a port the list does not hold (`None`: ICMP echo, which has no port).
    Port(Option<u16>),
    /// An address of this host: loopback, unspecified (which the kernel dials as loopback)
    /// or one its routing tables deliver locally.
    ThisHost,
    /// A broadcast, multicast or anycast address, which this host's own services may answer.
    NotUnicast,
    /// The route lookup failed, so whose address it is cannot be told.
    Unknown(String),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Port(Some(port)) => write!(f, "host loopback port {port} is not in the list"),
            Self::Port(None) => write!(f, "ICMP echo to the host's loopback has no port to allow"),
            Self::ThisHost => write!(f, "the address is this host's own"),
            Self::NotUnicast => write!(f, "the address is not a unicast one"),
            Self::Unknown(error) => write!(f, "looking up its route failed: {error}"),
        }
    }
}

impl std::str::FromStr for HostLoopbackPorts {
    type Err = String;

    /// Comma-separated ports; an empty string is the empty list.
    fn from_str(text: &str) -> std::result::Result<Self, String> {
        if text.is_empty() {
            return Ok(Self::default());
        }
        text.split(',')
            .map(|port| match port.parse::<u16>() {
                Ok(port) if port != 0 => Ok(port),
                _ => Err(format!("{port:?} is not a port (1 to 65535)")),
            })
            .collect::<std::result::Result<_, _>>()
            .map(Self)
    }
}

impl std::fmt::Display for HostLoopbackPorts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ports: Vec<String> = self.0.iter().map(u16::to_string).collect();
        f.write_str(&ports.join(","))
    }
}

impl HostLoopbackPorts {
    pub fn contains(&self, port: u16) -> bool {
        self.0.contains(&port)
    }

    /// Whether the guest may send to `dest`, the address it named, on `port` (`None` for
    /// ICMP echo). It is asked once for each TCP connection and each UDP or echo flow, when
    /// it opens. The routing tables answer as they are then: an address the host gains later
    /// is refused to new ones, and one that is already open keeps going until it closes or
    /// has been idle for the forwarder's timeout.
    pub fn check(&self, dest: IpAddr, port: Option<u16>) -> std::result::Result<(), Refused> {
        self.check_with(dest, port, |dest| Rtnl::open()?.route_kind(dest))
    }

    fn check_with(
        &self,
        dest: IpAddr,
        port: Option<u16>,
        route_kind: impl FnOnce(IpAddr) -> std::io::Result<u8>,
    ) -> std::result::Result<(), Refused> {
        if dest == IpAddr::V4(GUEST_GATEWAY_V4) || dest == IpAddr::V6(GUEST_GATEWAY_V6) {
            return match port {
                Some(port) if self.contains(port) => Ok(()),
                _ => Err(Refused::Port(port)),
            };
        }
        // A socket connected to ::ffff:a.b.c.d sends IPv4 to a.b.c.d.
        let dest = dest.to_canonical();
        if dest.is_loopback() || dest.is_unspecified() {
            return Err(Refused::ThisHost);
        }
        match route_kind(dest) {
            Ok(RTN_UNICAST) => Ok(()),
            Ok(RTN_LOCAL) => Err(Refused::ThisHost),
            Ok(_) => Err(Refused::NotUnicast),
            Err(error) => Err(Refused::Unknown(error.to_string())),
        }
    }

    /// Refuse a boot or restore whose guest would use only resolvers the limit keeps from it:
    /// every lookup would fail in the guest, far from the reason. fc-agent writes `servers` to
    /// resolv.conf in this order, and a resolver uses the first three (`MAXNS`), so the others
    /// do not count. One reachable resolver is enough, and a refused one beside it is logged.
    /// A guest given none asks its gateway, which fc-agent takes from the `ip=` parameter.
    pub fn check_resolvers(&self, servers: &[String]) -> Result<()> {
        let gateway = [GUEST_GATEWAY_V4.to_string()];
        let servers = if servers.is_empty() {
            &gateway
        } else {
            &servers[..servers.len().min(3)]
        };
        let mut refused = Vec::new();
        for server in servers {
            let address: IpAddr = server
                .parse()
                .with_context(|| format!("the guest's DNS server {server:?} is not an address"))?;
            if let Err(why) = self.check(address, Some(53)) {
                refused.push(format!("{server} ({why})"));
            }
        }
        if refused.is_empty() {
            return Ok(());
        }
        let all = refused.len() == servers.len();
        let refused = refused.join(", ");
        if all {
            bail!(
                "--host-loopback-ports \"{self}\" keeps the guest from every DNS server it would \
                 use: {refused}. Name a server elsewhere with --dns, or, for one on this \
                 host's loopback, pass --dns {GUEST_GATEWAY_V4} and add 53 to the list"
            );
        }
        tracing::warn!("--host-loopback-ports keeps the guest from DNS servers {refused}");
        Ok(())
    }
}

/// Refuse a limit that leaves out a `--forward-localhost` port: the guest's relay for it would
/// accept connections and reach nothing. `otherwise` is what the user can do about a port the
/// list is meant to leave out.
pub fn check_forwarded(
    limit: Option<&HostLoopbackPorts>,
    forwarded: &[u16],
    otherwise: &str,
) -> Result<()> {
    for port in forwarded {
        anyhow::ensure!(
            limit.is_none_or(|limit| limit.contains(*port)),
            "--forward-localhost {port} relays to a host loopback port that \
             --host-loopback-ports leaves out. Add {port} to the list or {otherwise} \
             --forward-localhost {port}"
        );
    }
    Ok(())
}

/// Refuse a limit where fcvm does not open the guest's host sockets itself, rather than start
/// a VM that ignores it.
pub fn require_enforceable(
    limit: Option<&HostLoopbackPorts>,
    mode: FcNetworkMode,
    stack: RootlessStack,
) -> Result<()> {
    if limit.is_none() {
        return Ok(());
    }
    match (mode, stack) {
        (FcNetworkMode::Rootless, RootlessStack::Tun) => Ok(()),
        (FcNetworkMode::Rootless, RootlessStack::Pasta) => bail!(
            "--host-loopback-ports needs --rootless-stack tun: pasta opens the guest's host \
             sockets itself, so fcvm cannot limit them"
        ),
        (mode, _) => bail!(
            "--host-loopback-ports is not supported with {mode:?} networking: the host's kernel \
             forwards the guest's packets, so fcvm cannot limit them. Use --network rootless \
             --rootless-stack tun"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ports(text: &str) -> HostLoopbackPorts {
        text.parse().unwrap()
    }

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    fn no_lookup(dest: IpAddr) -> std::io::Result<u8> {
        panic!("{dest} is decided without its route")
    }

    #[test]
    fn the_metadata_service_is_refused_in_every_spelling_unless_allowed() {
        let allowed = HostReach {
            metadata: true,
            ..HostReach::default()
        };
        for address in ["169.254.169.254", "::ffff:169.254.169.254", "fd00:ec2::254"] {
            for port in [80, 443] {
                let error = HostReach::default().check(ip(address), port).unwrap_err();
                assert!(error.to_string().contains("--allow-host-metadata"));
                allowed.check(ip(address), port).unwrap();
            }
        }
        for address in ["169.254.169.253", "fd00:ec2::253", "10.0.2.2", "192.0.2.7"] {
            HostReach::default().check(ip(address), 80).unwrap();
        }
    }

    #[test]
    fn a_list_parses_and_prints_and_an_empty_one_is_a_limit_of_nothing() {
        assert_eq!(ports("9000,8080,8080").to_string(), "8080,9000");
        assert_eq!(ports(""), HostLoopbackPorts::default());
        assert_eq!(ports("").to_string(), "");
        for bad in ["0", "65536", "80,", "80, 81", "-1", "http"] {
            assert!(bad.parse::<HostLoopbackPorts>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_gateway_reaches_the_listed_ports_and_no_other() {
        let limit = ports("8080,9000");
        for gateway in [ip("10.0.2.2"), ip("fd00::2")] {
            for port in [8080, 9000] {
                assert_eq!(limit.check_with(gateway, Some(port), no_lookup), Ok(()));
                assert_eq!(
                    ports("").check_with(gateway, Some(port), no_lookup),
                    Err(Refused::Port(Some(port)))
                );
            }
            for port in [22, 11031] {
                assert_eq!(
                    limit.check_with(gateway, Some(port), no_lookup),
                    Err(Refused::Port(Some(port)))
                );
            }
            assert_eq!(
                limit.check_with(gateway, None, no_lookup),
                Err(Refused::Port(None))
            );
        }
    }

    /// A listed port is one of the gateway's: naming loopback itself is refused on it too, in
    /// every spelling a socket call takes, without a route lookup.
    #[test]
    fn a_literal_loopback_address_is_refused_on_a_listed_port() {
        for address in [
            "127.0.0.1",
            "127.0.0.2",
            "127.255.255.254",
            "::1",
            "::ffff:127.0.0.1",
            "0.0.0.0",
            "::",
            "::ffff:0.0.0.0",
        ] {
            assert_eq!(
                ports("8080").check_with(ip(address), Some(8080), no_lookup),
                Err(Refused::ThisHost),
                "{address}"
            );
        }
    }

    #[test]
    fn the_route_decides_every_other_address_and_an_unknown_one_is_refused() {
        let check = |address: &str, kind: std::io::Result<u8>| {
            ports("8080").check_with(ip(address), Some(8080), |asked| {
                assert_eq!(asked, ip(address).to_canonical());
                kind
            })
        };
        for address in ["192.0.2.7", "2001:db8::7", "::ffff:192.0.2.7"] {
            assert_eq!(check(address, Ok(RTN_UNICAST)), Ok(()));
            assert_eq!(check(address, Ok(RTN_LOCAL)), Err(Refused::ThisHost));
            for kind in [libc::RTN_BROADCAST, libc::RTN_ANYCAST, libc::RTN_MULTICAST] {
                assert_eq!(check(address, Ok(kind)), Err(Refused::NotUnicast));
            }
            let error = std::io::Error::from_raw_os_error(libc::ENETUNREACH);
            assert!(matches!(
                check(address, Err(error)),
                Err(Refused::Unknown(_))
            ));
        }
    }

    /// Against this host's own routing tables: every address `getifaddrs` lists is refused.
    #[test]
    fn every_address_of_this_host_is_refused() {
        let mut checked = 0;
        for interface in nix::ifaddrs::getifaddrs().unwrap() {
            let Some(address) = interface.address else {
                continue;
            };
            let address: IpAddr = match (address.as_sockaddr_in(), address.as_sockaddr_in6()) {
                (Some(v4), _) => v4.ip().into(),
                (_, Some(v6)) => v6.ip().into(),
                _ => continue,
            };
            // A tentative or duplicate address is not in the local table; nothing answers on it.
            if std::net::UdpSocket::bind((address, 0)).is_err() {
                continue;
            }
            assert_eq!(
                ports("8080").check(address, Some(8080)),
                Err(Refused::ThisHost),
                "{address}"
            );
            checked += 1;
        }
        assert!(checked > 0, "no address of this host was checked");
    }

    #[test]
    fn a_limit_needs_the_tun_stack() {
        let limit = ports("");
        let refusal = |mode, stack| {
            require_enforceable(Some(&limit), mode, stack)
                .unwrap_err()
                .to_string()
        };
        require_enforceable(Some(&limit), FcNetworkMode::Rootless, RootlessStack::Tun).unwrap();
        assert!(refusal(FcNetworkMode::Rootless, RootlessStack::Pasta)
            .contains("needs --rootless-stack tun"));
        for mode in [FcNetworkMode::Bridged, FcNetworkMode::Routed] {
            for stack in [RootlessStack::Pasta, RootlessStack::Tun] {
                assert!(refusal(mode, stack).contains("is not supported with"));
                require_enforceable(None, mode, stack).unwrap();
            }
        }
        require_enforceable(None, FcNetworkMode::Rootless, RootlessStack::Pasta).unwrap();
    }

    #[test]
    fn a_guest_left_without_a_resolver_is_refused() {
        let gateway = ["10.0.2.2".to_string()];
        let error = ports("8080").check_resolvers(&gateway).unwrap_err();
        assert!(error.to_string().contains("add 53 to the list"), "{error}");
        ports("53").check_resolvers(&gateway).unwrap();
        // With no server given, fc-agent points the guest at the gateway.
        let error = ports("8080").check_resolvers(&[]).unwrap_err();
        assert!(error.to_string().contains("add 53 to the list"), "{error}");
        ports("53").check_resolvers(&[]).unwrap();
        // One it can reach is enough.
        let both = ["10.0.2.2".to_string(), "127.0.0.1".to_string()];
        ports("53").check_resolvers(&both).unwrap();
        // The guest's resolver asks the first three alone.
        let mut four = ["127.0.0.1", "127.0.0.2", "::1", "10.0.2.2"].map(String::from);
        let error = ports("53").check_resolvers(&four).unwrap_err().to_string();
        assert!(
            error.contains("::1 (") && !error.contains("10.0.2.2 ("),
            "{error}"
        );
        four.swap(2, 3);
        ports("53").check_resolvers(&four).unwrap();
    }
}
