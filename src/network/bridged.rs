use anyhow::{Context, Result};
use std::net::Ipv4Addr;
use tracing::{debug, info, warn};

use super::{
    names, namespace, portmap, rtnl, types::generate_mac, veth, NetworkConfig, NetworkManager,
    PortMapping,
};

/// Derive the host-side IP for a given subnet_id
fn derive_host_ip(subnet_id: u16, is_clone: bool) -> String {
    let third_octet = (subnet_id / 64) as u8;
    let subnet_within_block = (subnet_id % 64) as u8;
    let subnet_base = subnet_within_block * 4;

    if is_clone {
        format!(
            "10.{}.{}.{}",
            third_octet,
            subnet_within_block,
            subnet_base + 1
        )
    } else {
        format!("172.30.{}.{}", third_octet, subnet_base + 1)
    }
}

/// How many candidate subnets a launch tries before it sweeps what killed VMs left and
/// tries them once more, and then before it gives up.
const SUBNET_ATTEMPTS: u32 = 100;

/// What the host's routing tables say about one candidate /30.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Candidate {
    /// Nothing of the host or of a VM is in it.
    Free,
    /// A VM's veth (`veth0-*`) holds one of its addresses.
    HeldByAVm,
    /// It is on a network the host is on, or holds one of the host's own addresses.
    OnAHostNetwork,
}

/// The kernel's answer to `ip route get fibmatch ADDRESS`, with the name of the link it
/// names, or None when no route covers the address.
type Found = Option<(rtnl::Route, String)>;

/// One fib-match lookup through `rtnl`. No route at all (a host with no default route)
/// is None; any other failure is an error, so a candidate nobody could check is never
/// taken.
fn fib_match(rtnl: &mut rtnl::Rtnl, address: Ipv4Addr) -> Result<Found> {
    match rtnl.route_get(address, true) {
        Ok(route) => {
            let link = route.oif.and_then(rtnl::link_name).unwrap_or_default();
            Ok(Some((route, link)))
        }
        Err(e) if rtnl::is_no_route(&e) => Ok(None),
        Err(e) => Err(e).with_context(|| format!("looking up the route to {address}")),
    }
}

/// What one lookup says of the address it was asked about: an address of a link (a
/// `local` entry), or inside a network routed straight onto a link (no gateway: the route
/// the kernel made when an address was added, or one added by hand or through a nexthop
/// object for an address added with `noprefixroute`), is held by that link. A route through
/// gateways holds nothing, an ECMP route (gateways in `RTA_MULTIPATH`) included: a clone's
/// `/32` to its guest is one. Neither does a default route, even one straight onto a link
/// (`default dev wg0`): it names no network the host is on.
///
/// A VM's /30 must not overlap a network the host is on (#1735): on a VPC host at
/// 10.20.30.40/24 a clone's 10.20.30.4/30 would take the host's traffic to 10.20.30.4-7,
/// and the routing probe after the assignment cannot see that, since the /30 wins there.
fn classify(found: &Found) -> Candidate {
    let Some((route, link)) = found else {
        return Candidate::Free;
    };
    let holds = route.kind == rtnl::RTN_LOCAL
        || (route.kind == rtnl::RTN_UNICAST
            && route.prefix_len > 0
            && route.gateway.is_none()
            && !route.multipath);
    match (holds, link.starts_with("veth0-")) {
        (false, _) => Candidate::Free,
        (true, true) => Candidate::HeldByAVm,
        (true, false) => Candidate::OnAHostNetwork,
    }
}

/// The /30 whose host side is `host_ip`, asked of the kernel one address at a time, the host
/// side first. Four lookups whatever the number of VMs alive, where reading every address on
/// the host grew by two lines per bridged VM running (#2204).
fn classify_subnet(
    lookup: &mut dyn FnMut(Ipv4Addr) -> Result<Found>,
    host_ip: Ipv4Addr,
) -> Result<Candidate> {
    let base = u32::from(host_ip) & !3;
    for offset in [1, 0, 2, 3] {
        let verdict = classify(&lookup(Ipv4Addr::from(base + offset))?);
        if verdict != Candidate::Free {
            return Ok(verdict);
        }
    }
    Ok(Candidate::Free)
}

/// The first subnet id from `start` (wrapping) whose /30 is off every network the host is
/// on, and whether a VM's veth holds it, or None when all 16384 are on one.
fn first_subnet_off_the_host(
    lookup: &mut dyn FnMut(Ipv4Addr) -> Result<Found>,
    start: u16,
    is_clone: bool,
) -> Result<Option<(u16, bool)>> {
    for offset in 0..16384u16 {
        let id = (start + offset) % 16384;
        let host_ip: Ipv4Addr = derive_host_ip(id, is_clone)
            .parse()
            .expect("derive_host_ip renders an IPv4 address");
        match classify_subnet(lookup, host_ip)? {
            Candidate::OnAHostNetwork => continue,
            Candidate::HeldByAVm => return Ok(Some((id, true))),
            Candidate::Free => return Ok(Some((id, false))),
        }
    }
    Ok(None)
}

/// The /30 peer of a derived host-side veth address (.1 → .2).
fn peer_of(host_ip: &str) -> Option<String> {
    let (prefix, last) = host_ip.rsplit_once('.')?;
    let n: u8 = last.parse().ok()?;
    Some(format!("{}.{}", prefix, n.checked_add(1)?))
}

/// The address through which the host reaches this VM's guest: the /30 peer of the host
/// end of the VM's own veth.
///
/// In a VM restored from a snapshot the namespace end of the veth holds that address, so it
/// is the VM's own. The namespace DNATs every TCP and UDP port on it to the guest
/// (`veth::setup_in_namespace_nat`), which is also how that VM's published ports arrive.
///
/// In a baseline the guest holds the address itself, because the namespace bridges the TAP
/// and the veth at layer 2. It is the baseline's guest address, and every VM restored from
/// the baseline's snapshot has the same one. The health probe still reaches the baseline,
/// because its socket is bound to the baseline's veth and leaves through that device
/// whatever the host's routing table says about the address.
///
/// Either way `setup` has required the kernel to route this address through the VM's own
/// veth (`peer_routes_via_veth`).
///
/// `guest_ip` does not identify a VM. Every VM restored from one snapshot has the same
/// one, and the host's `/32` route to it belongs to whichever of them set up last
/// (`veth::add_host_route_to_guest`), unless a running cold boot's `/30` holds it.
pub fn host_reachable_ip(net: &NetworkConfig) -> Option<String> {
    peer_of(net.host_ip.as_deref()?)
}

/// After the candidate /30 is assigned, ask the kernel where the pair's
/// namespace-side address routes NOW. Anything but our veth means a more
/// specific host route claims it and the subnet is unusable (#820): AWS DHCP
/// installs a /32 to the VPC resolver (`10.0.0.2 via <gw> dev <primary>` in a
/// 10.0.0.0/16 VPC), which beats the /30 drawn by subnet_id 0, so that
/// clone's forwarded ports timed out for its whole life — a 1-in-16384
/// silent death. No route-table policy is modeled here: the kernel answers
/// the exact question the data path will ask.
/// Fails closed: an unavailable verdict is an error, never an acceptance. The
/// whole point of the probe is that an unverified candidate costs a clone its
/// entire life on a hung port.
fn peer_routes_via_veth(
    answer: std::io::Result<rtnl::Route>,
    veth_index: u32,
    peer: Ipv4Addr,
) -> Result<bool> {
    let route = answer.with_context(|| format!("asking the kernel for the route to {peer}"))?;
    Ok(route.oif == Some(veth_index))
}

/// A host proxy variable, lowercase first.
fn env_proxy(lower: &str, upper: &str) -> Option<String> {
    [lower, upper]
        .into_iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
}

