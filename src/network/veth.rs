use anyhow::{Context, Result};
use tokio::process::Command;
use tracing::{debug, info, warn};

use super::namespace::exec_in_namespace;

/// The ports a restored guest mounts its NFS shares at, from `NFS_RESTORE_PORT`, each
/// forwarded to the host's nfsd in every clone namespace. fc-agent's
/// `types::NFS_RESTORE_PORT` and `NFS_RESTORE_PORTS` must match
/// (`nfs_restore_port_matches_fc_agent`).
pub const NFS_RESTORE_PORT: u16 = 20049;
pub const NFS_RESTORE_PORTS: u16 = 16;

/// In-Namespace NAT configuration for clone egress
///
/// When clones are restored from a snapshot, they all have the same guest IP
/// (e.g., 172.30.90.2). With In-Namespace NAT, each clone's namespace:
/// 1. Has br0 assigned the guest's expected gateway IP (172.30.90.1)
/// 2. Has veth1 assigned a unique IP in the 10.x.y.0/30 range
/// 3. NATs outgoing traffic to the veth1 IP via MASQUERADE
/// 4. DNATs incoming traffic from veth IP to guest IP (for health checks)
///
/// This eliminates the need for CONNMARK/policy routing in the host namespace.
pub struct InNamespaceNatConfig {
    /// Gateway IP to assign to br0 (e.g., 172.30.90.1)
    pub gateway_ip: String,
    /// Guest IP inside the VM (e.g., 172.30.90.2)
    pub guest_ip: String,
    /// Unique veth IP inside namespace (e.g., 10.0.1.2/30)
    pub veth_ip_cidr: String,
    /// Corresponding host-side veth IP (e.g., 10.0.1.1/30)
    pub host_veth_ip_cidr: String,
}

/// Whether an interface of this name exists in the calling namespace.
///
/// `/sys/class/net` is per network namespace, so this answers for the
/// namespace the caller is in.
pub fn link_exists(if_name: &str) -> bool {
    std::path::Path::new("/sys/class/net")
        .join(if_name)
        .exists()
}

/// The `ip link add` arguments for a veth pair whose two ends carry the given MACs.
///
/// Both MACs are set at creation. A veth the kernel gives a random MAC is
/// rewritten by systemd-udevd's default link policy (`MACAddressPolicy=persistent`
/// in 99-default.link) once udev handles the add event, and how long after the
/// add that lands depends on udev's queue. With a clone's traffic already flowing,
/// the namespace keeps the MAC it resolved first, and its frames then reach the host
/// addressed to a MAC the host veth no longer has: the host drops them as
/// PACKET_OTHERHOST. Seen on a bridged corpus run: the host veth sent the TLS
/// server flight from one MAC and its FIN, 10 s later, from another; every client
/// segment in between arrived as OTHERHOST, and the request failed with
/// ERR_EMPTY_RESPONSE. udev leaves a MAC set by userspace alone.
///
/// The guest end is created inside the VM's namespace (`netns` on the peer). Creating
/// it in the host namespace and moving it there afterwards (`ip link set ... netns`)
/// runs the kernel's `__dev_change_net_namespace`, which waits in `rcu_barrier()`
/// while it holds RTNL, and every other VM's network setup or teardown waits on
/// RTNL behind it. With four restores and four snapshots at once on a fleet host,
/// that move and the RTNL waits it caused made the veth and namespace step 184 ms
/// at the median against 101 ms with the end created in place (interleaved A/B,
/// 120 restores per arm).
///
/// Each end gets one queue each way. By default a veth gets one per possible CPU, and the
/// kernel creates every queue's sysfs objects while it holds RTNL: on a 96-CPU host on Linux
/// 7.3.3, `rtnl_newlink` for one pair took 15.8 to 44 ms with the default and 0.93 ms with
/// one queue (function_graph). fcvm's veths run neither XDP nor GRO, so a frame never picks a
/// queue: the extra queues cost every wake and teardown and carry nothing.
fn veth_add_args(
    host_veth: &str,
    guest_veth: &str,
    host_mac: &str,
    guest_mac: &str,
    ns_name: &str,
) -> Vec<String> {
    [
        "link",
        "add",
        host_veth,
        "address",
        host_mac,
        "numtxqueues",
        "1",
        "numrxqueues",
        "1",
        "type",
        "veth",
        "peer",
        "name",
        guest_veth,
        "address",
        guest_mac,
        "numtxqueues",
        "1",
        "numrxqueues",
        "1",
        "netns",
        ns_name,
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// Creates a veth pair with its guest side in a namespace
///
/// Creates a pair of virtual ethernet devices, each end with a MAC set at
/// creation (see `veth_add_args`), and returns their MACs as (host, guest). The
/// host side is in the root namespace and the guest side is created in the VM's
/// namespace.
pub async fn create_veth_pair(
    host_veth: &str,
    guest_veth: &str,
    ns_name: &str,
) -> Result<(String, String)> {
    let host_mac = super::types::generate_mac();
    let guest_mac = super::types::generate_mac();
    debug!(
        host = %host_veth,
        guest = %guest_veth,
        namespace = %ns_name,
        host_mac = %host_mac,
        guest_mac = %guest_mac,
        "creating veth pair"
    );

    let output = Command::new("ip")
        .args(veth_add_args(
            host_veth, guest_veth, &host_mac, &guest_mac, ns_name,
        ))
        .output()
        .await
        .context("executing ip link add veth")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("failed to create veth pair: {}", stderr);
    }

    Ok((host_mac, guest_mac))
}

/// How long `prepare_host_veth`'s iptables calls wait for the xtables lock: bridged starts
/// run them at the same time, and without `-w` iptables-legacy fails a call at once when
/// another holds the lock.
const XTABLES_WAIT_SECS: &str = "10";

/// Configures the host side of a veth pair, apart from its address: brings it up, adds
/// its FORWARD rule and turns on forwarding on it, and returns its index.
///
/// Everything here is this VM's own link and rule, so it runs before the subnet lock; the
/// address is assigned under the lock, where the candidate is checked
/// (`bridged::first_subnet_off_the_host`).
pub async fn prepare_host_veth(veth_name: &str) -> Result<u32> {
    debug!(veth = %veth_name, "configuring host veth");

    let index = super::rtnl::link_index(veth_name)
        .with_context(|| format!("looking up the index of host veth {veth_name}"))?;
    super::rtnl::Rtnl::open()
        .and_then(|mut rtnl| {
            rtnl.set_link(
                index,
                &super::rtnl::LinkChange {
                    up: true,
                    ..Default::default()
                },
            )
        })
        .with_context(|| format!("bringing up host veth {veth_name}"))?;

    // Add FORWARD rule to allow outbound traffic from this veth (`forward_rule`)
    let forward_rule = format!("-A FORWARD -i {} -j ACCEPT", veth_name);
    let output = Command::new("iptables")
        .args(["-w", XTABLES_WAIT_SECS])
        .args(["-t", "filter", "-C", "FORWARD"]) // Include chain name for -C check
        .args(forward_rule.split_whitespace().skip(2)) // Skip "-A FORWARD"
        .output()
        .await
        .context("checking FORWARD rule")?;

    if !output.status.success() {
        // Rule doesn't exist, add it
        let output = Command::new("iptables")
            .args(["-w", XTABLES_WAIT_SECS])
            .args(["-t", "filter"])
            .args(forward_rule.split_whitespace())
            .output()
            .await
            .context("adding FORWARD rule for veth")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("failed to add FORWARD rule for {}: {}", veth_name, stderr);
        }
        debug!(veth = %veth_name, "added FORWARD rule for outbound traffic");
    }

    // Enable per-interface forwarding on this veth
    // (required even when global ip_forward=1, as per-interface default may be 0)
    let forwarding = format!("/proc/sys/net/ipv4/conf/{veth_name}/forwarding");
    if let Err(e) = std::fs::write(&forwarding, b"1") {
        warn!(veth = %veth_name, "failed to enable per-interface forwarding ({forwarding}): {e}");
    }

    Ok(index)
}

