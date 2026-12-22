//! The slots' IPv6 addresses. Each GPU host has a public IPv6 prefix (a /80 that AWS
//! delegates to its network interface, or one given on the command line); a slot's VM runs
//! in fcvm's routed mode at `<prefix>::<GPU index + 2>`, so it keeps its address across
//! relaunches and a browser reaches it directly. fcvm refuses the prefix's addresses 0 and 1.

use anyhow::{bail, Context, Result};
use std::net::Ipv6Addr;

/// Potato players' addresses start here in the host's prefix.
pub const PLAYER_BASE: u128 = 0x1000;
/// The length of the block from [`PLAYER_BASE`] up to [`STARTS_HOST_OFFSET`].
const PLAYER_BLOCK_LEN: u32 = 116;
/// Starts mode's host TLS listener address offset in the host's prefix (`<prefix>::2000`),
/// clear of the aggregator (`::1`), slots (`::2..`), and potato players (`::1000..`).
pub const STARTS_HOST_OFFSET: u128 = 0x2000;

#[derive(Debug, Clone, PartialEq)]
pub struct Prefix {
    base: u128,
    len: u8,
}

impl Prefix {
    /// `2001:db8:1:2:3::/80`.
    pub fn parse(s: &str) -> Result<Prefix> {
        let (addr, len) = s
            .trim()
            .split_once('/')
            .with_context(|| format!("{s:?} is not an IPv6 prefix (<address>/<length>)"))?;
        let addr: Ipv6Addr = addr
            .parse()
            .with_context(|| format!("{s:?}: the address"))?;
        let len: u8 = len.parse().with_context(|| format!("{s:?}: the length"))?;
        if !(1..=124).contains(&len) {
            bail!("{s:?}: a prefix length must be 1 to 124");
        }
        let mask = u128::MAX << (128 - len);
        Ok(Prefix {
            base: u128::from(addr) & mask,
            len,
        })
    }

    /// The host aggregator's address, `<prefix>::1`: the host's side of the prefix, which
    /// fcvm never gives a VM.
    pub fn aggregator_address(&self) -> Ipv6Addr {
        Ipv6Addr::from(self.base | 1)
    }

    /// Starts mode's host TLS listener address (`<prefix>::2000`), clear of slots and potato.
    pub fn starts_address(&self) -> Result<Ipv6Addr> {
        let host_bits = 128 - u32::from(self.len);
        if host_bits < 128 && STARTS_HOST_OFFSET >> host_bits != 0 {
            bail!("{self} has no address for Starts mode");
        }
        Ok(Ipv6Addr::from(self.base | STARTS_HOST_OFFSET))
    }

    /// The address of potato player `n` (potato mode): `<prefix>::<0x1000 + n>`, clear of
    /// the slots' addresses (the GPUs' indexes plus 2).
    pub fn player_address(&self, n: u32) -> Result<Ipv6Addr> {
        let host_bits = 128 - u32::from(self.len);
        let k = u128::from(n) + PLAYER_BASE;
        if k >= STARTS_HOST_OFFSET || (host_bits < 128 && k >> host_bits != 0) {
            bail!("{self} has no address for potato player {n}");
        }
        Ok(Ipv6Addr::from(self.base | k))
    }

    /// The block of the prefix every potato player's address is in, `<prefix>::1000/116`, and
    /// nothing else's.
    pub fn players(&self) -> Result<String> {
        Ok(format!("{}/{PLAYER_BLOCK_LEN}", self.player_address(0)?))
    }

    /// The address of the slot on the GPU at `index` in the host's inventory.
    pub fn slot_address(&self, index: usize) -> Result<Ipv6Addr> {
        let host_bits = 128 - u32::from(self.len);
        let n = index as u128 + 2;
        if host_bits < 128 && n >> host_bits != 0 {
            bail!("{self} has no address for GPU {index}");
        }
        Ok(Ipv6Addr::from(self.base | n))
    }
}

impl std::fmt::Display for Prefix {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", Ipv6Addr::from(self.base), self.len)
    }
}

/// The IPv6 prefix delegated to the instance's primary network interface, from IMDS.
pub async fn from_imds() -> Result<Prefix> {
    let mac = crate::fleet::coord::aws::imds("mac").await?;
    let list = crate::fleet::coord::aws::imds(&format!(
        "network/interfaces/macs/{}/ipv6-prefix",
        mac.trim()
    ))
    .await
    .context("the primary interface has no delegated IPv6 prefix (Ipv6PrefixCount)")?;
    let first = list.lines().next().context("an empty IPv6 prefix list")?;
    Prefix::parse(first)
}