/// The relays a bridged VM needs for the host's proxies (`http`, `https`: the host's
/// variables), and the proxy URL the guest gets for each scheme. Only a proxy on the
/// host's loopback is relayed; the guest reaches any other through the NAT as it is.
///
/// The guest reaches the host side of its veth (`host_ip`) at its gateway: a fresh
/// boot's gateway is that address, and a clone's namespace DNATs every guest-to-gateway
/// connection to it (`setup_in_namespace_nat`, step 9). So each relay listens on
/// `host_ip`, outside the namespace, and the guest's URL names `guest_gateway`. The
/// HTTP and HTTPS proxies each get a relay on its own port, or share one when they are
/// the same proxy (`tcp_proxy::plan_scheme_proxies`).
fn bridged_proxy_relays(
    http: Option<&str>,
    https: Option<&str>,
    guest_gateway: &str,
) -> super::tcp_proxy::SchemeProxies {
    super::tcp_proxy::plan_scheme_proxies(http, https, guest_gateway, |upstream| {
        upstream.iter().all(|address| address.ip().is_loopback())
    })
}

/// Bridged networking using network namespace isolation with veth pairs
///
/// This mode requires sudo/root for network namespace and iptables setup.
/// For true rootless operation (no sudo), use PastaNetwork instead.
///
/// Architecture for baseline VMs:
/// - Each VM runs in dedicated network namespace (fcvm-{vm_id})
/// - veth pair connects host namespace to VM namespace
/// - TAP device created inside VM namespace
/// - TAP connected to veth via L2 bridge (no IP on bridge)
/// - Port mappings via iptables DNAT/FORWARD rules
/// - Firecracker process runs inside the namespace
///
/// Architecture for clones (In-Namespace NAT):
/// - TAP connected to br0 which has the guest's expected gateway IP
/// - veth pair has unique 10.x.y.0/30 IPs (not connected to bridge)
/// - NAT inside namespace changes source IP to veth IP
/// - Host routes 10.x.y.0/30 to the veth (no CONNMARK needed!)
pub struct BridgedNetwork {
    vm_id: String,
    tap_device: String,
    port_mappings: Vec<PortMapping>,
    guest_ip_override: Option<String>,
    /// VM ID to use for subnet calculation (for cache restore with fresh networking)
    network_vm_id: Option<String>,
    /// The resolver the guest is told to use, threaded in by the caller.
    /// Fresh boots pass the launch config's first hashed host_dns entry so
    /// the snapshot key and the guest-visible value cannot diverge; clone
    /// restores pass the resolver captured in the snapshot metadata (#863).
    dns_server: Option<String>,

    // Network state (populated during setup)
    namespace_id: Option<String>,
    host_veth: Option<String>,
    guest_veth: Option<String>,
    host_ip: Option<String>,
    guest_ip: Option<String>,
    subnet_cidr: Option<String>,
    port_mapping_rules: Vec<String>,
    is_clone: bool,
    /// For clones: the veth IP inside the namespace (used for port forwarding)
    veth_inner_ip: Option<String>,
    /// The relays for host proxies on loopback, which the guest cannot reach itself.
    proxy_relays: Vec<super::tcp_proxy::Relay>,
    /// A restore: the TAP drops datagrams to the published UDP guest ports until the
    /// guest acknowledges ([`super::udp_gate`]).
    restore_udp_gate: bool,
}

impl BridgedNetwork {
    /// `tap_device` is the caller's derivation of the TAP name. `setup()`
    /// replaces it with the name from the reservation it makes, because the
    /// TAP is created inside the reserved namespace and has to be named from
    /// the same base. Read the settled name back from the returned
    /// `NetworkConfig` (or `tap_device()`), never from the argument.
    pub fn new(vm_id: String, tap_device: String, port_mappings: Vec<PortMapping>) -> Self {
        Self {
            vm_id,
            tap_device,
            port_mappings,
            guest_ip_override: None,
            network_vm_id: None,
            dns_server: None,
            namespace_id: None,
            host_veth: None,
            guest_veth: None,
            host_ip: None,
            guest_ip: None,
            subnet_cidr: None,
            port_mapping_rules: Vec::new(),
            is_clone: false,
            veth_inner_ip: None,
            proxy_relays: Vec::new(),
            restore_udp_gate: false,
        }
    }

    /// This network is a restored clone's: close the host's gate on its published UDP
    /// ports before the TAP joins the namespace's network, and keep it closed until
    /// [`NetworkManager::open_restore_udp_gate`].
    pub fn with_restore_udp_gate(mut self) -> Self {
        self.restore_udp_gate = true;
        self
    }

    /// The guest UDP ports this network gates, empty when it gates none.
    fn gated_udp_ports(&self) -> Vec<u16> {
        if !self.restore_udp_gate {
            return Vec::new();
        }
        super::udp_gate::published_udp_guest_ports(&self.port_mappings)
    }

    /// Set the resolver setup() reports as the guest's DNS server. setup()
    /// deliberately has no fallback read of the host's resolv.conf: the
    /// caller resolved this value once, alongside whatever hashed or recorded
    /// it, and a second read here could disagree with that copy.
    pub fn with_dns_server(mut self, dns_server: Option<String>) -> Self {
        self.dns_server = dns_server;
        self
    }

    /// Set guest IP to use (for clones - use same IP as original VM)
    pub fn with_guest_ip(mut self, guest_ip: String) -> Self {
        self.guest_ip_override = Some(guest_ip);
        self.is_clone = true;
        self
    }

    /// The clone's in-namespace veth IP (set by setup() for clones only).
    /// Guest→host traffic leaves the namespace masqueraded as this address —
    /// it's the client IP the host's NFS server sees for clone mounts.
    pub fn veth_inner_ip(&self) -> Option<&str> {
        self.veth_inner_ip.as_deref()
    }

    /// Use a specific VM ID for network subnet calculation (for cache restore).
    /// This allows restored VMs to get the same subnet/IPs as the original
    /// while keeping fresh VM networking (not clone networking with NAT).
    /// The new vm_id is still used for namespace/TAP naming (isolation).
    pub fn with_network_vm_id(mut self, network_vm_id: String) -> Self {
        self.network_vm_id = Some(network_vm_id);
        self
    }

    /// Get the namespace ID for this network
    pub fn namespace_id(&self) -> Option<&str> {
        self.namespace_id.as_deref()
    }
}

