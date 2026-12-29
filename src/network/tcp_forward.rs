//! Guest TCP on the TUN stack, relayed by fcvm from the VM's namespace to host sockets.
//!
//! Two nftables rules in the namespace hand every TCP packet that arrives from the bridge
//! for an address beyond the namespace to a transparent listener on its loopback (TPROXY),
//! and a policy route delivers the marked packet there. The namespace holder makes the
//! listeners ([`listener`]) and passes them to fcvm, which accepts, reads the guest's
//! destination from the accepted socket's own address, dials it as the egress proxy does
//! ([`super::egress_proxy::connect_destination`]: the gateway mapping,
//! `--host-loopback-ports`, the dial turns) and relays with splice(2). The connection's two
//! ends are sockets of the host's kernel, so `snapshot create` leaves it open.
//!
//! What the rules do not take, the namespace routes as before, to the TUN forwarder, which
//! resets TCP: a destination the namespace holds (delivered in the namespace, where nothing
//! listens on an address the guest can name), link-local destinations, and every segment
//! while no listener exists (the rule then does not match). Where the namespace's kernel
//! does not forward IPv6 ([`super::packet6`]) it drops those segments itself.

use std::io::Write as _;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::Stdio;

use anyhow::{Context, Result};

use super::rtnl::{link_index, Rtnl};
use super::tcp_proxy::{spawn_relay_loop_by_client, OnFailure, Relay, RELAY_CONNECTION_LIMIT};
use super::HostReach;

/// The port of the two listeners, on the namespace's own 127.0.0.1 and ::1. The guest
/// cannot name either address: the kernel drops a loopback destination from any other link.
pub const PORT: u16 = 31482;
/// The mark the rules set, and the routing table a marked packet is looked up in.
const MARK: u32 = 1;
const TABLE: u8 = 100;

/// The rules for a namespace whose guest is on `bridge`.
fn ruleset(bridge: &str) -> String {
    // `fib daddr type unicast` leaves out the namespace's own addresses, loopback,
    // broadcast and multicast.
    let from_guest = format!("iifname \"{bridge}\" meta l4proto tcp fib daddr type unicast");
    let take = format!("meta mark set {MARK} accept");
    table(&format!(
        "{}\
         {from_guest} ip daddr != 169.254.0.0/16 tproxy ip to 127.0.0.1:{PORT} {take}\n\
         {from_guest} ip6 daddr != fe80::/10 tproxy ip6 to [::1]:{PORT} {take}\n",
        no_configuration(bridge)
    ))
}

/// The rule that keeps the namespace from taking a route, an address or a setting from its
/// guest. A kernel that forwards IPv6 ignores router advertisements and redirects by itself;
/// one that may not ([`super::packet6`]) would act on them.
fn no_configuration(bridge: &str) -> String {
    format!("iifname \"{bridge}\" icmpv6 type {{ nd-router-advert, nd-redirect }} drop\n")
}

fn table(rules: &str) -> String {
    format!(
        "table inet fcvm {{\n\
         chain tcp_forward {{\n\
         type filter hook prerouting priority mangle; policy accept;\n\
         {rules}\
         }}\n\
         }}\n"
    )
}

/// The `nft` process loading the rules. Loading waits for kernel grace periods (tens of
/// milliseconds), so it is started before the namespace's links are built and waited for
/// after them.
pub struct Loading(std::process::Child);

/// Start loading the rules into the calling process's network namespace.
pub fn start_loading(bridge: &str) -> Result<Loading> {
    start_loading_table(&ruleset(bridge))
}

/// Load what is left of the rules after `error`, with which they were refused, in a namespace
/// whose kernel does not forward IPv6: one rule that is refused, as TPROXY's are without
/// `nft_tproxy`, takes the others with it. Returns `error`, and where this fails too, as
/// without an `nft`, what a guest can then do: change the IPv6 settings of its own namespace.
/// The pool finds that in the fingerprint and destroys the namespace.
pub fn load_without_tproxy(bridge: &str, error: anyhow::Error) -> anyhow::Error {
    let rules = table(&no_configuration(bridge));
    match start_loading_table(&rules).and_then(Loading::finish) {
        Ok(()) => error,
        Err(_) => error.context("nothing drops the guest's IPv6 router advertisements either"),
    }
}