/// Configures the guest side of a veth pair inside a namespace
///
/// Brings up the veth interface and loopback inside the namespace.
/// Note: Neither veth nor bridge get an IP - they are pure L2 devices.
/// The guest VM has the IP and routing happens inside the VM.
pub async fn setup_guest_veth_in_ns(ns_name: &str, veth_name: &str) -> Result<()> {
    debug!(
        namespace = %ns_name,
        veth = %veth_name,
        "configuring guest veth in namespace"
    );

    // Bring up loopback interface
    let output = exec_in_namespace(ns_name, &["ip", "link", "set", "lo", "up"]).await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        warn!(
            "failed to bring up loopback (may already be up): {}",
            stderr
        );
    }

    // Bring up veth interface
    let output = exec_in_namespace(ns_name, &["ip", "link", "set", veth_name, "up"]).await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "failed to bring up guest veth {} in namespace: {}",
            veth_name,
            stderr
        );
    }

    // NOTE: Neither veth nor bridge get an IP - they are pure L2 devices.
    // No default route needed in namespace - routing happens in the guest VM.
    // The namespace only does L2 bridging between TAP and veth.

    Ok(())
}

/// Creates a TAP device inside a namespace
///
/// Creates a TAP device that Firecracker will use. The TAP is created inside
/// the VM's namespace so it's isolated from other VMs.
pub async fn create_tap_in_ns(ns_name: &str, tap_name: &str) -> Result<()> {
    debug!(
        namespace = %ns_name,
        tap = %tap_name,
        "creating TAP device in namespace"
    );

    // Create TAP device
    let output =
        exec_in_namespace(ns_name, &["ip", "tuntap", "add", tap_name, "mode", "tap"]).await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "failed to create TAP device {} in namespace: {}",
            tap_name,
            stderr
        );
    }

    // Bring up TAP device
    let output = exec_in_namespace(ns_name, &["ip", "link", "set", tap_name, "up"]).await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "failed to bring up TAP device {} in namespace: {}",
            tap_name,
            stderr
        );
    }

    spread_tap_receive(ns_name, tap_name).await;
    Ok(())
}

/// The `rps_cpus` mask naming CPUs 0 to `cpus - 1`: hexadecimal words of 32 CPUs,
/// most significant first, separated by commas, as sysfs writes it.
pub fn rps_mask(cpus: usize) -> String {
    let cpus = cpus.max(1);
    let words = cpus.div_ceil(32);
    (0..words)
        .rev()
        .map(|w| {
            let n = (cpus - w * 32).min(32);
            let v: u32 = if n == 32 { u32::MAX } else { (1u32 << n) - 1 };
            if w == words - 1 {
                format!("{v:x}")
            } else {
                format!("{v:08x}")
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// Process what the guest sends on every host CPU (RPS on the TAP's receive queue).
///
/// A frame the VMM writes to the TAP is otherwise carried through the whole host path
/// (the bridge, the veth, routing, and the software segmentation that ENA's lack of TSO
/// leaves to the kernel) inside that `write`, on the VMM's one device event-loop thread,
/// which caps the VM's egress. Measured on a g4dn.metal, eight 4-vCPU routed VMs each
/// streaming to 750 TLS clients: the busiest event-loop thread went from 100% to 62%, and
/// the worst client's frame delay (95th percentile) from 799 ms to 41 ms.
///
/// A kernel without RPS has no `rps_cpus`; the VM still works, with its egress on the
/// event-loop thread, so a failure is logged and not returned.
pub async fn spread_tap_receive(ns_name: &str, tap_name: &str) {
    let tap = tap_name.to_string();
    let spread = super::namespace::within_namespace(ns_name, move || {
        spread_tap_receive_here(&tap);
        Ok(())
    });
    if let Err(e) = spread.await {
        warn!(namespace = %ns_name, tap = %tap_name, error = %format!("{e:#}"), "could not set RPS on the TAP");
    }
}

/// [`spread_tap_receive`] for a TAP of the calling thread's network namespace.
pub(super) fn spread_tap_receive_here(tap_name: &str) {
    // SAFETY: sysconf has no preconditions.
    let cpus = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_CONF) };
    let mask = rps_mask(usize::try_from(cpus).unwrap_or(1));
    match write_net_sysfs(&format!("{tap_name}/queues/rx-0/rps_cpus"), &mask) {
        Ok(()) => debug!(tap = %tap_name, %mask, "RPS on the TAP's receive queue"),
        Err(e) => warn!(
            tap = %tap_name,
            error = %e,
            "could not set RPS on the TAP; its egress stays on the VMM's event-loop thread"
        ),
    }
}

/// Write `value` to `path` below `/sys/class/net` of the calling thread's network namespace.
///
/// The `/sys` that is mounted shows the namespace it was mounted in, so this makes a sysfs of
/// the thread's own namespace and writes through its descriptor. It is attached nowhere and
/// goes with the descriptor, so no mount namespace is needed (`ip netns exec` makes one).
fn write_net_sysfs(path: &str, value: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    const FSOPEN_CLOEXEC: libc::c_uint = 1;
    const FSCONFIG_CMD_CREATE: libc::c_uint = 6;
    const FSMOUNT_CLOEXEC: libc::c_uint = 1;
    let owned = |fd: libc::c_long| {
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: the call returned a new descriptor nothing else owns.
        Ok(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) })
    };
    // SAFETY: the name is a NUL-terminated literal.
    let context =
        owned(unsafe { libc::syscall(libc::SYS_fsopen, c"sysfs".as_ptr(), FSOPEN_CLOEXEC) })?;
    // SAFETY: this command takes no key and no value.
    let created = unsafe {
        libc::syscall(
            libc::SYS_fsconfig,
            context.as_raw_fd(),
            FSCONFIG_CMD_CREATE,
            std::ptr::null::<libc::c_char>(),
            std::ptr::null::<libc::c_void>(),
            0,
        )
    };
    if created != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: every argument is a value.
    let sysfs = owned(unsafe {
        libc::syscall(libc::SYS_fsmount, context.as_raw_fd(), FSMOUNT_CLOEXEC, 0)
    })?;
    let path = std::ffi::CString::new(format!("class/net/{path}"))?;
    // SAFETY: the path is NUL-terminated and outlives the call.
    let file = owned(libc::c_long::from(unsafe {
        libc::openat(
            sysfs.as_raw_fd(),
            path.as_ptr(),
            libc::O_WRONLY | libc::O_CLOEXEC,
        )
    }))?;
    std::fs::File::from(file).write_all(value.as_bytes())
}