#[async_trait::async_trait]
impl NetworkManager for BridgedNetwork {
    async fn setup(&mut self) -> Result<NetworkConfig> {
        // Checked on the mappings as given, before anything is created: step 8
        // rescopes every mapping to the veth's host address, which would hide an
        // IPv6 HOSTIP instead of refusing it, and make one socket of two mappings
        // that share a host port.
        portmap::require_ipv4_host_addresses(&self.port_mappings)?;
        PortMapping::require_bindable(
            &self.port_mappings,
            crate::firecracker::FcNetworkMode::Bridged,
        )?;

        info!(vm_id = %self.vm_id, is_clone = %self.is_clone, "setting up network namespace");

        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        // Use network_vm_id for subnet calculation if set (for cache restore)
        // This allows restored VMs to get the same IPs as the original VM
        let id_for_subnet = self.network_vm_id.as_ref().unwrap_or(&self.vm_id);
        let mut hasher = DefaultHasher::new();
        id_for_subnet.hash(&mut hasher);
        let mut subnet_id = (hasher.finish() % 16384) as u16;

        // Everything below outlives this process unless cleanup() removes it, so it is
        // recorded with the VM's owner (crate::reclaim): the shared NAT first, so that it
        // is undone last, then each object before it exists, except the namespace, whose
        // creation decides who owns the name.
        crate::reclaim::record(&self.vm_id, crate::reclaim::Resource::GlobalNat)?;

        // Namespace and veth pair are subnet-independent; they exist before
        // subnet selection so each candidate /30 can be assigned to the real
        // veth and verified against the kernel's actual routing decision.
        //
        // The names come from names::reserve, which creates the namespace and
        // so decides which VM owns the base. Two vm_ids that share the leading
        // hex digits used to derive the same names, and creating the namespace
        // silently adopted the first VM's: the second then failed on `veth
        // pair: File exists` or `TUNSETIFF: Device or resource busy`, and its
        // cleanup deleted the namespace the first VM was still running in
        // (#888).
        let vm_names = names::reserve(&self.vm_id, &["veth0-", "veth1-"])
            .await
            .context("reserving per-VM network names")?;
        let namespace_id = vm_names.namespace.clone();
        self.namespace_id = Some(namespace_id.clone());

        let host_veth = vm_names.link("veth0-");
        let guest_veth = vm_names.link("veth1-");
        // The TAP is created inside the reserved namespace, so its name is
        // settled by the reservation and not by the caller's derivation, which
        // two VMs sharing leading hex digits render identically.
        self.tap_device = vm_names.link("tap-");
        let recorded = [
            crate::reclaim::Resource::Netns {
                name: namespace_id.clone(),
            },
            crate::reclaim::Resource::Link {
                name: host_veth.clone(),
            },
            // Added by prepare_host_veth below.
            veth::forward_rule(&host_veth),
        ]
        .into_iter()
        .try_for_each(|resource| crate::reclaim::record(&self.vm_id, resource));
        if let Err(e) = recorded {
            // The namespace exists and nothing records it: remove it here.
            self.host_veth = Some(host_veth.clone());
            let _ = self.cleanup().await;
            return Err(e);
        }
        if let Err(e) = veth::create_veth_pair(&host_veth, &guest_veth, &namespace_id).await {
            let _ = self.cleanup().await;
            return Err(e).context("creating veth pair");
        }
        self.host_veth = Some(host_veth.clone());
        self.guest_veth = Some(guest_veth.clone());

        // The veth's own setup (up, its FORWARD rule, forwarding) is this VM's alone and
        // is done before the host-wide lock below.
        let veth_index = match veth::prepare_host_veth(&host_veth).await {
            Ok(index) => index,
            Err(e) => {
                let _ = self.cleanup().await;
                return Err(e).context("configuring host veth");
            }
        };

        // Serialize subnet selection through host-IP assignment across fcvm processes.
        // The check sees an address only once a veth holds it, and the chosen address is
        // assigned inside the loop below. Without a cross-process lock, two concurrently
        // starting VMs could both pass the check for the same subnet (check-then-act race)
        // and end up with duplicate host IPs and ambiguous DNAT/return routing. The lock
        // covers that check, the assignment and the routing probe, and nothing else: the
        // namespace and the veth pair are named by `names::reserve`, which needs no lock,
        // and every step under it is a netlink request from this process, so no other
        // bridged start waits on a child program (#2204).
        // Lock ordering: this lock may be held while portmap takes bridged-nat.lock
        // (cleanup() on the error paths below); the reverse never happens.
        let subnet_lock = match super::acquire_host_network_lock("bridged-subnet.lock").await {
            Ok(lock) => lock,
            Err(e) => {
                let _ = self.cleanup().await;
                return Err(e).context("acquiring bridged subnet allocation lock");
            }
        };
        failpoint::hit_async("bridged.subnet_locked").await;
        let mut rtnl = match rtnl::Rtnl::open() {
            Ok(rtnl) => rtnl,
            Err(e) => {
                let _ = self.cleanup().await;
                return Err(e).context("opening a netlink socket for subnet selection");
            }
        };

        // Select a subnet: skip candidates a veth already holds (live VM), then assign
        // the /30 and require the kernel to route the pair's namespace-side address
        // through OUR veth. A more specific host route claiming it (#820: AWS DHCP's /32
        // to the VPC resolver beats the /30 drawn by subnet_id 0) fails the probe and
        // the candidate is stripped and skipped instead of producing a clone whose
        // forwarded ports time out for its whole life. A candidate on one of the host's
        // own networks is skipped without spending an attempt, since one host network
        // can cover many /30s.
        let subnet_id = {
            let first_candidate = subnet_id;
            let mut attempts = 0u32;
            let mut swept = false;
            loop {
                let found = first_subnet_off_the_host(
                    &mut |address| fib_match(&mut rtnl, address),
                    subnet_id,
                    self.is_clone,
                );
                let held;
                (subnet_id, held) = match found {
                    Ok(Some(found)) => found,
                    Ok(None) => {
                        let _ = self.cleanup().await;
                        anyhow::bail!(
                            "subnet allocation failed: every candidate subnet overlaps a \
                             network this host is on"
                        );
                    }
                    Err(e) => {
                        let _ = self.cleanup().await;
                        return Err(e)
                            .context("checking candidate subnets against the host's routes");
                    }
                };
                let host_ip = derive_host_ip(subnet_id, self.is_clone);
                if !held {
                    let address: Ipv4Addr = host_ip
                        .parse()
                        .expect("derive_host_ip renders an IPv4 address");
                    match rtnl.add_address(veth_index, address, 30) {
                        Ok(()) => {}
                        Err(e) if e.raw_os_error() == Some(libc::EEXIST) => {}
                        Err(e) => {
                            let _ = self.cleanup().await;
                            return Err(e).context(format!(
                                "configuring host veth: assigning {host_ip}/30 to {host_veth}"
                            ));
                        }
                    }
                    // Derived addresses always end .1 with a .2 peer, so a
                    // candidate the derivation cannot pair is a bug in
                    // derive_host_ip, not a routing verdict — fail rather
                    // than accept it unprobed.
                    let peer = match peer_of(&host_ip).and_then(|p| p.parse::<Ipv4Addr>().ok()) {
                        Some(peer) => peer,
                        None => {
                            let _ = self.cleanup().await;
                            anyhow::bail!("derived host IP {host_ip} has no /30 peer address");
                        }
                    };
                    match peer_routes_via_veth(rtnl.route_get(peer, false), veth_index, peer) {
                        Ok(true) => break subnet_id,
                        Ok(false) => {}
                        Err(e) => {
                            let _ = self.cleanup().await;
                            return Err(e).context("verifying the candidate subnet's routing");
                        }
                    }
                    // Strip the losing address before trying the next /30.
                    // Checked, not discarded: a failed delete leaves the
                    // rejected address on the veth, and the next accepted
                    // candidate would return with that routed address still
                    // configured alongside it.
                    if let Err(e) = rtnl.del_address(veth_index, address, 30) {
                        let _ = self.cleanup().await;
                        return Err(e).context(format!(
                            "removing rejected address {host_ip}/30 from {host_veth}"
                        ));
                    }
                }
                attempts += 1;
                if attempts >= SUBNET_ATTEMPTS && !swept {
                    // A launch sweeps only when a sweep is due (crate::reclaim), so the
                    // veths of VMs killed since the last one may be what holds these
                    // subnets. Sweep now and go over the candidates once more. No undo
                    // takes the subnet lock this launch holds.
                    swept = true;
                    let reclaimed = crate::reclaim::reclaim_abandoned_on_contention().await;
                    warn!(
                        owners = reclaimed.owners,
                        resources = reclaimed.resources,
                        "no free subnet in {SUBNET_ATTEMPTS} candidates; swept what killed VMs left and trying them again"
                    );
                    attempts = 0;
                    subnet_id = first_candidate;
                    continue;
                }
                if attempts >= SUBNET_ATTEMPTS {
                    let _ = self.cleanup().await;
                    anyhow::bail!(
                        "subnet allocation failed: no free subnet found after {} attempts",
                        attempts
                    );
                }
                warn!(
                    subnet_id = subnet_id,
                    host_ip = %host_ip,
                    attempt = attempts,
                    "subnet collision detected, trying next"
                );
                subnet_id = (subnet_id + 1) % 16384;
            }
        };

        // For clones, use In-Namespace NAT with unique 10.x.y.0/30 for veth
        // For baseline VMs, use 172.30.x.y/30 with L2 bridge
        let (host_ip, veth_subnet, guest_ip, guest_gateway_ip, veth_inner_ip) = if self.is_clone {
            // Clone case: veth gets unique 10.x.y.0/30 IP
            // Guest keeps its original 172.30.x.y IP from snapshot
            let third_octet = (subnet_id / 64) as u8;
            let subnet_within_block = (subnet_id % 64) as u8;
            let subnet_base = subnet_within_block * 4;

            // Use 10.x.y.0/30 for veth IPs (unique per clone)
            // host_ip = .1 (host side), veth_inner_ip = .2 (namespace side)
            let host_ip = format!(
                "10.{}.{}.{}",
                third_octet,
                subnet_within_block,
                subnet_base + 1
            );
            let veth_inner_ip = format!(
                "10.{}.{}.{}",
                third_octet,
                subnet_within_block,
                subnet_base + 2
            );
            let veth_subnet = format!(
                "10.{}.{}.{}/30",
                third_octet, subnet_within_block, subnet_base
            );

            // Guest IP from snapshot (what the guest OS expects)
            let guest_ip = self.guest_ip_override.clone().unwrap_or_default();

            // Calculate the original gateway IP that guest expects (guest_ip - 1 in the /30)
            let parts: Vec<&str> = guest_ip.split('.').collect();
            let orig_third: u8 = parts.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
            let orig_fourth: u8 = parts.get(3).and_then(|s| s.parse().ok()).unwrap_or(0);
            let orig_gateway = format!("172.30.{}.{}", orig_third, orig_fourth.saturating_sub(1));

            debug!(
                guest_ip = %guest_ip,
                guest_gateway = %orig_gateway,
                veth_host_ip = %host_ip,
                veth_inner_ip = %veth_inner_ip,
                veth_subnet = %veth_subnet,
                "clone using In-Namespace NAT"
            );

            (
                host_ip,
                veth_subnet,
                guest_ip,
                Some(orig_gateway),
                Some(veth_inner_ip),
            )
        } else {
            // Baseline VM case: use 172.30.x.y/30 for everything
            let third_octet = (subnet_id / 64) as u8;
            let subnet_within_block = (subnet_id % 64) as u8;
            let subnet_base = subnet_within_block * 4;

            let host_ip = format!("172.30.{}.{}", third_octet, subnet_base + 1);
            let veth_subnet = format!("172.30.{}.{}/30", third_octet, subnet_base);
            let guest_ip = format!("172.30.{}.{}", third_octet, subnet_base + 2);

            (host_ip, veth_subnet, guest_ip, None, None)
        };

        // Extract CIDR for host IP assignment
        let cidr_bits = veth_subnet.split('/').nth(1).unwrap_or("30");
        let host_ip_with_cidr = format!("{}/{}", host_ip, cidr_bits);

        // Store state progressively for cleanup on error
        self.host_ip = Some(host_ip.clone());
        self.guest_ip = Some(guest_ip.clone());
        self.subnet_cidr = Some(veth_subnet.clone());
        self.veth_inner_ip = veth_inner_ip.clone();

        // The winning host IP was assigned inside the selection loop, so other
        // processes' collision checks can see it. The remaining steps don't
        // touch subnet allocation state.
        drop(rtnl);
        drop(subnet_lock);

        // Step 4: Create TAP device inside namespace
        if let Err(e) = veth::create_tap_in_ns(&namespace_id, &self.tap_device).await {
            let _ = self.cleanup().await;
            return Err(e).context("creating TAP device in namespace");
        }

        // Step 4b: a restore drops datagrams to its published UDP ports until the guest
        // acknowledges, from before the TAP is connected to anything.
        let gated = self.gated_udp_ports();
        if !gated.is_empty() {
            let script = super::udp_gate::close_script(&self.tap_device, &gated);
            if let Err(e) =
                namespace::exec_in_namespace_checked(&namespace_id, &["sh", "-c", &script]).await
            {
                let _ = self.cleanup().await;
                return Err(e).context("closing the restored clone's UDP gate");
            }
        }

        // Step 5: Connect TAP to network - different for clones vs baseline
        if self.is_clone {
            // Clone: Use In-Namespace NAT
            // br0 gets gateway IP, veth1 gets unique IP, NAT inside namespace
            let gateway_ip = guest_gateway_ip
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("clone missing gateway IP"))?;

            // Calculate veth IP inside namespace (host_ip + 1)
            let parts: Vec<&str> = host_ip.split('.').collect();
            let last_octet: u8 = parts[3].parse().unwrap_or(1);
            let veth_inner_ip =
                format!("{}.{}.{}.{}", parts[0], parts[1], parts[2], last_octet + 1);
            let veth_inner_ip_cidr = format!("{}/30", veth_inner_ip);

            let nat_config = veth::InNamespaceNatConfig {
                gateway_ip: gateway_ip.clone(),
                guest_ip: guest_ip.clone(),
                veth_ip_cidr: veth_inner_ip_cidr,
                host_veth_ip_cidr: host_ip_with_cidr.clone(),
            };

            if let Err(e) = veth::setup_in_namespace_nat(
                &namespace_id,
                &self.tap_device,
                &guest_veth,
                &nat_config,
            )
            .await
            {
                let _ = self.cleanup().await;
                return Err(e).context("setting up in-namespace NAT");
            }

            // Add host route to guest IP for direct access
            // This allows curling the guest IP directly from the host
            // Traffic: host → veth0 → veth1 (namespace) → br0 → TAP → guest
            let route = crate::reclaim::Resource::HostRoute {
                guest_ip: guest_ip.clone(),
                via: veth_inner_ip.clone(),
            };
            if let Err(e) = crate::reclaim::record(&self.vm_id, route) {
                let _ = self.cleanup().await;
                return Err(e);
            }
            if let Err(e) =
                veth::add_host_route_to_guest(&host_veth, &guest_ip, &veth_inner_ip).await
            {
                let _ = self.cleanup().await;
                return Err(e).context("adding host route to guest IP");
            }
        } else {
            // Baseline VM: Configure guest side of veth and connect via L2 bridge
            if let Err(e) = veth::setup_guest_veth_in_ns(&namespace_id, &guest_veth).await {
                let _ = self.cleanup().await;
                return Err(e).context("configuring guest veth");
            }

            if let Err(e) =
                veth::connect_tap_to_veth(&namespace_id, &self.tap_device, &guest_veth).await
            {
                let _ = self.cleanup().await;
                return Err(e).context("connecting TAP to veth");
            }
        }

