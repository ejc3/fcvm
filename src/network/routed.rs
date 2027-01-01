use anyhow::{Context, Result};
use tracing::{debug, info, warn};

use super::names;
use super::namespace;
use super::rtnl;
use super::tcp_proxy;
use super::types::generate_mac;
use super::veth;
use super::{NetworkConfig, NetworkManager, PortMapping, Protocol};

/// Guest network addressing (same as pasta/bridged for Firecracker compatibility)
const GUEST_IP: &str = "10.0.2.100";
const GUEST_GATEWAY: &str = "10.0.2.1";
/// The namespace bridge's IPv6 address and the guest's IPv6 default gateway.
/// The bridge's MAC is `NAMESPACE_MAC`, and a restored guest pins its
/// neighbour entry for this address to it (fc-agent's `ROUTED_GATEWAY_IPV6`,
/// kept equal by `routed_gateway_matches_the_guests_pinned_neighbour`).
const ROUTED_GATEWAY_IPV6: &str = "fd00::1";

/// Host loopback alias for `--forward-localhost`. fc-agent's guest-side relay
/// connects to this address (pasta maps it to host loopback in rootless mode).
/// In routed mode nothing owns it by default, so setup assigns it to the bridge
/// and listens there, relaying to the host's loopback (127.0.0.1, or ::1 when
/// nothing accepts on 127.0.0.1).
const HOST_LOOPBACK_ALIAS: &str = "10.0.2.2";

/// Bridge device name
const BRIDGE_DEVICE: &str = "br0";

/// The host's IPv6 forwarding switch, which routed mode requires (see
/// `RoutedNetwork::require_ipv6_forwarding`).
const ALL_IPV6_FORWARDING: &str = "/proc/sys/net/ipv6/conf/all/forwarding";

/// Where routed VMs hold their IPv6 addresses ([`AddressLease`]). Under /run, so the
/// scope matches the host route table the addresses are routed in: one per kernel,
/// shared by every fcvm data directory on it, and empty after a reboot.
const ADDRESS_LEASE_DIR: &str = "/run/fcvm/routed-ipv6";

/// One routed VM's hold on its IPv6 address, for as long as the VM lives.
///
/// A host /128 route says an address is in use only once a VM's setup has reached the
/// step that adds it, so two VMs that start together could both find no route and
/// both take the address. The lease closes that window: it is an exclusive `flock` on
/// `<ADDRESS_LEASE_DIR>/<address>.lock`, taken before the address is used and held
/// until the VM's network is torn down. The kernel releases it when the process
/// exits, SIGKILL included, so a VM that died frees its address without cleanup.
pub(crate) struct AddressLease {
    path: std::path::PathBuf,
    _lock: nix::fcntl::Flock<std::fs::File>,
}

impl Drop for AddressLease {
    fn drop(&mut self) {
        // Unlinked while still held (the lock is dropped after this body): a contender
        // that opened the old file finds it unlinked once it gets the lock and opens
        // the path again (`lease_address`), so the file never outlives the lease.
        if let Err(error) = crate::state::manager::remove_if_exists(&self.path) {
            warn!(path = %self.path.display(), %error, "removing an IPv6 address lease");
        }
    }
}

/// The process holding an address lease, as its holder wrote it into the lease file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LeaseHolder {
    pub pid: u32,
    pub vm_id: String,
}

/// What `lease_address` found.
pub(crate) enum LeaseAttempt {
    Leased(AddressLease),
    /// Another live process holds the address. `holder` is None only in the moment
    /// between its lock and its write of who it is.
    Held {
        holder: Option<LeaseHolder>,
    },
}

/// Take the lease on `address` in `dir` for VM `vm_id` of this process, or report who
/// holds it.
///
/// The holder writes `<pid> <vm_id>` into the lease file, so a refused VM can name it
/// even before the holder has recorded its address anywhere else. The file is therefore
/// opened without truncation: a contender opening it must not erase what the holder
/// wrote.
///
/// The lease files of killed holders are swept when a sweep is due
/// (`crate::sweep::ROUTED_LEASES`), not by every lease: the sweep lists the directory and
/// tries every file's lock, and run by every start under the table's exclusive lock it made
/// routed starts take turns for longer the more routed VMs ran (#2202).
pub(crate) fn lease_address(
    dir: &std::path::Path,
    address: std::net::Ipv6Addr,
    vm_id: &str,
) -> Result<LeaseAttempt> {
    lease_address_sweeping(dir, address, vm_id, crate::sweep::ROUTED_LEASES.interval())
}

/// [`lease_address`] with the lease sweep's interval given.
fn lease_address_sweeping(
    dir: &std::path::Path,
    address: std::net::Ipv6Addr,
    vm_id: &str,
    sweep_every: std::time::Duration,
) -> Result<LeaseAttempt> {
    use nix::fcntl::{Flock, FlockArg};
    use std::io::{Read, Seek, Write};
    use std::os::unix::fs::MetadataExt;

    crate::paths::ensure_dir(dir).with_context(|| {
        format!(
            "creating the IPv6 address lease directory {}",
            dir.display()
        )
    })?;
    // Ipv6Addr's Display is the canonical (RFC 5952) form, so every spelling of one
    // address names one file.
    let path = dir.join(format!("{address}.lock"));
    sweep_abandoned_leases_if_due(dir, &path, sweep_every);
    // The lease table (`crate::sweep::table`): held shared until this attempt has locked
    // its file or found it held, so leases do not wait for each other. A sweep locks lease
    // files only while it holds the table exclusively, so it never locks a file a VM has
    // opened and not yet locked, and that VM never mistakes the sweep for a holder.
    let _table = crate::sweep::table::shared(dir)
        .with_context(|| format!("locking the IPv6 address lease directory {}", dir.display()))?;
    // A retry needs a holder that unlinked the file between this open and this lock,
    // which takes a release and a new lease each time.
    for _ in 0..100 {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("opening the lease of IPv6 address {address}"))?;
        match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
            Ok(lock) => {
                let held = lock
                    .metadata()
                    .context("reading the lease file's identity")?;
                let current = match std::fs::metadata(&path) {
                    Ok(current) => Some(current),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => return Err(error).context("reading the lease path"),
                };
                if !current.is_some_and(|c| c.dev() == held.dev() && c.ino() == held.ino()) {
                    // The previous holder unlinked this file after we opened it.
                    continue;
                }
                let mut file: &std::fs::File = &lock;
                file.set_len(0)
                    .and_then(|()| file.rewind())
                    .and_then(|()| writeln!(file, "{} {}", std::process::id(), vm_id))
                    .with_context(|| format!("recording the holder of IPv6 address {address}"))?;
                return Ok(LeaseAttempt::Leased(AddressLease { path, _lock: lock }));
            }
            Err((mut file, nix::errno::Errno::EWOULDBLOCK)) => {
                let mut written = String::new();
                file.read_to_string(&mut written)
                    .with_context(|| format!("reading the holder of IPv6 address {address}"))?;
                let mut fields = written.split_whitespace();
                let holder = match (fields.next().map(str::parse), fields.next()) {
                    (Some(Ok(pid)), Some(vm_id)) => Some(LeaseHolder {
                        pid,
                        vm_id: vm_id.to_string(),
                    }),
                    _ => None,
                };
                return Ok(LeaseAttempt::Held { holder });
            }
            Err((_, error)) => {
                return Err(error).with_context(|| format!("leasing IPv6 address {address}"))
            }
        }
    }
    anyhow::bail!("the lease of IPv6 address {address} kept being replaced while taking it")
}

/// Sweep `dir` for the lease files of killed holders when a sweep is due: at most once
/// per `every`, by the lease that has the turn (`crate::sweep`). The stamp and the lock of
/// the sweep are in `dir` itself, which is on tmpfs, so a reboot clears them with the
/// leases. A stamp that cannot be read or written means no sweep from this lease, not a
/// sweep in every lease.
fn sweep_abandoned_leases_if_due(
    dir: &std::path::Path,
    keep: &std::path::Path,
    every: std::time::Duration,
) {
    use crate::sweep::TableSweep;
    let swept = crate::sweep::open_dir(dir).and_then(|table| {
        crate::sweep::sweep_table(
            &crate::sweep::Place::new(&table, dir),
            every,
            dir,
            crate::sweep::TABLE_WAIT,
            || lease_files(dir, keep),
            |files| remove_abandoned_leases(&files),
        )
    });
    match swept {
        Ok(TableSweep::Swept(_) | TableSweep::NotDue | TableSweep::NothingFound) => {}
        Ok(TableSweep::TableBusy) => {
            debug!(dir = %dir.display(), "the IPv6 address lease directory stayed locked; the next sweep removes abandoned leases")
        }
        Err(error) => {
            debug!(dir = %dir.display(), error = %format!("{error:#}"), "no sweep of IPv6 address leases from this lease")
        }
    }
}

/// The lease files in `dir`, except `keep`: what a sweep may find abandoned. Reads only.
/// Whether a file's holder is gone is known only by trying its lock, which
/// [`remove_abandoned_leases`] does under the table's lock.
fn lease_files(dir: &std::path::Path, keep: &std::path::Path) -> Vec<std::path::PathBuf> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            warn!(dir = %dir.display(), %error, "listing IPv6 address leases");
            return Vec::new();
        }
    };
    let mut files = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => {
                let path = entry.path();
                if path != keep && path.extension().is_some_and(|ext| ext == "lock") {
                    files.push(path);
                }
            }
            Err(error) => {
                warn!(dir = %dir.display(), %error, "listing IPv6 address leases");
                break;
            }
        }
    }
    files
}

/// Remove those of the lease files `files` that no process holds.
///
/// A holder that is SIGKILLed releases its lock but leaves its file, and derived
/// addresses differ on every launch, so nothing else would remove it before a reboot
/// (#1147). Each file is removed the way a holder removes its own (`AddressLease`'s
/// Drop): under an exclusive lock, and only while the path still names the locked inode.
/// A file another process holds refuses the lock and is kept. The caller holds the lease
/// table exclusively (`crate::sweep::sweep_table`), so no other process is between its
/// open and its lock of a lease file, where the sweep's lock would make it report the
/// address held.
///
/// Every error here is logged and skipped: a leftover file costs an inode, never a lease.
fn remove_abandoned_leases(files: &[std::path::PathBuf]) {
    use nix::fcntl::{Flock, FlockArg};
    use std::os::unix::fs::MetadataExt;

    for path in files {
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            // Its holder released it, or another sweep removed it.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                debug!(path = %path.display(), %error, "opening an IPv6 address lease");
                continue;
            }
        };
        let lock = match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
            Ok(lock) => lock,
            // Held: a live VM's lease.
            Err((_, nix::errno::Errno::EWOULDBLOCK)) => continue,
            Err((_, error)) => {
                debug!(path = %path.display(), %error, "locking an IPv6 address lease");
                continue;
            }
        };
        let names_the_locked_file = match (lock.metadata(), std::fs::metadata(path)) {
            (Ok(held), Ok(current)) => held.dev() == current.dev() && held.ino() == current.ino(),
            _ => false,
        };
        if !names_the_locked_file {
            // Removed and created again since the open: the new file is not this one.
            continue;
        }
        match crate::state::manager::remove_if_exists(path) {
            Ok(()) => debug!(path = %path.display(), "removed an abandoned IPv6 address lease"),
            Err(error) => {
                warn!(path = %path.display(), %error, "removing an abandoned IPv6 address lease")
            }
        }
        drop(lock);
    }
}

/// Remove the proxy NDP entry and, with `masquerade`, the MASQUERADE rule a routed VM that
/// exited without teardown left for `address` (`crate::reclaim`). Both are keyed by the
/// address alone, so they are touched only while this holds the address's lease: a VM
/// that holds it now owns the entry and the rule.
pub(crate) async fn release_address(
    address: std::net::Ipv6Addr,
    iface: &str,
    masquerade: bool,
) -> crate::reclaim::Undo {
    release_address_in(
        std::path::Path::new(ADDRESS_LEASE_DIR),
        address,
        iface,
        masquerade,
    )
    .await
}

/// [`release_address`] with the leases in `lease_dir`.
async fn release_address_in(
    lease_dir: &std::path::Path,
    address: std::net::Ipv6Addr,
    iface: &str,
    masquerade: bool,
) -> crate::reclaim::Undo {
    use crate::reclaim::Undo;
    let lease = match lease_address(lease_dir, address, "reclaim") {
        Ok(LeaseAttempt::Leased(lease)) => lease,
        // Another VM holds the address now, or holds it while it checks for leftovers
        // like these; either way not now.
        Ok(LeaseAttempt::Held { .. }) => {
            return Undo::InUse(format!("the lease of {address} is held"))
        }
        Err(error) => return Undo::Kept(format!("{error:#}")),
    };
    let removed = remove_address_objects(address, iface, masquerade).await;
    drop(lease);
    removed
}

/// Remove `address`'s proxy NDP entry and, with `masquerade`, its MASQUERADE rule. The
/// caller holds the address's lease. Either one already gone is not a failure.
async fn remove_address_objects(
    address: std::net::Ipv6Addr,
    iface: &str,
    masquerade: bool,
) -> crate::reclaim::Undo {
    use crate::reclaim::Undo;
    let source = format!("{address}/128");
    if masquerade {
        let rule = [
            "-t",
            "nat",
            "-D",
            "POSTROUTING",
            "-o",
            iface,
            "-s",
            &source,
            "-j",
            "MASQUERADE",
        ];
        match crate::utils::helper_command("ip6tables")
            .args(rule)
            .output()
            .await
        {
            Ok(output) if output.status.success() => {}
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                if !stderr.contains("Bad rule") && !stderr.contains("does a matching rule exist") {
                    return Undo::Kept(stderr.trim().to_string());
                }
            }
            Err(error) => return Undo::Kept(error.to_string()),
        }
    }
    let removed = super::rtnl::link_index(iface)
        .and_then(|index| super::rtnl::Rtnl::open()?.del_proxy_neighbour6(index, address));
    match removed {
        // the entry is gone already
        Err(error) if error.raw_os_error() != Some(libc::ENOENT) => Undo::Kept(error.to_string()),
        _ => Undo::Done,
    }
}

/// Refuse `--ipv6-address` for a VM that does not use routed networking: only routed
/// gives a VM an address of its own on the host's network. `network` is the VM's mode,
/// the run's `--network` or, for a restore, the one its snapshot was created with.
pub fn require_routed_for_address(
    network: crate::firecracker::FcNetworkMode,
    address: Option<std::net::Ipv6Addr>,
) -> Result<()> {
    use crate::firecracker::FcNetworkMode;
    let mode = match network {
        FcNetworkMode::Routed => return Ok(()),
        FcNetworkMode::Bridged => "bridged",
        FcNetworkMode::Rootless => "rootless",
    };
    match address {
        None => Ok(()),
        Some(address) => anyhow::bail!(
            "--ipv6-address {address} is only valid with routed networking, and this VM \
             uses {mode} networking (--network routed, or a snapshot created with it)"
        ),
    }
}

/// Check an address given with `--ipv6-address` against the prefix in use: it must lie
/// inside the prefix and must not be its address 0 (the subnet-router anycast address)
/// or 1 (the host's side of the prefix), the two a derived address never takes either.
fn check_requested_address(
    network: u128,
    len: u8,
    address: std::net::Ipv6Addr,
    prefix_source: &str,
) -> Result<()> {
    let host_mask = u128::MAX >> len;
    let bits = u128::from(address);
    let prefix = format!("{}/{}", std::net::Ipv6Addr::from(network), len);
    if bits & !host_mask != network {
        anyhow::bail!(
            "--ipv6-address {address} is outside {prefix}, the prefix in use ({prefix_source})"
        );
    }
    if bits & host_mask <= 1 {
        anyhow::bail!(
            "--ipv6-address {address} is reserved in {prefix} ({prefix_source}): suffix 0 is \
             the subnet-router anycast address and suffix 1 is the host's side of the prefix"
        );
    }
    Ok(())
}