/// Connects TAP device to veth interface via bridge inside namespace
///
/// Creates a Linux bridge to connect the TAP device (used by Firecracker) to the
/// veth device (connected to host). This allows L2 forwarding between VM and host.
///
/// IMPORTANT: The bridge is a pure L2 device with NO IP address. If we assign
/// the guest IP to the bridge, it will respond to ARP requests instead of
/// forwarding them to the VM, breaking connectivity.
pub async fn connect_tap_to_veth(ns_name: &str, tap_name: &str, veth_name: &str) -> Result<()> {
    debug!(
        namespace = %ns_name,
        tap = %tap_name,
        veth = %veth_name,
        "connecting TAP to veth via bridge in namespace"
    );

    let bridge_name = "br0";

    // Create bridge
    let output = exec_in_namespace(
        ns_name,
        &["ip", "link", "add", bridge_name, "type", "bridge"],
    )
    .await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        // Ignore if bridge already exists
        if !stderr.contains("File exists") {
            anyhow::bail!("failed to create bridge in namespace: {}", stderr);
        }
    }

    // NOTE: Bridge has NO IP address - it's a pure L2 device.
    // The guest VM has the IP, and packets are forwarded via the bridge.

    // Attach TAP to bridge
    let output = exec_in_namespace(
        ns_name,
        &["ip", "link", "set", tap_name, "master", bridge_name],
    )
    .await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("failed to attach TAP to bridge: {}", stderr);
    }

    // Attach veth to bridge
    let output = exec_in_namespace(
        ns_name,
        &["ip", "link", "set", veth_name, "master", bridge_name],
    )
    .await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("failed to attach veth to bridge: {}", stderr);
    }

    // Bring up bridge
    let output = exec_in_namespace(ns_name, &["ip", "link", "set", bridge_name, "up"]).await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("failed to bring up bridge: {}", stderr);
    }

    debug!(bridge = %bridge_name, "bridge created and configured in namespace");

    Ok(())
}

/// Sets up In-Namespace NAT for clone egress
///
/// This is an alternative to `connect_tap_to_veth` for clones. Instead of bridging
/// TAP directly to veth (L2), this creates a routed setup with NAT:
///
/// Architecture:
/// ```text
/// TAP → br0 (gateway_ip, e.g. 172.30.90.1)  ← Guest sends here
///                    ↓ routing + NAT
/// veth1 (10.x.y.2) → veth0 (host, 10.x.y.1) ← Unique IP per clone
/// ```
///
/// The guest VM has IP 172.30.90.2 and gateway 172.30.90.1. When it sends traffic:
/// 1. TAP forwards to br0 (L2 bridge with only TAP attached)
/// 2. br0 has the gateway IP, so it accepts the packet
/// 3. Namespace routes the packet out via veth1
/// 4. MASQUERADE changes source IP from 172.30.90.2 to 10.x.y.2
/// 5. Packet reaches host with unique source IP (no CONNMARK needed!)
///
/// Returns on success, or error if setup fails.
pub async fn setup_in_namespace_nat(
    ns_name: &str,
    tap_name: &str,
    veth_name: &str,
    config: &InNamespaceNatConfig,
) -> Result<()> {
    info!(
        namespace = %ns_name,
        tap = %tap_name,
        veth = %veth_name,
        gateway_ip = %config.gateway_ip,
        veth_ip = %config.veth_ip_cidr,
        "setting up in-namespace NAT for clone"
    );
    let ns_path = super::namespace::namespace_path(ns_name);
    let plan = NatPlan::new(tap_name, veth_name, config)?;
    // A thread of its own enters the namespace and ends with the step, so no thread of the
    // runtime is ever left in it. Every request is netlink or a write under /proc/sys from
    // that thread, and the one child (iptables-restore) is forked from it, so it starts in
    // the namespace: no `ip netns exec`, whose mount namespace and sysfs mount per child
    // made this step 1.9 s at the median with 64 clones starting at once (#2355).
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("fcvm-ns-nat".into())
        .spawn(move || {
            let _ = tx.send(plan.apply_in(&ns_path));
        })
        .context("starting the in-namespace NAT thread")?;
    rx.await
        .context("the in-namespace NAT thread ended without an answer")?
        .with_context(|| format!("setting up in-namespace NAT in {ns_name}"))?;

    info!(
        namespace = %ns_name,
        bridge = %NAT_BRIDGE,
        gateway = %config.gateway_ip,
        guest_ip = %config.guest_ip,
        veth = %veth_name,
        veth_ip = %config.veth_ip_cidr,
        "in-namespace NAT configured successfully"
    );
    Ok(())
}