fn start_loading_table(rules: &str) -> Result<Loading> {
    let mut nft = crate::utils::helper_command_std("nft")
        .args(["-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting nft")?;
    // Far less than a pipe holds, so this returns whether nft reads it or not.
    let written = nft
        .stdin
        .take()
        .expect("nft's stdin is piped")
        .write_all(rules.as_bytes());
    let loading = Loading(nft);
    if let Err(error) = written {
        // nft's own message says more than the broken pipe.
        loading.finish()?;
        return Err(error).context("writing the rules to nft");
    }
    Ok(loading)
}

impl Loading {
    /// Wait for the rules to be loaded.
    pub fn finish(self) -> Result<()> {
        let output = self.0.wait_with_output().context("waiting for nft")?;
        anyhow::ensure!(
            output.status.success(),
            "nft failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        );
        Ok(())
    }
}

/// Whether the bridge setting `name` is off after writing 0 to it: it is when the write
/// succeeded, when there is no such setting, and when the write was refused and the setting
/// reads 0 already.
fn require_cleared(
    name: &str,
    written: std::io::Result<()>,
    read: impl FnOnce() -> std::io::Result<String>,
) -> Result<()> {
    let Err(error) = written else {
        return Ok(());
    };
    if error.kind() == std::io::ErrorKind::NotFound
        || (super::sysctl_refused(&error) && read().is_ok_and(|value| value.trim() == "0"))
    {
        return Ok(());
    }
    Err(error).with_context(|| {
        format!(
            "clearing net.bridge.{name}, with which the bridge takes the guest's TCP away from \
             the rules"
        )
    })
}

/// Deliver the packets the rules mark to the namespace itself.
pub fn route_marked(rtnl: &mut Rtnl) -> Result<()> {
    // With br_netfilter loaded, a bridge runs the IP prerouting hooks itself, before the
    // packet reaches the IP layer, which then drops the socket TPROXY assigned. These are
    // this namespace's own settings; they are absent where the module is not loaded.
    for name in ["bridge-nf-call-iptables", "bridge-nf-call-ip6tables"] {
        let path = format!("/proc/sys/net/bridge/{name}");
        let written = std::fs::write(&path, "0");
        require_cleared(name, written, || std::fs::read_to_string(&path))?;
    }
    let lo = link_index("lo").context("finding lo")?;
    for family in [libc::AF_INET as u8, libc::AF_INET6 as u8] {
        rtnl.add_fwmark_rule(family, MARK, TABLE)
            .context("adding the policy rule for marked packets")?;
        rtnl.add_local_default_route(family, lo, TABLE)
            .context("adding the local default route for marked packets")?;
    }
    Ok(())
}

/// A transparent listener on [`PORT`] of the calling process's network namespace, on
/// 127.0.0.1 or ::1. It takes `CAP_NET_ADMIN` in that namespace.
pub fn listener(v6: bool) -> std::io::Result<OwnedFd> {
    let (family, level, transparent) = if v6 {
        (libc::AF_INET6, libc::SOL_IPV6, libc::IPV6_TRANSPARENT)
    } else {
        (libc::AF_INET, libc::SOL_IP, libc::IP_TRANSPARENT)
    };
    // SAFETY: socket takes no pointers.
    let fd = unsafe {
        libc::socket(
            family,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: socket returned a new descriptor nothing else owns.
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    let one: libc::c_int = 1;
    for (level, option) in [(libc::SOL_SOCKET, libc::SO_REUSEADDR), (level, transparent)] {
        // SAFETY: the option value is a c_int that outlives the call, with its size.
        let set = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                level,
                option,
                (&raw const one).cast(),
                std::mem::size_of_val(&one) as libc::socklen_t,
            )
        };
        if set != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    let address = if v6 {
        SocketAddr::from((Ipv6Addr::LOCALHOST, PORT))
    } else {
        SocketAddr::from((Ipv4Addr::LOCALHOST, PORT))
    };
    nix::sys::socket::bind(
        socket.as_raw_fd(),
        &nix::sys::socket::SockaddrStorage::from(address),
    )?;
    // As long as the namespace's somaxconn allows.
    nix::sys::socket::listen(&socket, nix::sys::socket::Backlog::MAXCONN)?;
    Ok(socket)
}

/// Relay the guest's connections arriving on `listeners`, the two of [`listener`], to
/// where the guest addressed them, as far as `reach` allows. The two share one limit of
/// [`RELAY_CONNECTION_LIMIT`] connections. `keep` is held for as long as a relay runs
/// (a pooled namespace's lease).
pub(crate) fn start(
    listeners: [std::net::TcpListener; 2],
    reach: HostReach,
    keep: Option<OwnedFd>,
) -> Result<Vec<Relay>> {
    let limit = super::tcp_proxy::relay_limit(RELAY_CONNECTION_LIMIT);
    let reach = std::sync::Arc::new(reach);
    let keep = std::sync::Arc::new(keep);
    listeners
        .into_iter()
        .map(|listener| {
            let listener = tokio::net::TcpListener::from_std(listener)
                .context("registering a transparent listener")?;
            let (reach, keep) = (reach.clone(), keep.clone());
            Ok(spawn_relay_loop_by_client(
                listener,
                limit.clone(),
                None,
                move |client| {
                    let _ = &keep;
                    // A TPROXY'd connection's own address is the one the guest dialed.
                    let destination = client.local_addr();
                    let reach = reach.clone();
                    async move {
                        let destination = destination.context("reading the destination")?;
                        // Without the incoming link's scope id, which would name a link of
                        // this host in the dial.
                        let destination = SocketAddr::new(destination.ip(), destination.port());
                        super::egress_proxy::connect_destination(destination, &reach)
                            .await
                            .with_context(|| format!("connecting to {destination}"))
                    }
                },
                OnFailure::Reset,
                "guest TCP",
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bridge setting that is on and cannot be cleared stops the namespace from taking
    /// guest TCP, so fcvm says so and uses the egress proxy: with it on, the kernel drops the
    /// socket the rules assign and every guest connection is reset. One that is off already,
    /// or absent, does not.
    #[test]
    fn a_bridge_setting_that_stays_on_is_an_error() {
        let refused = || std::io::Error::from_raw_os_error(libc::EROFS);
        let name = "bridge-nf-call-iptables";
        let error = require_cleared(name, Err(refused()), || Ok("1\n".into())).unwrap_err();
        assert!(format!("{error:#}").contains(name), "{error:#}");
        require_cleared(name, Err(refused()), || Err(refused())).unwrap_err();
        require_cleared(name, Err(refused()), || Ok("0\n".into())).unwrap();
        require_cleared(name, Ok(()), || unreachable!()).unwrap();
        let absent = std::io::Error::from_raw_os_error(libc::ENOENT);
        require_cleared(name, Err(absent), || unreachable!()).unwrap();
    }
}