/// The host's /128 route for `address` in any routing table, or None when there is
/// none. Every table, not only main: an address the host itself holds has its /128 only
/// in table `local`.
async fn host_route_for(address: &str) -> Result<Option<String>> {
    let output = tokio::process::Command::new("ip")
        .args(HOST_ROUTE_QUERY)
        .arg(format!("{address}/128"))
        .output()
        .await
        .context("running `ip -6 route show`")?;
    anyhow::ensure!(
        output.status.success(),
        "`ip -6 route show table all {address}/128` failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let route = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok((!route.is_empty()).then_some(route))
}

/// `ip` arguments that list the routes for one exact prefix, appended, in every table.
const HOST_ROUTE_QUERY: [&str; 5] = ["-6", "route", "show", "table", "all"];

/// The VM holding `address`, for the error that refuses it to another: by the state this
/// data directory records for the lease holder (its first state, with its name, is
/// written before its network is set up), else by the pid and VM id the holder wrote
/// into the lease.
async fn describe_address_holder(holder: Option<LeaseHolder>) -> String {
    let Some(holder) = holder else {
        return "another live fcvm process, which has not yet recorded who it is".to_string();
    };
    let manager = crate::state::StateManager::new(crate::paths::state_dir());
    let state = manager.load_state(&holder.vm_id).await.ok();
    match state {
        Some(vm) if vm.pid == Some(holder.pid) && crate::state::owner_is_live(&vm) => format!(
            "live VM '{}' (pid {})",
            vm.name.as_deref().unwrap_or(&vm.vm_id),
            holder.pid
        ),
        _ => format!(
            "fcvm pid {} (VM {}, recorded in another data directory)",
            holder.pid, holder.vm_id
        ),
    }
}

/// How the name of the host's end of every routed VM's link starts, and of nothing else's: bridged
/// networking's are `veth0-` and `veth1-`. The fleet's agent knows its VMs' traffic by it.
pub const HOST_LINK_PREFIX: &str = "veth-";

/// Routed networking using veth + IPv6 routing
///
/// Unlike pasta mode (which proxies all outbound traffic through userspace L4),
/// routed mode connects the VM's network namespace to the host via a veth pair.
/// Outbound IPv6 traffic goes through the kernel's routing stack at line rate.
///
/// Requires sudo (creates veth pairs and modifies host routing table).
///
/// Architecture:
/// ```text
/// Host namespace                     Namespace (ip netns)
///
/// eth0 (/64 subnet)
///   |
/// veth-host ←───veth pair────→ veth-ns
///   (proxy NDP)                    |
///                              br0 (10.0.2.1/24)
///                                  |
///                              tap-vm → Firecracker VM (10.0.2.100)
/// ```
pub struct RoutedNetwork {
    vm_id: String,
    tap_device: String,
    port_mappings: Vec<PortMapping>,
    loopback_ip: Option<String>,
    /// Explicit routable prefix (CIDR or bare 4-group /64 shorthand).
    /// Skips auto-detect and MASQUERADE.
    ipv6_prefix: Option<String>,
    /// The VM's address (--ipv6-address), instead of one derived from `vm_id`.
    ipv6_address: Option<std::net::Ipv6Addr>,
    /// Guest localhost ports forwarded to the host's loopback (--forward-localhost).
    forward_localhost: Vec<u16>,
    /// The most connections one source may hold on the published ports
    /// (--publish-limit-per-source).
    publish_limit_per_source: Option<usize>,
    /// The IPv6 resolver the launch's resolv.conf snapshot selected, threaded
    /// in by the caller. None means the snapshot named no IPv6 server.
    ipv6_dns: Option<String>,
    /// A clone restoring into this network. Its guest already holds the
    /// resolver it booted with, so `setup` reports the one it was given and
    /// never probes for another.
    restore_mode: bool,

    // Network state (populated during setup)
    namespace_id: Option<String>,
    host_veth: Option<String>,
    /// Cleanup leaves the veth to the kernel ([`NetworkManager::leave_link_to_kernel`]).
    link_goes_with_namespace: bool,
    /// Cleanup left the veth ([`NetworkManager::delete_left_link`]).
    link_left: bool,
    vm_ipv6: Option<String>,
    /// Held from the moment `vm_ipv6` is chosen until `cleanup` has removed everything
    /// that names it.
    address_lease: Option<AddressLease>,
    default_iface: Option<String>,
    /// Listeners a VM torn down in this process handed over (`with_port_listeners`);
    /// `setup` listens on them instead of binding their addresses again.
    handed_listeners: tcp_proxy::PortListeners,
    /// The published ports' host listeners, bound first in `setup` and closed by
    /// `cleanup`, unless `take_port_listeners` took them.
    port_listeners: tcp_proxy::PortListeners,
    proxy_handles: Vec<tcp_proxy::Relay>,
}

/// The relays a routed VM needs for the host's proxies and the URL it gets for each
/// scheme: every proxy is relayed, loopback or not, because the host's connect() hooks
/// that add proxy auth see the relay's connection and not the guest's. The HTTP and
/// HTTPS proxies get a relay each on its own port, or share one when they are the same
/// proxy (#1464).
fn routed_proxy_relays(http: Option<&str>, https: Option<&str>) -> tcp_proxy::SchemeProxies {
    tcp_proxy::plan_scheme_proxies(http, https, GUEST_GATEWAY, |_| true)
}

impl RoutedNetwork {
    async fn delete_veth(&self) {
        if let Some(ref host_veth) = self.host_veth {
            if let Err(e) = veth::delete_veth_pair(host_veth).await {
                warn!(error = %e, host_veth = %host_veth, "veth pair cleanup failed");
            }
        }
    }

    /// Remove the host's route to the VM through its veth. Either one gone already is not a
    /// failure.
    fn remove_host_route(&self) -> Result<()> {
        let (Some(address), Some(host_veth)) = (&self.vm_ipv6, &self.host_veth) else {
            return Ok(());
        };
        let address = address.parse().context("parsing the VM's address")?;
        let removed = super::rtnl::link_index(host_veth)
            .and_then(|index| super::rtnl::Rtnl::open()?.del_device_route6(address, index));
        match removed {
            Err(e) if !matches!(e.raw_os_error(), Some(libc::ESRCH | libc::ENODEV)) => {
                Err(e).context("deleting the route")
            }
            _ => Ok(()),
        }
    }

    /// `tap_device` is the caller's derivation of the TAP name. `setup()`
    /// replaces it with the name from the reservation it makes, for the same
    /// reason as `BridgedNetwork::new`.
    pub fn new(vm_id: String, tap_device: String, port_mappings: Vec<PortMapping>) -> Self {
        Self {
            vm_id,
            tap_device,
            port_mappings,
            loopback_ip: None,
            ipv6_prefix: None,
            ipv6_address: None,
            forward_localhost: Vec::new(),
            publish_limit_per_source: None,
            ipv6_dns: None,
            restore_mode: false,
            namespace_id: None,
            host_veth: None,
            link_goes_with_namespace: false,
            link_left: false,
            vm_ipv6: None,
            address_lease: None,
            default_iface: None,
            handed_listeners: tcp_proxy::PortListeners::default(),
            port_listeners: tcp_proxy::PortListeners::default(),
            proxy_handles: Vec::new(),
        }
    }

    pub fn with_ipv6_prefix(mut self, prefix: String) -> Self {
        self.ipv6_prefix = Some(prefix);
        self
    }

    /// Give the VM this address (--ipv6-address) instead of deriving one from its id.
    /// `setup` refuses it when it is outside the prefix in use, reserved, or held by
    /// another live VM.
    pub fn with_ipv6_address(mut self, address: Option<std::net::Ipv6Addr>) -> Self {
        self.ipv6_address = address;
        self
    }

    /// The IPv6 resolver chosen from the launch's single resolv.conf snapshot.
    ///
    /// The same snapshot the snapshot key and the guest's search domains come
    /// from (GuestBootInputs). Reading the host again here would let the guest
    /// get one resolver while its search list and its key describe another.
    pub fn with_ipv6_dns(mut self, server: Option<String>) -> Self {
        self.ipv6_dns = server;
        self
    }

    /// Set guest localhost ports to forward to the host's loopback (--forward-localhost).
    ///
    /// fc-agent relays guest 127.0.0.1:<port> to 10.0.2.2:<port>; setup() makes the
    /// namespace own 10.0.2.2 and relays each connection to the host's loopback.
    pub fn with_forward_localhost(mut self, ports: Vec<u16>) -> Self {
        self.forward_localhost = ports;
        self
    }

    /// Listen on these, the host listeners a VM torn down in this process published
    /// (`NetworkManager::take_port_listeners`), for the mappings bound to their
    /// addresses. `setup` closes the others.
    pub fn with_port_listeners(mut self, listeners: tcp_proxy::PortListeners) -> Self {
        self.handed_listeners = listeners;
        self
    }

    /// Refuse a published port's client whose source already holds `limit` connections
    /// on the VM's published ports (`tcp_proxy::SourceCap`).
    pub fn with_publish_limit_per_source(mut self, limit: Option<usize>) -> Self {
        self.publish_limit_per_source = limit;
        self
    }

    /// A clone restores into this network: `setup` reports the resolver it was
    /// given, which is the one the snapshot recorded, and never probes.
    pub fn with_restore_mode(mut self) -> Self {
        self.restore_mode = true;
        self
    }

    /// What `setup` reports as the guest's IPv6 resolver without probing.
    #[cfg(test)]
    pub(crate) fn ipv6_dns(&self) -> Option<&str> {
        self.ipv6_dns.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn ipv6_prefix(&self) -> Option<&str> {
        self.ipv6_prefix.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn ipv6_address(&self) -> Option<std::net::Ipv6Addr> {
        self.ipv6_address
    }

    #[cfg(test)]
    pub(crate) fn forward_localhost(&self) -> &[u16] {
        &self.forward_localhost
    }

    #[cfg(test)]
    pub(crate) fn is_restore(&self) -> bool {
        self.restore_mode
    }

    /// Parse `--ipv6-prefix` into (network bits, prefix length).
    ///
    /// Two forms. Standard CIDR covers delegated subnets of any size
    /// ("2803:6086:9892:947b:1feb:1cca:2:0/112", "2600:1f1c:494:201::/64"):
    /// hosts whose fabric routes them a subnet longer than /64 (a /112 service
    /// subnet is common on shared dev machines) could not be expressed by the
    /// /64-only form at all. The bare 4-group form ("2600:1f1c:494:201") stays
    /// as documented shorthand for that /64.
    ///
    /// The length is capped at /120 so at least 8 host bits remain for VM
    /// addressing, and set host bits below the prefix are an error rather
    /// than silently masked: a typo like 2600::1/64 means the caller was
    /// confused about which part is the subnet.
    fn parse_ipv6_prefix(prefix: &str) -> Result<(u128, u8)> {
        if let Some((addr_part, len_part)) = prefix.split_once('/') {
            let len: u8 = len_part.parse().map_err(|_| {
                anyhow::anyhow!(
                    "invalid --ipv6-prefix '{}': '{}' is not a prefix length",
                    prefix,
                    len_part
                )
            })?;
            if !(1..=120).contains(&len) {
                anyhow::bail!(
                    "invalid --ipv6-prefix '{}': length /{} out of range (1-120; \
                     at least 8 host bits are needed for VM addresses)",
                    prefix,
                    len
                );
            }
            let addr: std::net::Ipv6Addr = addr_part.parse().map_err(|_| {
                anyhow::anyhow!(
                    "invalid --ipv6-prefix '{}': '{}' is not an IPv6 address",
                    prefix,
                    addr_part
                )
            })?;
            let bits = u128::from(addr);
            let host_mask = u128::MAX >> len;
            if bits & host_mask != 0 {
                anyhow::bail!(
                    "invalid --ipv6-prefix '{}': host bits set below /{} \
                     (the network part must end in zeros)",
                    prefix,
                    len
                );
            }
            return Ok((bits, len));
        }

        // Bare 4-group shorthand for a /64 (e.g. "2600:1f1c:494:201").
        let groups: Vec<&str> = prefix.split(':').collect();
        if groups.len() != 4 {
            anyhow::bail!(
                "invalid --ipv6-prefix '{}': expected 4 colon-separated hex groups \
                 (e.g. 2600:1f1c:494:201) or CIDR notation (e.g. \
                 2803:6086:9892:947b:1feb:1cca:2:0/112)",
                prefix
            );
        }
        for group in &groups {
            if group.is_empty() || group.len() > 4 {
                anyhow::bail!(
                    "invalid --ipv6-prefix '{}': each group must be 1-4 hex digits",
                    prefix
                );
            }
            if u16::from_str_radix(group, 16).is_err() {
                anyhow::bail!(
                    "invalid --ipv6-prefix '{}': '{}' is not valid hex",
                    prefix,
                    group
                );
            }
        }
        let addr: std::net::Ipv6Addr = format!("{}::", prefix)
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid --ipv6-prefix '{}'", prefix))?;
        Ok((u128::from(addr), 64))
    }

    /// Get the network namespace ID (for setting Firecracker's namespace).
    pub fn namespace_id(&self) -> Option<&str> {
        self.namespace_id.as_deref()
    }

    /// Set a unique loopback IP for port forwarding (127.x.y.z)
    ///
    /// Allocated by StateManager::allocate_loopback_ip(), whose host-wide lease keeps two
    /// concurrently starting VMs from getting the same address.
    pub fn with_loopback_ip(mut self, loopback_ip: String) -> Self {
        self.loopback_ip = Some(loopback_ip);
        self
    }

    /// Whether a port forward listens on this VM's loopback address: a mapping that
    /// names no host address does. The caller allocates the address only then and
    /// `setup` reports it only then, so `loopback_ip` in the VM's state is always an
    /// address a published port answers on.
    pub fn needs_loopback_ip(&self) -> bool {
        Self::mappings_need_loopback_ip(&self.port_mappings)
    }

    /// [`Self::needs_loopback_ip`] for the mappings a routed VM will be made with, for a
    /// start that leases the address before it has made its network.
    pub fn mappings_need_loopback_ip(port_mappings: &[PortMapping]) -> bool {
        port_mappings.iter().any(|m| m.host_ip.is_none())
    }

    /// Validate that the host meets requirements for routed networking.
    ///
    /// Call this early (before VM setup) to give clear error messages.
    /// When `--ipv6-prefix` was set (via `with_ipv6_prefix`), auto-detect and
    /// ip6tables checks are skipped.
    pub fn preflight_check(&self) -> Result<()> {
        // Must be root
        if !nix::unistd::getuid().is_root() {
            anyhow::bail!(
                "routed networking requires root (creates network namespaces and veth pairs). \
                 Run with sudo or use --network rootless instead."
            );
        }

        // Routed-mode port forwarding is a TCP relay (tcp_proxy::start_port_forwards),
        // so UDP mappings would be silently set up as useless TCP listeners.
        if self.port_mappings.iter().any(|m| m.proto == Protocol::Udp) {
            anyhow::bail!(
                "routed networking does not support UDP port mappings (--publish .../udp); \
                 use bridged or rootless networking for UDP"
            );
        }

        Self::require_ipv6_forwarding(std::path::Path::new(ALL_IPV6_FORWARDING))?;

        if let Some(ref prefix) = self.ipv6_prefix {
            Self::parse_ipv6_prefix(prefix)?;
            return Ok(()); // Explicit prefix — no auto-detect or ip6tables needed
        }

        // Must have global IPv6
        if Self::detect_host_ipv6().is_none() {
            anyhow::bail!(
                "routed networking requires a host with a global IPv6 address.\n\
                 The host needs a non-deprecated /64 (or a /128 with a /64 on-link route).\n\
                 Use --ipv6-prefix to specify a routable /64 prefix explicitly.\n\
                 Check with: ip -6 addr show scope global"
            );
        }

        // ip6tables must be available (for MASQUERADE)
        let ip6tables = std::process::Command::new("ip6tables")
            .args(["--version"])
            .output();
        if ip6tables.is_err() || !ip6tables.unwrap().status.success() {
            anyhow::bail!(
                "routed networking requires ip6tables for IPv6 MASQUERADE.\n\
                 Use --ipv6-prefix to specify a routable prefix (skips MASQUERADE).\n\
                 Install with: apt-get install iptables"
            );
        }

        Ok(())
    }

    /// Refuse a host whose kernel does not forward IPv6. Every packet between a routed
    /// VM and the outside is forwarded by the host (veth to uplink and back), and the
    /// kernel forwards IPv6 only with `net.ipv6.conf.all.forwarding=1`: the per-device
    /// switch fcvm sets on its veth does not do it. Without it the guest holds its
    /// address and reaches nothing, with no error anywhere.
    fn require_ipv6_forwarding(path: &std::path::Path) -> Result<()> {
        let value =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        if value.trim() != "1" {
            anyhow::bail!(
                "routed networking needs the host to forward IPv6, and {} is {}.\n\
                 Set net.ipv6.conf.all.forwarding=1 (in /etc/sysctl.d/ to keep it), and \
                 accept_ra=2 on the uplink if its default route comes from router \
                 advertisements the kernel processes.",
                path.display(),
                value.trim()
            );
        }
        Ok(())
    }

    /// Get the unique per-clone vm_ipv6 address.
    pub fn vm_ipv6(&self) -> Option<&str> {
        self.vm_ipv6.as_deref()
    }

    /// Detect host's global IPv6 address and /64 subnet for VM addressing.
    /// Returns (host_ip, subnet_prefix) e.g. ("2600:1f1c:494:201::1", "2600:1f1c:494:201")
    ///
    /// Skips deprecated addresses (preferred_lft 0). Supports:
    /// - Direct /64: host has an active address with /64 prefix length
    /// - /128 with on-link /64 route: AWS VPC, service networks
    ///
    /// For hosts where auto-detect fails (e.g. only deprecated /64s), use
    /// --ipv6-prefix to specify the routable prefix explicitly.
    fn detect_host_ipv6() -> Option<(String, String)> {
        let output = std::process::Command::new("ip")
            .args(["-6", "addr", "show", "scope", "global"])
            .output()
            .ok()?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        // First pass: look for /64 addresses (preferred over /128)
        if let Some(result) = Self::parse_host_ipv6(&stdout, false) {
            return Some(result);
        }
        // Second pass: check /128 addresses with on-link /64 routes
        Self::parse_host_ipv6(&stdout, true)
    }

    /// Parse `ip -6 addr show` output to find a usable global IPv6 address.
    /// When `check_onlink` is false, only returns /64 addresses.
    /// When `check_onlink` is true, returns /128 addresses that have on-link /64 routes.
    /// Skips deprecated, link-local, and ULA addresses.
    fn parse_host_ipv6(output: &str, check_onlink: bool) -> Option<(String, String)> {
        for line in output.lines() {
            let line = line.trim();
            if let Some(addr) = line.strip_prefix("inet6 ") {
                if line.contains("deprecated") {
                    continue;
                }
                if let Some(addr_cidr) = addr.split_whitespace().next() {
                    if let Some((addr, prefix_len)) = addr_cidr.split_once('/') {
                        if addr.starts_with("fe80") || addr.starts_with("fd") {
                            continue; // Skip link-local and ULA
                        }
                        if let Ok(ip) = addr.parse::<std::net::Ipv6Addr>() {
                            let segments = ip.segments();
                            let prefix = format!(
                                "{:x}:{:x}:{:x}:{:x}",
                                segments[0], segments[1], segments[2], segments[3]
                            );

                            if !check_onlink && prefix_len == "64" {
                                return Some((addr.to_string(), prefix));
                            }
                            if check_onlink
                                && prefix_len == "128"
                                && Self::has_onlink_64_route(&prefix)
                            {
                                info!(
                                    addr = %addr,
                                    prefix = %prefix,
                                    "using /128 address with /64 on-link route"
                                );
                                return Some((addr.to_string(), prefix));
                            }
                        }
                    }
                }
            }
        }
        None
    }

    /// Check if the kernel has a /64 on-link route for the given prefix.
    /// AWS VPC configures this via Router Advertisements.
    fn has_onlink_64_route(prefix: &str) -> bool {
        let route_prefix = format!("{prefix}::/64");
        let output = std::process::Command::new("ip")
            .args(["-6", "route", "show", &route_prefix])
            .output();
        match output {
            Ok(out) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                !stdout.trim().is_empty()
            }
            Err(_) => false,
        }
    }

    /// Generate a deterministic IPv6 for the VM inside the delegated subnet.
    ///
    /// The vm_id hash fills the host bits below `len`. Suffixes 0 and 1 are
    /// bumped to 2: 0 is the subnet-router anycast address and 1 is the host
    /// side of the prefix.
    fn generate_vm_ipv6(network: u128, len: u8, vm_id: &str) -> String {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let mut hasher = DefaultHasher::new();
        vm_id.hash(&mut hasher);
        let hash = hasher.finish();

        let host_mask = u128::MAX >> len;
        let mut suffix = (hash as u128) & host_mask;
        if suffix <= 1 {
            suffix = 2;
        }
        std::net::Ipv6Addr::from(network | suffix).to_string()
    }
}

#[async_trait::async_trait]
impl NetworkManager for RoutedNetwork {
    async fn setup(&mut self) -> Result<NetworkConfig> {
        // 0. Bind the published ports' host listeners before anything is created, so a
        //    host address in use fails the run with nothing to undo (#1025). A mapping
        //    listens on the host address its HOSTIP names, or on this VM's loopback IP
        //    when it names none (allocated by StateManager with lock-based
        //    coordination). The listeners are plain values until step 14 starts their
        //    relays.
        let loopback_ip = self
            .loopback_ip
            .clone()
            .unwrap_or_else(|| "127.0.0.2".to_string());
        self.port_listeners = tcp_proxy::bind_port_forwards(
            &loopback_ip,
            &self.port_mappings,
            std::mem::take(&mut self.handed_listeners),
        )
        .context("binding the published ports' host listeners")?;

        // Resolve the IPv6 subnet: explicit --ipv6-prefix or auto-detect a /64
        // from host interfaces.
        let (host_ipv6, network, prefix_len) = if let Some(ref prefix) = self.ipv6_prefix {
            let (network, len) = Self::parse_ipv6_prefix(prefix)?;
            let host_addr = std::net::Ipv6Addr::from(network | 1).to_string();
            info!(prefix = %prefix, "using explicit --ipv6-prefix (routable, no MASQUERADE)");
            (host_addr, network, len)
        } else {
            let (host_addr, prefix) = Self::detect_host_ipv6().context(
                "routed mode requires a global IPv6 /64 subnet. \
                          Use --ipv6-prefix to specify one explicitly.",
            )?;
            let (network, len) = Self::parse_ipv6_prefix(&prefix)
                .context("auto-detected host prefix failed to parse")?;
            (host_addr, network, len)
        };

        // Choose the VM's address and lease it before anything names it. The lease
        // decides between fcvm VMs that start together; a /128 route on an address
        // nobody leases is something else's (a VM that exited without cleanup, or
        // another program), and is never taken over.
        let lease_dir = std::path::Path::new(ADDRESS_LEASE_DIR);
        let (vm_ipv6, lease) = if let Some(address) = self.ipv6_address {
            let source = if self.ipv6_prefix.is_some() {
                "--ipv6-prefix or FCVM_IPV6_PREFIX"
            } else {
                "the host's detected /64"
            };
            check_requested_address(network, prefix_len, address, source)?;
            let lease = match lease_address(lease_dir, address, &self.vm_id)? {
                LeaseAttempt::Leased(lease) => lease,
                LeaseAttempt::Held { holder } => anyhow::bail!(
                    "--ipv6-address {address} is held by {}; a routed VM's address is \
                     unique among live VMs",
                    describe_address_holder(holder).await
                ),
            };
            let candidate = address.to_string();
            if let Some(route) = host_route_for(&candidate).await? {
                anyhow::bail!(
                    "--ipv6-address {address} already has a host route ({route}) that no \
                     live fcvm VM holds: the host's own address, a route left by a VM that \
                     exited without cleanup, or another program's. Choose another address, \
                     or remove a stale route (ip -6 route del {address}/128)"
                );
            }
            (candidate, lease)
        } else {
            // A derived address: on a lease or route collision (astronomically
            // unlikely with a 64-bit hash), derive another.
            let mut chosen = None;
            for attempt in 0..10 {
                let seed = if attempt == 0 {
                    self.vm_id.clone()
                } else {
                    format!("{}:{}", self.vm_id, attempt - 1)
                };
                let candidate = Self::generate_vm_ipv6(network, prefix_len, &seed);
                let address: std::net::Ipv6Addr = candidate
                    .parse()
                    .context("parsing a derived VM IPv6 address")?;
                let LeaseAttempt::Leased(lease) = lease_address(lease_dir, address, &self.vm_id)?
                else {
                    warn!(ipv6 = %candidate, attempt, "IPv6 address leased by another VM, trying another");
                    continue;
                };
                if host_route_for(&candidate).await?.is_some() {
                    warn!(ipv6 = %candidate, attempt, "IPv6 route collision detected, trying another");
                    continue;
                }
                chosen = Some((candidate, lease));
                break;
            }
            chosen.context("no free IPv6 address after 10 derived candidates")?
        };
        self.address_lease = Some(lease);
        // Record state as soon as it's known so cleanup() can tear down a
        // partially-completed setup if a later step fails.
        self.vm_ipv6 = Some(vm_ipv6.clone());
        info!(
            host_ipv6 = %host_ipv6,
            vm_ipv6 = %vm_ipv6,
            prefix = %format!("{}/{}", std::net::Ipv6Addr::from(network), prefix_len),
            "IPv6 addresses for routed networking"
        );

        // 1. Reserve the namespace and, with it, the name base for the veth
        //    pair and the TAP. names::reserve creates the namespace, so the
        //    creation itself decides which VM owns the base; the
        //    check-then-create this replaced could hand one name to two VMs,
        //    and bumped the suffix by appending and truncating, which rendered
        //    two attempts as one name for an id ending in digits (#888).
        let vm_names = names::reserve(&self.vm_id, &[HOST_LINK_PREFIX, "vns-"])
            .await
            .context("reserving per-VM network names")?;
        let ns_name = vm_names.namespace.clone();
        self.namespace_id = Some(ns_name.clone());
        // Recorded once the namespace exists, and every name built on its base before
        // the object exists (crate::reclaim).
        crate::reclaim::record(
            &self.vm_id,
            crate::reclaim::Resource::Netns {
                name: ns_name.clone(),
            },
        )?;
        let host_veth = vm_names.link(HOST_LINK_PREFIX);
        let guest_veth = vm_names.link("vns-");
        // The TAP is created inside the reserved namespace, so its name is
        // settled by the reservation, not by the caller's derivation.
        self.tap_device = vm_names.link("tap-");

        info!(
            vm_id = %self.vm_id,
            namespace = %ns_name,
            "setting up routed networking"
        );

        // 1b. Turn Duplicate Address Detection off inside the namespace, before any
        //     interface exists there. Every link in here is a private point-to-point
        //     segment we built ourselves, so there is nothing to detect a duplicate
        //     against — but DAD still costs a random 0..router_solicitation_delay (1s)
        //     kick plus dad_transmits(1) x retrans_time_ms(1000), during which br0's
        //     link-local is `tentative`.
        //
        //     That is not merely cosmetic: the namespace routes guest traffic out via
        //     the host veth's link-local, and to resolve that nexthop it must send a
        //     Neighbor Solicitation sourced from a VALID link-local of its own. While
        //     br0's is tentative there is no such source, so the NS is not sent and the
        //     guest has no egress for 1-2s after restore.
        //
        //     `all` and `default` are both namespace-local here (unlike on the host,
        //     where they are global), so this is scoped entirely to this VM: the kernel
        //     skips DAD only when net.ipv6.conf.all.accept_dad AND the per-device value
        //     are both < 1, and `default` supplies the per-device value for interfaces
        //     created in — or moved into — the namespace after this point.
        namespace::within_namespace(&ns_name, || {
            for conf in ["all", "default"] {
                std::fs::write(format!("/proc/sys/net/ipv6/conf/{conf}/accept_dad"), "0")
                    .with_context(|| format!("writing {conf}/accept_dad"))?;
            }
            Ok(())
        })
        .await
        .context("disabling IPv6 DAD in the VM namespace")?;

        // 2. Create veth pair and move guest side to namespace
        crate::reclaim::record(
            &self.vm_id,
            crate::reclaim::Resource::Link {
                name: host_veth.clone(),
            },
        )?;
        let (host_mac, _) = veth::create_veth_pair(&host_veth, &guest_veth, &ns_name).await?;
        self.host_veth = Some(host_veth.clone());

        // 2b. Stop the kernel from autogenerating the host veth's link-local BEFORE
        //     the link comes up (step 6). `create_veth_pair` leaves both ends down, so
        //     this window is race-free.
        //
        //     Without this, the moment both ends go up the kernel installs the EUI-64
        //     link-local itself, in `tentative` state, and runs Duplicate Address
        //     Detection on it: a random 0..router_solicitation_delay (1s) kick delay
        //     plus dad_transmits(1) x retrans_time_ms(1000) = 1-2s before the address
        //     is usable. A tentative address does not answer Neighbor Solicitations,
        //     so for that whole window the namespace cannot resolve its IPv6
        //     default-route nexthop (this veth's link-local) and the guest has no
        //     egress. Step 8's `nodad` add cannot rescue it either — the address is
        //     already there, so the add fails EEXIST ("address already assigned") and
        //     the NODAD flag never lands. `ip addr replace/change ... nodad` sets the
        //     flag but does NOT cancel the in-flight DAD.
        //
        //     addr_gen_mode=1 (none) means the kernel installs nothing, so step 8's
        //     explicit `nodad` add is the one that takes effect and is instantly valid.
        //
        //     keep_addr_on_down=1 compensates for the self-healing addr_gen_mode=1
        //     gives up: by default the kernel flushes addresses on link-down and,
        //     with autogeneration off, would never regenerate the link-local on
        //     link-up — a veth bounce would leave the nexthop address gone for good.
        //     With it, the manually-installed address survives down/up cycles.
        //
        //     Fresh boots hid this: DAD ran in the shadow of the multi-second guest
        //     boot. Restored clones are ready in ~700ms, so it landed on the critical
        //     path and cost every routed clone ~1s of egress downtime.
        write_host_sysctls(
            "disabling kernel IPv6 address autogeneration on host veth",
            &[
                (&format!("net/ipv6/conf/{}/addr_gen_mode", host_veth), "1"),
                (
                    &format!("net/ipv6/conf/{}/keep_addr_on_down", host_veth),
                    "1",
                ),
            ],
        )
        .await;

        // 3-5. What the namespace holds (NamespaceLinks), in one visit by a thread: the TAP
        //      Firecracker uses, and a bridge with BOTH the TAP and the veth. The bridge does L2
        //      forwarding: VM → TAP → bridge → veth → host. IPv6 for the bridge's own address
        //      (fd00::1) is locally delivered; IPv6 for external destinations traverses the
        //      bridge to the veth peer on the host.
        //
        //      The bridge MAC is pinned before the bridge comes up. The guest holds a
        //      PERMANENT neighbour entry for GUEST_GATEWAY pointing at this exact address
        //      (fc-agent's NAMESPACE_MAC), so a kernel-assigned MAC here would send every
        //      reply to an address nothing owns. Routed mode uses 10.0.2.1 as the guest's
        //      DEFAULT GATEWAY, so that is not a degraded published port -- it is all IPv4
        //      egress.
        //
        //      The gateway IPv6 address takes nodad, so it is usable at once: without it the
        //      address stays "tentative" for ~1-3s and the kernel silently drops all IPv6
        //      packets to it, breaking the VM's default route via fd00::1.
        //
        //      The default IPv6 route goes through bridge → veth → host: the bridge forwards
        //      L2 frames from br0 to the veth, and the host kernel routes what its end
        //      receives. The next hop is the host veth's link-local (reachable by NDP on the
        //      bridge), which step 8 assigns. The veth was created with `host_mac`, so its
        //      link-local is known here and needs no `ip link show`.
        let host_ll: std::net::Ipv6Addr = link_local_from_mac(&host_mac)
            .with_context(|| format!("deriving a link-local from host veth MAC {host_mac}"))?
            .parse()
            .context("parsing the host veth's link-local")?;
        let links = NamespaceLinks {
            tap: self.tap_device.clone(),
            veth: guest_veth.clone(),
            next_hop: host_ll,
        };
        namespace::within_namespace(&ns_name, move || links.make_here())
            .await
            .context("configuring the VM namespace's TAP and bridge")?;

        // 6. Bring up host veth
        let host_veth_index = rtnl::link_index(&host_veth)
            .with_context(|| format!("looking up host veth {host_veth}"))?;
        rtnl::Rtnl::open()
            .and_then(|mut rtnl| rtnl.set_link(host_veth_index, &LINK_UP))
            .context("bringing up host veth")?;
        // 7. Enable IPv6 forwarding on the host veth only (not all.forwarding —
        //    that prevents link-local auto-assignment on future interfaces).
        write_host_sysctls(
            "enabling IPv6 forwarding on host veth",
            &[(&format!("net/ipv6/conf/{}/forwarding", host_veth), "1")],
        )
        .await;

        // Detect default interface early — used for sysctl checks AND proxy NDP below.
        let detected_iface = detect_default_ipv6_interface().await;
        let default_iface = detected_iface.clone().unwrap_or_else(|| "eth0".to_string());
        self.default_iface = Some(default_iface.clone());
        if self.ipv6_prefix.is_some() {
            // The detected uplink only: a rule for a guessed name answers nothing.
            hold_hairpin_rule(lease_dir, network, prefix_len, detected_iface.as_deref()).await;
        }

        // Verify host routing is set up correctly. These sysctls are the user's
        // responsibility (host sysctl configuration), not fcvm's — but warn
        // loudly if they're wrong because IPv6 egress silently fails without them.
        // Forwarding itself is refused in preflight_check.
        if self.ipv6_prefix.is_none() {
            if let Ok(val) = tokio::fs::read_to_string(format!(
                "/proc/sys/net/ipv6/conf/{}/accept_ra",
                default_iface
            ))
            .await
            {
                if val.trim() != "2" {
                    warn!(
                        "net.ipv6.conf.{}.accept_ra={} (need 2) — IPv6 routing may fail after reboot",
                        default_iface,
                        val.trim()
                    );
                }
            }
            let route_check = tokio::process::Command::new("ip")
                .args(["-6", "route", "show", "default"])
                .output()
                .await;
            if let Ok(out) = route_check {
                if !String::from_utf8_lossy(&out.stdout).contains("default via") {
                    warn!("no default IPv6 route — fix host sysctls to fix accept_ra");
                }
            }
        }

        // 8. Assign the host veth's link-local (EUI-64 from MAC) with nodad. This is
        //    the namespace's IPv6 default-route nexthop, so it must be usable — not
        //    `tentative` — the instant the VM starts sending. Step 2b keeps the kernel
        //    from claiming it first; assign_link_local_nodad repairs the address if
        //    anything did claim it anyway (see its doc comment).
        assign_link_local_nodad(&host_veth, host_ll)
            .await
            .with_context(|| {
                format!(
                    "assigning link-local {} to host veth {}",
                    host_ll, host_veth
                )
            })?;
        info!(host_ll = %host_ll, "assigned link-local to host veth");

        // IPv4 stays internal to the namespace (bridge at 10.0.2.1 for health checks).
        // All external traffic uses IPv6 — each clone gets a unique IPv6 address,
        // so return routing works naturally without CONNMARK or ECMP workarounds.

        // 11. On host: route VM's IPv6 back through veth to the namespace (per-VM, no collision)
        let vm_address: std::net::Ipv6Addr =
            vm_ipv6.parse().context("parsing the VM's IPv6 address")?;
        if let Err(error) = rtnl::Rtnl::open()
            .and_then(|mut rtnl| rtnl.replace_device_route6(vm_address, host_veth_index))
        {
            warn!(%error, "adding host return route for VM IPv6 failed");
        }

        // 12. Add proxy NDP so the network fabric routes VM's IPv6 to this host
        // (default_iface already detected above). Recorded first, with step 13's rule:
        // the lease makes both this VM's until it is released.
        crate::reclaim::record(
            &self.vm_id,
            crate::reclaim::Resource::RoutedAddress {
                address: vm_address,
                iface: default_iface.clone(),
                masquerade: self.ipv6_prefix.is_none(),
            },
        )?;
        // Enable proxy NDP on the interface so the kernel actually responds
        // to neighbor solicitations for our proxy entries.
        write_host_sysctls(
            "enabling proxy NDP on default interface",
            &[(&format!("net/ipv6/conf/{}/proxy_ndp", default_iface), "1")],
        )
        .await;
        match rtnl::link_index(&default_iface)
            .and_then(|index| rtnl::Rtnl::open()?.add_proxy_neighbour6(index, vm_address))
        {
            Ok(()) => info!(vm_ipv6 = %vm_ipv6, iface = %default_iface, "added proxy NDP"),
            Err(error) => {
                warn!(%error, iface = %default_iface, "adding proxy NDP entry failed")
            }
        }

        // 13. MASQUERADE outbound IPv6 traffic from the namespace.
        //     On AWS, source/dest check drops packets with unassigned source IPs.
        //     MASQUERADE rewrites the source to the host's IP so the VPC fabric
        //     accepts the traffic. IPv4 is not routed externally — only IPv6.
        //     Skipped when --ipv6-prefix is set: the prefix is directly routable
        //     and the VM's source IP matches the cert's IP SANs.
        if self.ipv6_prefix.is_some() {
            info!(iface = %default_iface, "skipping MASQUERADE (--ipv6-prefix is routable)");
        } else if run_host_command(
            "adding IPv6 MASQUERADE rule",
            "ip6tables",
            &[
                "-t",
                "nat",
                "-A",
                "POSTROUTING",
                "-o",
                &default_iface,
                "-s",
                &format!("{}/128", vm_ipv6),
                "-j",
                "MASQUERADE",
            ],
        )
        .await
        {
            info!(iface = %default_iface, "added IPv6 MASQUERADE for outbound traffic");
        }

        // 14. Port forwarding: relay each connection on the listeners step 0 bound to
        //     the VM inside the namespace via setns(2). The veth is a bridge member so
        //     host-side IPv4 routing to 10.0.2.100 doesn't work, and the connect side
        //     must run inside the namespace where the bridge is directly reachable.
        if !self.port_mappings.is_empty() {
            let handles = tcp_proxy::start_port_forwards(
                &self.port_listeners,
                &self.port_mappings,
                &ns_name,
                GUEST_IP,
                self.publish_limit_per_source,
            )
            .context("starting port forward proxies")?;
            self.proxy_handles.extend(handles);
        }

        // 15. Localhost forwarding (--forward-localhost): fc-agent's guest relay
        //     connects to 10.0.2.2:<port> (the pasta-style host gateway). Nothing
        //     owns 10.0.2.2 in routed mode, so assign it to the bridge and listen
        //     there inside the namespace, relaying each connection to the host's
        //     loopback from the host namespace: 127.0.0.1:<port>, or [::1]:<port>
        //     when nothing accepts on 127.0.0.1.
        if !self.forward_localhost.is_empty() {
            let alias: std::net::Ipv4Addr = HOST_LOOPBACK_ALIAS
                .parse()
                .context("parsing the host loopback alias")?;
            namespace::within_namespace(&ns_name, move || {
                let bridge = rtnl::link_index(BRIDGE_DEVICE)?;
                Ok(rtnl::Rtnl::open()?.add_address(bridge, alias, 32)?)
            })
            .await
            .context("assigning host loopback alias for --forward-localhost")?;

            let handles = tcp_proxy::start_localhost_forwards(
                &ns_name,
                HOST_LOOPBACK_ALIAS,
                &self.forward_localhost,
            )
            .await
            .context("starting localhost forward proxies")?;
            self.proxy_handles.extend(handles);
            info!(
                ports = ?self.forward_localhost,
                alias = %HOST_LOOPBACK_ALIAS,
                "forwarding guest localhost ports to host loopback"
            );
        }

        // 16. Reverse proxy relay: TCP proxy listens inside the namespace on the
        //     gateway and connects to the actual proxy from the HOST namespace.
        //     Host-side BPF programs intercept connect() syscalls and inject
        //     client certs for proxy auth. Without this relay, the VM's direct
        //     connections bypass these hooks and get rejected (407).
        //     The guest's URL names the relay and keeps the proxy's credentials.
        let (http, https) = tcp_proxy::host_scheme_proxies_from_env();
        let proxies = routed_proxy_relays(http.as_deref(), https.as_deref());
        for relay in proxies.relays {
            let handle =
                tcp_proxy::start_proxy_relay(&ns_name, GUEST_GATEWAY, relay.port, relay.upstream)
                    .await
                    .context("starting proxy relay")?;
            self.proxy_handles.push(handle);
        }

        let guest_mac = generate_mac();
        let guest_ip = format!("{}/{}", GUEST_IP, "24");

        Ok(NetworkConfig {
            tap_device: self.tap_device.clone(),
            tap_fd: None,
            guest_mac,
            guest_ip: Some(guest_ip),
            host_ip: Some(GUEST_GATEWAY.to_string()),
            guest_gateway_ip: None,
            host_veth: self.host_veth.clone(),
            loopback_ip: self.needs_loopback_ip().then_some(loopback_ip),
            // IPv4 DNS (e.g. VPC's 10.0.0.2) is unreachable without MASQUERADE.
            // Detect an IPv6 DNS server reachable via native routed IPv6.
            dns_server: if probes_for_resolver(self.restore_mode, &self.ipv6_dns) {
                detect_ipv6_dns(None).await
            } else {
                self.ipv6_dns.clone()
            },
            // Include /128 prefix so fc-agent uses a host route instead of /64 on-link.
            // With /64, the VM would try NDP for other addresses in the host's subnet
            // directly on eth0, which fails (they're behind the veth + physical network).
            guest_ipv6: Some(format!("{}/128", vm_ipv6)),
            // fd00::1 is on the bridge inside the namespace. The VM uses it as IPv6 gateway.
            // NDP resolves it on the VM's local link (TAP → bridge → fd00::1 responds).
            // The namespace kernel then forwards to the veth → host.
            host_ipv6: Some(ROUTED_GATEWAY_IPV6.to_string()),
            guest_ipv6_local_only: false,
            dns_search: None,
            // The gateway relay (step 16), whose host side goes through the host's
            // connect() hooks.
            http_proxy: proxies.http_url,
            https_proxy: proxies.https_url,
            namespace_name: self.namespace_id.clone(),
            guest_mtu: None,
            gateway_through_egress_proxy: None,
            guest_tcp_direct: Default::default(),
            proxy: None,
        })
    }

    /// The VMM uses the namespace, which lives until it has exited, and the TAP in it, not
    /// what cleanup removes. With MASQUERADE a helper process removes the rule, whose CPU
    /// time teardown would count as the VMM's.
    fn cleanup_beside_processes(&self) -> bool {
        self.ipv6_prefix.is_some()
    }

    /// Only what a namespace takes with it can be left, and with MASQUERADE the interface's
    /// rule names the address.
    fn leave_link_to_kernel(&mut self) {
        self.link_goes_with_namespace = self.ipv6_prefix.is_some();
    }

    async fn delete_left_link(&mut self) {
        if std::mem::take(&mut self.link_left) {
            self.delete_veth().await;
        }
    }

    async fn cleanup(&mut self) -> Result<()> {
        info!(vm_id = %self.vm_id, "cleaning up routed network resources");

        // Stop the TCP proxy relays (port forwards, localhost forwards, proxy relay).
        // When this returns their listeners are closed and their connection tasks have
        // finished.
        tcp_proxy::stop_relays(self.proxy_handles.drain(..)).await;
        // The relays accepted on duplicates: this closes the published ports.
        self.port_listeners = tcp_proxy::PortListeners::default();

        // Remove IPv6 MASQUERADE and proxy NDP
        let mut address_left = false;
        if let Some(ref vm_ipv6) = self.vm_ipv6 {
            let default_iface = self.default_iface.as_deref().unwrap_or("eth0");

            // Remove the IPv6 MASQUERADE rule (only set without --ipv6-prefix) and the
            // proxy NDP entry. One that cannot be removed keeps its record, under this
            // address's lease, for the next sweep.
            match vm_ipv6.parse() {
                Ok(address) => {
                    if let crate::reclaim::Undo::Kept(why) =
                        remove_address_objects(address, default_iface, self.ipv6_prefix.is_none())
                            .await
                    {
                        warn!(vm_ipv6 = %vm_ipv6, reason = %why, "MASQUERADE or proxy NDP cleanup failed");
                        address_left = true;
                    }
                }
                Err(e) => warn!(vm_ipv6 = %vm_ipv6, error = %e, "unparseable VM IPv6 address"),
            }
        }
        // Delete veth pair (auto-deletes peer, and with it the VM's host route). Its
        // name, and the address once the lease goes, can be another VM's from here on,
        // so the records go first (crate::reclaim). If they cannot be dropped, the veth
        // and the namespace stay, still recorded, and the next sweep removes them.
        if let Err(e) = crate::reclaim::forget(&self.vm_id, |r| {
            r.is_network()
                && !matches!(r, crate::reclaim::Resource::Netns { .. })
                && !(address_left && matches!(r, crate::reclaim::Resource::RoutedAddress { .. }))
        }) {
            self.address_lease.take();
            anyhow::bail!(
                "dropping the records of the routed network, so its veth and namespace stay \
                 for the next sweep: {e:#}"
            );
        }
        // Deleting the veth waits 25 to 40 ms for the kernel. A process that exits next only
        // takes the VM's route from it: its peer is in the namespace, and the kernel destroys
        // both with that.
        let mut link_left = self.link_goes_with_namespace && self.namespace_id.is_some();
        // The relays' connections to the guest are closed, but the guest is gone and answers no
        // FIN: the kernel would repeat it for about 100 s, and keep the namespace that long.
        if let Some(ref ns) = self.namespace_id {
            let destroy = || super::sock_destroy::destroy_tcp_sockets().map_err(Into::into);
            if let Err(e) = namespace::within_namespace(ns, destroy).await {
                warn!(error = %format!("{e:#}"), "the namespace's TCP connections are left to time out");
                link_left = false;
            }
        }
        // Also when the veth is deleted next, which takes the route with it: that can fail, and
        // nothing records the route any more.
        if let Err(e) = self.remove_host_route() {
            warn!(error = %e, "host route cleanup failed, so the veth is deleted");
            link_left = false;
        }
        if !link_left {
            self.delete_veth().await;
        }
        // Before anything below can fail: nothing records a veth that is left.
        self.link_left = link_left;
        // Only now that nothing on the host names the address may another VM take it.
        self.address_lease.take();

        // Delete namespace
        if let Err(e) = crate::reclaim::forget(&self.vm_id, |r| {
            matches!(r, crate::reclaim::Resource::Netns { .. })
        }) {
            anyhow::bail!(
                "dropping the record of the routed namespace, so it stays for the next sweep: \
                 {e:#}"
            );
        }
        if let Some(ref ns_name) = self.namespace_id {
            if let Err(e) = namespace::delete_namespace(ns_name).await {
                warn!(error = %e, namespace = %ns_name, "namespace cleanup failed");
                self.delete_left_link().await;
            }
        }

        Ok(())
    }

    /// The listeners of the mappings that name a host address. Those on this VM's
    /// loopback IP are closed: that address goes back to the pool when this VM's state
    /// is deleted, and another VM given it must be able to bind it.
    fn take_port_listeners(&mut self) -> tcp_proxy::PortListeners {
        let mut listeners = std::mem::take(&mut self.port_listeners);
        let mappings = &self.port_mappings;
        listeners.retain(|index| mappings.get(index).is_some_and(|m| m.host_ip.is_some()));
        listeners
    }

    fn tap_device(&self) -> &str {
        &self.tap_device
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Write host sysctls (paths under /proc/sys, and values) from this process, where each
/// was a `sysctl` process. Logs and goes on when one fails, as a failed `sysctl` did.
async fn write_host_sysctls(what: &str, values: &[(&str, &str)]) -> bool {
    let mut ok = true;
    for (path, value) in values {
        let path = std::path::Path::new("/proc/sys").join(path);
        if let Err(e) = tokio::fs::write(&path, value).await {
            warn!(path = %path.display(), error = %e, "{} failed", what);
            ok = false;
        }
    }
    ok
}

/// Run a host-namespace command, returning whether it succeeded.
///
/// Failures are logged with the command's stderr instead of bailing — some of
/// these commands legitimately fail on re-runs (e.g. a stale proxy-NDP entry
/// left by a previous VM). Callers should only log success messages when this
/// returns true.
async fn run_host_command(what: &str, program: &str, args: &[&str]) -> bool {
    match tokio::process::Command::new(program)
        .args(args)
        .output()
        .await
    {
        Ok(output) if output.status.success() => true,
        Ok(output) => {
            warn!(
                stderr = %String::from_utf8_lossy(&output.stderr).trim(),
                "{} failed",
                what
            );
            false
        }
        Err(e) => {
            warn!(error = %e, "{} failed to run", what);
            false
        }
    }
}

/// `ip link set ... up`.
const LINK_UP: rtnl::LinkChange = rtnl::LinkChange {
    mtu: None,
    master: None,
    up: true,
    no_ipv6_link_local: false,
};

/// What a routed VM's namespace holds besides its end of the veth.
struct NamespaceLinks {
    tap: String,
    veth: String,
    /// The host veth's link-local.
    next_hop: std::net::Ipv6Addr,
}

impl NamespaceLinks {
    /// Make them in the calling thread's namespace. By netlink and `/proc/sys`: as `ip`,
    /// `sysctl` and `sh` processes these were 9 of the 13 processes a routed wake started,
    /// one after another.
    fn make_here(self) -> Result<()> {
        let mut rtnl = rtnl::Rtnl::open().context("opening a netlink socket")?;
        rtnl::add_tap(&self.tap).with_context(|| format!("creating TAP {}", self.tap))?;
        rtnl.add_bridge(BRIDGE_DEVICE, Some(crate::network::pasta::namespace_mac()))
            .context("creating the bridge")?;
        let index =
            |name: &str| rtnl::link_index(name).with_context(|| format!("looking up {name}"));
        let bridge = index(BRIDGE_DEVICE)?;
        for port in [&self.tap, &self.veth] {
            let port_up = rtnl::LinkChange {
                master: Some(bridge),
                ..LINK_UP
            };
            rtnl.set_link(index(port)?, &port_up)
                .with_context(|| format!("putting {port} on the bridge"))?;
        }
        for link in [index("lo")?, bridge] {
            rtnl.set_link(link, &LINK_UP).context("bringing links up")?;
        }
        rtnl.add_address(bridge, GUEST_GATEWAY.parse()?, 24)
            .context("assigning the gateway address")?;
        rtnl.add_address6(bridge, ROUTED_GATEWAY_IPV6.parse()?, 64)
            .context("assigning the IPv6 gateway address")?;
        veth::spread_tap_receive_here(&self.tap);
        rtnl.add_default_route6(self.next_hop, bridge)
            .context("adding the default IPv6 route")?;
        std::fs::write("/proc/sys/net/ipv6/conf/all/forwarding", "1")
            .context("enabling IPv6 forwarding in the namespace")
    }
}

/// Assign `link_local` to `iface` as a scope-link address that is usable immediately.
///
/// "Immediately" is the whole point: this address is the VM namespace's IPv6
/// default-route nexthop. While an IPv6 address is `tentative` the kernel does not
/// answer Neighbor Solicitations for it, so the namespace cannot resolve the nexthop
/// and the guest has no egress at all.
///
/// The plain `add ... nodad` path is what normally runs (step 2b disables kernel
/// autogeneration, so nothing else has claimed the address). If something did claim it
/// — an older kernel that rejects `addr_gen_mode`, or a leftover from a previous VM on
/// a recycled interface name — the add fails EEXIST and the pre-existing address is
/// mid-DAD. `ip addr replace`/`change` cannot fix that: they set the NODAD flag but
/// leave the in-flight DAD running, so the address stays tentative for its full 1-2s.
/// Deleting and re-adding is the only sequence that yields a non-tentative address, so
/// that is the repair — and it runs ONLY when the interface really does hold the
/// address already. Any other add failure (wrong device, permissions, ENOBUFS)
/// propagates as an error without deleting anything: a blind `addr del` on such a
/// failure could remove a valid in-use address.
async fn assign_link_local_nodad(iface: &str, link_local: std::net::Ipv6Addr) -> Result<()> {
    let index = rtnl::link_index(iface).with_context(|| format!("looking up {iface}"))?;
    let add = || rtnl::Rtnl::open()?.add_address6(index, link_local, 64);
    match add() {
        Ok(()) => return Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::EEXIST) => {}
        Err(e) => {
            return Err(e).with_context(|| format!("adding {link_local}/64 to {iface}"));
        }
    }
    warn!(
        iface = %iface,
        link_local = %link_local,
        "link-local already present — deleting and re-adding so nodad takes effect"
    );
    run_host_command(
        "removing pre-existing link-local from host veth",
        "ip",
        &[
            "-6",
            "addr",
            "del",
            &format!("{link_local}/64"),
            "dev",
            iface,
        ],
    )
    .await;
    add().with_context(|| {
        format!(
            "could not assign a non-tentative link-local {link_local} to {iface}: the guest's \
             IPv6 default-route nexthop would be unreachable"
        )
    })
}

/// Generate the EUI-64 link-local address for an interface from its MAC.
///
/// This is the same address the kernel would autogenerate. Setup suppresses that
/// autogeneration (step 2b) precisely so it can install this address itself with
/// `nodad`, so fcvm has to compute it rather than read it back.
/// The EUI-64 link-local of a MAC written `aa:bb:cc:dd:ee:ff`: bit 1 of the first byte
/// flipped, ff:fe in the middle.
pub(crate) fn link_local_from_mac(mac: &str) -> Option<String> {
    let bytes: Vec<u8> = mac
        .split(':')
        .filter_map(|h| u8::from_str_radix(h, 16).ok())
        .collect();
    if bytes.len() != 6 {
        return None;
    }
    let b0 = bytes[0] ^ 0x02;
    Some(format!(
        "fe80::{:02x}{:02x}:{:02x}ff:fe{:02x}:{:02x}{:02x}",
        b0, bytes[1], bytes[2], bytes[3], bytes[4], bytes[5]
    ))
}

/// Whether `setup` probes for an IPv6 resolver: only a fresh launch whose
/// resolv.conf snapshot named none. A restore reports what the snapshot
/// recorded, because its guest already booted with that.
fn probes_for_resolver(restore_mode: bool, selected: &Option<String>) -> bool {
    !restore_mode && selected.is_none()
}

/// The DNS server a routed guest reaches over IPv6.
///
/// IPv4 DNS (e.g. VPC's 10.0.0.2) is unreachable from the VM without MASQUERADE.
/// The server is either:
/// 1. `selected`, the IPv6 nameserver the launch's resolv.conf snapshot named
/// 2. a probe of the AWS VPC resolver at [`crate::network::AWS_VPC_IPV6_RESOLVER`],
///    which runs only when that snapshot named no IPv6 server
async fn detect_ipv6_dns(selected: Option<String>) -> Option<String> {
    // `selected` is network::first_ipv6_nameserver applied to the launch's one
    // resolv.conf snapshot, the same snapshot GuestBootInputs::for_launch
    // narrows this guest's search domains with and the snapshot key is
    // computed from. Reading the sources again here would be a second
    // snapshot: a resolv.conf change between the two reads would give the
    // guest one resolver while its search list and its key describe another,
    // and a cached snapshot would preserve the mismatch.
    if let Some(server) = selected {
        return Some(server);
    }

    // The snapshot named no IPv6 nameserver. Fall back to the AWS VPC
    // resolver, which every dual-stack VPC provides at a well-known ULA.
    let server = crate::network::AWS_VPC_IPV6_RESOLVER;
    let probe = tokio::process::Command::new("dig")
        .args([
            "+short",
            "+timeout=2",
            "+tries=1",
            &format!("@{server}"),
            "example.com",
        ])
        .output()
        .await
        .ok()?;

    if probe.status.success() && !String::from_utf8_lossy(&probe.stdout).trim().is_empty() {
        info!("detected IPv6 DNS at {server} (AWS VPC)");
        return Some(server.to_string());
    }

    None
}

/// The built-in chain the hairpin rule is in.
const HAIRPIN_CHAIN: &str = "FORWARD";

/// Seconds `ip6tables` waits for the xtables lock (`-w`), where the binary takes one.
const HAIRPIN_XTABLES_WAIT_SECS: &str = "2";

/// How long one `ip6tables` call for the hairpin rule may take before it is killed.
const HAIRPIN_COMMAND_BOUND: std::time::Duration = std::time::Duration::from_secs(5);

/// The host's rule for a VM prefix given with `--ipv6-prefix`: a packet for the prefix that
/// came in on the uplink and would be forwarded back out of it is answered with an ICMPv6
/// address-unreachable.
///
/// Such a prefix is routed to the host by the network. A packet for one of its addresses
/// that no VM holds (a VM that is still starting, or stopped, or a client's stray
/// connection) matches only the default route, leaves by the uplink and comes straight
/// back, until its hop limit runs out: 9,560 of 10,291 packets captured for one address in
/// 64 s were one SYN going out and in again (#2109). The rule answers it the first time it
/// comes back.
///
/// It matches that packet and nothing else. What the host itself sends is not forwarded, so
/// the host still reaches every address of the prefix by its routes; a VM's traffic comes in
/// on its veth; and traffic for a VM goes out on its veth. So a prefix shared with other
/// hosts on the link keeps working, and a prefix given by mistake loses nothing. The rule
/// reads the packet's devices and destination only: no connection tracking.
fn hairpin_rule(uplink: &str, prefix: &str) -> [String; 10] {
    [
        "-i",
        uplink,
        "-o",
        uplink,
        "-d",
        prefix,
        "-j",
        "REJECT",
        "--reject-with",
        "icmp6-addr-unreachable",
    ]
    .map(str::to_string)
}

/// Run `<program> -w <secs> <action> FORWARD <the hairpin rule>`, killed after `bound`.
/// `Ok(true)` is exit status 0 and `Ok(false)` exit status 1, which is how `-C` says the
/// rule is absent. Anything else is the reason nothing is known: the program did not run,
/// did not finish in time, or failed another way (status 4: the xtables lock stayed held).
async fn hairpin_rule_command(
    program: &std::ffi::OsStr,
    bound: std::time::Duration,
    action: &str,
    uplink: &str,
    prefix: &str,
) -> std::result::Result<bool, String> {
    let mut command = crate::utils::helper_command(program);
    command
        .args(["-w", HAIRPIN_XTABLES_WAIT_SECS, action, HAIRPIN_CHAIN])
        .args(hairpin_rule(uplink, prefix))
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(bound, command.output()).await {
        Err(_) => Err(format!("no answer within {bound:?}")),
        Ok(Err(error)) => Err(error.to_string()),
        Ok(Ok(output)) => match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(format!(
                "{}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )),
        },
    }
}

/// The record that a prefix's hairpin rule has been added since boot: a file in the lease
/// directory holding, one per line, the uplinks the rule was added for. Its name does not
/// end in `.lock`, so the sweep of abandoned leases leaves it.
fn hairpin_record(dir: &std::path::Path, network: u128, len: u8) -> std::path::PathBuf {
    dir.join(format!(
        "hairpin-{}-{len}.rule",
        std::net::Ipv6Addr::from(network)
    ))
}

/// Add the prefix's hairpin rule (`hairpin_rule`) for `uplink`, unless the record says it
/// was added since boot.
///
/// The rule is host configuration fcvm adds once per prefix per boot, like the sysctls it
/// sets, and never removes: it rejects only uplink-to-uplink forwards for a prefix this
/// host was told to serve, so one left in place after the prefix's last VM costs nothing,
/// where every way of removing a rule VMs share is a way to remove it under one of them.
/// The record lives in `/run/fcvm/routed-ipv6`, on tmpfs, so a reboot clears it with the
/// kernel's ruleset.
///
/// The record is what lets every later launch skip the `ip6tables` process: a launch that
/// finds its uplink in it reads one file and takes no lock. It is a hint, not a check. A
/// ruleset reload (`nft flush ruleset`, a firewalld restart, an `ip6tables-restore`)
/// removes the rule and leaves the record, and the host is then where it was before the
/// rule existed until the next boot, or until the record is removed and the next routed
/// launch adds the rule again: `rm /run/fcvm/routed-ipv6/hairpin-*.rule`.
///
/// A launch that does not find its uplink adds the rule while it holds the record's own
/// lock, never the lease table's. A second launch that finds the lock held goes on without
/// waiting: the first is adding the rule, and no launch needs it in order to start. Each
/// `ip6tables` call is bounded (`HAIRPIN_COMMAND_BOUND`), and a failure writes no record,
/// so the next launch tries again. An uplink that differs from the recorded ones (the
/// default route moved, or the host has two) gets a rule of its own beside theirs. No
/// rule is added for a device that does not exist, or when no uplink was detected.
async fn hold_hairpin_rule(dir: &std::path::Path, network: u128, len: u8, uplink: Option<&str>) {
    hold_hairpin_rule_with(
        std::ffi::OsStr::new("ip6tables"),
        HAIRPIN_COMMAND_BOUND,
        dir,
        network,
        len,
        uplink,
    )
    .await
}

/// [`hold_hairpin_rule`] with the program to run and the bound on each run of it.
async fn hold_hairpin_rule_with(
    program: &std::ffi::OsStr,
    bound: std::time::Duration,
    dir: &std::path::Path,
    network: u128,
    len: u8,
    uplink: Option<&str>,
) {
    use nix::fcntl::{Flock, FlockArg};
    use std::io::Write;

    let prefix = format!("{}/{len}", std::net::Ipv6Addr::from(network));
    let Some(uplink) = uplink else {
        warn!(%prefix, "no default IPv6 interface was found, so the prefix's hairpin rule was not added");
        return;
    };
    let record = hairpin_record(dir, network, len);
    let recorded = || {
        std::fs::read_to_string(&record).is_ok_and(|text| text.lines().any(|line| line == uplink))
    };
    if recorded() {
        return;
    }
    // By index, not `/sys/class/net`: sysfs lists the devices of the namespace it was
    // mounted in, and the rule goes into this thread's.
    if nix::net::if_::if_nametoindex(uplink).is_err() {
        warn!(%prefix, %uplink, "the default IPv6 interface does not exist, so the prefix's hairpin rule was not added");
        return;
    }
    let file = match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&record)
    {
        Ok(file) => file,
        Err(error) => {
            warn!(path = %record.display(), %error, "opening the record of the prefix's hairpin rule; the rule was not added");
            return;
        }
    };
    let lock = match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
        Ok(lock) => lock,
        // Another launch is adding the rule.
        Err((_, nix::errno::Errno::EWOULDBLOCK)) => return,
        Err((_, error)) => {
            warn!(path = %record.display(), %error, "locking the record of the prefix's hairpin rule; the rule was not added");
            return;
        }
    };
    // The launch that held the lock a moment ago may have added it.
    if recorded() {
        return;
    }
    // A rule with no record: a launch killed between the two, or an operator's own.
    let present = match hairpin_rule_command(program, bound, "-C", uplink, &prefix).await {
        Ok(present) => present,
        Err(reason) => {
            warn!(%prefix, %uplink, %reason, "checking for the prefix's hairpin rule failed; the next routed launch tries again");
            return;
        }
    };
    if !present {
        match hairpin_rule_command(program, bound, "-I", uplink, &prefix).await {
            Ok(true) => {
                info!(%prefix, %uplink, "the host answers a packet for the prefix that would go back out of the uplink")
            }
            Ok(false) => {
                warn!(%prefix, %uplink, "adding the prefix's hairpin rule failed; the next routed launch tries again");
                return;
            }
            Err(reason) => {
                warn!(%prefix, %uplink, %reason, "adding the prefix's hairpin rule failed; the next routed launch tries again");
                return;
            }
        }
    }
    let mut file: &std::fs::File = &lock;
    if let Err(error) = writeln!(file, "{uplink}") {
        warn!(path = %record.display(), %error, "recording the prefix's hairpin rule; the next routed launch checks for it again");
    }
}

/// Detect the default IPv6 outgoing interface
pub(crate) async fn detect_default_ipv6_interface() -> Option<String> {
    let found = rtnl::Rtnl::open().and_then(|mut rtnl| rtnl.default_link6());
    match found {
        Ok(index) => index.and_then(rtnl::link_name),
        Err(error) => {
            warn!(%error, "reading the host's default IPv6 route failed");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sweep::Sweep;

    /// Routed relays every host proxy, loopback or not (the host's connect() hooks see
    /// the relay's connection, not the guest's), the HTTP and HTTPS proxies each on its
    /// own port, or one relay when they are the same proxy (#1464).
    #[test]
    fn routed_relays_each_schemes_proxy() {
        let gateway_url = |port: u16| format!("http://{GUEST_GATEWAY}:{port}/");
        let plan =
            routed_proxy_relays(Some("http://192.0.2.7:3128"), Some("http://127.0.0.1:3129"));
        assert_eq!(
            plan.relays,
            vec![
                tcp_proxy::PlannedRelay {
                    port: tcp_proxy::PROXY_RELAY_PORT,
                    upstream: vec!["192.0.2.7:3128".parse().unwrap()],
                },
                tcp_proxy::PlannedRelay {
                    port: tcp_proxy::HTTPS_PROXY_RELAY_PORT,
                    upstream: vec!["127.0.0.1:3129".parse().unwrap()],
                },
            ]
        );
        assert_eq!(
            plan.http_url,
            Some(gateway_url(tcp_proxy::PROXY_RELAY_PORT))
        );
        assert_eq!(
            plan.https_url,
            Some(gateway_url(tcp_proxy::HTTPS_PROXY_RELAY_PORT))
        );

        let same = Some("http://192.0.2.7:3128");
        let plan = routed_proxy_relays(same, same);
        assert_eq!(plan.relays.len(), 1);
        assert_eq!(plan.http_url, plan.https_url);
        assert_eq!(
            routed_proxy_relays(None, None),
            tcp_proxy::SchemeProxies::default()
        );
    }

    /// A routed VM's proxy NDP entry and MASQUERADE rule are keyed by its address alone.
    /// While another process holds the address's lease, the reclaim leaves them recorded
    /// instead of dropping the record of objects it did not remove.
    #[tokio::test]
    async fn a_held_address_keeps_its_record() {
        let leases = tempfile::tempdir().unwrap();
        let address: std::net::Ipv6Addr = "2001:db8::42".parse().unwrap();
        let LeaseAttempt::Leased(_held) = lease_address(leases.path(), address, "vm-live").unwrap()
        else {
            panic!("a fresh lease directory refused the address");
        };
        assert!(matches!(
            release_address_in(leases.path(), address, "eth-test", true).await,
            crate::reclaim::Undo::InUse(_)
        ));
    }

    /// A restored routed guest pins its neighbour entry for its IPv6 gateway
    /// to `NAMESPACE_MAC` (#1160). That is right only while the gateway is
    /// this bridge's address and the bridge carries that MAC.
    #[test]
    fn routed_gateway_matches_the_guests_pinned_neighbour() {
        let agent = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fc-agent/src/network.rs"),
        )
        .expect("reading fc-agent/src/network.rs");
        assert!(
            agent.contains(&format!(
                "const ROUTED_GATEWAY_IPV6: &str = \"{ROUTED_GATEWAY_IPV6}\";"
            )),
            "fc-agent pins a different IPv6 gateway than routed mode gives its guests"
        );
        // Search the production half only: the test module quotes every needle.
        let routed = include_str!("routed.rs")
            .split("\nmod tests {")
            .next()
            .expect("routed.rs has a production section");
        assert!(routed.contains("host_ipv6: Some(ROUTED_GATEWAY_IPV6.to_string())"));
        assert!(routed.contains("rtnl.add_address6(bridge, ROUTED_GATEWAY_IPV6.parse()?, 64)"));
        assert!(routed.contains("Some(crate::network::pasta::namespace_mac())"));
    }

    /// `setup` starts no process of its own for a VM with `--ipv6-prefix` but the ones in
    /// `names::reserve`, `create_veth_pair` and `host_route_for`: each was 2 ms or more, one
    /// after another, and a wake waited for 13 of them. The two commands left in it are for a
    /// host whose prefix was detected (the default route check and the MASQUERADE rule).
    #[test]
    fn a_routed_setup_starts_no_process_per_link_address_or_route() {
        let source = include_str!("routed.rs");
        let step = &source[source.find("    async fn setup(&mut self)").unwrap()..];
        let step = &step[..step.find("\n    async fn cleanup(&mut self)").unwrap()];
        assert!(!step.contains("exec_in_namespace"));
        assert!(!step.contains("create_tap_in_ns(") && !step.contains("connect_tap_to_veth("));
        assert_eq!(step.matches("Command::new(").count(), 1);
        assert_eq!(step.matches("run_host_command(").count(), 1);
        assert!(step.contains(".args([\"-6\", \"route\", \"show\", \"default\"])"));
        assert!(step.contains("\"adding IPv6 MASQUERADE rule\""));
    }

    /// What the namespace holds after its one visit, read back with `ip` and `sysctl`: the
    /// links, addresses, default route and settings that commands made before. And the host
    /// end's link-local is usable at once, also when the address was there already.
    #[cfg(feature = "privileged-tests")]
    #[tokio::test]
    async fn a_namespace_gets_its_links_addresses_and_default_route() {
        let (name, host_veth, guest_veth) = ("fcvm-test-links", "test-links-h", "test-links-g");
        let _ = veth::delete_veth_pair(host_veth).await;
        let _ = namespace::delete_namespace(name).await;
        assert_eq!(
            namespace::create_namespace(name).await.unwrap(),
            namespace::NamespaceCreation::Created
        );
        let (host_mac, _) = veth::create_veth_pair(host_veth, guest_veth, name)
            .await
            .unwrap();
        let next_hop: std::net::Ipv6Addr = link_local_from_mac(&host_mac).unwrap().parse().unwrap();
        let links = NamespaceLinks {
            tap: "test-links-t".to_string(),
            veth: guest_veth.to_string(),
            next_hop,
        };
        namespace::within_namespace(name, move || links.make_here())
            .await
            .unwrap();
        assert_eq!(
            rtnl::link_index("test-links-t").ok(),
            None,
            "the TAP was made in the host's namespace"
        );
        let run = |args: &'static [&'static str]| async move {
            let out = namespace::exec_in_namespace(name, args).await.unwrap();
            assert!(out.status.success(), "{args:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        let shown: Vec<serde_json::Value> =
            serde_json::from_str(&run(&["ip", "-j", "-d", "addr", "show"]).await).unwrap();
        let link = |wanted: &str| {
            shown
                .iter()
                .find(|l| l["ifname"] == wanted)
                .unwrap_or_else(|| panic!("no {wanted} in {shown:?}"))
        };
        let up = |wanted: &str| {
            let flags = link(wanted)["flags"].as_array().unwrap();
            flags.iter().any(|f| f == "UP")
        };
        for wanted in ["lo", "br0", "test-links-t", guest_veth] {
            assert!(up(wanted), "{wanted} is down");
        }
        for port in ["test-links-t", guest_veth] {
            assert_eq!(link(port)["master"], "br0");
        }
        assert_eq!(link("br0")["address"], crate::network::pasta::NAMESPACE_MAC);
        assert_eq!(
            link("test-links-t")["linkinfo"]["info_data"]["persist"],
            true
        );
        let addresses: Vec<(&str, u64)> = link("br0")["addr_info"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| {
                (
                    a["local"].as_str().unwrap(),
                    a["prefixlen"].as_u64().unwrap(),
                )
            })
            .collect();
        assert!(addresses.contains(&(GUEST_GATEWAY, 24)), "{addresses:?}");
        assert!(
            addresses.contains(&(ROUTED_GATEWAY_IPV6, 64)),
            "{addresses:?}"
        );
        let route: Vec<serde_json::Value> =
            serde_json::from_str(&run(&["ip", "-j", "-6", "route", "show", "default"]).await)
                .unwrap();
        assert_eq!(route.len(), 1, "{route:?}");
        assert_eq!(route[0]["gateway"], next_hop.to_string());
        assert_eq!(route[0]["dev"], "br0");
        assert_eq!(
            run(&["sysctl", "-n", "net.ipv6.conf.all.forwarding"])
                .await
                .trim(),
            "1"
        );
        // SAFETY: sysconf has no preconditions.
        let cpus = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_CONF) };
        let mask = run(&["cat", "/sys/class/net/test-links-t/queues/rx-0/rps_cpus"]).await;
        assert_eq!(
            mask.trim().trim_start_matches(['0', ',']),
            veth::rps_mask(cpus as usize)
        );

        // The link is down, so an address added without `nodad` stays tentative.
        let host = |args: &[&str]| {
            let out = std::process::Command::new("ip")
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        let cidr = format!("{next_hop}/64");
        let show = ["-6", "addr", "show", "dev", host_veth];
        assign_link_local_nodad(host_veth, next_hop).await.unwrap();
        let text = host(&show);
        assert!(
            text.contains(&cidr) && !text.contains("tentative"),
            "{text}"
        );
        host(&["-6", "addr", "del", &cidr, "dev", host_veth]);
        host(&["-6", "addr", "add", &cidr, "dev", host_veth]);
        assert!(host(&show).contains("tentative"));
        assign_link_local_nodad(host_veth, next_hop).await.unwrap();
        let text = host(&show);
        assert!(
            text.contains(&cidr) && !text.contains("tentative"),
            "{text}"
        );
        veth::delete_veth_pair(host_veth).await.unwrap();
        namespace::delete_namespace(name).await.unwrap();
    }

    #[test]
    fn a_link_local_is_the_mac_in_eui64() {
        assert_eq!(
            link_local_from_mac("02:48:4d:4a:7b:c3").as_deref(),
            Some("fe80::0048:4dff:fe4a:7bc3")
        );
        assert_eq!(link_local_from_mac("02:48:4d"), None);
    }

    const NET_2600: u128 = 0x2600_1f1c_0494_0201 << 64;
    const NET_2803: u128 = 0x2803_6084_7058_46f6 << 64;

    #[test]
    fn routed_networking_refuses_a_host_that_does_not_forward_ipv6() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("forwarding");
        std::fs::write(&path, "0\n").unwrap();
        let err = RoutedNetwork::require_ipv6_forwarding(&path).unwrap_err();
        assert!(
            err.to_string().contains("net.ipv6.conf.all.forwarding=1"),
            "the refusal names the sysctl to set: {err:#}"
        );
        std::fs::write(&path, "1\n").unwrap();
        RoutedNetwork::require_ipv6_forwarding(&path).unwrap();
        assert!(RoutedNetwork::require_ipv6_forwarding(&dir.path().join("absent")).is_err());

        // The check runs with --ipv6-prefix too: the prefix path returns early, and
        // the host forwards a prefix VM's packets exactly as it forwards any other's.
        let source = include_str!("routed.rs");
        let body = &source[source.find("pub fn preflight_check").unwrap()..];
        let check = body.find("Self::require_ipv6_forwarding(").unwrap();
        let prefix_return = body
            .find("if let Some(ref prefix) = self.ipv6_prefix")
            .unwrap();
        assert!(
            check < prefix_return,
            "preflight checks forwarding before the --ipv6-prefix return"
        );
    }

    #[test]
    fn a_loopback_address_is_needed_only_by_a_mapping_without_a_host_address() {
        let needs = |host_ips: &[Option<&str>]| {
            let mappings = host_ips
                .iter()
                .map(|host_ip| PortMapping {
                    host_ip: host_ip.map(str::to_string),
                    host_port: 8080,
                    guest_port: 80,
                    proto: Protocol::Tcp,
                    loopback_client: false,
                })
                .collect();
            RoutedNetwork::new("vm-test".into(), "tap-test".into(), mappings).needs_loopback_ip()
        };
        assert!(!needs(&[]));
        assert!(needs(&[None]));
        assert!(!needs(&[Some("::")]));
        assert!(!needs(&[Some("127.0.0.1"), Some("::1")]));
        assert!(needs(&[Some("::"), None]));
    }

    // --- --ipv6-address tests ---

    fn prefix(cidr: &str) -> (u128, u8) {
        RoutedNetwork::parse_ipv6_prefix(cidr).unwrap()
    }

    #[test]
    fn a_requested_address_must_lie_inside_the_prefix_in_use() {
        let (network, len) = prefix("2001:db8:0:1::/64");
        let check = |address: &str| {
            check_requested_address(network, len, address.parse().unwrap(), "test")
                .map_err(|error| error.to_string())
        };
        assert!(check("2001:db8:0:1::2").is_ok());
        assert!(check("2001:db8:0:1:ffff:ffff:ffff:ffff").is_ok());
        let outside = check("2001:db8:0:2::2").unwrap_err();
        assert!(
            outside.contains("outside 2001:db8:0:1::/64"),
            "the refusal names the prefix: {outside}"
        );

        let (network, len) = prefix("2001:db8:0:1:0:0:5:0/112");
        assert!(check_requested_address(
            network,
            len,
            "2001:db8:0:1::5:3".parse().unwrap(),
            "test"
        )
        .is_ok());
        assert!(check_requested_address(
            network,
            len,
            "2001:db8:0:1::6:3".parse().unwrap(),
            "test"
        )
        .is_err());
    }

    #[test]
    fn a_requested_address_may_not_be_the_prefix_suffix_zero_or_one() {
        let (network, len) = prefix("2001:db8:0:1::/64");
        for reserved in ["2001:db8:0:1::", "2001:db8:0:1::1"] {
            let error = check_requested_address(network, len, reserved.parse().unwrap(), "test")
                .unwrap_err()
                .to_string();
            assert!(error.contains("reserved"), "{reserved}: {error}");
        }
    }

    #[test]
    fn only_routed_networking_takes_an_address() {
        use crate::firecracker::FcNetworkMode;
        let address = Some("2001:db8::5".parse().unwrap());
        assert!(require_routed_for_address(FcNetworkMode::Routed, address).is_ok());
        for (mode, name) in [
            (FcNetworkMode::Bridged, "bridged"),
            (FcNetworkMode::Rootless, "rootless"),
        ] {
            let error = require_routed_for_address(mode, address)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("only valid with routed networking") && error.contains(name),
                "{error}"
            );
            assert!(require_routed_for_address(mode, None).is_ok());
        }
    }

    fn leased(attempt: LeaseAttempt) -> Option<AddressLease> {
        match attempt {
            LeaseAttempt::Leased(lease) => Some(lease),
            LeaseAttempt::Held { .. } => None,
        }
    }

    /// Two VMs asking for one address: the second is refused while the first holds it,
    /// in any spelling, and gets it once the first lets go.
    #[test]
    fn an_address_is_leased_to_one_vm_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let address: std::net::Ipv6Addr = "2001:db8::5".parse().unwrap();
        let first = leased(lease_address(dir.path(), address, "vm-a").unwrap()).expect("free");
        let same: std::net::Ipv6Addr = "2001:0db8:0:0::0005".parse().unwrap();
        assert!(
            leased(lease_address(dir.path(), same, "vm-b").unwrap()).is_none(),
            "a held address must not be leased again"
        );
        assert!(
            leased(lease_address(dir.path(), "2001:db8::6".parse().unwrap(), "vm-b").unwrap())
                .is_some()
        );
        drop(first);
        assert!(
            !dir.path().join("2001:db8::5.lock").exists(),
            "a released lease leaves no file"
        );
        assert!(leased(lease_address(dir.path(), same, "vm-b").unwrap()).is_some());
    }

    /// A VM refused an address learns who holds it from the lease itself, so the refusal
    /// can name the holder before the holder has recorded its address anywhere else.
    #[test]
    fn a_refused_lease_names_its_holder() {
        let dir = tempfile::tempdir().unwrap();
        let address: std::net::Ipv6Addr = "2001:db8::8".parse().unwrap();
        let _held = leased(lease_address(dir.path(), address, "vm-holder").unwrap()).unwrap();
        for _ in 0..2 {
            match lease_address(dir.path(), address, "vm-other").unwrap() {
                LeaseAttempt::Held { holder } => assert_eq!(
                    holder,
                    Some(LeaseHolder {
                        pid: std::process::id(),
                        vm_id: "vm-holder".to_string()
                    }),
                    "a contender must read the holder, and must not erase it for the next one"
                ),
                LeaseAttempt::Leased(_) => panic!("a held address was leased again"),
            }
        }
    }

    /// A lease taken while another VM's sweep holds the lease file is not refused. The
    /// sweep (`remove_abandoned_leases`) locks every file it may remove, including one a
    /// VM has just created and not yet locked; that VM's lock then failed and it reported
    /// the address held by nobody. Here the sweep is played by a thread that holds the
    /// table the way a sweep does (exclusively), locks the file, removes it and lets go.
    #[test]
    fn a_lease_taken_during_another_vms_sweep_is_not_refused() {
        use nix::fcntl::{Flock, FlockArg};
        let dir = tempfile::tempdir().unwrap();
        let address: std::net::Ipv6Addr = "2001:db8::9".parse().unwrap();
        let path = dir.path().join(format!("{address}.lock"));
        let (locked, wait_locked) = std::sync::mpsc::channel();
        let sweep = {
            let (dir, path) = (dir.path().to_path_buf(), path.clone());
            std::thread::spawn(move || {
                let table = crate::sweep::table::exclusive(&dir).unwrap();
                let file = std::fs::OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .write(true)
                    .open(&path)
                    .unwrap();
                let lock = Flock::lock(file, FlockArg::LockExclusiveNonblock).unwrap();
                locked.send(()).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(300));
                std::fs::remove_file(&path).unwrap();
                drop(lock);
                drop(table);
            })
        };
        wait_locked.recv().unwrap();
        let attempt = lease_address(dir.path(), address, "vm-new").unwrap();
        sweep.join().unwrap();
        assert!(
            leased(attempt).is_some(),
            "a lease taken while a sweep held the file was refused"
        );
    }

    /// A lease is held by the process, so a process that dies releases it with no
    /// cleanup. The lock is taken by a shell that then execs `sleep` (one process holding
    /// the descriptor), which is then SIGKILLed.
    #[test]
    fn a_killed_holder_releases_its_lease() {
        let dir = tempfile::tempdir().unwrap();
        let address: std::net::Ipv6Addr = "2001:db8::7".parse().unwrap();
        let mut holder = hold_in_child(&dir.path().join(format!("{address}.lock")));
        assert!(leased(lease_address(dir.path(), address, "vm-b").unwrap()).is_none());
        holder.kill();
        assert!(leased(lease_address(dir.path(), address, "vm-b").unwrap()).is_some());
    }

    /// A child process holding a lease file's lock, SIGKILLed when dropped so a failed
    /// assertion leaves no holder (with the test runner's inherited descriptors) behind.
    struct ChildHolder(std::process::Child);

    impl ChildHolder {
        fn kill(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    impl Drop for ChildHolder {
        fn drop(&mut self) {
            self.kill();
        }
    }

    /// Lock `path` from a child process that holds it until it is killed (a shell that
    /// execs `sleep`, so one process holds the descriptor).
    fn hold_in_child(path: &std::path::Path) -> ChildHolder {
        use std::io::BufRead;
        let mut holder = std::process::Command::new("bash")
            .args([
                "-c",
                "exec 9>\"$1\" && flock 9 && echo locked && exec sleep 600",
                "holder",
                path.to_str().unwrap(),
            ])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufReader::new(holder.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line.trim(), "locked");
        ChildHolder(holder)
    }

    /// A killed holder's lease file is removed by the first lease of any address that is
    /// taken an interval or more after the last sweep began, and a live holder's is kept
    /// (#1147). A lease inside the interval removes nothing and does not list the directory
    /// (#2202). The killed holders are a file nobody ever locked and a child that locked
    /// its file and was SIGKILLed; the live ones are a child and a lease of this process.
    #[test]
    fn a_lease_removes_the_files_of_killed_holders_when_a_sweep_is_due() {
        let dir = tempfile::tempdir().unwrap();
        let file = |address: &str| dir.path().join(format!("{address}.lock"));
        let hour = std::time::Duration::from_secs(3600);
        let lease = |address: &str, vm_id: &str| {
            leased(
                lease_address_sweeping(dir.path(), address.parse().unwrap(), vm_id, hour).unwrap(),
            )
        };
        let left = || {
            let mut left: Vec<String> = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            left.sort();
            left
        };

        // The first lease finds no stamp, sweeps an empty directory and stamps.
        let _ours = lease("2001:db8::13", "vm-c").unwrap();
        std::fs::write(file("2001:db8::10"), "4242 vm-gone\n").unwrap();
        hold_in_child(&file("2001:db8::11")).kill();
        let _live = hold_in_child(&file("2001:db8::12"));
        // Not a lease file: left alone.
        std::fs::write(dir.path().join("README"), "").unwrap();

        // A lease inside the interval: no sweep.
        let _new = lease("2001:db8::14", "vm-d").unwrap();
        assert_eq!(
            left(),
            [
                ".sweep-lock",
                ".sweep-stamp",
                "2001:db8::10.lock",
                "2001:db8::11.lock",
                "2001:db8::12.lock",
                "2001:db8::13.lock",
                "2001:db8::14.lock",
                "README"
            ]
        );

        // The interval has passed: the next lease sweeps.
        let table = crate::sweep::open_dir(dir.path()).unwrap();
        crate::sweep::set_stamp(
            &crate::sweep::Place::new(&table, dir.path()),
            hour + std::time::Duration::from_secs(1),
        )
        .unwrap();
        let _next = lease("2001:db8::15", "vm-f").unwrap();
        assert_eq!(
            left(),
            [
                ".sweep-lock",
                ".sweep-stamp",
                "2001:db8::12.lock",
                "2001:db8::13.lock",
                "2001:db8::14.lock",
                "2001:db8::15.lock",
                "README"
            ],
            "only the files of live holders, and the new lease, may remain"
        );
        // The live holder still holds its address.
        assert!(lease("2001:db8::12", "vm-e").is_none());
    }

    /// The address leases as a caller of the sweep (`crate::sweep::testing`): a lease
    /// directory, lease files of killed and of live holders, and what a start's lease does.
    struct LeasesOfAHost {
        dir: tempfile::TempDir,
        taken: std::sync::atomic::AtomicU32,
        held: std::sync::Mutex<Vec<AddressLease>>,
    }

    impl crate::sweep::testing::Caller for LeasesOfAHost {
        const SWEEP: &'static Sweep = &crate::sweep::ROUTED_LEASES;

        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
                taken: std::sync::atomic::AtomicU32::new(1),
                held: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn abandon(&self, n: usize) -> std::path::PathBuf {
            // A killed holder's file: its lock went with the process.
            let file = self.dir.path().join(format!("2001:db8:dead::{n:x}.lock"));
            std::fs::write(&file, "4242 vm-gone\n").unwrap();
            file
        }

        fn live(&self, n: usize) -> (std::path::PathBuf, Box<dyn std::any::Any>) {
            let file = self.dir.path().join(format!("2001:db8:a11e::{n:x}.lock"));
            let holder = crate::sweep::testing::hold_from_another_process(&file);
            (file, Box::new(holder))
        }

        fn start(&self, every: std::time::Duration) {
            let n = self.taken.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let address = format!("2001:db8:5::{n:x}").parse().unwrap();
            let lease = leased(
                lease_address_sweeping(self.dir.path(), address, "vm-start", every).unwrap(),
            )
            .expect("an address nobody holds");
            self.held.lock().unwrap().push(lease);
        }

        fn with_place<R>(&self, f: impl FnOnce(&crate::sweep::Place) -> R) -> R {
            let table = crate::sweep::open_dir(self.dir.path()).unwrap();
            f(&crate::sweep::Place::new(&table, self.dir.path()))
        }

        fn listed(&self) -> Vec<std::path::PathBuf> {
            vec![self.dir.path().to_path_buf()]
        }

        fn table(&self) -> Option<std::path::PathBuf> {
            Some(self.dir.path().to_path_buf())
        }
    }

    crate::sweep::testing::caller_matrix!(LeasesOfAHost);
    crate::sweep::testing::table_matrix!(LeasesOfAHost);

    /// A VM torn down to be restored in this process hands over the listeners of the
    /// mappings that name a host address, and closes those on its own loopback IP: that
    /// address returns to the pool with the VM's state, and a listener kept on it would
    /// refuse the bind of another VM given it before the restore binds (#1025).
    #[tokio::test]
    async fn a_handover_keeps_host_address_listeners_and_closes_loopback_ones() {
        let mapping = |host_ip: Option<&str>| PortMapping {
            host_ip: host_ip.map(str::to_string),
            host_port: 0,
            guest_port: 80,
            proto: Protocol::Tcp,
            loopback_client: false,
        };
        let mappings = vec![mapping(Some("127.0.0.1")), mapping(None)];
        let mut net = RoutedNetwork::new("vm-test".into(), "tap-test".into(), mappings.clone());
        net.port_listeners =
            tcp_proxy::bind_port_forwards("127.0.0.1", &mappings, Default::default()).unwrap();
        let named = net.port_listeners[0].local_addr().unwrap();
        let on_loopback = net.port_listeners[1].local_addr().unwrap();

        let handed = net.take_port_listeners();
        assert_eq!(handed[0].local_addr().unwrap(), named);
        let refused = std::net::TcpStream::connect(on_loopback)
            .expect_err("the listener on the VM's loopback IP must be closed");
        assert_eq!(refused.kind(), std::io::ErrorKind::ConnectionRefused);
        std::net::TcpStream::connect(named).expect("the handed listener still listens");
    }

    /// A published host address that is in use fails setup before setup creates
    /// anything: no namespace, veth pair, route, proxy NDP entry or ip6tables rule
    /// (#1025). Setup does not undo what it created, so a bind late in setup would leave
    /// the namespace and the veth for `cleanup` to remove.
    #[cfg(feature = "privileged-tests")]
    #[tokio::test]
    async fn a_host_address_in_use_fails_setup_before_anything_exists() {
        let squatter = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = squatter.local_addr().unwrap();
        let vm_id = format!("vm-{}", uuid::Uuid::new_v4().simple());
        let owners = tempfile::tempdir().unwrap();
        let _owner = crate::reclaim::Owner::begin_in(owners.path(), &vm_id).unwrap();
        let mut net = RoutedNetwork::new(
            vm_id.clone(),
            "tap-unused".to_string(),
            vec![PortMapping {
                host_ip: Some(taken.ip().to_string()),
                host_port: taken.port(),
                guest_port: 80,
                proto: Protocol::Tcp,
                loopback_client: false,
            }],
        )
        // A documentation prefix: what a late bind creates is routed nowhere.
        .with_ipv6_prefix("2001:db8:1025::/64".to_string());

        let error = format!(
            "{:#}",
            net.setup().await.expect_err("the address is in use")
        );
        let created = (
            net.namespace_id().map(str::to_string),
            net.host_veth.clone(),
        );
        net.cleanup().await.unwrap();

        assert_eq!(
            created,
            (None, None),
            "setup created a namespace and veth before binding the host listeners: {error}"
        );
        assert!(error.contains(&taken.to_string()), "{error}");
    }

    /// An address the host itself holds has its /128 only in table `local`, and the
    /// collision check must see it, or `--ipv6-address` could give a VM the host's own
    /// address. Gated on privileged-tests: the lanes that run it run routed VMs, so the
    /// host has a global IPv6 address.
    #[cfg(feature = "privileged-tests")]
    #[tokio::test]
    async fn the_hosts_own_address_counts_as_routed() {
        let output = std::process::Command::new("ip")
            .args(["-6", "addr", "show", "scope", "global"])
            .output()
            .unwrap();
        let listing = String::from_utf8_lossy(&output.stdout);
        let own = listing
            .lines()
            .find_map(|line| line.trim().strip_prefix("inet6 "))
            .and_then(|rest| rest.split('/').next())
            .expect("a host that runs routed VMs has a global IPv6 address")
            .to_string();
        assert!(
            host_route_for(&own).await.unwrap().is_some(),
            "the host's own address was not found as a route"
        );
        assert!(host_route_for("2001:db8:ffff::77").await.unwrap().is_none());
    }

    /// The rule is added where `setup` finds the uplink, with the uplink it found and not
    /// the name it falls back to. Nothing removes the rule: `cleanup` drops the lease as it
    /// always did, and the rule's code runs no `-D` and never takes the lease table.
    #[test]
    fn the_hairpin_rule_is_added_with_the_detected_uplink_and_never_removed() {
        let source = include_str!("routed.rs");
        let setup = &source[source.find("    async fn setup(&mut self)").unwrap()..];
        let detected = setup
            .find("let detected_iface = detect_default_ipv6_interface().await;")
            .unwrap();
        let held = setup
            .find("hold_hairpin_rule(lease_dir, network, prefix_len, detected_iface.as_deref())")
            .unwrap();
        assert!(detected < held);
        let cleanup = &source[source.find("    async fn cleanup(&mut self)").unwrap()..];
        let cleanup = &cleanup[..cleanup.find("\n    fn take_port_listeners").unwrap()];
        assert_eq!(cleanup.matches("self.address_lease.take();").count(), 2);
        let rule = &source[source.find("const HAIRPIN_CHAIN").unwrap()..];
        let rule = &rule[..rule
            .find("/// Detect the default IPv6 outgoing interface")
            .unwrap()];
        assert!(
            !rule.contains("\"-D\""),
            "the hairpin rule is removed somewhere"
        );
        assert!(!rule.contains("sweep::table::") && !rule.contains("lease_address("));
    }

    /// The rule reads devices and a destination, and nothing that attaches connection
    /// tracking or looks at a route.
    #[test]
    fn the_hairpin_rule_matches_only_uplink_to_uplink_for_the_prefix() {
        assert_eq!(
            hairpin_rule("up0", "2001:db8:2109::/64").join(" "),
            "-i up0 -o up0 -d 2001:db8:2109::/64 -j REJECT --reject-with icmp6-addr-unreachable"
        );
    }

    /// The host's route goes on every way through cleanup: a veth whose deletion fails keeps
    /// its route, and nothing records it any more.
    #[test]
    fn cleanup_removes_the_route_whether_or_not_it_leaves_the_veth() {
        let source = include_str!("routed.rs");
        let cleanup = &source[source.find("    async fn cleanup(&mut self)").unwrap()..];
        // At the function's own indentation, so under no condition.
        let route = "\n        if let Err(e) = self.remove_host_route() {";
        let route = cleanup.find(route).expect("the route goes unconditionally");
        assert!(route < cleanup.find("self.delete_veth().await").unwrap());
    }

    /// Cleanup leaves the veth to the kernel only in a process that said it exits next. Its
    /// route and the namespace's name are gone when cleanup returns, and the veth goes when
    /// the last holder of the namespace does. In any other process the veth is gone too, even
    /// while something still holds the namespace. No TCP socket is left to be such a holder. A
    /// veth that was left is deleted when a process of the VM turns out to be still there.
    ///
    /// RED BEFORE the sockets were destroyed: FIN-WAIT-1 after cleanup.
    #[cfg(feature = "privileged-tests")]
    #[tokio::test]
    async fn a_veth_left_to_the_kernel_has_no_route_and_goes_with_its_namespace() {
        use crate::network::rtnl::link_index;
        let route = |address: &str| {
            let out = std::process::Command::new("ip")
                .args(["-6", "route", "show", &format!("{address}/128")])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        for (leaves, stays, name, address) in [
            (true, false, "fcvm-test-left", "2001:db8:51ef::7"),
            (false, false, "fcvm-test-gone", "2001:db8:51ef::8"),
            (true, true, "fcvm-test-stay", "2001:db8:51ef::9"),
        ] {
            let host_veth = format!("{}-h", &name[5..]);
            assert_eq!(
                namespace::create_namespace(name).await.unwrap(),
                namespace::NamespaceCreation::Created
            );
            veth::create_veth_pair(&host_veth, "peer0", name)
                .await
                .unwrap();
            let index = link_index(&host_veth).unwrap();
            let up = std::process::Command::new("ip")
                .args(["link", "set", &host_veth, "up"])
                .status()
                .unwrap();
            assert!(up.success());
            super::super::rtnl::Rtnl::open()
                .unwrap()
                .add_device_route(address.parse().unwrap(), 128, index)
                .unwrap();
            assert!(route(address).contains(&host_veth));
            // holds the namespace as the VM's last process does
            let holder = std::fs::File::open(namespace::namespace_path(name)).unwrap();
            // a connection of a relay whose peer is gone: closed, and its FIN is not answered
            namespace::exec_in_namespace_checked(name, &["ip", "link", "set", "lo", "up"])
                .await
                .unwrap();
            let connection = namespace::within_namespace(name, || {
                let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
                let client = std::net::TcpStream::connect(listener.local_addr()?)?;
                Ok((client, listener.accept()?.0))
            })
            .await
            .unwrap();
            namespace::exec_in_namespace_checked(name, &["ip", "link", "set", "lo", "down"])
                .await
                .unwrap();
            drop(connection);
            let sockets = || {
                let fd = std::os::fd::AsRawFd::as_raw_fd(&holder);
                let out = std::process::Command::new("nsenter")
                    .arg(format!("--net=/proc/{}/fd/{fd}", std::process::id()))
                    .args(["ss", "-tanH"])
                    .output()
                    .unwrap();
                assert!(out.status.success(), "{out:?}");
                String::from_utf8(out.stdout).unwrap()
            };
            assert!(sockets().contains("FIN-WAIT-1"), "{}", sockets());

            let mut network = RoutedNetwork::new(name.into(), "tap0".into(), Vec::new());
            network.ipv6_prefix = Some("2001:db8:51ef::/64".into());
            network.default_iface = Some("lo".into());
            network.vm_ipv6 = Some(address.into());
            network.host_veth = Some(host_veth.clone());
            network.namespace_id = Some(name.into());
            if leaves {
                network.leave_link_to_kernel();
            }
            network.cleanup().await.unwrap();

            assert_eq!(sockets(), "", "a socket keeps the namespace");
            assert_eq!(route(address), "");
            assert!(!namespace::namespace_path(name).exists());
            assert_eq!(link_index(&host_veth).is_ok(), leaves);
            if stays {
                // A process of the VM did not exit, and holds the namespace.
                network.delete_left_link().await;
                assert!(link_index(&host_veth).is_err(), "{host_veth} is left");
            }
            drop(holder);
            let started = std::time::Instant::now();
            while link_index(&host_veth).is_ok() {
                assert!(
                    started.elapsed().as_secs() < 120,
                    "{host_veth} outlived its namespace"
                );
                tokio::task::yield_now().await;
            }
        }
    }

    /// A stand-in for `ip6tables`: a shell script with `body`. Its third argument is the
    /// action (`-w 2 -C FORWARD ...`).
    fn stand_in(dir: &std::path::Path, name: &str, body: &str) -> std::ffi::OsString {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.into_os_string()
    }

    const QUICK: std::time::Duration = std::time::Duration::from_secs(5);

    /// The first launch of a prefix checks for the rule, adds it when it is missing and
    /// records the uplink. A launch that finds its uplink recorded runs nothing. A failed
    /// add records nothing, so the next launch tries again.
    #[tokio::test]
    async fn a_launch_that_finds_its_uplink_recorded_runs_no_process() {
        let dir = tempfile::tempdir().unwrap();
        let ran = dir.path().join("ran");
        let actions = || std::fs::read_to_string(&ran).unwrap_or_default();
        let logged = format!("echo \"$3\" >> {}", ran.display());
        let (vms, len) = prefix("2001:db8:2109::/64");
        let record = hairpin_record(dir.path(), vms, len);

        // the add fails: nothing is recorded, and the next launch runs both again
        let failing = stand_in(dir.path(), "failing", &format!("{logged}; exit 1"));
        for _launch in 0..2 {
            hold_hairpin_rule_with(&failing, QUICK, dir.path(), vms, len, Some("lo")).await;
        }
        assert_eq!(actions(), "-C\n-I\n-C\n-I\n");
        assert_eq!(std::fs::read_to_string(&record).unwrap(), "");

        // the rule is missing and the add works
        std::fs::remove_file(&ran).unwrap();
        let adding = stand_in(
            dir.path(),
            "adding",
            &format!("{logged}; [ \"$3\" = -C ] && exit 1; exit 0"),
        );
        hold_hairpin_rule_with(&adding, QUICK, dir.path(), vms, len, Some("lo")).await;
        assert_eq!(actions(), "-C\n-I\n");
        assert_eq!(std::fs::read_to_string(&record).unwrap(), "lo\n");
        for _launch in 0..3 {
            hold_hairpin_rule_with(&adding, QUICK, dir.path(), vms, len, Some("lo")).await;
        }
        assert_eq!(
            actions(),
            "-C\n-I\n",
            "a launch with its uplink recorded ran ip6tables"
        );

        // a rule already there (a launch killed before it recorded it, or an operator's)
        // is recorded and not added twice
        let (other, len) = prefix("2001:db8:2110::/64");
        std::fs::remove_file(&ran).unwrap();
        let present = stand_in(dir.path(), "present", &format!("{logged}; exit 0"));
        hold_hairpin_rule_with(&present, QUICK, dir.path(), other, len, Some("lo")).await;
        assert_eq!(actions(), "-C\n");
        assert_eq!(
            std::fs::read_to_string(hairpin_record(dir.path(), other, len)).unwrap(),
            "lo\n"
        );
        // the sweep every lease runs leaves the records
        let lease = leased(
            lease_address(dir.path(), "2001:db8:2109::5".parse().unwrap(), "vm-test").unwrap(),
        )
        .unwrap();
        assert!(record.exists());
        drop(lease);
    }

    /// No rule for a device that does not exist, and none when no uplink was detected:
    /// `ip6tables` is not run and nothing is recorded.
    #[tokio::test]
    async fn no_rule_is_added_for_a_missing_device_or_an_undetected_uplink() {
        let dir = tempfile::tempdir().unwrap();
        let ran = dir.path().join("ran");
        let program = stand_in(
            dir.path(),
            "logging",
            &format!("echo \"$3\" >> {}; exit 0", ran.display()),
        );
        let (vms, len) = prefix("2001:db8:2109::/64");
        hold_hairpin_rule_with(&program, QUICK, dir.path(), vms, len, Some("nosuch0")).await;
        hold_hairpin_rule_with(&program, QUICK, dir.path(), vms, len, None).await;
        assert!(
            !ran.exists(),
            "ip6tables ran for an uplink that is not there"
        );
        assert!(!hairpin_record(dir.path(), vms, len).exists());
    }

    /// An `ip6tables` that does not return (the xtables lock held by something else, or
    /// anything else) holds up nothing but the one launch that runs it, and that one for
    /// the bound: a second launch of the prefix takes its lease and goes on at once, on the
    /// same runtime thread, and the first is back after one bound with nothing recorded.
    ///
    /// RED WITH THE LEASE TABLE LOCKED ACROSS THE CALL: the second launch's lease waits.
    /// RED WITHOUT THE BOUND: the first launch is back when the program is.
    #[tokio::test]
    async fn a_stuck_ip6tables_holds_up_no_lease_and_no_second_launch() {
        const BOUND: std::time::Duration = std::time::Duration::from_secs(2);
        let dir = tempfile::tempdir().unwrap();
        let stuck = stand_in(dir.path(), "stuck", "exec sleep 20");
        let (vms, len) = prefix("2001:db8:2109::/64");
        let started = std::time::Instant::now();
        let first = {
            let (stuck, dir) = (stuck.clone(), dir.path().to_path_buf());
            tokio::spawn(async move {
                hold_hairpin_rule_with(&stuck, BOUND, &dir, vms, len, Some("lo")).await
            })
        };
        // the first launch is inside its `ip6tables -C`
        tokio::time::sleep(BOUND / 5).await;
        let attempt = {
            let dir = dir.path().to_path_buf();
            tokio::time::timeout(
                BOUND / 5,
                tokio::task::spawn_blocking(move || {
                    lease_address(&dir, "2001:db8:2109::6".parse().unwrap(), "vm-second")
                }),
            )
            .await
            .expect("the second launch's lease waited for the first launch's ip6tables")
            .unwrap()
            .unwrap()
        };
        let lease = leased(attempt).unwrap();
        // The second launch's own look at the rule: it never waits, so the first, on the
        // same runtime thread, has not moved.
        hold_hairpin_rule_with(&stuck, BOUND, dir.path(), vms, len, Some("lo")).await;
        assert!(
            !first.is_finished(),
            "the second launch waited for the first"
        );
        first.await.unwrap();
        let took = started.elapsed();
        assert!(
            took >= BOUND && took < BOUND * 4,
            "the first launch was back after {took:?}"
        );
        assert_eq!(
            std::fs::read_to_string(hairpin_record(dir.path(), vms, len)).unwrap(),
            ""
        );
        drop(lease);
    }

    /// A network of namespaces for the hairpin rule's tests: a router `r`, two hosts `h1`
    /// and `h2` each on a link of its own to the router, and a VM behind each host.
    ///
    /// ```text
    ///   v1 (2001:db8:d::7) -- h1 (2001:db8:a1::1) -- r -- (2001:db8:a2::1) h2 -- v2 (2001:db8:b::22)
    /// ```
    ///
    /// The router routes `2001:db8:d::/64` to h1 (a prefix delegated to one host), holds
    /// `2001:db8:b::/64` on-link towards h2, which answers neighbour solicitations for v2
    /// there (a prefix shared on the link, with proxy NDP), and holds `2001:db8:c::9`
    /// itself. Each host's default route is the router, and its uplink is `uplink`.
    ///
    /// The namespaces have no names. Each is one a thread of the test made for itself and
    /// is held by a descriptor here, and every device is made inside one of them, so
    /// nothing is in the host's namespace and everything goes with the test process,
    /// however it ends.
    #[cfg(feature = "privileged-tests")]
    struct Lan(std::collections::HashMap<&'static str, std::sync::Arc<std::fs::File>>);

    #[cfg(feature = "privileged-tests")]
    impl Lan {
        fn build() -> Lan {
            let mut namespaces = std::collections::HashMap::new();
            for name in ["r", "h1", "h2", "v1", "v2"] {
                let namespace = std::thread::spawn(|| {
                    nix::sched::unshare(nix::sched::CloneFlags::CLONE_NEWNET).unwrap();
                    std::fs::File::open("/proc/thread-self/ns/net").unwrap()
                })
                .join()
                .unwrap();
                namespaces.insert(name, std::sync::Arc::new(namespace));
            }
            let lan = Lan(namespaces);
            for name in ["r", "h1", "h2", "v1", "v2"] {
                lan.ip(name, &["link", "set", "dev", "lo", "up"]);
            }
            // (one end, its namespace, its addresses, the other end, its namespace, its addresses)
            let links: [(&str, &str, &[&str], &str, &str, &[&str]); 4] = [
                (
                    "r1",
                    "r",
                    &["2001:db8:a1::ff/64"],
                    "uplink",
                    "h1",
                    &["2001:db8:a1::1/64"],
                ),
                (
                    "r2",
                    "r",
                    &["2001:db8:a2::ff/64"],
                    "uplink",
                    "h2",
                    &["2001:db8:a2::1/64"],
                ),
                (
                    "vm",
                    "h1",
                    &["fd00:1::1/64"],
                    "eth0",
                    "v1",
                    &["fd00:1::2/64", "2001:db8:d::7/128"],
                ),
                (
                    "vm",
                    "h2",
                    &["fd00:2::1/64"],
                    "eth0",
                    "v2",
                    &["fd00:2::2/64", "2001:db8:b::22/128"],
                ),
            ];
            for (a, a_ns, a_addrs, b, b_ns, b_addrs) in links {
                // made in the first namespace, its other end moved to the second
                lan.ip(
                    a_ns,
                    &["link", "add", a, "type", "veth", "peer", "name", "hp-peer"],
                );
                let there = lan.path(b_ns);
                lan.ip(
                    a_ns,
                    &["link", "set", "dev", "hp-peer", "netns", &there, "name", b],
                );
                for (ns, device, addrs) in [(a_ns, a, a_addrs), (b_ns, b, b_addrs)] {
                    lan.ip(ns, &["link", "set", "dev", device, "up"]);
                    for addr in addrs {
                        lan.ip(ns, &["-6", "addr", "add", addr, "dev", device, "nodad"]);
                    }
                }
            }
            for host in ["r", "h1", "h2"] {
                lan.sysctl(host, "net/ipv6/conf/all/forwarding", "1");
            }
            let route =
                |ns, args: &[&str]| lan.ip(ns, &[&["-6", "route", "add"][..], args].concat());
            route(
                "h1",
                &["default", "via", "2001:db8:a1::ff", "dev", "uplink"],
            );
            route(
                "h2",
                &["default", "via", "2001:db8:a2::ff", "dev", "uplink"],
            );
            route("v1", &["default", "via", "fd00:1::1", "dev", "eth0"]);
            route("v2", &["default", "via", "fd00:2::1", "dev", "eth0"]);
            // a VM's /128 on each host, as routed mode adds it
            route("h1", &["2001:db8:d::7/128", "dev", "vm"]);
            route("h2", &["2001:db8:b::22/128", "dev", "vm"]);
            // the delegated prefix, the shared one with h2 answering for its VM, the router's own
            route(
                "r",
                &["2001:db8:d::/64", "via", "2001:db8:a1::1", "dev", "r1"],
            );
            route("r", &["2001:db8:b::/64", "dev", "r2"]);
            lan.sysctl("h2", "net/ipv6/conf/uplink/proxy_ndp", "1");
            lan.sysctl("h2", "net/ipv6/neigh/uplink/proxy_delay", "0");
            lan.ip(
                "h2",
                &[
                    "-6",
                    "neigh",
                    "add",
                    "proxy",
                    "2001:db8:b::22",
                    "dev",
                    "uplink",
                ],
            );
            lan.ip(
                "r",
                &[
                    "-6",
                    "addr",
                    "add",
                    "2001:db8:c::9/128",
                    "dev",
                    "lo",
                    "nodad",
                ],
            );
            lan
        }

        /// A path another process can open namespace `name` by.
        fn path(&self, name: &str) -> String {
            use std::os::fd::AsRawFd;
            format!(
                "/proc/{}/fd/{}",
                std::process::id(),
                self.0[name].as_raw_fd()
            )
        }

        /// Run `work` on a thread of its own inside namespace `name`. What it starts and
        /// the sockets it opens are in that namespace.
        fn within<T: Send + 'static>(
            &self,
            name: &str,
            work: impl FnOnce() -> T + Send + 'static,
        ) -> T {
            let namespace = self.0[name].clone();
            std::thread::spawn(move || {
                nix::sched::setns(&*namespace, nix::sched::CloneFlags::CLONE_NEWNET).unwrap();
                work()
            })
            .join()
            .unwrap()
        }

        /// Run a program inside namespace `name` and return what it printed.
        fn run(&self, name: &str, program: &'static str, args: &[&str]) -> String {
            let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
            self.within(name, move || {
                let out = std::process::Command::new(program)
                    .args(&args)
                    .output()
                    .unwrap();
                assert!(
                    out.status.success(),
                    "{program} {args:?}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                String::from_utf8_lossy(&out.stdout).to_string()
            })
        }

        fn ip(&self, name: &str, args: &[&str]) -> String {
            self.run(name, "ip", args)
        }

        fn sysctl(&self, name: &str, key: &'static str, value: &'static str) {
            self.within(name, move || {
                std::fs::write(format!("/proc/sys/{key}"), value).unwrap()
            })
        }

        /// A listener on port 9000 of every address of namespace `name`, which accepts and
        /// drops connections for as long as the test runs.
        fn listen(&self, name: &str) {
            let listener = self.within(name, || std::net::TcpListener::bind("[::]:9000").unwrap());
            std::thread::spawn(move || for _connection in listener.incoming() {});
        }

        /// One connection from namespace `from` to port 9000 of `address`.
        fn connect(&self, from: &str, address: &'static str) -> std::io::Result<()> {
            self.within(from, move || {
                let to = std::net::SocketAddr::new(address.parse().unwrap(), 9000);
                std::net::TcpStream::connect_timeout(&to, std::time::Duration::from_secs(5))
                    .map(drop)
            })
        }

        /// Packets `device` of namespace `name` has received.
        fn received(&self, name: &str, device: &str) -> u64 {
            let stats = self.ip(name, &["-j", "-s", "link", "show", "dev", device]);
            let stats: serde_json::Value = serde_json::from_str(&stats).unwrap();
            stats[0]["stats64"]["rx"]["packets"].as_u64().unwrap()
        }

        /// What a routed launch in namespace `name` does about the rule for `cidr`, with
        /// `uplink` the default interface it found.
        fn launch(&self, name: &str, dir: &std::path::Path, cidr: &str, uplink: &'static str) {
            let (network, len) = prefix(cidr);
            let dir = dir.to_path_buf();
            self.within(name, move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(hold_hairpin_rule(&dir, network, len, Some(uplink)))
            })
        }

        /// The hairpin rules in namespace `name`, as `ip6tables -S` prints them.
        fn hairpin_rules(&self, name: &str) -> Vec<String> {
            self.run(name, "ip6tables", &["-w", "-S", "FORWARD"])
                .lines()
                .filter(|rule| rule.contains("icmp6-addr-unreachable"))
                .map(str::to_string)
                .collect()
        }
    }

    /// #2109: a packet for an address of a prefix routed to the host, which no VM holds,
    /// went out of the uplink and came back until its hop limit ran out. With the rule the
    /// host answers it the first time it comes back, whether the network or the host itself
    /// sent it, and a VM's own address is reached as before. Later launches add no second
    /// rule, a launch with another uplink adds one for it beside the first, and passing
    /// traffic attaches no connection tracking.
    ///
    /// A connect in this network sends two SYNs. The answer to the first comes back inside
    /// the connect call, the namespaces being on one machine, and the kernel only notes an
    /// error that arrives while the caller holds the socket; the answer to the retransmitted
    /// one ends the connect. With the rule each SYN is on the host's uplink once.
    ///
    /// RED WITHOUT THE RULE: 64 to 66 packets on the host's uplink for one connect.
    #[cfg(feature = "privileged-tests")]
    #[test]
    fn a_packet_for_an_address_no_vm_holds_is_answered_the_first_time_it_comes_back() {
        const DELEGATED: &str = "2001:db8:d::/64";
        let lan = Lan::build();
        let records = tempfile::tempdir().unwrap();
        lan.listen("v1");
        let circled = |from: &str| {
            let before = lan.received("h1", "uplink");
            let refused = lan
                .connect(from, "2001:db8:d::5")
                .expect_err("nobody holds it");
            (
                lan.received("h1", "uplink") - before,
                refused.raw_os_error(),
            )
        };
        // the premise: without the rule the packet circles between h1 and the router
        let (packets, _) = circled("r");
        assert!(
            packets > 20,
            "the network does not loop here: {packets} packets"
        );

        lan.launch("h1", records.path(), DELEGATED, "uplink");
        for from in ["r", "h1"] {
            let (packets, error) = circled(from);
            assert!(
                packets <= 4,
                "a connect from {from} to an address no VM holds put {packets} packets on the \
                 host's uplink"
            );
            assert_eq!(error, Some(libc::EHOSTUNREACH), "from {from}");
        }
        // as `ip6tables -S` prints it, which puts the destination first
        const RULE: &str = "-A FORWARD -d 2001:db8:d::/64 -i uplink -o uplink -j REJECT \
                            --reject-with icmp6-addr-unreachable";
        assert_eq!(lan.hairpin_rules("h1"), [RULE]);
        // a VM's address: from the network, and from the host
        lan.connect("r", "2001:db8:d::7")
            .expect("the VM, from the network");
        lan.connect("h1", "2001:db8:d::7")
            .expect("the VM, from its host");

        // later launches add nothing
        let record = hairpin_record(records.path(), prefix(DELEGATED).0, 64);
        lan.launch("h1", records.path(), DELEGATED, "uplink");
        assert_eq!(lan.hairpin_rules("h1"), [RULE]);
        assert_eq!(std::fs::read_to_string(&record).unwrap(), "uplink\n");
        // a launch killed after adding the rule and before recording it: the next one
        // finds the rule and adds no second
        std::fs::remove_file(&record).unwrap();
        lan.launch("h1", records.path(), DELEGATED, "uplink");
        assert_eq!(lan.hairpin_rules("h1"), [RULE]);
        assert_eq!(std::fs::read_to_string(&record).unwrap(), "uplink\n");
        // the default route on another device: a rule for it beside the first, which stays
        lan.launch("h1", records.path(), DELEGATED, "vm");
        assert_eq!(
            lan.hairpin_rules("h1"),
            [
                "-A FORWARD -d 2001:db8:d::/64 -i vm -o vm -j REJECT --reject-with \
                 icmp6-addr-unreachable",
                RULE
            ]
        );
        assert_eq!(std::fs::read_to_string(&record).unwrap(), "uplink\nvm\n");
        lan.connect("r", "2001:db8:d::7")
            .expect("the VM, with both rules");

        // nothing above made the host track connections
        let tracked = lan.within("h1", || {
            std::fs::read_to_string("/proc/sys/net/netfilter/nf_conntrack_count")
                .unwrap_or_else(|_| "0".to_string())
        });
        assert_eq!(tracked.trim(), "0", "the rule attached connection tracking");
    }

    /// Two hosts share a prefix on their link, each answering neighbour solicitations for
    /// its own VMs, and their own addresses are outside it. Each runs a VM of the prefix,
    /// so each holds the rule. A host still reaches the other host's VM: what a host sends
    /// is not forwarded, so the rule does not see it.
    ///
    /// RED WITH AN UNREACHABLE ROUTE FOR THE PREFIX (what this rule replaced): h1 has no
    /// route to h2's VM but that one.
    #[cfg(feature = "privileged-tests")]
    #[test]
    fn hosts_sharing_a_prefix_still_reach_each_others_vms() {
        const SHARED: &str = "2001:db8:b::/64";
        let lan = Lan::build();
        let records = tempfile::tempdir().unwrap();
        lan.listen("v2");
        lan.connect("h1", "2001:db8:b::22")
            .expect("the test's premise");
        // each host's records are its own
        for host in ["h1", "h2"] {
            let records = records.path().join(host);
            std::fs::create_dir_all(&records).unwrap();
            lan.launch(host, &records, SHARED, "uplink");
            assert_eq!(lan.hairpin_rules(host).len(), 1);
        }
        lan.connect("h1", "2001:db8:b::22")
            .expect("h1 reaches h2's VM in the prefix they share");
        lan.connect("v1", "2001:db8:b::22")
            .expect("h1's VM reaches h2's VM in the prefix they share");
    }

    /// A prefix given by mistake, one the network does not route to this host, stays
    /// reachable from the host and from its VMs.
    ///
    /// RED WITH AN UNREACHABLE ROUTE FOR THE PREFIX: the host has no route to it left.
    #[cfg(feature = "privileged-tests")]
    #[test]
    fn a_prefix_given_by_mistake_stays_reachable() {
        const MISTAKEN: &str = "2001:db8:c::/64";
        let lan = Lan::build();
        let records = tempfile::tempdir().unwrap();
        lan.listen("r");
        lan.launch("h1", records.path(), MISTAKEN, "uplink");
        assert_eq!(lan.hairpin_rules("h1").len(), 1);
        lan.connect("h1", "2001:db8:c::9")
            .expect("the host reaches the prefix it was wrongly given");
        lan.connect("v1", "2001:db8:c::9")
            .expect("a VM reaches the prefix its host was wrongly given");
    }

    // --- parse_ipv6_prefix tests ---

    #[test]
    fn bare_four_group_shorthand_is_a_slash_64() {
        let (network, len) = RoutedNetwork::parse_ipv6_prefix("2600:1f1c:494:201").unwrap();
        assert_eq!(len, 64);
        assert_eq!(
            std::net::Ipv6Addr::from(network).to_string(),
            "2600:1f1c:494:201::"
        );
        assert!(RoutedNetwork::parse_ipv6_prefix("0:0:0:0").is_ok());
        assert!(RoutedNetwork::parse_ipv6_prefix("ffff:ffff:ffff:ffff").is_ok());
        assert!(RoutedNetwork::parse_ipv6_prefix("a:b:c:d").is_ok());
    }

    #[test]
    fn cidr_form_accepts_delegated_subnets_of_any_length() {
        // The devserver shape that motivated this: a /112 service subnet the
        // fabric routes to the host, exactly as /etc/fbwhoami-style config
        // reports it (full 8 groups, zeros written out).
        let (network, len) =
            RoutedNetwork::parse_ipv6_prefix("2803:6086:9892:947b:1feb:1cca:0002:0000/112")
                .unwrap();
        assert_eq!(len, 112);
        assert_eq!(
            std::net::Ipv6Addr::from(network).to_string(),
            "2803:6086:9892:947b:1feb:1cca:2:0"
        );

        // Compressed form of a /64.
        let (network, len) = RoutedNetwork::parse_ipv6_prefix("2600:1f1c:494:201::/64").unwrap();
        assert_eq!(len, 64);
        assert_eq!(
            std::net::Ipv6Addr::from(network).to_string(),
            "2600:1f1c:494:201::"
        );
    }

    #[test]
    fn cidr_form_rejects_bad_lengths_and_set_host_bits() {
        // Fewer than 8 host bits leaves no room for VM addresses.
        let err = RoutedNetwork::parse_ipv6_prefix("2600::/121").unwrap_err();
        assert!(err.to_string().contains("out of range"));
        let err = RoutedNetwork::parse_ipv6_prefix("2600::/0").unwrap_err();
        assert!(err.to_string().contains("out of range"));

        // Host bits set below the length is a confused caller, not a subnet.
        let err = RoutedNetwork::parse_ipv6_prefix("2600::1/64").unwrap_err();
        assert!(err.to_string().contains("host bits set"));

        // A 7-group non-address (the old Makefile-mangled form) must fail
        // with a message naming the address part.
        let err =
            RoutedNetwork::parse_ipv6_prefix("2803:6086:9892:947b:1feb:1cca:0002/112").unwrap_err();
        assert!(err.to_string().contains("is not an IPv6 address"));

        let err = RoutedNetwork::parse_ipv6_prefix("2600::/abc").unwrap_err();
        assert!(err.to_string().contains("is not a prefix length"));
    }

    #[test]
    fn shorthand_rejects_wrong_group_counts_and_bad_hex() {
        for bad in ["2600:1f1c:494", "2600:1f1c:494:201:abcd", "2600", ""] {
            let err = RoutedNetwork::parse_ipv6_prefix(bad).unwrap_err();
            assert!(
                err.to_string()
                    .contains("expected 4 colon-separated hex groups"),
                "{bad}: {err}"
            );
        }
        let err = RoutedNetwork::parse_ipv6_prefix("zzzz:1f1c:494:201").unwrap_err();
        assert!(err.to_string().contains("not valid hex"));
        let err = RoutedNetwork::parse_ipv6_prefix("2600::494:201").unwrap_err();
        assert!(err
            .to_string()
            .contains("each group must be 1-4 hex digits"));
        let err = RoutedNetwork::parse_ipv6_prefix("26000:1f1c:494:201").unwrap_err();
        assert!(err
            .to_string()
            .contains("each group must be 1-4 hex digits"));
        let err = RoutedNetwork::parse_ipv6_prefix("2600:1f1c:494:201:1:2:3:4").unwrap_err();
        assert!(err
            .to_string()
            .contains("expected 4 colon-separated hex groups"));
        let err = RoutedNetwork::parse_ipv6_prefix("2600:1f1c:494:201::1").unwrap_err();
        assert!(err
            .to_string()
            .contains("expected 4 colon-separated hex groups"));
    }

    #[test]
    fn vm_addresses_stay_inside_a_delegated_112() {
        let (network, len) =
            RoutedNetwork::parse_ipv6_prefix("2803:6086:9892:947b:1feb:1cca:2:0/112").unwrap();
        for vm in ["vm-a", "vm-b", "vm-c", "vm-d"] {
            let addr: std::net::Ipv6Addr = RoutedNetwork::generate_vm_ipv6(network, len, vm)
                .parse()
                .unwrap();
            let bits = u128::from(addr);
            assert_eq!(bits >> 16, network >> 16, "{vm} escaped the /112: {addr}");
            let suffix = bits & 0xffff;
            assert!(suffix >= 2, "{vm} landed on a reserved suffix: {addr}");
        }
    }

    // --- generate_vm_ipv6 tests ---

    #[test]
    fn test_generate_vm_ipv6_deterministic() {
        let a1 = RoutedNetwork::generate_vm_ipv6(NET_2600, 64, "vm-abc");
        let a2 = RoutedNetwork::generate_vm_ipv6(NET_2600, 64, "vm-abc");
        assert_eq!(a1, a2, "same inputs must produce same output");

        let b = RoutedNetwork::generate_vm_ipv6(NET_2600, 64, "vm-xyz");
        assert_ne!(a1, b, "different vm_ids must produce different addresses");

        let c = RoutedNetwork::generate_vm_ipv6(NET_2803, 64, "vm-abc");
        assert_ne!(a1, c, "different prefixes must produce different addresses");
    }

    #[test]
    fn test_generate_vm_ipv6_format() {
        let addr = RoutedNetwork::generate_vm_ipv6(NET_2600, 64, "vm-test");
        assert!(
            addr.starts_with("2600:1f1c:494:201:"),
            "address must start with prefix: {}",
            addr
        );
        // Should have 8 colon-separated groups total (4 prefix + 4 interface ID)
        let groups: Vec<&str> = addr.split(':').collect();
        assert_eq!(groups.len(), 8, "IPv6 must have 8 groups: {}", addr);
        // Each interface ID group should be valid hex
        for group in &groups[4..] {
            assert!(
                u16::from_str_radix(group, 16).is_ok(),
                "group '{}' is not valid hex in: {}",
                group,
                addr
            );
        }
    }

    // --- parse_host_ipv6 tests (deprecated address filtering) ---

    #[test]
    fn test_parse_host_ipv6_skips_deprecated() {
        let output = "\
2: eth0: <BROADCAST,MULTICAST,UP,LOWER_UP> mtu 9001 state UP
    inet6 2600:1f1c:494:201::1/64 scope global deprecated dynamic noprefixroute
       valid_lft 3552sec preferred_lft 0sec
    inet6 2803:6084:7058:46f6::1/64 scope global dynamic noprefixroute
       valid_lft 3552sec preferred_lft 3552sec";

        let result = RoutedNetwork::parse_host_ipv6(output, false);
        assert!(result.is_some(), "should find non-deprecated address");
        let (addr, prefix) = result.unwrap();
        assert_eq!(addr, "2803:6084:7058:46f6::1");
        assert_eq!(prefix, "2803:6084:7058:46f6");
    }

    #[test]
    fn test_parse_host_ipv6_skips_link_local_and_ula() {
        let output = "\
    inet6 fe80::1/64 scope global
    inet6 fd00::1/64 scope global
    inet6 2600:1f1c:494:201::5/64 scope global dynamic";

        let result = RoutedNetwork::parse_host_ipv6(output, false);
        assert!(result.is_some());
        let (addr, _) = result.unwrap();
        assert_eq!(addr, "2600:1f1c:494:201::5");
    }

    #[test]
    fn test_parse_host_ipv6_all_deprecated_returns_none() {
        let output = "\
    inet6 2600:1f1c:494:201::1/64 scope global deprecated dynamic
    inet6 2803:6084:7058:46f6::1/64 scope global deprecated dynamic";

        let result = RoutedNetwork::parse_host_ipv6(output, false);
        assert!(result.is_none(), "all deprecated should return None");
    }

    #[test]
    fn test_parse_host_ipv6_extracts_prefix() {
        let output = "    inet6 2600:1f1c:0494:0201::abcd/64 scope global dynamic";

        let result = RoutedNetwork::parse_host_ipv6(output, false);
        assert!(result.is_some());
        let (addr, prefix) = result.unwrap();
        assert_eq!(addr, "2600:1f1c:0494:0201::abcd");
        // Prefix is normalized through Ipv6Addr parsing (leading zeros stripped)
        assert_eq!(prefix, "2600:1f1c:494:201");
    }

    /// A launch takes ONE resolv.conf snapshot. Selecting the routed resolver
    /// from a second read at setup time lets the guest receive resolver B while
    /// its search domains and its snapshot key describe resolver A, and a
    /// cached snapshot then preserves that mismatch.
    ///
    /// 2001:db8::53 is the documentation range (RFC 3849). No host's
    /// resolv.conf names it, and the probe fallback can only return the AWS
    /// VPC resolver or None, so a second read of THIS machine cannot produce
    /// it. Returning it is therefore proof that the launch snapshot decided.
    /// Before the snapshot was threaded through, this returned whatever the
    /// host named at setup time (or None), never the argument.
    #[tokio::test]
    async fn routed_uses_the_launch_snapshot_resolver_not_a_second_read() {
        let from_snapshot = Some("2001:db8::53".to_string());
        assert_eq!(
            detect_ipv6_dns(from_snapshot.clone()).await,
            from_snapshot,
            "the resolver must come from the launch snapshot, not a fresh read"
        );
    }

    /// A restore never probes, whatever its snapshot recorded: with no
    /// resolver recorded, a probe on a VPC host would hand the clone's state,
    /// its reboot plan and any later snapshot a resolver its guest never
    /// booted with. A fresh launch probes only when its snapshot named none.
    #[test]
    fn only_a_fresh_launch_without_a_resolver_probes() {
        let given = Some("2001:db8::53".to_string());
        assert!(!probes_for_resolver(false, &given));
        assert!(probes_for_resolver(false, &None));
        assert!(!probes_for_resolver(true, &given));
        assert!(
            !probes_for_resolver(true, &None),
            "a restore must not probe"
        );
    }

    /// The probe fallback still runs, but only when the shared snapshot named
    /// no IPv6 resolver. Its result is whatever this host answers, so only the
    /// shape is asserted: it never invents a server the snapshot ruled out.
    #[tokio::test]
    async fn routed_probes_only_when_the_snapshot_named_no_ipv6_resolver() {
        let probed = detect_ipv6_dns(None).await;
        assert!(
            probed.is_none() || probed.as_deref() == Some(crate::network::AWS_VPC_IPV6_RESOLVER),
            "with no snapshot resolver the only outcomes are the AWS VPC probe \
             or nothing, got {probed:?}"
        );
    }
}