/// The bridge a clone namespace holds its TAP and the guest's gateway address on.
const NAT_BRIDGE: &str = "br0";

/// What [`setup_in_namespace_nat`] makes in a clone namespace.
struct NatPlan {
    tap: String,
    veth: String,
    gateway: std::net::Ipv4Addr,
    veth_ip: std::net::Ipv4Addr,
    veth_prefix: u8,
    host_ip: std::net::Ipv4Addr,
    rules: String,
}

/// An address and prefix length from `A.B.C.D/N`.
fn parse_cidr(cidr: &str) -> Result<(std::net::Ipv4Addr, u8)> {
    let (address, len) = cidr
        .split_once('/')
        .with_context(|| format!("{cidr:?} has no prefix length"))?;
    let len: u8 = len
        .parse()
        .ok()
        .filter(|l| *l <= 32)
        .with_context(|| format!("{cidr:?}: bad prefix length"))?;
    Ok((address.parse().with_context(|| format!("{cidr:?}"))?, len))
}

impl NatPlan {
    fn new(tap: &str, veth: &str, config: &InNamespaceNatConfig) -> Result<Self> {
        let (veth_ip, veth_prefix) = parse_cidr(&config.veth_ip_cidr)?;
        let (host_ip, _) = parse_cidr(&config.host_veth_ip_cidr)?;
        let gateway = config
            .gateway_ip
            .parse()
            .with_context(|| format!("gateway address {:?}", config.gateway_ip))?;
        let guest: std::net::Ipv4Addr = config
            .guest_ip
            .parse()
            .with_context(|| format!("guest address {:?}", config.guest_ip))?;
        Ok(Self {
            tap: tap.to_string(),
            veth: veth.to_string(),
            gateway,
            veth_ip,
            veth_prefix,
            host_ip,
            rules: nat_rules(guest, gateway, veth_ip, host_ip, veth),
        })
    }

    /// Enter the namespace at `ns_path` and build everything. Runs on a thread that is
    /// never used again.
    fn apply_in(self, ns_path: &std::path::Path) -> Result<()> {
        use super::rtnl::{link_index, LinkChange, Rtnl};
        let exists = |e: &std::io::Error| e.raw_os_error() == Some(libc::EEXIST);
        let namespace = std::fs::File::open(ns_path)
            .with_context(|| format!("opening namespace {}", ns_path.display()))?;
        nix::sched::setns(&namespace, nix::sched::CloneFlags::CLONE_NEWNET)
            .context("entering the namespace")?;

        let mut rtnl = Rtnl::open().context("opening a netlink socket")?;
        // 1. The bridge, with only the TAP on it (the veth is not a port).
        match rtnl.add_bridge(NAT_BRIDGE, None) {
            Err(e) if !exists(&e) => return Err(e).context("creating the bridge"),
            _ => {}
        }
        let bridge = link_index(NAT_BRIDGE).context("looking up the bridge")?;
        let tap = link_index(&self.tap).with_context(|| format!("looking up {}", self.tap))?;
        rtnl.set_link(
            tap,
            &LinkChange {
                master: Some(bridge),
                ..Default::default()
            },
        )
        .context("attaching the TAP to the bridge")?;
        // 2. The guest's gateway address on the bridge, and 3. the bridge up.
        match rtnl.add_address(bridge, self.gateway, 30) {
            Err(e) if !exists(&e) => return Err(e).context("assigning the gateway address"),
            _ => {}
        }
        let up = LinkChange {
            up: true,
            ..Default::default()
        };
        rtnl.set_link(bridge, &up)
            .context("bringing the bridge up")?;
        // 4. The veth up with this clone's own address: the egress path.
        let veth = link_index(&self.veth).with_context(|| format!("looking up {}", self.veth))?;
        rtnl.set_link(veth, &up).context("bringing the veth up")?;
        match rtnl.add_address(veth, self.veth_ip, self.veth_prefix) {
            Err(e) if !exists(&e) => return Err(e).context("assigning the veth's address"),
            _ => {}
        }
        // 5. The default route through the host side of the veth.
        match rtnl.add_route(std::net::Ipv4Addr::UNSPECIFIED, 0, self.host_ip, veth) {
            Err(e) if !exists(&e) => return Err(e).context("adding the default route"),
            _ => {}
        }
        // 6. Forwarding, globally and on each link: a host whose
        // net.ipv4.conf.default.forwarding is 0 gives new links 0 even with ip_forward on.
        std::fs::write("/proc/sys/net/ipv4/ip_forward", "1")
            .context("enabling IP forwarding in the namespace")?;
        for link in ["all", NAT_BRIDGE, &self.veth] {
            let path = format!("/proc/sys/net/ipv4/conf/{link}/forwarding");
            if let Err(e) = std::fs::write(&path, "1") {
                warn!(path = %path, error = %e, "failed to enable forwarding");
            }
        }
        // 7 to 9. Every NAT rule in one iptables-restore, forked from this thread so it
        // runs in the namespace.
        apply_nat_rules(&self.rules)
    }
}