        // Step 6: Ensure global NAT is configured
        // NAT for baseline VMs (172.30.x.x)
        if let Err(e) = portmap::ensure_global_nat("172.30.0.0/16").await {
            let _ = self.cleanup().await;
            return Err(e).context("ensuring global NAT for 172.30.0.0/16");
        }

        // NAT for clone veth traffic (10.x.x.x) - only needed for clones but harmless for baseline
        if let Err(e) = portmap::ensure_global_nat("10.0.0.0/8").await {
            let _ = self.cleanup().await;
            return Err(e).context("ensuring global NAT for 10.0.0.0/8");
        }

        // Step 7: The guest's DNS server, threaded in by the caller (see the
        // dns_server field). Not re-read from the host here.
        let dns_server = self.dns_server.clone();

        // Step 8: Setup port mappings if any
        if !self.port_mappings.is_empty() {
            // For clones: DNAT to veth_inner_ip (host-reachable), blanket DNAT in namespace
            //             already forwards veth_inner_ip → guest_ip (set up in step 5)
            // For baseline: DNAT directly to guest_ip (host can route to it)
            let target_ip = if self.is_clone {
                self.veth_inner_ip
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("clone missing veth_inner_ip"))?
                    .clone()
            } else {
                guest_ip.clone()
            };

            // Scope DNAT rules to the veth's host IP - this allows parallel VMs to use
            // the same port since each VM has a unique veth IP
            let scoped_mappings: Vec<_> = self
                .port_mappings
                .iter()
                .map(|m| super::PortMapping {
                    host_ip: Some(host_ip.clone()),
                    ..m.clone()
                })
                .collect();