/// Put `addr` on the host's default IPv6 interface (the one fcvm's routed mode answers for
/// its VMs on), so the aggregator can listen there. Idempotent: an agent that restarts finds
/// it in place.
pub async fn add_host_address(addr: Ipv6Addr) -> Result<()> {
    let iface = crate::network::routed::detect_default_ipv6_interface()
        .await
        .context("the host has no default IPv6 route, so no interface to put the aggregator's address on")?;
    let out = tokio::process::Command::new("ip")
        .args([
            "-6",
            "addr",
            "replace",
            &format!("{addr}/128"),
            "dev",
            &iface,
            "nodad",
        ])
        .output()
        .await
        .context("running ip")?;
    if !out.status.success() {
        bail!(
            "ip -6 addr replace {addr}/128 dev {iface}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    tracing::info!(%addr, %iface, "aggregator address on the host");
    Ok(())
}

/// Whether the frame socket can listen on `addr`, which binding it (and letting it go) tells
/// before the module starts. The error names the address and the OS's reason, and for an
/// address that is not on the host, what puts it there.
pub fn probe_listen(addr: std::net::SocketAddr) -> Result<()> {
    match std::net::TcpListener::bind(addr) {
        Ok(_) => Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::EADDRNOTAVAIL) => bail!(
            "the frame socket cannot listen on {addr} ({e}): the address is not on this host; the unit run as root before the agent puts it there (ip -6 addr replace {}/128 dev <the default IPv6 route's interface> nodad)",
            addr.ip()
        ),
        Err(e) => bail!("the frame socket cannot listen on {addr}: {e}"),
    }
}

/// fcvm's routed mode needs root, so an agent given a prefix must run as root; refusing at
/// start beats every VM failing (and being retried) with the same configuration error.
pub fn check_routed_user(routed: bool, root: bool) -> Result<()> {
    if routed && !root {
        bail!(
            "--ipv6-prefix runs every VM in fcvm's routed mode, which needs root: run the agent as root (on a fleet host, fcvm-fleet-agent.service runs it, fleet/ami/host/fcvm-fleet-agent.service in the AMI recipe: it must not set User=ubuntu)"
        );
    }
    Ok(())
}

/// The `fcvm podman run` arguments that put a VM at `addr` in routed mode.
pub fn vm_args(prefix: &Prefix, addr: Ipv6Addr) -> Vec<String> {
    vec![
        "--network".into(),
        "routed".into(),
        "--ipv6-prefix".into(),
        prefix.to_string(),
        "--ipv6-address".into(),
        addr.to_string(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The frame socket's addresses and ports are bound before the module starts: one not on
    /// the host says what puts it there, a port taken says so, with the address.
    #[test]
    fn the_frame_sockets_addresses_and_ports_are_probed() {
        assert!(probe_listen("[::1]:0".parse().unwrap()).is_ok());
        let e = probe_listen("[2001:db8:ffff::1]:20217".parse().unwrap())
            .unwrap_err()
            .to_string();
        assert!(e.contains("ip -6 addr replace 2001:db8:ffff::1/128"), "{e}");
        assert!(e.contains("[2001:db8:ffff::1]:20217"), "{e}");
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = taken.local_addr().unwrap();
        let e = probe_listen(at).unwrap_err().to_string();
        assert!(
            e.contains(&format!("cannot listen on {at}")) && e.contains("in use"),
            "{e}"
        );
    }

    #[test]
    fn a_routed_agent_must_be_root() {
        let e = check_routed_user(true, false).unwrap_err().to_string();
        assert!(e.contains("fcvm-fleet-agent.service"), "{e}");
        assert!(check_routed_user(true, true).is_ok());
        assert!(check_routed_user(false, false).is_ok());
    }

    #[test]
    fn a_slot_address_is_the_gpu_index_plus_two_in_the_prefix() {
        let p = Prefix::parse("2001:db8:1:2:3:4:5:6/80").unwrap();
        assert_eq!(p.to_string(), "2001:db8:1:2:3::/80");
        assert_eq!(p.slot_address(0).unwrap().to_string(), "2001:db8:1:2:3::2");
        assert_eq!(p.slot_address(7).unwrap().to_string(), "2001:db8:1:2:3::9");
        assert_eq!(p.aggregator_address().to_string(), "2001:db8:1:2:3::1");
        let small = Prefix::parse("2001:db8::/124").unwrap();
        assert_eq!(small.slot_address(13).unwrap().to_string(), "2001:db8::f");
        assert!(small.slot_address(14).is_err(), "past the prefix");
        assert!(Prefix::parse("2001:db8::").is_err());
        assert!(Prefix::parse("2001:db8::/0").is_err());
    }

    #[test]
    fn a_player_address_is_clear_of_the_slots() {
        let p = Prefix::parse("2001:db8:1:2:3::/80").unwrap();
        assert_eq!(
            p.player_address(0).unwrap().to_string(),
            "2001:db8:1:2:3::1000"
        );
        assert_eq!(
            p.player_address(95).unwrap().to_string(),
            "2001:db8:1:2:3::105f"
        );
        assert_eq!(p.players().unwrap(), "2001:db8:1:2:3::1000/116");
        assert!(p.player_address(0xfff).is_ok());
        assert!(p.player_address(0x1000).is_err(), "past the players' block");
        let small = Prefix::parse("2001:db8::/116").unwrap();
        assert!(small.player_address(0).is_err(), "a /116 has no ::1000");
    }
}