/// The nat table rules of a clone namespace, as `iptables-restore --noflush` input:
///
/// - MASQUERADE the guest's traffic leaving by the veth, except to the host side of the
///   veth, so a direct connection's replies keep the guest's address;
/// - DNAT every TCP and UDP port of the veth's own address to the guest (health checks and
///   published ports);
/// - give the guest the gateway-is-the-host contact surface a baseline VM has: in a
///   baseline namespace the gateway address is the host side of the veth, so the guest
///   reaches host services (NFS exports in particular) at it; here br0 holds it, so DNAT
///   the guest's connections to it to the host side of the veth, and MASQUERADE them so
///   replies route back over this clone's own /30 (clones of one snapshot share the guest
///   address, and only one can hold the host's /32 to it). A restored guest remounts its
///   NFS shares at the ports of the restore range (`NFS_RESTORE_PORT`), each to get an NFS
///   client of its own; that range goes to the host's nfsd, ahead of the rule that keeps
///   every other port, so every earlier generation's mounts of a chain still reach it.
fn nat_rules(
    guest: std::net::Ipv4Addr,
    gateway: std::net::Ipv4Addr,
    veth_ip: std::net::Ipv4Addr,
    host_ip: std::net::Ipv4Addr,
    veth: &str,
) -> String {
    let last = NFS_RESTORE_PORT + NFS_RESTORE_PORTS - 1;
    let mut rules = String::from("*nat\n");
    let mut rule = |line: String| {
        rules.push_str(&line);
        rules.push('\n');
    };
    rule(format!(
        "-A POSTROUTING -s {guest} ! -d {host_ip} -o {veth} -j MASQUERADE"
    ));
    for proto in ["tcp", "udp"] {
        rule(format!(
            "-A PREROUTING -d {veth_ip} -p {proto} -j DNAT --to-destination {guest}"
        ));
    }
    rule(format!(
        "-A PREROUTING -s {guest} -d {gateway} -p tcp --dport {NFS_RESTORE_PORT}:{last} \
         -j DNAT --to-destination {host_ip}:2049"
    ));
    for proto in ["tcp", "udp"] {
        rule(format!(
            "-A PREROUTING -s {guest} -d {gateway} -p {proto} -j DNAT --to-destination {host_ip}"
        ));
    }
    rule(format!(
        "-A POSTROUTING -s {guest} -d {host_ip} -o {veth} -j MASQUERADE"
    ));
    rules.push_str("COMMIT\n");
    rules
}

/// `iptables-restore --noflush -w` with `rules` on its stdin, in the calling thread's
/// network namespace.
fn apply_nat_rules(rules: &str) -> Result<()> {
    use std::io::Write;
    let mut child = crate::utils::helper_command_std("iptables-restore")
        .args(["--noflush", "-w"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("starting iptables-restore in the namespace")?;
    child
        .stdin
        .take()
        .context("iptables-restore stdin")?
        .write_all(rules.as_bytes())
        .context("writing the NAT rules to iptables-restore")?;
    let output = child
        .wait_with_output()
        .context("waiting for iptables-restore")?;
    anyhow::ensure!(
        output.status.success(),
        "iptables-restore of the namespace's NAT rules failed ({}): {}\nrules:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim(),
        rules.trim_end()
    );
    Ok(())
}

/// Adds a host route to reach the guest IP via the namespace's veth IP
///
/// For clones using in-namespace NAT, the guest IP (e.g., 172.30.90.2) is not
/// directly reachable from the host because it's behind the namespace's bridge.
/// We add a route that uses the namespace veth IP as the nexthop:
///   ip route add 172.30.90.2/32 via 10.x.y.2
///
/// This works because:
/// - Host ARPs for 10.x.y.2 (namespace veth IP) which IS on the same L2 segment
/// - Packet is delivered to namespace with dst=172.30.90.2
/// - Namespace routes it to br0 → TAP → guest
///
/// Using just "dev veth0" doesn't work because the host would ARP for 172.30.90.2
/// directly, but only devices on the veth L2 segment can respond, and the guest
/// is on a different L2 segment (br0/TAP).
///
/// A cold-booted bridged VM whose `/30` holds `guest_ip` keeps it (#1882). Its guest
/// has that address, its published ports DNAT to it, and the `/32` would take those
/// connections to this VM instead. The VM's subnet was chosen so that the address
/// routes through its veth (`bridged::peer_routes_via_veth`), and that holds
/// while it runs: no route is added then, and this VM is reached at its own veth
/// address as before (`bridged::host_reachable_ip`). The check and the route are made
/// under `bridged-subnet.lock`, which a cold boot holds from choosing its subnet
/// through that routing check, so neither can come between the other's check and its
/// change.
pub async fn add_host_route_to_guest(
    host_veth: &str,
    guest_ip: &str,
    veth_inner_ip: &str,
) -> Result<()> {
    debug!(
        veth = %host_veth,
        guest_ip = %guest_ip,
        via = %veth_inner_ip,
        "adding host route to guest IP via namespace veth"
    );
    let guest: std::net::Ipv4Addr = guest_ip
        .parse()
        .with_context(|| format!("guest address {guest_ip:?}"))?;
    let via: std::net::Ipv4Addr = veth_inner_ip
        .parse()
        .with_context(|| format!("namespace veth address {veth_inner_ip:?}"))?;
    let veth_index = super::rtnl::link_index(host_veth)
        .with_context(|| format!("looking up the index of host veth {host_veth}"))?;

    let _subnet_lock = super::acquire_host_network_lock("bridged-subnet.lock")
        .await
        .context("acquiring the bridged subnet lock for the host route to the guest")?;
    let mut rtnl = super::rtnl::Rtnl::open().context("opening a netlink socket")?;
    // The host's addresses from one netlink dump, as `ip -o -4 addr show` read them; no
    // route is read (#2204, #2355).
    let addresses = super::bridged::host_addresses(&mut rtnl)?;
    if let Some(owner) = veth_whose_subnet_holds(&addresses, guest) {
        info!(
            veth = %host_veth,
            guest_ip = %guest_ip,
            owner = %owner,
            "a running VM's veth holds the guest address; leaving its route there"
        );
        return Ok(());
    }

    // Another clone of the same snapshot, or one that died, may hold the /32: the newest
    // clone takes it, so it is reachable. A replace of the same route changes nothing.
    rtnl.replace_route(guest, 32, via, veth_index)
        .with_context(|| format!("adding host route to {guest_ip} via {veth_inner_ip}"))?;

    info!(
        veth = %host_veth,
        guest_ip = %guest_ip,
        via = %veth_inner_ip,
        "host can now reach guest IP directly"
    );

    Ok(())
}

/// The `veth0-*` link of a cold-booted bridged VM whose network holds `address`, if any.
fn veth_whose_subnet_holds(
    addresses: &[(super::rtnl::Address, String)],
    address: std::net::Ipv4Addr,
) -> Option<String> {
    addresses.iter().find_map(|(held, link)| {
        let mask = u32::MAX
            .checked_shl(32 - u32::from(held.prefix_len.min(32)))
            .unwrap_or(0);
        (link.starts_with("veth0-") && u32::from(held.address) & mask == u32::from(address) & mask)
            .then(|| link.clone())
    })
}

/// Deletes the host route to a guest IP, but only the route this clone owns
///
/// This removes the route added by `add_host_route_to_guest`. Must be called during
/// cleanup to prevent stale routes from interfering with future VMs using the same guest IP.
///
/// Bridged clones restored from the same snapshot share one guest IP, and
/// `add_host_route_to_guest` deliberately lets the newest clone replace the
/// {guest_ip}/32 route. Deleting unconditionally on cleanup would remove the route
/// out from under a surviving clone, breaking host -> guest access for it. (Health
/// checks do not use this route: `bridged::host_reachable_ip`.) The delete is therefore
/// qualified with `via {veth_inner_ip}`:
/// it only matches the route that points at this clone's namespace veth, so a route
/// owned by another clone is left in place. The kernel evaluates the qualifier
/// atomically, so this stays correct even if another clone replaces the route
/// concurrently.
pub async fn delete_host_route_to_guest(guest_ip: &str, veth_inner_ip: &str) -> Result<()> {
    debug!(
        guest_ip = %guest_ip,
        via = %veth_inner_ip,
        "deleting host route to guest IP (if owned by this clone)"
    );

    let route = format!("{}/32", guest_ip);
    let output = crate::utils::helper_command("ip")
        .args(["route", "del", &route, "via", veth_inner_ip])
        .output()
        .await
        .context("deleting host route to guest IP")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        // Ignore "No such process" - route already deleted, never existed,
        // or is owned by another clone (different nexthop)
        if !stderr.contains("No such process") {
            warn!(guest_ip = %guest_ip, error = %stderr, "failed to delete host route (non-fatal)");
        }
    }

    Ok(())
}

/// Deletes a veth pair
///
/// Deleting the host side automatically removes the peer (if it still exists).
/// If the peer was moved to a namespace that was deleted, this still works.
pub async fn delete_veth_pair(host_veth: &str) -> Result<()> {
    debug!(veth = %host_veth, "deleting veth pair");

    let name = host_veth.to_string();
    let deleted = tokio::task::spawn_blocking(move || super::rtnl::Rtnl::open()?.del_link(&name))
        .await
        .context("joining the veth deletion")?;
    match deleted {
        Err(e) if e.raw_os_error() == Some(libc::ENODEV) => {
            warn!(veth = %host_veth, "veth already deleted");
            Ok(())
        }
        deleted => deleted.with_context(|| format!("deleting veth {host_veth}")),
    }
}

/// The FORWARD rule `prepare_host_veth` adds for `veth_name`, as the record that lets a
/// later launch remove it (`crate::reclaim`).
pub fn forward_rule(veth_name: &str) -> crate::reclaim::Resource {
    crate::reclaim::Resource::Rule {
        program: "iptables".to_string(),
        args: [
            "-t", "filter", "-A", "FORWARD", "-i", veth_name, "-j", "ACCEPT",
        ]
        .map(str::to_string)
        .to_vec(),
    }
}

/// Deletes the FORWARD rule for a veth interface
///
/// This removes the iptables FORWARD rule that allows outbound traffic from the veth interface.
/// Should be called before deleting the veth pair to avoid accumulating orphaned rules.
pub async fn delete_veth_forward_rule(veth_name: &str) -> Result<()> {
    debug!(veth = %veth_name, "deleting FORWARD rule");

    let forward_rule = format!("-D FORWARD -i {} -j ACCEPT", veth_name);
    let output = Command::new("iptables")
        .args(["-t", "filter"])
        .args(forward_rule.split_whitespace())
        .output()
        .await
        .context("deleting FORWARD rule")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        // Ignore "No chain/target/match" or "does not exist" - rule already gone
        if stderr.contains("No chain")
            || stderr.contains("does not exist")
            || stderr.contains("Bad rule")
        {
            warn!(veth = %veth_name, "FORWARD rule already deleted or never existed");
            return Ok(());
        }
        anyhow::bail!(
            "failed to delete FORWARD rule for {}: {}",
            veth_name,
            stderr
        );
    }

    Ok(())
}