            let recorded = portmap::port_mapping_rules(&target_ip, &scoped_mappings)
                .into_iter()
                .try_for_each(|rule| {
                    crate::reclaim::record(&self.vm_id, portmap::rule_resource(&rule))
                });
            if let Err(e) = recorded {
                let _ = self.cleanup().await;
                return Err(e);
            }
            match portmap::setup_port_mappings(&target_ip, &scoped_mappings).await {
                Ok(rules) => self.port_mapping_rules = rules,
                Err(e) => {
                    let _ = self.cleanup().await;
                    return Err(e).context("setting up port mappings");
                }
            }
        }

        // A proxy on the host's loopback is the guest's own loopback inside the guest;
        // relay it (`bridged_proxy_relays`), the HTTP and HTTPS proxies separately.
        let proxies = bridged_proxy_relays(
            env_proxy("http_proxy", "HTTP_PROXY").as_deref(),
            env_proxy("https_proxy", "HTTPS_PROXY").as_deref(),
            guest_gateway_ip.as_deref().unwrap_or(&host_ip),
        );
        for relay in proxies.relays {
            match super::tcp_proxy::start_host_proxy_relay(&host_ip, relay.port, relay.upstream)
                .await
            {
                Ok(handle) => self.proxy_relays.push(handle),
                Err(e) => {
                    let _ = self.cleanup().await;
                    return Err(e).context("starting the relay for the host's proxy");
                }
            }
        }

        // Generate MAC address
        let guest_mac = generate_mac();

        info!(
            namespace = %namespace_id,
            host_ip = %host_ip,
            guest_ip = %guest_ip,
            is_clone = %self.is_clone,
            "network namespace configured successfully"
        );

        // The health probe does not use `guest_ip`, which a restored VM shares with its
        // siblings. It derives this VM's own address from `host_ip` (`host_reachable_ip`).
        Ok(NetworkConfig {
            tap_device: self.tap_device.clone(),
            tap_fd: None,
            guest_mac,
            guest_ip: Some(guest_ip.clone()),
            host_ip: Some(host_ip.clone()),
            host_veth: self.host_veth.clone(),
            loopback_ip: None,
            dns_server,
            guest_ipv6: None, // Bridged mode doesn't support IPv6 yet
            host_ipv6: None,
            guest_ipv6_local_only: false,
            dns_search: None,
            http_proxy: proxies.http_url,
            https_proxy: proxies.https_url,
            namespace_name: None,
            guest_mtu: None,
        })
    }

    async fn cleanup(&mut self) -> Result<()> {
        info!(vm_id = %self.vm_id, "cleaning up network namespace and resources");
        let mut errors = Vec::new();

        // Step 0: stop the proxy relays, whose listeners hold an address of the veth.
        super::tcp_proxy::stop_relays(std::mem::take(&mut self.proxy_relays)).await;

        // Step 1: Cleanup port mapping rules (if any)
        if !self.port_mapping_rules.is_empty() {
            if let Err(e) = portmap::cleanup_port_mappings(&self.port_mapping_rules).await {
                warn!(vm_id = %self.vm_id, error = %e, "failed to cleanup port mappings");
                errors.push(format!("port mappings: {}", e));
            }
        }

        // Step 2: Delete host route to guest IP (for clones).
        // All clones of a snapshot share the same guest IP and the {guest_ip}/32 route
        // points at whichever clone last set it up. Only delete the route this clone
        // owns (via its veth_inner_ip) so a surviving clone keeps host -> guest access.
        if self.is_clone {
            if let (Some(guest_ip), Some(veth_inner_ip)) = (&self.guest_ip, &self.veth_inner_ip) {
                if let Err(e) = veth::delete_host_route_to_guest(guest_ip, veth_inner_ip).await {
                    warn!(vm_id = %self.vm_id, error = %e, "failed to delete host route");
                    errors.push(format!("host route: {}", e));
                }
            }
        }

        // Step 3: Delete FORWARD rule and veth pair. With the veth gone its address, and
        // the rules and routes that name it, can be another VM's, so this VM's records of
        // them go first (crate::reclaim). If they cannot be dropped, the objects stay,
        // still recorded, and the next sweep removes them. A kill from here on leaks
        // what is left.
        // The veth's FORWARD rule is named by the veth, which keeps the name this VM's
        // until it is deleted below.
        if let Some(ref host_veth) = self.host_veth {
            if let Err(e) = veth::delete_veth_forward_rule(host_veth).await {
                warn!(vm_id = %self.vm_id, error = %e, "failed to delete forward rule");
                errors.push(format!("forward rule: {}", e));
            }
        }

        // A rule or route that could not be removed keeps its record, and with it the
        // veth and namespace that keep its address this VM's, for the next sweep.
        let forgotten = if !errors.is_empty() {
            Err(anyhow::anyhow!("rules or routes of this VM remain"))
        } else {
            crate::reclaim::forget(&self.vm_id, |r| {
                r.is_network()
                    && !matches!(
                        r,
                        crate::reclaim::Resource::Netns { .. }
                            | crate::reclaim::Resource::GlobalNat
                    )
            })
        };
        let network_kept = forgotten.is_err();
        if let Err(e) = forgotten {
            errors.push(format!(
                "dropping network records, so the veth and namespace stay for the next sweep: {e:#}"
            ));
        } else {
            if let Some(ref host_veth) = self.host_veth {
                if let Err(e) = veth::delete_veth_pair(host_veth).await {
                    warn!(vm_id = %self.vm_id, error = %e, "failed to delete veth pair");
                    errors.push(format!("veth pair: {}", e));
                }
            }

            // Step 4: Delete network namespace
            match crate::reclaim::forget(&self.vm_id, |r| {
                matches!(r, crate::reclaim::Resource::Netns { .. })
            }) {
                Err(e) => errors.push(format!(
                    "dropping the namespace record, so it stays for the next sweep: {e:#}"
                )),
                Ok(()) => {
                    if let Some(ref namespace_id) = self.namespace_id {
                        if let Err(e) = namespace::delete_namespace(namespace_id).await {
                            warn!(vm_id = %self.vm_id, error = %e, "failed to delete namespace");
                            errors.push(format!("namespace: {}", e));
                        }
                    }
                }
            }
        }

        // Step 5: Remove global NAT rules if no other bridged VMs are running. A failure
        // leaves the record, so the next sweep tries again. While this VM's own veth
        // stays for the next sweep, the shared rules stay recorded with it: the reclaim
        // removes them after the veth (it recorded them first).
        if !network_kept {
            match portmap::cleanup_global_nat_if_unused().await {
                Ok(()) => {
                    if let Err(e) = crate::reclaim::forget(&self.vm_id, |r| {
                        matches!(r, crate::reclaim::Resource::GlobalNat)
                    }) {
                        errors.push(format!("dropping the shared NAT record: {e:#}"));
                    }
                }
                Err(e) => {
                    warn!(vm_id = %self.vm_id, error = %format!("{e:#}"), "global NAT cleanup")
                }
            }
        }

        if errors.is_empty() {
            debug!(vm_id = %self.vm_id, "network cleanup complete");
            Ok(())
        } else {
            anyhow::bail!(
                "network cleanup had {} error(s): {}",
                errors.len(),
                errors.join("; ")
            )
        }
    }

    async fn open_restore_udp_gate(&mut self) -> Result<()> {
        if self.gated_udp_ports().is_empty() {
            return Ok(());
        }
        let namespace_id = self
            .namespace_id
            .as_deref()
            .context("opening the clone's UDP gate: the network was never set up")?;
        let mut command = vec!["tc"];
        command.extend(super::udp_gate::open_args(&self.tap_device));
        namespace::exec_in_namespace_checked(namespace_id, &command)
            .await
            .context("opening the clone's UDP gate")?;
        info!(tap = %self.tap_device, "opened the published UDP ports after the restore ACK");
        Ok(())
    }

    fn tap_device(&self) -> &str {
        &self.tap_device
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Before it gives up for want of a free subnet, a launch sweeps what killed VMs left
    /// and goes over its candidates once more: since launches sweep only when a sweep is
    /// due (`crate::reclaim`), the veths of VMs killed in the last interval can hold them.
    ///
    /// Pinned on the source. A run of it needs 100 consecutive subnets held by a dead
    /// owner's veths, starting at the subnet a hash of the new VM's random id picks, so it
    /// would have to fill all 16,384. What the sweep does when called this way is tested
    /// in `reclaim::tests::a_refused_launch_sweeps_at_once_and_waits_only_so_long`.
    #[test]
    fn subnet_selection_sweeps_once_before_it_gives_up() {
        let source = include_str!("bridged.rs");
        let code = &source[..source.find("\nmod tests {").unwrap()];
        let guard = code
            .find("if attempts >= SUBNET_ATTEMPTS && !swept {")
            .expect("the first exhaustion is not the end");
        let sweep = code
            .find("crate::reclaim::reclaim_abandoned_on_contention().await")
            .expect("the sweep");
        let give_up = code
            .find("subnet allocation failed: no free subnet found")
            .unwrap();
        assert!(guard < sweep && sweep < give_up);
        assert_eq!(code.matches("reclaim_abandoned_on_contention").count(), 1);
        let retry = &code[guard..give_up];
        for step in [
            "swept = true;",
            "attempts = 0;",
            "subnet_id = first_candidate;",
            "continue;",
        ] {
            assert!(retry.contains(step), "the retry has no {step:?}");
        }
        // The second exhaustion ends the launch.
        assert!(retry.contains("if attempts >= SUBNET_ATTEMPTS {"));
    }

    /// A routing table for `classify_subnet`, answered as `ip route get fibmatch` does:
    /// the longest prefix that holds the address. Each entry is a CIDR, a kind
    /// (`local`, `kernel` for an address's network, or `via <gateway>`) and a link.
    fn table(entries: &[(&str, &str, &str)]) -> impl FnMut(Ipv4Addr) -> Result<Found> {
        let entries: Vec<(u32, u8, rtnl::Route, String)> = entries
            .iter()
            .map(|(cidr, kind, link)| {
                let (network, len) = cidr.split_once('/').unwrap();
                let len: u8 = len.parse().unwrap();
                let network = u32::from(network.parse::<Ipv4Addr>().unwrap());
                let route = rtnl::Route {
                    kind: if *kind == "local" {
                        rtnl::RTN_LOCAL
                    } else {
                        rtnl::RTN_UNICAST
                    },
                    prefix_len: len,
                    protocol: if *kind == "kernel" || *kind == "local" {
                        rtnl::RTPROT_KERNEL
                    } else {
                        3
                    },
                    gateway: kind.strip_prefix("via ").map(|g| g.parse().unwrap()),
                    // An ECMP route, whose gateways are in RTA_MULTIPATH.
                    multipath: *kind == "multipath",
                    oif: Some(1),
                };
                (network, len, route, link.to_string())
            })
            .collect();
        move |address| {
            let address = u32::from(address);
            let mask = |len: u8| u32::MAX.checked_shl(32 - u32::from(len)).unwrap_or(0);
            Ok(entries
                .iter()
                .filter(|(network, len, _, _)| address & mask(*len) == network & mask(*len))
                .max_by_key(|(_, len, route, _)| (*len, route.kind == rtnl::RTN_LOCAL))
                .map(|(_, _, route, link)| (route.clone(), link.clone())))
        }
    }

    /// A network the host is on overlaps whoever made its route: an address added with
    /// `noprefixroute` and its network routed by hand (`proto static`, no gateway) is as
    /// much the host's as the kernel's prefix route (codex review of #2204).
    #[test]
    fn a_connected_route_of_any_protocol_is_the_hosts_network() {
        let mut host = table(&[
            ("0.0.0.0/0", "via 10.20.30.1", "eth0"),
            ("10.20.30.0/24", "static", "eth0"),
            ("10.20.30.40/32", "local", "eth0"),
            ("10.0.2.8/30", "static", "veth0-abc"),
        ]);
        for (candidate, verdict) in [
            ("10.20.30.121", Candidate::OnAHostNetwork),
            ("10.0.2.9", Candidate::HeldByAVm),
            ("10.1.0.1", Candidate::Free),
        ] {
            assert_eq!(
                classify_subnet(&mut host, candidate.parse().unwrap()).unwrap(),
                verdict,
                "{candidate}"
            );
        }
    }

    /// A network routed straight onto a link through a nexthop object (`ip nexthop add id
    /// 85 dev eth0; ip route add 10.20.30.0/24 nhid 85`) is universe scope and has no
    /// gateway: it is still a network the host is on (codex review of #2204's second repair).
    #[test]
    fn a_gatewayless_nexthop_route_is_the_hosts_network() {
        let mut host = table(&[
            ("0.0.0.0/0", "via 192.0.2.1", "eth1"),
            ("10.20.30.0/24", "nhdev", "eth0"),
            ("10.20.30.40/32", "local", "eth0"),
        ]);
        assert_eq!(
            classify_subnet(&mut host, "10.20.30.121".parse().unwrap()).unwrap(),
            Candidate::OnAHostNetwork
        );
    }

    /// A route with no gateway of its own is not a network the host is on when it is reached
    /// through gateways all the same: an ECMP default keeps its gateways in RTA_MULTIPATH,
    /// and a default route straight onto a link (`default dev wg0`) names no network
    /// (codex review of #2204's repair).
    #[test]
    fn a_multipath_or_link_default_route_holds_no_candidate() {
        for kind in ["multipath", "static"] {
            let mut host = table(&[("0.0.0.0/0", kind, "eth0")]);
            assert_eq!(
                first_subnet_off_the_host(&mut host, 0, true).unwrap(),
                Some((0, false)),
                "{kind}"
            );
        }
    }

    /// One host network covers many /30s, and they are skipped without spending the
    /// allocation's attempts: a host on 172.30.0.0/23 gets the first /30 after it.
    #[test]
    fn subnets_on_the_hosts_network_are_skipped_not_counted() {
        let mut host = table(&[
            ("0.0.0.0/0", "via 192.0.2.1", "eth1"),
            ("172.30.0.0/23", "kernel", "eth0"),
            ("172.30.1.5/32", "local", "eth0"),
        ]);
        assert_eq!(
            first_subnet_off_the_host(&mut host, 0, false).unwrap(),
            Some((128, false))
        );
        assert_eq!(
            first_subnet_off_the_host(&mut host, 200, false).unwrap(),
            Some((200, false))
        );
        let mut all = table(&[
            ("172.30.0.0/16", "kernel", "eth0"),
            ("172.30.0.1/32", "local", "eth0"),
        ]);
        assert_eq!(first_subnet_off_the_host(&mut all, 0, false).unwrap(), None);
    }

    /// A VM's /30 never overlaps a network the host is on (#1735): on a VPC host at
    /// 10.20.30.40/24, a clone's 10.20.30.4/30 would take the host's traffic to
    /// 10.20.30.4-7. fcvm's own veths and gateway routes do not count as the host's, and a
    /// veth holding the candidate's address is a VM's.
    #[test]
    fn a_vms_subnet_never_overlaps_the_hosts_own_network() {
        let mut host = table(&[
            ("0.0.0.0/0", "via 10.20.30.1", "eth0"),
            ("127.0.0.0/8", "kernel", "lo"),
            ("10.20.30.0/24", "kernel", "eth0"),
            ("10.20.30.40/32", "local", "eth0"),
            ("10.0.2.8/30", "kernel", "veth0-abc"),
            ("10.0.2.9/32", "local", "veth0-abc"),
            ("172.30.5.2/32", "via 10.0.2.10", "veth0-abc"),
            ("10.8.0.0/16", "via 10.20.30.1", "eth0"),
        ]);
        for (candidate, verdict) in [
            ("10.20.30.5", Candidate::OnAHostNetwork), // 10.20.30.4/30, inside the host's /24
            ("10.20.30.41", Candidate::OnAHostNetwork), // around the host's own address
            ("10.0.2.9", Candidate::HeldByAVm),        // another VM's veth holds it
            ("10.1.0.1", Candidate::Free),
            ("10.8.0.1", Candidate::Free), // a route through a gateway is no network
            ("172.30.5.1", Candidate::Free), // a clone's /32 to its guest holds nothing
            ("172.30.0.1", Candidate::Free),
        ] {
            assert_eq!(
                classify_subnet(&mut host, candidate.parse().unwrap()).unwrap(),
                verdict,
                "{candidate}"
            );
        }
        // A host network wider than the /30 and an address of the host inside it both
        // overlap, wherever in the /30 the address is.
        let mut wide = table(&[("10.0.0.0/8", "kernel", "eth1")]);
        assert_eq!(
            classify_subnet(&mut wide, "10.9.9.1".parse().unwrap()).unwrap(),
            Candidate::OnAHostNetwork
        );
        for inside in ["10.9.9.0/32", "10.9.9.2/32", "10.9.9.3/32"] {
            let mut one = table(&[
                ("0.0.0.0/0", "via 192.0.2.1", "eth0"),
                (inside, "local", "eth1"),
            ]);
            assert_eq!(
                classify_subnet(&mut one, "10.9.9.1".parse().unwrap()).unwrap(),
                Candidate::OnAHostNetwork,
                "{inside}"
            );
        }
        // No route at all: nothing holds it.
        let mut none = table(&[]);
        assert_eq!(
            classify_subnet(&mut none, "10.9.9.1".parse().unwrap()).unwrap(),
            Candidate::Free
        );
    }

    /// The kernel's own answer for loopback, through a real netlink socket: an address of
    /// this host is `local` on a link that is not a VM's.
    #[test]
    fn the_kernel_answers_a_fib_match_for_an_address_of_this_host() {
        let mut rtnl = rtnl::Rtnl::open().unwrap();
        let found = fib_match(&mut rtnl, Ipv4Addr::LOCALHOST).unwrap();
        let (route, link) = found.as_ref().expect("127.0.0.1 has a route");
        assert_eq!(route.kind, rtnl::RTN_LOCAL, "{route:?}");
        assert_eq!(link, "lo");
        assert_eq!(classify(&found), Candidate::OnAHostNetwork);
        // The resolved route to the same address leaves through loopback too.
        let resolved = rtnl.route_get(Ipv4Addr::LOCALHOST, false).unwrap();
        assert_eq!(resolved.oif, Some(rtnl::link_index("lo").unwrap()));
    }

    /// The guest reaches the host side of its veth at its gateway: a fresh boot's gateway
    /// is that address, and a clone's namespace DNATs every guest-to-gateway TCP
    /// connection to it (veth.rs, setup_in_namespace_nat step 9). So the guest's URL names
    /// the gateway, whichever layout, and the relay listens on the veth's host address.
    #[test]
    fn a_bridged_relay_url_names_the_guests_gateway() {
        let proxy = Some("http://user:secret@127.0.0.1:3128");
        for gateway in ["10.0.0.1", "172.30.0.1"] {
            let plan = bridged_proxy_relays(None, proxy, gateway);
            let url = format!(
                "http://user:secret@{gateway}:{}/",
                super::super::tcp_proxy::PROXY_RELAY_PORT
            );
            assert_eq!(plan.relays.len(), 1, "{gateway}");
            assert_eq!(plan.http_url.as_deref(), Some(url.as_str()));
            assert_eq!(plan.https_url.as_deref(), Some(url.as_str()));
        }
    }

    /// Separate loopback HTTP and HTTPS proxies each get a relay on its own port, with
    /// its own upstream, and the guest gets each scheme its own relay's URL (#1464).
    #[test]
    fn separate_loopback_proxies_get_separate_relays() {
        use super::super::tcp_proxy::{HTTPS_PROXY_RELAY_PORT, PROXY_RELAY_PORT};
        let plan = bridged_proxy_relays(
            Some("http://user:a@127.0.0.1:3128"),
            Some("http://user:b@127.0.0.1:3129"),
            "10.0.0.1",
        );
        let upstream = |port: u16| vec![format!("127.0.0.1:{port}").parse().unwrap()];
        assert_eq!(
            plan.relays,
            vec![
                super::super::tcp_proxy::PlannedRelay {
                    port: PROXY_RELAY_PORT,
                    upstream: upstream(3128)
                },
                super::super::tcp_proxy::PlannedRelay {
                    port: HTTPS_PROXY_RELAY_PORT,
                    upstream: upstream(3129)
                },
            ]
        );
        assert_eq!(
            plan.http_url,
            Some(format!("http://user:a@10.0.0.1:{PROXY_RELAY_PORT}/"))
        );
        assert_eq!(
            plan.https_url,
            Some(format!("http://user:b@10.0.0.1:{HTTPS_PROXY_RELAY_PORT}/"))
        );
    }

    /// One proxy for both schemes is one relay, whichever variables name it.
    #[test]
    fn one_loopback_proxy_for_both_schemes_is_one_relay() {
        let proxy = Some("http://127.0.0.1:3128");
        for (http, https) in [(proxy, proxy), (proxy, None), (None, proxy)] {
            let plan = bridged_proxy_relays(http, https, "10.0.0.1");
            assert_eq!(plan.relays.len(), 1, "{http:?} {https:?}");
            assert_eq!(plan.http_url, plan.https_url);
            assert!(plan.http_url.is_some());
        }
    }

    /// A proxy that is not on loopback is reached through the NAT as it is, so only the
    /// loopback one is relayed and the other scheme keeps its own URL.
    #[test]
    fn a_remote_proxy_beside_a_loopback_one_is_not_relayed() {
        use super::super::tcp_proxy::HTTPS_PROXY_RELAY_PORT;
        let plan = bridged_proxy_relays(
            Some("http://192.0.2.7:3128"),
            Some("http://127.0.0.1:3129"),
            "10.0.0.1",
        );
        assert_eq!(plan.relays.len(), 1);
        assert_eq!(plan.relays[0].port, HTTPS_PROXY_RELAY_PORT);
        assert_eq!(plan.http_url.as_deref(), Some("http://192.0.2.7:3128"));
        assert_eq!(
            plan.https_url,
            Some(format!("http://10.0.0.1:{HTTPS_PROXY_RELAY_PORT}/"))
        );
        // The other way round: the HTTP one is relayed on the HTTP port.
        let plan = bridged_proxy_relays(
            Some("http://127.0.0.1:3128"),
            Some("http://192.0.2.7:3129"),
            "10.0.0.1",
        );
        assert_eq!(plan.relays.len(), 1);
        assert_eq!(
            plan.relays[0].port,
            super::super::tcp_proxy::PROXY_RELAY_PORT
        );
        assert_eq!(plan.https_url.as_deref(), Some("http://192.0.2.7:3129"));
        // Nothing on loopback: nothing relayed, and the guest takes the variables as they are.
        let plan = bridged_proxy_relays(
            Some("http://192.0.2.7:3128"),
            Some("http://192.0.2.8:3129"),
            "10.0.0.1",
        );
        assert_eq!(plan, super::super::tcp_proxy::SchemeProxies::default());
    }

    /// A rule or route that cleanup could not remove keeps its record, and the veth and
    /// namespace that keep its address this VM's are not deleted (or forgotten) after it.
    #[test]
    fn cleanup_keeps_the_records_when_a_rule_stays() {
        let source = include_str!("bridged.rs");
        let cleanup = &source[source.find("async fn cleanup(&mut self)").unwrap()..];
        let guard = cleanup
            .find("let forgotten = if !errors.is_empty() {")
            .expect("cleanup guards its forget on earlier failures");
        let veth = cleanup.find("veth::delete_veth_pair(host_veth)").unwrap();
        let rules = cleanup.find("portmap::cleanup_port_mappings(").unwrap();
        let forward = cleanup
            .find("veth::delete_veth_forward_rule(host_veth)")
            .unwrap();
        assert!(rules < guard && forward < guard && guard < veth);
        // The shared NAT record goes only with this VM's network.
        let nat = cleanup
            .find("if !network_kept {")
            .expect("the shared NAT cleanup waits for this VM's network to be gone");
        assert!(veth < nat && nat < cleanup.find("cleanup_global_nat_if_unused()").unwrap());
    }

    /// Bridged forwarding is IPv4 DNAT scoped to the veth address, so it cannot honour
    /// an IPv6 HOSTIP. setup() says so before it creates anything.
    #[tokio::test]
    async fn an_ipv6_host_address_is_refused_before_any_setup() {
        let mut network = BridgedNetwork::new(
            "vm-ipv6-publish".into(),
            "tap-ipv6-publish".into(),
            vec![PortMapping {
                host_ip: Some("::".into()),
                host_port: 8080,
                guest_port: 80,
                proto: crate::network::Protocol::Tcp,
                loopback_client: false,
            }],
        );
        let result = network.setup().await;
        if result.is_ok() {
            // Reachable only as root with the refusal gone: do not leave the
            // namespace behind.
            let _ = network.cleanup().await;
        }
        let error = result
            .expect_err("an IPv6 host address must be refused")
            .to_string();
        assert!(error.contains("[::]:8080"), "{error}");
    }

    fn mappings(specs: &[&str]) -> Vec<PortMapping> {
        specs
            .iter()
            .map(|spec| PortMapping::parse(spec).unwrap())
            .collect()
    }

    /// The error `setup()` refuses `specs` with, before it has created anything.
    async fn refusal_before_any_setup(vm_id: &str, specs: &[&str]) -> String {
        let mut network =
            BridgedNetwork::new(vm_id.into(), format!("tap-{vm_id}"), mappings(specs));
        let result = network.setup().await;
        if result.is_ok() {
            // Reachable only as root with the refusal gone: do not leave the
            // namespace behind.
            let _ = network.cleanup().await;
        }
        let error = result.expect_err("the mappings must be refused");
        format!("{error:#}")
    }

    /// Bridged forwarding listens on the VM's veth address whatever HOSTIP says, so two
    /// mappings with one host port and protocol are one socket there even when their
    /// HOSTIPs differ. setup() refuses them before it creates anything, and names both
    /// as they were given.
    #[tokio::test]
    async fn two_host_addresses_on_one_host_port_are_refused_before_any_setup() {
        let error = refusal_before_any_setup(
            "vm-one-port-two-ips",
            &["127.0.0.1:8080:80", "127.0.0.2:8080:443"],
        )
        .await;
        assert!(
            error.contains("127.0.0.1:8080:80/tcp and 127.0.0.2:8080:443/tcp")
                && error.contains("veth address")
                && error.contains("HOSTIP"),
            "{error}"
        );
    }

    /// The same when one mapping names a HOSTIP and the other names none.
    #[tokio::test]
    async fn a_host_address_and_none_on_one_host_port_are_refused_before_any_setup() {
        let error =
            refusal_before_any_setup("vm-one-port-one-ip", &["8080:80", "127.0.0.1:8080:443"])
                .await;
        assert!(
            error.contains("mappings 8080:80/tcp and 127.0.0.1:8080:443/tcp")
                && error.contains("veth address")
                && error.contains("HOSTIP"),
            "{error}"
        );
    }

    /// Another host port, or another protocol on the same port, is another socket on the
    /// veth address. The check lets those through, with a HOSTIP or without one.
    #[test]
    fn mappings_on_different_host_ports_or_protocols_are_not_refused() {
        for specs in [
            &["8080:80", "8081:80"][..],
            &["127.0.0.1:8080:80", "127.0.0.1:8081:443"][..],
            &["8080:80", "8080:80/udp"][..],
            &["127.0.0.1:53:53", "127.0.0.2:53:53/udp"][..],
        ] {
            PortMapping::require_bindable(
                &mappings(specs),
                crate::firecracker::FcNetworkMode::Bridged,
            )
            .unwrap_or_else(|e| panic!("{specs:?}: {e}"));
        }
    }

    fn resolved(oif: u32, gateway: Option<&str>) -> rtnl::Route {
        rtnl::Route {
            kind: rtnl::RTN_UNICAST,
            prefix_len: 32,
            protocol: 0,
            gateway: gateway.map(|g| g.parse().unwrap()),
            multipath: false,
            oif: Some(oif),
        }
    }

    /// The #820 collision: with the veth's 10.0.0.1/30 assigned, the route to 10.0.0.2
    /// still leaves through the VPC gateway on the primary link, because AWS DHCP's /32
    /// host route to the VPC resolver beats the /30. The probe must reject. The healthy
    /// case: the connected /30 wins and the kernel names our veth.
    #[test]
    fn the_probe_accepts_only_a_peer_routed_through_our_veth() {
        let peer = "10.0.0.2".parse().unwrap();
        assert!(!peer_routes_via_veth(Ok(resolved(2, Some("10.0.1.1"))), 9, peer).unwrap());
        assert!(peer_routes_via_veth(Ok(resolved(9, None)), 9, peer).unwrap());
    }

    /// The probe must FAIL, not accept, when it cannot get a verdict: a candidate nobody
    /// could verify taken as verified is the silent acceptance #820 is about.
    #[test]
    fn an_unavailable_route_verdict_is_an_error_not_an_acceptance() {
        let unreachable = std::io::Error::from_raw_os_error(libc::ENETUNREACH);
        let err = peer_routes_via_veth(Err(unreachable), 9, "10.0.0.2".parse().unwrap())
            .expect_err("a lookup that cannot answer must be an error");
        assert!(
            format!("{err:#}").contains("route to 10.0.0.2"),
            "the error must name the probe that failed: {err:#}"
        );
    }

    /// #863: the bridged guest's resolver is threaded in from the launch
    /// config, the same value the snapshot key hashed. setup() must not read
    /// the host's resolv.conf itself: a mid-launch change would save the
    /// snapshot under one resolver's key while the guest boots with another.
    #[test]
    fn setup_does_not_reread_host_dns() {
        let src = include_str!("bridged.rs");
        let start = src
            .find("async fn setup")
            .expect("setup present in bridged.rs");
        let end = src[start..]
            .find("async fn cleanup")
            .expect("cleanup still follows setup")
            + start;
        for reader in [
            "RESOLV_CONF_SOURCES",
            "nameservers_from_sources",
            "ResolvSource",
        ] {
            assert!(
                !src[start..end].contains(reader),
                "BridgedNetwork::setup reads host DNS itself ({reader}); thread the \
                 launch config's hashed value via with_dns_server instead"
            );
        }
    }

    /// The health probe's target, in both layouts `setup` builds. The host end comes from
    /// `derive_host_ip`. A baseline's guest sits at the peer (172.30.x.y+1), and a
    /// restored VM's namespace veth does (10.x.y.z+1), with the guest behind its DNAT.
    #[test]
    fn host_reachable_ip_is_the_peer_of_the_vms_own_host_address() {
        let config = |host_ip: Option<&str>, guest_ip: &str| NetworkConfig {
            host_ip: host_ip.map(str::to_string),
            guest_ip: Some(guest_ip.to_string()),
            ..Default::default()
        };

        let baseline_host = derive_host_ip(1, false);
        assert_eq!(baseline_host, "172.30.0.5");
        assert_eq!(
            host_reachable_ip(&config(Some(&baseline_host), "172.30.0.6")).as_deref(),
            Some("172.30.0.6"),
            "a baseline is reached at its guest address"
        );

        // Two VMs restored from one snapshot: one guest address, two addresses of their own.
        let (first_host, second_host) = (derive_host_ip(1, true), derive_host_ip(2, true));
        let first = host_reachable_ip(&config(Some(&first_host), "172.30.135.98"));
        let second = host_reachable_ip(&config(Some(&second_host), "172.30.135.98"));
        assert_eq!(first.as_deref(), Some("10.0.1.6"));
        assert_eq!(second.as_deref(), Some("10.0.2.10"));

        assert_eq!(host_reachable_ip(&config(None, "172.30.135.98")), None);
        assert_eq!(
            host_reachable_ip(&config(Some("not-an-address"), "172.30.135.98")),
            None
        );
    }

    #[test]
    fn peer_of_increments_last_octet() {
        assert_eq!(peer_of("10.0.0.1").as_deref(), Some("10.0.0.2"));
        assert_eq!(peer_of("172.30.23.93").as_deref(), Some("172.30.23.94"));
        assert_eq!(peer_of("not-an-ip"), None);
        // .255 cannot have a /30 peer above it; refuse rather than wrap.
        assert_eq!(peer_of("10.0.0.255"), None);
    }
}