#[cfg(test)]
mod parse_tests {
    use super::*;

    /// Bridged starts run `prepare_host_veth` at the same time (it is outside the subnet lock),
    /// so each of its iptables calls waits for the xtables lock, bounded, instead of failing
    /// when another start holds it, as iptables-legacy does without `-w` (codex review of #2204).
    #[test]
    fn the_forward_rule_waits_for_the_xtables_lock() {
        let source = include_str!("veth.rs");
        let start = source
            .find("pub async fn prepare_host_veth")
            .expect("prepare_host_veth");
        let body = &source[start..];
        let body = &body[..body.find("\n}\n").expect("end of prepare_host_veth")];
        let calls: Vec<&str> = body.split("Command::new(\"iptables\")").skip(1).collect();
        assert_eq!(calls.len(), 2, "the check and the append");
        for call in calls {
            let call = &call[..call.find(".output()").expect("the call runs")];
            assert!(
                call.contains("XTABLES_WAIT"),
                "an iptables call in prepare_host_veth does not wait for the xtables lock: {call}"
            );
        }
    }

    #[test]
    fn rps_mask_names_every_cpu_in_32_bit_words() {
        assert_eq!(rps_mask(1), "1");
        assert_eq!(rps_mask(4), "f");
        assert_eq!(rps_mask(32), "ffffffff");
        assert_eq!(rps_mask(33), "1,ffffffff");
        assert_eq!(rps_mask(96), "ffffffff,ffffffff,ffffffff");
        assert_eq!(rps_mask(100), "f,ffffffff,ffffffff,ffffffff");
    }

    /// A cold-booted VM's veth holds the guest's address in its /30 (#1882): the route
    /// there is left alone. The host's own network and the next /30 are no cold boot's.
    #[test]
    fn veth_whose_subnet_holds_names_the_cold_boot_whose_30_holds_the_address() {
        let address = |cidr: &str, link: &str| {
            let (a, len) = cidr.split_once('/').unwrap();
            let held = super::super::rtnl::Address {
                index: 1,
                address: a.parse().unwrap(),
                prefix_len: len.parse().unwrap(),
            };
            (held, link.to_string())
        };
        let host = [
            address("127.0.0.1/8", "lo"),
            address("192.0.2.10/24", "eth0"),
            address("172.30.40.1/30", "veth0-vm-aaaaaa"),
        ];
        let holds = |a: &str| veth_whose_subnet_holds(&host, a.parse().unwrap());
        assert_eq!(holds("172.30.40.2").as_deref(), Some("veth0-vm-aaaaaa"));
        assert_eq!(holds("172.30.40.6"), None);
        assert_eq!(holds("192.0.2.20"), None);
    }

    /// RED BEFORE THE FIX: the pair was added with no address on either end, so
    /// the kernel gave both random MACs and udev rewrote the host end's after the
    /// clone had resolved it (`veth_add_args` explains the drop this caused).
    #[test]
    fn veth_pair_is_created_with_both_macs_set() {
        let args = veth_add_args(
            "veth0-vm-x",
            "veth1-vm-x",
            "02:00:00:00:00:01",
            "02:00:00:00:00:02",
            "fcvm-vm-x",
        );
        let at = |name: &str| args.iter().position(|a| a == name).unwrap();
        assert_eq!(
            args[at("veth0-vm-x") + 1..at("veth0-vm-x") + 3],
            ["address", "02:00:00:00:00:01"]
        );
        assert_eq!(
            args[at("veth1-vm-x") + 1..at("veth1-vm-x") + 3],
            ["address", "02:00:00:00:00:02"]
        );
        assert_eq!(args[at("peer") + 1], "name");
    }

    /// RED BEFORE THE FIX: each end was created with the kernel's default queue count, one
    /// per possible CPU, and the kernel makes the sysfs objects of every queue while it holds
    /// RTNL. On a 96-CPU 7.3.3 host that made `rtnl_newlink` 15.8 to 44 ms against 0.93 ms
    /// with one queue each way (`veth_add_args`).
    #[test]
    fn veth_pair_is_created_with_one_queue_each_way() {
        let args = veth_add_args("veth0-vm-x", "veth1-vm-x", "m1", "m2", "fcvm-vm-x");
        let peer = args.iter().position(|a| a == "peer").unwrap();
        for end in [&args[..peer], &args[peer..]] {
            let at = |name: &str| end.iter().position(|a| a == name);
            for key in ["numtxqueues", "numrxqueues"] {
                let i = at(key).unwrap_or_else(|| panic!("{key} missing from {end:?}"));
                assert_eq!(end[i + 1], "1", "{end:?}");
            }
        }
    }

    /// The guest end is created in the namespace, not moved there after: the move
    /// waits in an rcu_barrier while holding RTNL (`veth_add_args`).
    #[test]
    fn veth_guest_end_is_created_in_its_namespace() {
        let args = veth_add_args("veth0-vm-x", "veth1-vm-x", "m1", "m2", "fcvm-vm-x");
        let peer = args.iter().position(|a| a == "peer").unwrap();
        assert_eq!(
            args[peer..],
            [
                "peer",
                "name",
                "veth1-vm-x",
                "address",
                "m2",
                "numtxqueues",
                "1",
                "numrxqueues",
                "1",
                "netns",
                "fcvm-vm-x"
            ]
        );
        let source = include_str!("veth.rs");
        let body = &source[source.find("pub async fn create_veth_pair").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(
            !body.contains("\"netns\", ns_name]"),
            "create_veth_pair must not move the guest end after creating it"
        );
    }
}

#[cfg(test)]
#[cfg(feature = "privileged-tests")]
mod tests {
    use super::*;

    /// fc-agent remounts at the port this file forwards; the two must agree.
    #[test]
    fn nfs_restore_port_matches_fc_agent() {
        let agent = include_str!("../../fc-agent/src/types.rs");
        assert!(
            agent.contains(&format!(
                "pub const NFS_RESTORE_PORT: u16 = {NFS_RESTORE_PORT};"
            )),
            "fc-agent/src/types.rs NFS_RESTORE_PORT differs from src/network/veth.rs"
        );
        assert!(
            agent.contains(&format!(
                "pub const NFS_RESTORE_PORTS: u16 = {NFS_RESTORE_PORTS};"
            )),
            "fc-agent/src/types.rs NFS_RESTORE_PORTS differs from src/network/veth.rs"
        );
    }

    /// #1009: the clone namespace forwards the NFS restore port to the host's nfsd, and
    /// does so ahead of the rule that keeps every other gateway port as it is.
    #[test]
    fn a_clone_namespace_forwards_the_nfs_restore_port_before_the_other_ports() {
        let ip = |a: &str| a.parse::<std::net::Ipv4Addr>().unwrap();
        let rules = nat_rules(
            ip("172.30.90.2"),
            ip("172.30.90.1"),
            ip("10.0.1.2"),
            ip("10.0.1.1"),
            "veth1-x",
        );
        let restore = rules
            .find("--dport 20049:20064 -j DNAT --to-destination 10.0.1.1:2049")
            .expect("no DNAT rule for the NFS restore port");
        let general = rules
            .find("-A PREROUTING -s 172.30.90.2 -d 172.30.90.1 -p tcp -j DNAT --to-destination 10.0.1.1\n")
            .expect("no gateway DNAT rule");
        assert!(
            restore < general,
            "the NFS restore port rule must come first"
        );
    }
    use crate::network::namespace::{
        create_namespace, delete_namespace, exec_in_namespace, NamespaceCreation,
    };

    #[tokio::test]
    async fn test_veth_lifecycle() {
        let ns_name = "fcvm-test-veth";
        let host_veth = "veth-host-test";
        let guest_veth = "veth-ns-test";

        // Cleanup from previous runs
        let _ = delete_veth_pair(host_veth).await;
        let _ = delete_namespace(ns_name).await;

        // Create namespace
        assert_eq!(
            create_namespace(ns_name).await.unwrap(),
            NamespaceCreation::Created
        );

        // Create veth pair
        create_veth_pair(host_veth, guest_veth, ns_name)
            .await
            .unwrap();

        // Setup host side
        prepare_host_veth(host_veth).await.unwrap();

        // Setup guest side
        setup_guest_veth_in_ns(ns_name, guest_veth).await.unwrap();

        // Verify host veth exists
        let output = Command::new("ip")
            .args(["link", "show", host_veth])
            .output()
            .await
            .unwrap();
        assert!(output.status.success());

        // Verify guest veth exists in namespace
        let output = exec_in_namespace(ns_name, &["ip", "link", "show", guest_veth])
            .await
            .unwrap();
        assert!(output.status.success());

        // Cleanup
        delete_veth_pair(host_veth).await.unwrap();
        delete_namespace(ns_name).await.unwrap();
    }

    /// What a routed VM leaves on the host is gone when its removal returns: the veth with the
    /// route to the VM through it, the proxy entry, and the namespace's name. Each removal
    /// says so when there is nothing to remove.
    #[tokio::test]
    async fn a_removed_veth_takes_its_route_and_a_proxy_entry_goes_by_its_address() {
        use crate::network::rtnl::{link_index, Rtnl};
        let (ns_name, host_veth) = ("fcvm-test-rm", "veth-rm-host");
        let address: std::net::Ipv6Addr = "2001:db8:51ee::7".parse().unwrap();
        let _ = delete_veth_pair(host_veth).await;
        let _ = delete_namespace(ns_name).await;
        assert_eq!(
            create_namespace(ns_name).await.unwrap(),
            NamespaceCreation::Created
        );
        create_veth_pair(host_veth, "veth-rm-ns", ns_name)
            .await
            .unwrap();
        let ip = |args: &str| {
            let out = std::process::Command::new("ip")
                .args(args.split(' '))
                .output()
                .unwrap();
            assert!(out.status.success(), "ip {args}: {out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        ip(&format!("link set {host_veth} up"));
        ip(&format!("-6 route add {address}/128 dev {host_veth}"));
        let lo = link_index("lo").unwrap();
        let mut rtnl = Rtnl::open().unwrap();
        rtnl.add_proxy_neighbour6(lo, address).unwrap();
        let entries = || ip("-6 neigh show proxy").contains(&address.to_string());
        assert!(entries());

        rtnl.del_proxy_neighbour6(lo, address).unwrap();
        assert!(!entries());
        let again = rtnl.del_proxy_neighbour6(lo, address).unwrap_err();
        assert_eq!(again.raw_os_error(), Some(libc::ENOENT));

        delete_veth_pair(host_veth).await.unwrap();
        assert_eq!(ip(&format!("-6 route show {address}/128")), "");
        assert_eq!(
            link_index(host_veth).unwrap_err().raw_os_error(),
            Some(libc::ENODEV)
        );
        let again = rtnl.del_link(host_veth).unwrap_err();
        assert_eq!(again.raw_os_error(), Some(libc::ENODEV));

        let path = crate::network::namespace::namespace_path(ns_name);
        assert!(path.exists());
        delete_namespace(ns_name).await.unwrap();
        assert!(!path.exists());
        delete_namespace(ns_name).await.unwrap();
    }

    /// The MACs `create_veth_pair` sets survive udev's handling of the add event.
    ///
    /// RED BEFORE THE FIX: with no address set, the device carried a kernel-random
    /// MAC, which systemd-udevd's MACAddressPolicy=persistent then rewrote, so it
    /// never matched the MAC the caller expected. udev is let finish (`udevadm
    /// settle`) before the check, so a rewrite it would make has landed. Where no
    /// udev runs, the same check holds: nothing rewrites a MAC.
    #[tokio::test]
    async fn test_veth_macs_survive_udev() {
        let ns_name = "fcvm-test-veth-mac";
        let host_veth = "veth-host-mac";
        let guest_veth = "veth-ns-mac";
        let _ = delete_veth_pair(host_veth).await;
        let _ = delete_namespace(ns_name).await;
        assert_eq!(
            create_namespace(ns_name).await.unwrap(),
            NamespaceCreation::Created
        );

        let created = create_veth_pair(host_veth, guest_veth, ns_name).await;
        if std::path::Path::new("/run/udev/control").exists() {
            let status = Command::new("udevadm")
                .args(["settle", "--timeout=30"])
                .status()
                .await
                .unwrap();
            assert!(status.success(), "udevadm settle");
        }
        let (host_mac, guest_mac) = created.unwrap();
        let host_now =
            std::fs::read_to_string(format!("/sys/class/net/{host_veth}/address")).unwrap();
        let guest_now = exec_in_namespace(
            ns_name,
            &["cat", &format!("/sys/class/net/{guest_veth}/address")],
        )
        .await
        .unwrap();
        delete_veth_pair(host_veth).await.unwrap();
        delete_namespace(ns_name).await.unwrap();
        assert_eq!(
            host_now.trim(),
            host_mac,
            "the host veth's MAC changed after creation"
        );
        assert_eq!(String::from_utf8_lossy(&guest_now.stdout).trim(), guest_mac);
    }

    #[tokio::test]
    async fn test_tap_creation() {
        let ns_name = "fcvm-test-tap";
        let tap_name = "tap-test";

        // Cleanup from previous runs
        let _ = delete_namespace(ns_name).await;

        // Create namespace
        assert_eq!(
            create_namespace(ns_name).await.unwrap(),
            NamespaceCreation::Created
        );

        // Create TAP device
        create_tap_in_ns(ns_name, tap_name).await.unwrap();

        // Verify TAP exists in namespace
        let output = exec_in_namespace(ns_name, &["ip", "link", "show", tap_name])
            .await
            .unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains(tap_name));

        // Its receive queue (what the guest sends) is spread over every CPU, so the
        // host's forwarding of a VM's egress does not run on the VMM's event-loop thread.
        let path = format!("/sys/class/net/{tap_name}/queues/rx-0/rps_cpus");
        let output = exec_in_namespace(ns_name, &["cat", &path]).await.unwrap();
        assert!(output.status.success(), "{path} is readable");
        // SAFETY: sysconf has no preconditions.
        let cpus = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_CONF) } as usize;
        let want = rps_mask(cpus);
        let got = String::from_utf8_lossy(&output.stdout).trim().to_string();
        // sysfs pads the mask to the kernel's CPU count (nr_cpu_ids), with zero words
        // before ours
        let got_tail = got.trim_start_matches(['0', ',']);
        assert_eq!(
            got_tail,
            want.trim_start_matches(['0', ',']),
            "rps_cpus is {got}"
        );

        // Cleanup
        delete_namespace(ns_name).await.unwrap();
    }
}
