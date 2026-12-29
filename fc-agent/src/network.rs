use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::fd::OwnedFd;
use std::sync::atomic::Ordering;

use anyhow::{bail, Context};

use crate::netlink::{
    append_netlink_header, decode_netlink_error, netlink_align, read_dump, read_unaligned,
    request_acknowledged, KernelChannel, NetlinkChannel, NetlinkHeader, OnInterrupt,
    NEXT_NETLINK_SEQUENCE, NLMSG_ERROR, NLM_F_ACK, NLM_F_CREATE, NLM_F_DUMP, NLM_F_EXCL,
    NLM_F_REPLACE, NLM_F_REQUEST,
};
use crate::snapshot_network::SYSFS_NET_PATH;

/// Open a raw kernel socket as an owned descriptor, SOCK_CLOEXEC always set.
/// The one unsafe socket(2) call shared by this crate's raw-socket users
/// (AF_PACKET frame sender, netlink).
pub(crate) fn open_raw_socket(
    domain: libc::c_int,
    socket_type: libc::c_int,
    protocol: libc::c_int,
) -> std::io::Result<OwnedFd> {
    // SAFETY: socket(2) takes plain integer arguments.
    let raw = unsafe { libc::socket(domain, socket_type | libc::SOCK_CLOEXEC, protocol) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `raw` is a newly-created descriptor owned solely by us.
    Ok(unsafe { std::os::fd::FromRawFd::from_raw_fd(raw) })
}

/// The one AF_PACKET socket fc-agent sends frames through (the gateway ARP
/// probe, the IPv6 announcement), opened on first use and never closed.
///
/// Releasing an AF_PACKET socket waits one RCU grace period
/// (`packet_release()` calls `synchronize_net()`): 26, 46 and 79 ms at 2, 4
/// and 8 vCPUs in restored clones. Released inline it sat on the restore's
/// path; released on another thread it raced with process spawns, because a
/// child forked before the release holds a reference until its exec closes
/// the CLOEXEC descriptor, and the child then made the final release and
/// waited inside its own exec (the `iptables -S` verification after the ARP
/// probe went from 2-3 ms to 27-75 ms). A socket that is never released costs
/// neither. Protocol 0 registers no receive hook, so it sees no traffic; each
/// send names its protocol in the address. The receive barrier waits its own
/// grace period with membarrier(2) (`snapshot_network::membarrier_grace_period`).
fn packet_sender() -> std::io::Result<std::os::fd::BorrowedFd<'static>> {
    use std::os::fd::AsFd;
    static SENDER: std::sync::OnceLock<OwnedFd> = std::sync::OnceLock::new();
    if let Some(socket) = SENDER.get() {
        return Ok(socket.as_fd());
    }
    let socket = open_raw_socket(libc::AF_PACKET, libc::SOCK_RAW, 0)?;
    Ok(SENDER.get_or_init(|| socket).as_fd())
}

/// One row of the kernel's IPv4 route table that names a default gateway.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DefaultRoute {
    interface: String,
    gateway: Ipv4Addr,
}

/// Find the IPv4 default gateway (and its interface) from `/proc/net/route`.
///
/// Columns are `Iface Destination Gateway Flags ...`; addresses are
/// little-endian hex, and the default route has destination `00000000` with a
/// non-zero gateway. Reading the table directly keeps the restore hot path
/// free of an `ip route show` process spawn.
fn parse_default_route(route_table: &str) -> Option<DefaultRoute> {
    for line in route_table.lines().skip(1) {
        // A malformed or blank line skips that line, never the whole table.
        let mut fields = line.split_whitespace();
        let (Some(interface), Some(destination), Some(gateway)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if destination != "00000000" {
            continue;
        }
        let Some(raw) = u32::from_str_radix(gateway, 16)
            .ok()
            .filter(|raw| *raw != 0)
        else {
            continue;
        };
        return Some(DefaultRoute {
            interface: interface.to_string(),
            gateway: Ipv4Addr::from(raw.to_le_bytes()),
        });
    }
    None
}

/// Build one broadcast ARP who-has frame for `target`, sourced from us.
///
/// Byte-identical to the request `arping -c 1` sends: Ethernet header to
/// ff:ff:ff:ff:ff:ff, ethertype 0x0806, then a 28-byte IPv4 ARP request.
fn build_arp_request(source_mac: [u8; 6], source_ip: Ipv4Addr, target: Ipv4Addr) -> [u8; 42] {
    let mut frame = [0u8; 42];
    frame[0..6].copy_from_slice(&[0xff; 6]); // destination: broadcast
    frame[6..12].copy_from_slice(&source_mac);
    frame[12..14].copy_from_slice(&0x0806u16.to_be_bytes()); // ethertype: ARP
    frame[14..16].copy_from_slice(&1u16.to_be_bytes()); // htype: ethernet
    frame[16..18].copy_from_slice(&0x0800u16.to_be_bytes()); // ptype: IPv4
    frame[18] = 6; // hlen
    frame[19] = 4; // plen
    frame[20..22].copy_from_slice(&1u16.to_be_bytes()); // op: request
    frame[22..28].copy_from_slice(&source_mac);
    frame[28..32].copy_from_slice(&source_ip.octets());
    // target hardware address stays zero for a who-has
    frame[38..42].copy_from_slice(&target.octets());
    frame
}

/// Read an interface's MAC from sysfs (`aa:bb:cc:dd:ee:ff\n`).
fn interface_mac(interface: &str) -> Option<[u8; 6]> {
    let text = std::fs::read_to_string(format!("{SYSFS_NET_PATH}/{interface}/address")).ok()?;
    parse_mac(&text)
}

/// Parse a colon-separated MAC, requiring exactly six octets.
fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let mut parts = text.trim().split(':');
    let mut mac = [0u8; 6];
    for slot in &mut mac {
        *slot = u8::from_str_radix(parts.next()?, 16).ok()?;
    }
    parts.next().is_none().then_some(mac)
}

/// Find our IPv4 address on `interface` via getifaddrs (no process spawn).
fn interface_ipv4(interface: &str) -> Option<Ipv4Addr> {
    for entry in nix::ifaddrs::getifaddrs().ok()? {
        if entry.interface_name != interface {
            continue;
        }
        if let Some(address) = entry.address.and_then(|a| a.as_sockaddr_in().copied()) {
            return Some(address.ip());
        }
    }
    None
}

/// Read an interface's MTU from sysfs.
fn interface_mtu(interface: &str) -> Option<u32> {
    std::fs::read_to_string(format!("{SYSFS_NET_PATH}/{interface}/mtu"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Set an interface's MTU with SIOCSIFMTU on a datagram socket.
fn set_interface_mtu(interface: &str, mtu: u32) -> std::io::Result<()> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
    let name = interface.as_bytes();
    if name.is_empty() || name.len() >= request.ifr_name.len() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("interface name {interface:?} does not fit in ifr_name"),
        ));
    }
    for (slot, byte) in request.ifr_name.iter_mut().zip(name) {
        *slot = *byte as _;
    }
    request.ifr_ifru.ifru_mtu = i32::try_from(mtu).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("MTU {mtu} out of range"),
        )
    })? as _;
    let socket = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if socket < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let socket = unsafe { OwnedFd::from_raw_fd(socket) };
    // The request argument's type is the libc's choice (i32 on musl, c_ulong on glibc).
    if unsafe { libc::ioctl(socket.as_raw_fd(), libc::SIOCSIFMTU as _, &mut request) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Have every CPU do the network stack's work for the packets eth0 receives.
///
/// The network device has one queue, and its interrupt goes to one CPU, which does all of that
/// work unless the kernel is told to spread it (receive packet steering). With 20,000
/// connections to a published port in 1.5 s, that CPU was busy to the end of its capacity, the
/// VMM waited for it with the packets, and the VM's TAP dropped 67,399 of them. Packets of one
/// connection stay on one CPU, so their order stays too.
pub fn spread_receive_work() {
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    spread_receive_work_in(std::path::Path::new("/sys/class/net/eth0/queues"), cpus);
}

fn spread_receive_work_in(queues: &std::path::Path, cpus: usize) {
    if cpus < 2 {
        return;
    }
    let mask = cpu_mask(cpus);
    let set = || -> std::io::Result<()> {
        for queue in std::fs::read_dir(queues)? {
            let queue = queue?;
            if queue.file_name().as_encoded_bytes().starts_with(b"rx-") {
                std::fs::write(queue.path().join("rps_cpus"), &mask)?;
            }
        }
        Ok(())
    };
    if let Err(error) = set() {
        eprintln!(
            "[fc-agent] WARNING: one CPU does the work for all received packets: {}: {error}",
            queues.display()
        );
    }
}

/// The first `cpus` CPUs as the kernel reads a CPU mask: groups of 32 bits in hexadecimal, the
/// highest first, with commas between them.
fn cpu_mask(cpus: usize) -> String {
    let groups: Vec<String> = (0..cpus.div_ceil(32))
        .rev()
        .map(|group| {
            let bits = (cpus - 32 * group).min(32);
            format!("{:x}", u32::MAX >> (32 - bits))
        })
        .collect();
    groups.join(",")
}

/// The connections the guest's netfilter tracks at once, at least.
const TRACKED_CONNECTIONS: u32 = 65536;

/// The hash buckets that go with it: 8 bytes each, for chains of 8 entries in a full table (each
/// connection is in the hash twice).
const TRACKED_CONNECTION_BUCKETS: u32 = 16384;

/// Raise the size of netfilter's connection table to [`TRACKED_CONNECTIONS`].
///
/// The kernel sizes the table by memory, 2,048 connections for a 256 MiB guest, and a closed
/// connection stays in it for 120 s. The guest's NAT rules put every connection in the table, so
/// 18 short connections a second filled it. The kernel then drops the first packet of each new
/// one, and the client waits a second or more for its retransmission.
///
/// An entry takes memory (about 256 bytes) only while its connection is tracked.
pub fn widen_connection_table() {
    widen_connection_table_in(std::path::Path::new("/proc/sys/net/netfilter"));
}

fn widen_connection_table_in(dir: &std::path::Path) {
    // The buckets first: the kernel sets the maximum with them only at boot, and drops a new
    // connection whose hash chain is too long.
    for (file, wanted) in [
        ("nf_conntrack_buckets", TRACKED_CONNECTION_BUCKETS),
        ("nf_conntrack_max", TRACKED_CONNECTIONS),
    ] {
        let path = dir.join(file);
        let raised =
            std::fs::read_to_string(&path).and_then(|now| match now.trim().parse::<u32>() {
                Ok(now) if now >= wanted => Ok(()),
                _ => std::fs::write(&path, wanted.to_string()),
            });
        if let Err(error) = raised {
            eprintln!(
                "[fc-agent] WARNING: {} stays as the kernel set it: {error}",
                path.display()
            );
        }
    }
}

/// Set eth0's MTU to the one the host's links run at (`Plan::guest_mtu` at boot,
/// `LatestMetadata::guest_mtu` on a restore). The host's links are at that MTU whether
/// or not this succeeds, so a failure leaves the guest working at its old MTU and is
/// logged, not fatal. Returns the MTU eth0 has afterwards.
pub fn apply_guest_mtu(mtu: u32) -> Option<u32> {
    apply_guest_mtu_on("eth0", mtu, interface_mtu, set_interface_mtu)
}

fn apply_guest_mtu_on(
    interface: &str,
    mtu: u32,
    read: impl Fn(&str) -> Option<u32>,
    write: impl Fn(&str, u32) -> std::io::Result<()>,
) -> Option<u32> {
    let before = read(interface);
    if before == Some(mtu) {
        return before;
    }
    match write(interface, mtu) {
        Ok(()) => {
            let after = read(interface);
            eprintln!(
                "[fc-agent] {interface} MTU {} -> {}",
                before.map_or("unknown".to_string(), |m| m.to_string()),
                after.map_or("unknown".to_string(), |m| m.to_string())
            );
            after
        }
        Err(error) => {
            eprintln!(
                "[fc-agent] WARNING: could not set {interface} MTU to {mtu}: {error}; it stays {}",
                before.map_or("unknown".to_string(), |m| m.to_string())
            );
            before
        }
    }
}

/// Send `frame` on `interface` through `packet_sender`, as `protocol`,
/// addressed to `destination`.
fn send_ethernet_frame(
    interface: &str,
    frame: &[u8],
    protocol: u16,
    destination: [u8; 6],
) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;

    let index = nix::net::if_::if_nametoindex(interface)
        .map_err(|e| std::io::Error::from_raw_os_error(e as i32))?;
    let fd = packet_sender()?;
    // SAFETY: sockaddr_ll is fully zero-initialized before the fields we set.
    let mut address: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
    address.sll_family = libc::AF_PACKET as u16;
    address.sll_protocol = protocol.to_be();
    address.sll_ifindex = index as i32;
    address.sll_halen = 6;
    address.sll_addr[..6].copy_from_slice(&destination);
    // SAFETY: the frame buffer and address are valid for the duration of the call.
    let sent = unsafe {
        libc::sendto(
            fd.as_raw_fd(),
            frame.as_ptr().cast(),
            frame.len(),
            0,
            (&address as *const libc::sockaddr_ll).cast(),
            std::mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t,
        )
    };
    if sent < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if sent as usize != frame.len() {
        return Err(std::io::Error::other(format!(
            "short send: {sent} of {} bytes",
            frame.len()
        )));
    }
    Ok(())
}

/// Broadcast one ARP request for the gateway, natively and without waiting.
///
/// After snapshot restore, the bridge/pasta on the host side has no MAC→port
/// mapping for this clone. The broadcast's source teaches it, and the
/// gateway's ARP stack learns our sender mapping from the request itself.
/// That teaching is carried entirely by the outbound frame, so nothing here
/// waits for the reply; the kernel resolves its own neighbor entry on the
/// first real packet regardless, and a reply wait on the restore critical
/// path can stall up to a full second when the gateway stays silent. ARP
/// rather than ICMP ping because pasta doesn't answer ICMP in rootless mode.
/// The host's health-check address on the bridge, and the MAC the host pins it
/// to (`NAMESPACE_IP` / `NAMESPACE_MAC` in src/network/pasta.rs). Kept in sync
/// by `namespace_neighbour_matches_host_constants` in that file.
const NAMESPACE_IP: &str = "10.0.2.1";
const NAMESPACE_MAC: &str = "02:fc:00:00:02:01";

/// Drop every learned neighbour on the external link. RESTORE ONLY.
///
/// A restored clone runs in a NEW namespace: its bridge, veth and gateway are
/// different devices with different MACs from the ones the snapshot recorded.
/// Every dynamic entry it inherits therefore names hardware that does not exist
/// on its segment, and the guest will happily send to those addresses until the
/// entries expire.
///
/// The old boundary cleared them as a side effect of taking the link down. When
/// that purge was removed (it also destroyed routes, which is the defect this
/// work exists to fix), bridged clones inherited stale gateway MACs and lost all
/// egress: healthy VM, DNS and HTTP both dead. This does the clearing
/// deliberately and narrowly instead: one device, no routes touched, on the
/// restore path only.
///
/// The source never runs this. Its neighbours are correct and it is not to be
/// disturbed.
///
/// This is `ip neigh flush dev eth0`, sent over rtnetlink by fc-agent itself
/// (see `flush_neighbours`), so the restore path starts no process for it.
/// Its receives block, so it runs on tokio's blocking pool.
pub async fn flush_stale_neighbours() {
    flush_stale_neighbours_over(eth0_route_channel).await;
}

/// `flush_stale_neighbours` over the socket `open` returns.
async fn flush_stale_neighbours_over<C, F>(open: F)
where
    C: NetlinkChannel,
    F: FnOnce() -> anyhow::Result<(C, u32)> + Send + 'static,
{
    let flushed = off_the_runtime("the neighbour flush", move || {
        let (mut channel, index) = open()?;
        flush_neighbours(&mut channel, index)
    })
    .await;
    match flushed {
        Ok(deleted) => {
            eprintln!("[fc-agent] flushed {deleted} inherited neighbours on eth0 (restored clone)")
        }
        Err(error) => {
            eprintln!("[fc-agent] WARNING: could not flush inherited neighbours: {error:#}")
        }
    }
}

const RTM_NEWNEIGH: u16 = 28;
const RTM_DELNEIGH: u16 = 29;
const RTM_GETNEIGH: u16 = 30;
const NDA_DST: u16 = 1;
const NDA_LLADDR: u16 = 2;
const NDA_IFINDEX: u16 = 8;
const NUD_FAILED: u16 = 0x20;
const NUD_NOARP: u16 = 0x40;
const NUD_PERMANENT: u16 = 0x80;
const NTF_PROXY: u8 = 0x08;
const NTF_EXT_LEARNED: u8 = 0x10;
/// iproute2's stand-in for "no state bits", which a flush selects.
const NUD_NONE_SELECTED: u32 = 0x100;
/// `ip neigh flush` gives up after this many rounds (iproute2's MAX_ROUNDS).
const FLUSH_ROUNDS: usize = 10;
/// The buffer iproute2 collects a flush's deletes in, 4096 - 512 bytes, and so
/// the most it sends in one datagram.
const FLUSH_DATAGRAM_BYTES: usize = 3584;

/// `struct ndmsg`, the fixed part of every neighbour message.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct NeighbourMessage {
    family: u8,
    pad1: u8,
    pad2: u16,
    index: i32,
    state: u16,
    flags: u8,
    kind: u8,
}

const _: () = assert!(std::mem::size_of::<NeighbourMessage>() == 12);

/// `ip neigh flush dev <index>`, as iproute2 6.1 does it: dump the interface's
/// neighbours of both families, delete every entry the flush selects, and dump
/// again, until a dump selects nothing or ten rounds have passed.
///
/// A delete is the dumped record itself with its type set to RTM_DELNEIGH, its
/// flags to NLM_F_REQUEST and a fresh sequence number, so it asks for no
/// acknowledgement and the kernel answers only a failure. `ip` looks for one
/// with a non-blocking peek right after the send; here it is read ahead of the
/// next dump's records, and fails the flush the same way. ENOENT is the
/// exception: the entry is already gone, which the table's garbage collection
/// can cause between the dump and the delete, so the flush counts it as gone
/// and carries on where `ip` stops. Returns how many entries this flush
/// deleted.
fn flush_neighbours<C: NetlinkChannel>(channel: &mut C, index: u32) -> anyhow::Result<usize> {
    let mut states = !u32::from(NUD_PERMANENT | NUD_NOARP);
    let mut deleted = 0;
    let mut already_gone = 0;
    // The deletes sent in the previous round: first sequence number, count.
    let mut sent = (0u32, 0u32);
    for _ in 0..FLUSH_ROUNDS {
        let sequence = NEXT_NETLINK_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        channel.send(&neighbour_dump_request(sequence, index))?;
        let mut selected = Vec::new();
        read_dump(
            channel,
            sequence,
            RTM_GETNEIGH,
            RTM_NEWNEIGH,
            OnInterrupt::Keep,
            |header, payload| {
                if flush_selects(payload, index, states)? {
                    let mut record = Vec::with_capacity(header.length as usize);
                    append_netlink_header(&mut record, header);
                    record.extend_from_slice(payload);
                    selected.push(record);
                }
                Ok(())
            },
            |header, payload| {
                if header.message_type == NLMSG_ERROR
                    && header.sequence.wrapping_sub(sent.0) < sent.1
                {
                    let (error, _) = decode_netlink_error(payload)?;
                    if error == -libc::ENOENT {
                        already_gone += 1;
                    } else if error != 0 {
                        let errno = error.checked_neg().filter(|errno| *errno > 0);
                        return Err(std::io::Error::from_raw_os_error(
                            errno.unwrap_or(libc::EINVAL),
                        ))
                        .context("a neighbour delete failed");
                    }
                }
                Ok(())
            },
        )?;
        if selected.is_empty() {
            return Ok(deleted - already_gone);
        }
        let count = u32::try_from(selected.len()).context("too many neighbours to flush")?;
        let first = NEXT_NETLINK_SEQUENCE.fetch_add(count, Ordering::Relaxed);
        sent = (first, count);
        let mut datagram = Vec::new();
        for (offset, record) in (0u32..).zip(&selected) {
            if !datagram.is_empty()
                && netlink_align(datagram.len()) + record.len() > FLUSH_DATAGRAM_BYTES
            {
                channel.send(&datagram)?;
                datagram.clear();
            }
            datagram.resize(netlink_align(datagram.len()), 0);
            datagram.extend_from_slice(&delete_request(record, first.wrapping_add(offset)));
        }
        channel.send(&datagram)?;
        deleted += selected.len();
        // After the first round iproute2 no longer selects FAILED entries.
        states &= !u32::from(NUD_FAILED);
    }
    bail!("the flush was not complete after {FLUSH_ROUNDS} rounds")
}

/// Whether `ip neigh flush dev <index>` deletes this record. iproute2 6.1
/// selects an entry on the interface whose state has a bit in `states` or has
/// no state at all, and any proxy or externally learned entry whatever its
/// state.
fn flush_selects(payload: &[u8], index: u32, states: u32) -> anyhow::Result<bool> {
    let entry: NeighbourMessage = read_unaligned(payload)?;
    if u32::try_from(entry.index).ok() != Some(index) {
        return Ok(false);
    }
    let state = u32::from(entry.state);
    Ok(states & state != 0
        || entry.flags & (NTF_PROXY | NTF_EXT_LEARNED) != 0
        || (state == 0 && states & NUD_NONE_SELECTED != 0))
}

/// The RTM_GETNEIGH dump `ip neigh flush dev <index>` sends: both families
/// (AF_UNSPEC), filtered to the interface with NDA_IFINDEX. iproute2 sends its
/// whole 284-byte request buffer; the kernel reads only the message at the
/// start, which is what this builds.
fn neighbour_dump_request(sequence: u32, index: u32) -> Vec<u8> {
    let mut request = Vec::new();
    append_netlink_header(
        &mut request,
        NetlinkHeader {
            length: 0,
            message_type: RTM_GETNEIGH,
            flags: NLM_F_REQUEST | NLM_F_DUMP,
            sequence,
            port_id: 0,
        },
    );
    append_neighbour_message(
        &mut request,
        NeighbourMessage {
            family: libc::AF_UNSPEC as u8,
            pad1: 0,
            pad2: 0,
            index: 0,
            state: 0,
            flags: 0,
            kind: 0,
        },
    );
    append_attribute(&mut request, NDA_IFINDEX, &index.to_ne_bytes());
    with_length(request)
}

/// The delete `ip neigh flush` makes of a dumped record: the record itself,
/// with its type set to RTM_DELNEIGH, its flags to NLM_F_REQUEST, and
/// `sequence`. Its length and port id stay as the kernel wrote them.
fn delete_request(record: &[u8], sequence: u32) -> Vec<u8> {
    let mut request = record.to_vec();
    request[4..6].copy_from_slice(&RTM_DELNEIGH.to_ne_bytes());
    request[6..8].copy_from_slice(&NLM_F_REQUEST.to_ne_bytes());
    request[8..12].copy_from_slice(&sequence.to_ne_bytes());
    request
}

/// `ip neigh replace <address> lladdr <lladdr> dev <index> nud permanent`: an
/// RTM_NEWNEIGH that creates the entry or replaces the one there, and waits
/// for its acknowledgement.
fn replace_neighbour<C: NetlinkChannel>(
    channel: &mut C,
    index: u32,
    address: std::net::IpAddr,
    lladdr: [u8; 6],
) -> anyhow::Result<()> {
    let sequence = NEXT_NETLINK_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let mut request = Vec::new();
    append_netlink_header(
        &mut request,
        NetlinkHeader {
            length: 0,
            message_type: RTM_NEWNEIGH,
            flags: NLM_F_REQUEST | NLM_F_ACK | NLM_F_REPLACE | NLM_F_CREATE,
            sequence,
            port_id: 0,
        },
    );
    append_neighbour_message(
        &mut request,
        NeighbourMessage {
            family: match address {
                std::net::IpAddr::V4(_) => libc::AF_INET as u8,
                std::net::IpAddr::V6(_) => libc::AF_INET6 as u8,
            },
            pad1: 0,
            pad2: 0,
            index: i32::try_from(index).context("interface index out of range")?,
            state: NUD_PERMANENT,
            flags: 0,
            kind: 0,
        },
    );
    match address {
        std::net::IpAddr::V4(v4) => append_attribute(&mut request, NDA_DST, &v4.octets()),
        std::net::IpAddr::V6(v6) => append_attribute(&mut request, NDA_DST, &v6.octets()),
    }
    append_attribute(&mut request, NDA_LLADDR, &lladdr);
    request_acknowledged(channel, &with_length(request), sequence, RTM_NEWNEIGH)
}

fn append_neighbour_message(bytes: &mut Vec<u8>, message: NeighbourMessage) {
    bytes.extend_from_slice(&[message.family, message.pad1]);
    bytes.extend_from_slice(&message.pad2.to_ne_bytes());
    bytes.extend_from_slice(&message.index.to_ne_bytes());
    bytes.extend_from_slice(&message.state.to_ne_bytes());
    bytes.extend_from_slice(&[message.flags, message.kind]);
}

/// Append one netlink attribute, padded to the netlink alignment.
fn append_attribute(bytes: &mut Vec<u8>, kind: u16, value: &[u8]) {
    bytes.extend_from_slice(&((4 + value.len()) as u16).to_ne_bytes());
    bytes.extend_from_slice(&kind.to_ne_bytes());
    bytes.extend_from_slice(value);
    bytes.resize(netlink_align(bytes.len()), 0);
}

/// Write a message's total length into its header.
fn with_length(mut message: Vec<u8>) -> Vec<u8> {
    let length = message.len() as u32;
    message[0..4].copy_from_slice(&length.to_ne_bytes());
    message
}

/// Pin an AUTHORITATIVE neighbour entry for the host's health-check address.
///
/// Both the bridge (which owns 10.0.2.1) and pasta (which answers for the
/// subnet it routes) reply to the guest's ARP for that address, and the winner
/// decides where this guest sends its replies. When pasta won, every inbound
/// connection died in a way that left no trace: the guest SYN-ACKed to pasta's
/// MAC, pasta reset a connection it had never opened, and no counter anywhere
/// recorded a drop. Captured on the wire 2026-08-15:
///
///   SYN      br0  > guest  10.0.2.1 > 10.0.2.100  [S]
///   SYN-ACK  guest > 9a:55:9a:55:9a:55 (pasta)     [S.]
///   RST      9a:55:9a:55:9a:55 > guest             [R]
///
/// A `nud permanent` entry is not replaced by ARP replies, so the race has no
/// outcome left to win. Idempotent, and re-applied after restore because a
/// restored guest inherits the snapshot's neighbour table. Sent as the
/// RTM_NEWNEIGH `ip neigh replace` sends (see `replace_neighbour`), on tokio's
/// blocking pool.
pub async fn pin_namespace_neighbour() {
    pin_namespace_neighbour_over(eth0_route_channel).await;
}

/// `pin_namespace_neighbour` over the socket `open` returns.
async fn pin_namespace_neighbour_over<C, F>(open: F)
where
    C: NetlinkChannel,
    F: FnOnce() -> anyhow::Result<(C, u32)> + Send + 'static,
{
    let pinned = off_the_runtime("the neighbour pin", move || {
        let (mut channel, index) = open()?;
        let address: Ipv4Addr = NAMESPACE_IP
            .parse()
            .context("NAMESPACE_IP is not an IPv4 address")?;
        let lladdr = parse_mac(NAMESPACE_MAC).context("NAMESPACE_MAC is not a MAC address")?;
        replace_neighbour(&mut channel, index, address.into(), lladdr)
    })
    .await;
    match pinned {
        Ok(()) => eprintln!("[fc-agent] pinned {NAMESPACE_IP} to {NAMESPACE_MAC} (permanent)"),
        Err(error) => eprintln!("[fc-agent] WARNING: could not pin {NAMESPACE_IP}: {error:#}"),
    }
}

/// The routed namespace bridge's IPv6 address, the guest's IPv6 default
/// gateway in routed mode, on the bridge whose MAC is `NAMESPACE_MAC`. Kept in
/// sync with `ROUTED_GATEWAY_IPV6` in src/network/routed.rs by
/// `routed_gateway_matches_the_guests_pinned_neighbour` there.
pub(crate) const ROUTED_GATEWAY_IPV6: &str = "fd00::1";

/// Pin the routed IPv6 gateway's neighbour entry to the bridge MAC. RESTORE
/// ONLY, routed clones only (the ones that take a new IPv6).
///
/// A restored clone inherits a correct entry for `fd00::1` (the bridge MAC is
/// pinned on the host side), and `flush_stale_neighbours` deletes it with the
/// rest. The next packet then solicits the gateway sourced from the
/// snapshot-time address, and the address swap that follows deletes that
/// address; when the bridge's advertisement arrives after the deletion it is
/// not delivered, the entry stays INCOMPLETE, and every reply waits for the
/// retransmit a second later. Captured in a routed clone's namespace: the
/// solicitation from the old address at +56.5 ms, the bridge's answer to it at
/// +56.5 ms, the swap's announcement at +57.3 ms, and the clone's SYN-ACKs
/// only after the next solicitation, about one second on. A permanent entry
/// is never resolved, so no solicitation can straddle the swap. Runs after the
/// flush, which would otherwise delete nothing permanent anyway, and before
/// the swap.
pub async fn pin_routed_gateway_neighbour() {
    let pinned = off_the_runtime("the IPv6 gateway pin", move || {
        let (mut channel, index) = eth0_route_channel()?;
        let address: Ipv6Addr = ROUTED_GATEWAY_IPV6
            .parse()
            .context("ROUTED_GATEWAY_IPV6 is not an IPv6 address")?;
        let lladdr = parse_mac(NAMESPACE_MAC).context("NAMESPACE_MAC is not a MAC address")?;
        replace_neighbour(&mut channel, index, address.into(), lladdr)
    })
    .await;
    match pinned {
        Ok(()) => {
            eprintln!("[fc-agent] pinned {ROUTED_GATEWAY_IPV6} to {NAMESPACE_MAC} (permanent)")
        }
        Err(error) => {
            eprintln!("[fc-agent] WARNING: could not pin {ROUTED_GATEWAY_IPV6}: {error:#}")
        }
    }
}

pub fn refresh_gateway_arp() {
    let route_table = match std::fs::read_to_string("/proc/net/route") {
        Ok(table) => table,
        Err(error) => {
            eprintln!("[fc-agent] WARNING: cannot read route table for ARP: {error}");
            return;
        }
    };
    let Some(route) = parse_default_route(&route_table) else {
        eprintln!("[fc-agent] WARNING: could not determine gateway for ARP");
        return;
    };
    let Some(mac) = interface_mac(&route.interface) else {
        eprintln!(
            "[fc-agent] WARNING: no MAC for {}, skipping ARP",
            route.interface
        );
        return;
    };
    let Some(source_ip) = interface_ipv4(&route.interface) else {
        eprintln!(
            "[fc-agent] WARNING: no IPv4 on {}, skipping ARP",
            route.interface
        );
        return;
    };
    let frame = build_arp_request(mac, source_ip, route.gateway);
    const ETH_P_ARP: u16 = 0x0806;
    match send_ethernet_frame(&route.interface, &frame, ETH_P_ARP, [0xff; 6]) {
        Ok(()) => eprintln!(
            "[fc-agent] gateway {} ARP probe sent from {} ({})",
            route.gateway, source_ip, route.interface
        ),
        Err(error) => eprintln!(
            "[fc-agent] WARNING: gateway {} ARP probe failed: {error}",
            route.gateway
        ),
    }
}

/// Configure DNS from the kernel command line.
///
/// Writes `/etc/resolv.conf` on every path, including the paths that find no
/// resolver to write. The rootfs ships a placeholder resolv.conf naming
/// 127.0.0.53, and nothing in the guest listens there because systemd-resolved
/// is not enabled: leaving it in place would present a resolver that cannot
/// answer, and the guest would boot healthy carrying it (#875).
pub fn configure_dns_from_cmdline() {
    eprintln!("[fc-agent] configuring DNS from kernel cmdline");

    let cmdline = match std::fs::read_to_string("/proc/cmdline") {
        Ok(c) => c,
        Err(e) => {
            let reason = format!("/proc/cmdline unreadable: {e}");
            eprintln!("[fc-agent] ERROR: no DNS configured: {reason}");
            write_resolv_conf(&unconfigured_resolv_conf(&reason));
            return;
        }
    };
    eprintln!("[fc-agent] cmdline: {}", cmdline.trim());

    match resolv_conf_from_cmdline(&cmdline) {
        Ok(body) => write_resolv_conf(&body),
        Err(reason) => {
            eprintln!(
                "[fc-agent] ERROR: no DNS configured: {reason}. The guest gets a \
                 resolv.conf with no nameserver; name one with --dns."
            );
            write_resolv_conf(&unconfigured_resolv_conf(&reason));
        }
    }
}

/// Replace `/etc/resolv.conf` and report the body on one console line.
///
/// One line matters: multi-line console messages reach the captured job log
/// with their first line only, so reporting the body verbatim printed the
/// label and none of the nameservers under it.
fn write_resolv_conf(body: &str) {
    match std::fs::write("/etc/resolv.conf", body) {
        Ok(()) => eprintln!(
            "[fc-agent] wrote /etc/resolv.conf: {}",
            body.trim().replace('\n', " ; ")
        ),
        Err(e) => eprintln!(
            "[fc-agent] ERROR: failed to write /etc/resolv.conf: {e}. The rootfs \
             placeholder naming 127.0.0.53 stays in place and cannot answer."
        ),
    }
}

/// The resolv.conf body a kernel command line calls for.
///
/// `fcvm_dns=` carries the servers fcvm resolved and wins outright; it is the
/// only source that can carry more than one, or an IPv6 address. The `ip=`
/// parameter is the fallback: field 7 is the DNS server the kernel's own
/// configurator would use, and field 2 is the gateway, which in every fcvm
/// network mode also forwards DNS.
///
/// `Err` names why no resolver could be derived.
fn resolv_conf_from_cmdline(cmdline: &str) -> Result<String, String> {
    let token = |prefix: &str| -> Option<String> {
        cmdline
            .split_whitespace()
            .find_map(|s| s.strip_prefix(prefix))
            .map(str::to_string)
    };
    let list = |prefix: &str| -> Vec<String> {
        token(prefix)
            .map(|v| {
                v.split('|')
                    .filter(|item| !item.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    resolv_conf_for(&list("fcvm_dns="), &list("fcvm_dns_search="), cmdline)
}

/// The resolv.conf body for these nameservers and search domains.
///
/// With no nameserver the `ip=` parameter of `cmdline` is the fallback: field 7
/// is the DNS server the kernel's own configurator would use, and field 2 is the
/// gateway, which in every fcvm network mode also forwards DNS.
///
/// `Err` names why no resolver could be derived.
fn resolv_conf_for(
    nameservers: &[String],
    search: &[String],
    cmdline: &str,
) -> Result<String, String> {
    let mut nameservers = nameservers.to_vec();
    if nameservers.is_empty() {
        let ip_param = cmdline
            .split_whitespace()
            .find_map(|s| s.strip_prefix("ip="))
            .ok_or_else(|| "no fcvm_dns= or ip= on the kernel command line".to_string())?;
        let fields: Vec<&str> = ip_param.split(':').collect();
        let dns = fields.get(7).copied().unwrap_or("");
        let gateway = fields.get(2).copied().unwrap_or("");
        let fallback = [dns, gateway]
            .into_iter()
            .find(|field| !field.is_empty())
            .ok_or_else(|| format!("ip={ip_param} names neither a DNS server nor a gateway"))?;
        nameservers.push(fallback.to_string());
    }

    let mut body = String::new();
    if !search.is_empty() {
        body.push_str(&format!("search {}\n", search.join(" ")));
    }
    for ns in &nameservers {
        body.push_str(&format!("nameserver {ns}\n"));
    }
    Ok(body)
}

/// The guest's resolv.conf around a restore, for what the guest gave a copy of it.
pub struct GuestResolvers {
    /// What it held until this restore, None when it could not be read.
    pub before: Option<String>,
    /// What the boot command line gave it, None when that names no server.
    pub booted: Option<String>,
    pub now: String,
}

/// Give a restored guest the restoring host's resolvers, and the container that has the
/// guest's (`container_dns`).
///
/// The guest's resolv.conf was written at boot from the preparing host's
/// resolvers and search domains. The restore document carries the ones the
/// restoring host would boot this guest with, and the file is rewritten when its
/// body differs, so a clone on another host does not ask the preparing host's
/// resolvers, which that network may not reach. The `ip=` fallback reads the
/// snapshot's own command line, which names no host.
///
/// Fails when the file cannot be written: a clone published with the preparing
/// host's resolvers asks servers the restoring host's network may not reach.
///
/// Reads and writes files the guest owns, and `/etc/resolv.conf` can be a FIFO, so
/// the work runs on the blocking pool under `RESTORE_FILE_STEP_LIMIT`.
pub async fn apply_restore_dns(dns: &crate::types::RestoreDns) -> anyhow::Result<()> {
    let dns = dns.clone();
    off_the_runtime_within(
        "the restore resolvers",
        RESTORE_FILE_STEP_LIMIT,
        move || {
            let cmdline =
                std::fs::read_to_string("/proc/cmdline").context("reading /proc/cmdline")?;
            let guest =
                apply_restore_dns_at(std::path::Path::new("/etc/resolv.conf"), &dns, &cmdline)?;
            crate::container_dns::follow_guest(&guest).context("the container's resolv.conf")
        },
    )
    .await
}

/// How long a restore waits for one step that touches a file or mount a workload
/// can make block for good.
pub(crate) const RESTORE_FILE_STEP_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

fn apply_restore_dns_at(
    path: &std::path::Path,
    dns: &crate::types::RestoreDns,
    cmdline: &str,
) -> anyhow::Result<GuestResolvers> {
    let before = std::fs::read_to_string(path).ok();
    let rewritten = restore_resolv_conf(before.as_deref(), dns, cmdline);
    if let Some(body) = &rewritten {
        std::fs::write(path, body).with_context(|| format!("writing {}", path.display()))?;
        eprintln!(
            "[fc-agent] wrote {}: {}",
            path.display(),
            body.trim().replace('\n', " ; ")
        );
    }
    Ok(GuestResolvers {
        now: rewritten.or_else(|| before.clone()).unwrap_or_default(),
        before,
        booted: resolv_conf_from_cmdline(cmdline).ok(),
    })
}

/// The resolv.conf body a restore writes, or None when the current file already
/// holds it.
fn restore_resolv_conf(
    current: Option<&str>,
    dns: &crate::types::RestoreDns,
    cmdline: &str,
) -> Option<String> {
    let body = resolv_conf_for(&dns.servers, &dns.search, cmdline)
        .unwrap_or_else(|reason| unconfigured_resolv_conf(&reason));
    (current != Some(body.as_str())).then_some(body)
}

/// The body written when the command line named no resolver: the reason, and
/// no nameserver line. A comment cannot be mistaken for configuration.
fn unconfigured_resolv_conf(reason: &str) -> String {
    format!("# fc-agent configured no DNS: {reason}\n")
}

/// The `ipv6=<client>|<gateway>[|local]` boot parameter's parts: the guest's address,
/// its gateway, and whether the gateway is all it reaches (no default route).
fn parse_ipv6_param(param: &str) -> Option<(&str, &str, bool)> {
    match param.split('|').collect::<Vec<_>>()[..] {
        [client, gateway] => Some((client, gateway, false)),
        [client, gateway, "local"] => Some((client, gateway, true)),
        _ => None,
    }
}

/// Configure IPv6 from kernel ipv6= boot parameter.
pub fn configure_ipv6_from_cmdline() {
    eprintln!("[fc-agent] checking for IPv6 configuration");

    let cmdline = match std::fs::read_to_string("/proc/cmdline") {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[fc-agent] WARNING: failed to read /proc/cmdline: {}", e);
            return;
        }
    };

    let ipv6_param = cmdline
        .split_whitespace()
        .find(|s| s.starts_with("ipv6="))
        .map(|s| s.trim_start_matches("ipv6="));

    let ipv6_param = match ipv6_param {
        Some(p) => p,
        None => {
            eprintln!("[fc-agent] no ipv6= parameter, IPv6 not configured");
            return;
        }
    };
    eprintln!("[fc-agent] ipv6 param: {}", ipv6_param);

    let Some((client_raw, gateway, local_only)) = parse_ipv6_param(ipv6_param) else {
        eprintln!("[fc-agent] WARNING: invalid ipv6= format, expected <client>|<gateway>[|local]");
        return;
    };

    // Parse optional prefix length from client address (e.g., "addr/128" or just "addr").
    // Routed mode passes /128 (VM's only neighbor is the bridge, no on-link /64 needed).
    // Pasta mode omits the prefix, defaulting to /64 (needed for on-link NDP to fd00::2).
    let (client, prefix_len) = if let Some((addr, pfx)) = client_raw.split_once('/') {
        (addr, pfx)
    } else {
        (client_raw, "64")
    };

    eprintln!(
        "[fc-agent] IPv6: client={}, prefix=/{}, gateway={}",
        client, prefix_len, gateway
    );

    // nodad: DAD is pointless on a Firecracker TAP (single endpoint) and adds
    // 1-2s of "tentative" state that blocks IPv6 traffic.
    let addr_cidr = format!("{}/{}", client, prefix_len);
    let addr_output = std::process::Command::new("ip")
        .args(["-6", "addr", "add", &addr_cidr, "dev", "eth0", "nodad"])
        .output();

    match addr_output {
        Ok(output) if output.status.success() => {
            eprintln!("[fc-agent] added IPv6 address {} to eth0", addr_cidr);
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("File exists") {
                eprintln!("[fc-agent] IPv6 address already exists on eth0");
            } else {
                eprintln!("[fc-agent] WARNING: failed to add IPv6 address: {}", stderr);
            }
        }
        Err(e) => {
            eprintln!("[fc-agent] WARNING: failed to run ip -6 addr add: {}", e);
        }
    }

    // A guest on a host without global IPv6 reaches its gateway, on-link in the
    // /64, and nothing beyond it, so a connection elsewhere fails at once and the
    // client falls back to IPv4.
    if local_only {
        eprintln!("[fc-agent] IPv6 reaches only the gateway {gateway}: no default route");
        return;
    }

    // Use "replace" not "add" — RA may have already installed a default route.
    // "onlink" skips NDP reachability check — needed when the bridge gateway's
    // DAD hasn't completed yet at the time fc-agent runs.
    let route_output = std::process::Command::new("ip")
        .args([
            "-6", "route", "replace", "default", "via", gateway, "dev", "eth0", "onlink",
        ])
        .output();

    match route_output {
        Ok(output) if output.status.success() => {
            eprintln!("[fc-agent] added IPv6 default route via {}", gateway);
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("File exists") {
                eprintln!("[fc-agent] IPv6 default route already exists");
            } else {
                eprintln!("[fc-agent] WARNING: failed to add IPv6 route: {}", stderr);
            }
        }
        Err(e) => {
            eprintln!("[fc-agent] WARNING: failed to run ip -6 route add: {}", e);
        }
    }
}

/// The change a restore makes to eth0's IPv6 default route.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Ipv6RouteChange {
    /// Add the default route via the gateway, as a boot without `local` does.
    Add,
    /// Delete the default route via the gateway, as a boot with `local` never adds it.
    Delete,
}

/// The default routes on `device` in `/proc/net/ipv6_route`, by gateway. A row is
/// the destination, its prefix length, the source, its prefix length, the next hop,
/// the metric, three counters and flags, and the device; addresses are 32 hex digits.
fn ipv6_default_route_gateways(table: &str, device: &str) -> Vec<Ipv6Addr> {
    table
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let [destination, destination_len, _, _, next_hop, _, _, _, _, dev] = fields[..] else {
                return None;
            };
            let destination = u128::from_str_radix(destination, 16).ok()?;
            let destination_len = u8::from_str_radix(destination_len, 16).ok()?;
            (destination == 0 && destination_len == 0 && dev == device)
                .then(|| u128::from_str_radix(next_hop, 16).ok().map(Ipv6Addr::from))
                .flatten()
        })
        .collect()
}

/// What makes eth0's IPv6 default route the one the restoring host's mode needs:
/// a route via `gateway` when the host reaches beyond the gateway (`want` true), none
/// when the gateway is all it reaches. None when the route table already says so.
fn ipv6_default_route_change(
    table: &str,
    gateway: Ipv6Addr,
    want: bool,
) -> Option<Ipv6RouteChange> {
    let present = ipv6_default_route_gateways(table, "eth0").contains(&gateway);
    match (want, present) {
        (true, false) => Some(Ipv6RouteChange::Add),
        (false, true) => Some(Ipv6RouteChange::Delete),
        _ => None,
    }
}

/// Give eth0 the IPv6 default route the restoring host's mode needs (#2549). The
/// boot sets it once from the `ipv6=` parameter: a route via the gateway, or none
/// with `local`, when the host the snapshot was made on had no global IPv6 address.
/// A snapshot is restored on hosts whose state differs from that one's, so the
/// restore sets it from the host that restores it. The gateway is the boot
/// parameter's, which the restoring namespace has too. Returns whether it changed
/// the route; a guest booted without `ipv6=` has nothing to change.
pub fn apply_ipv6_default_route(want: bool) -> anyhow::Result<bool> {
    let cmdline = std::fs::read_to_string("/proc/cmdline").context("reading /proc/cmdline")?;
    let Some(param) = cmdline
        .split_whitespace()
        .find_map(|s| s.strip_prefix("ipv6="))
    else {
        return Ok(false);
    };
    let (_, gateway, _) = parse_ipv6_param(param)
        .with_context(|| format!("the boot's ipv6= parameter {param:?} is malformed"))?;
    let gateway: Ipv6Addr = gateway
        .parse()
        .with_context(|| format!("the boot's IPv6 gateway {gateway:?}"))?;
    let table =
        std::fs::read_to_string("/proc/net/ipv6_route").context("reading /proc/net/ipv6_route")?;
    let Some(change) = ipv6_default_route_change(&table, gateway, want) else {
        return Ok(false);
    };
    let gateway = gateway.to_string();
    let args: &[&str] = match change {
        Ipv6RouteChange::Add => &[
            "-6", "route", "replace", "default", "via", &gateway, "dev", "eth0", "onlink",
        ],
        Ipv6RouteChange::Delete => &[
            "-6", "route", "del", "default", "via", &gateway, "dev", "eth0",
        ],
    };
    let output = std::process::Command::new("ip")
        .args(args)
        .output()
        .context("running ip -6 route")?;
    if !output.status.success() {
        anyhow::bail!(
            "ip {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    eprintln!(
        "[fc-agent] IPv6 default route via {gateway}: {}",
        match change {
            Ipv6RouteChange::Add => "added, the restoring host has global IPv6",
            Ipv6RouteChange::Delete => "deleted, the restoring host has no global IPv6",
        }
    );
    Ok(true)
}

const NETLINK_ROUTE: i32 = 0;
const RTM_NEWADDR: u16 = 20;
const RTM_DELADDR: u16 = 21;
const RTM_GETADDR: u16 = 22;
const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const IFA_CACHEINFO: u16 = 6;
const IFA_F_NODAD: u8 = 0x02;
/// An address the kernel picks as the source of a connection only when it has no other.
const IFA_F_DEPRECATED: u8 = 0x20;
/// Flags of an address the kernel does not use as it uses a new one: duplicate address
/// detection failed (0x08) or is under way (0x40), or the address is deprecated (0x20).
const IFA_F_NOT_IN_FULL_USE: u8 = 0x08 | IFA_F_DEPRECATED | 0x40;
const RT_SCOPE_UNIVERSE: u8 = 0;

/// `struct ifaddrmsg`, the fixed part of every address message.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct IfAddrMessage {
    family: u8,
    prefix_len: u8,
    flags: u8,
    scope: u8,
    index: u32,
}

const _: () = assert!(std::mem::size_of::<IfAddrMessage>() == 8);

/// An IPv6 address and its prefix length, the form `ip -6 addr` names one in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Ipv6Prefix {
    address: Ipv6Addr,
    prefix_len: u8,
}

/// A global address on an interface, with its `ifa_flags`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HeldIpv6 {
    prefix: Ipv6Prefix,
    flags: u8,
}

impl std::fmt::Display for Ipv6Prefix {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}/{}", self.address, self.prefix_len)
    }
}

/// Reconfigure the guest's IPv6 address on eth0 after snapshot restore.
///
/// Replaces the snapshot's shared guest IPv6 with the unique per-clone address.
/// This is called during handle_clone_restore(), BEFORE any network traffic
/// can use the old address.
///
/// This is the swap `ip -6 addr show`, `del` and `add` performed, sent over
/// rtnetlink by fc-agent itself. The swap runs before the restore
/// acknowledgement, and in a restored guest every fork and exec of a binary
/// that was cold at snapshot time faults its pages in through the memory
/// server. Its receives block, so it runs on tokio's blocking pool (see
/// `off_the_runtime`).
/// Returns the address it removed from eth0, if it found one.
pub async fn reconfigure_ipv6(new_ipv6: &str) -> Option<Ipv6Addr> {
    let retired = reconfigure_ipv6_over(eth0_route_channel, new_ipv6).await;
    // Announced only once eth0 answers a solicitation for the address: see
    // `announce_ipv6`.
    let address = new_ipv6.to_owned();
    let joined = off_the_runtime("the solicited-node join", move || {
        await_solicited_node_group("eth0", &address, SOLICITED_NODE_JOIN_LIMIT);
        Ok(())
    })
    .await;
    if let Err(error) = joined {
        eprintln!("[fc-agent] WARNING: waiting for the solicited-node join: {error:#}");
    }
    announce_ipv6("eth0", new_ipv6);
    retired
}

/// The Ethernet multicast address of ff02::1, all nodes.
const ALL_NODES_MAC: [u8; 6] = [0x33, 0x33, 0x00, 0x00, 0x00, 0x01];
const ALL_NODES: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1);

/// Build an unsolicited Neighbor Advertisement for `address` (RFC 4861 7.2.6):
/// Ethernet to 33:33:00:00:00:01, IPv6 from `address` to ff02::1 with hop
/// limit 255, ICMPv6 type 136 with only the Override flag set, the target
/// `address`, and a Target Link-Layer Address option carrying `mac`.
fn build_unsolicited_na(mac: [u8; 6], address: Ipv6Addr) -> [u8; 86] {
    const ICMPV6_LENGTH: usize = 32;
    let mut frame = [0u8; 86];
    frame[0..6].copy_from_slice(&ALL_NODES_MAC);
    frame[6..12].copy_from_slice(&mac);
    frame[12..14].copy_from_slice(&0x86ddu16.to_be_bytes());
    let ip = &mut frame[14..54];
    ip[0] = 0x60; // version 6, traffic class and flow label zero
    ip[4..6].copy_from_slice(&(ICMPV6_LENGTH as u16).to_be_bytes());
    ip[6] = 58; // next header: ICMPv6
    ip[7] = 255; // hop limit: receivers drop ND messages with any other
    ip[8..24].copy_from_slice(&address.octets());
    ip[24..40].copy_from_slice(&ALL_NODES.octets());
    let icmp = &mut frame[54..86];
    icmp[0] = 136; // Neighbor Advertisement
    icmp[4] = 0x20; // Override; not Router, not Solicited
    icmp[8..24].copy_from_slice(&address.octets());
    icmp[24] = 2; // option: Target Link-Layer Address
    icmp[25] = 1; // length in units of 8 bytes
    icmp[26..32].copy_from_slice(&mac);
    let checksum = icmpv6_checksum(address, ALL_NODES, &frame[54..86]);
    frame[56..58].copy_from_slice(&checksum.to_be_bytes());
    frame
}

/// The ICMPv6 checksum over the IPv6 pseudo-header and `message` (whose own
/// checksum field must be zero).
fn icmpv6_checksum(source: Ipv6Addr, destination: Ipv6Addr, message: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut add = |bytes: &[u8]| {
        for pair in bytes.chunks(2) {
            let word = u16::from_be_bytes([pair[0], *pair.get(1).unwrap_or(&0)]);
            sum += u32::from(word);
        }
    };
    add(&source.octets());
    add(&destination.octets());
    add(&(message.len() as u32).to_be_bytes());
    add(&[0, 0, 0, 58]);
    add(message);
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// Announce a clone's new IPv6 on `interface` with one unsolicited Neighbor
/// Advertisement, natively and without waiting.
///
/// A client that dials the clone's address before the guest holds it (one
/// retrying while the clone restores) leaves the host's neighbour entry for
/// that address INCOMPLETE: its Neighbor Solicitation reached a guest that
/// did not have the address yet, and the next one goes out only after the
/// retransmit timer, one second later. Every connection to the address waits
/// in that entry's queue until then. Measured on routed clones: with a client
/// dialling from the clone's start, the host's entry was still INCOMPLETE at
/// the restore ACK and the first connection after the ACK took 787 to 893 ms;
/// with no client before the ACK it took 1 to 4 ms. An unsolicited
/// advertisement updates an INCOMPLETE entry and sends its queue at once
/// (`ndisc_recv_na`); with no entry it changes nothing.
///
/// So it is sent only after eth0 has joined the address's solicited-node group
/// (`await_solicited_node_group`, in `reconfigure_ipv6`). A host whose entry did
/// not exist when the advertisement arrived creates one on its next packet and
/// solicits the address on that group, and the guest drops that solicitation
/// until the join. Measured on potato burst wakes at 4 concurrent restores
/// (#2631): in each of 24 wakes that took 1.06 to 1.12 s, the advertisement
/// arrived 50.6 to 52.2 ms after `snapshot run` started, the host's first
/// solicitation 0.02 to 1.3 ms later went unanswered, and its retransmit a
/// second later was answered.
pub fn announce_ipv6(interface: &str, address: &str) {
    let Ok(address) = address.parse::<Ipv6Addr>() else {
        eprintln!("[fc-agent] WARNING: {address:?} is not an IPv6 address; not announcing it");
        return;
    };
    let Some(mac) = interface_mac(interface) else {
        eprintln!("[fc-agent] WARNING: no MAC for {interface}; not announcing {address}");
        return;
    };
    const ETH_P_IPV6: u16 = 0x86dd;
    let frame = build_unsolicited_na(mac, address);
    match send_ethernet_frame(interface, &frame, ETH_P_IPV6, ALL_NODES_MAC) {
        Ok(()) => eprintln!("[fc-agent] announced IPv6 {address} on {interface}"),
        Err(error) => {
            eprintln!(
                "[fc-agent] WARNING: announcing IPv6 {address} on {interface} failed: {error}"
            )
        }
    }
}

/// The solicited-node multicast group of `address` (RFC 4291 2.7.1):
/// ff02::1:ff00:0/104 with the address's low 24 bits.
fn solicited_node_group(address: Ipv6Addr) -> Ipv6Addr {
    let low = address.octets();
    let mut group = [0u8; 16];
    group[0] = 0xff;
    group[1] = 0x02;
    group[11] = 0x01;
    group[12] = 0xff;
    group[13..16].copy_from_slice(&low[13..16]);
    Ipv6Addr::from(group)
}

/// Whether `/proc/net/igmp6` text lists `group` on `interface`. Each line is
/// the interface index, its name, the group as 32 hex digits, then counters.
fn igmp6_lists(igmp6: &str, interface: &str, group: Ipv6Addr) -> bool {
    igmp6.lines().any(|line| {
        let mut fields = line.split_whitespace().skip(1);
        fields.next() == Some(interface)
            && fields
                .next()
                .and_then(|hex| u128::from_str_radix(hex, 16).ok())
                .is_some_and(|bits| Ipv6Addr::from(bits) == group)
    })
}

/// The longest a restore waits for eth0 to join a new address's solicited-node
/// group before it announces the address anyway.
const SOLICITED_NODE_JOIN_LIMIT: std::time::Duration = std::time::Duration::from_millis(250);

/// Wait until `interface` has joined the solicited-node group of `address`, at
/// most `limit`. Blocks: run it off the runtime.
///
/// An address added with RTM_NEWADDR is on the interface when the request
/// returns, but the kernel joins its solicited-node group later, in
/// `addrconf_dad_work`, a work item the add queues (`addrconf_dad_begin`,
/// Linux 7.3). Until then the guest drops a Neighbor Solicitation for the
/// address, which is sent to that group.
fn await_solicited_node_group(interface: &str, address: &str, limit: std::time::Duration) {
    let Ok(address) = address.parse::<Ipv6Addr>() else {
        return;
    };
    let group = solicited_node_group(address);
    let started = std::time::Instant::now();
    loop {
        let listed = std::fs::read_to_string("/proc/net/igmp6")
            .is_ok_and(|igmp6| igmp6_lists(&igmp6, interface, group));
        if listed {
            eprintln!(
                "[fc-agent] {interface} joined {group} for {address} after {:.3} ms",
                started.elapsed().as_secs_f64() * 1000.0
            );
            return;
        }
        if started.elapsed() >= limit {
            eprintln!(
                "[fc-agent] WARNING: {interface} has not joined {group} for {address} after \
                 {limit:?}; announcing it anyway"
            );
            return;
        }
        std::thread::sleep(std::time::Duration::from_micros(200));
    }
}

/// `reconfigure_ipv6` over the socket `open` returns.
async fn reconfigure_ipv6_over<C, F>(open: F, new_ipv6: &str) -> Option<Ipv6Addr>
where
    C: NetlinkChannel,
    F: FnOnce() -> anyhow::Result<(C, u32)> + Send + 'static,
{
    eprintln!("[fc-agent] reconfiguring IPv6: new address = {}", new_ipv6);
    let new_ipv6 = new_ipv6.to_owned();
    let swapped = off_the_runtime("the IPv6 swap", move || {
        let (mut channel, index) = open()?;
        Ok(swap_global_ipv6(&mut channel, index, &new_ipv6))
    })
    .await;
    swapped.unwrap_or_else(|error| {
        eprintln!("[fc-agent] WARNING: cannot reconfigure IPv6: {error:#}");
        None
    })
}

/// The host identity address this guest holds, and whether a restore set it.
///
/// It is the `HOST_IPV6` the boot plan named until a restore moves it to the
/// restoring host's (`apply_host_identity`). It is remembered here rather than
/// re-read from the boot plan, which still names the preparing host.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct HostIdentity {
    address: Option<Ipv6Addr>,
    restored: bool,
}

static HOST_IDENTITY: std::sync::Mutex<HostIdentity> = std::sync::Mutex::new(HostIdentity {
    address: None,
    restored: false,
});

/// Add the boot's host identity address to every interface that carries it,
/// given the boot plan's `HOST_IPV6`.
///
/// The decision and the adds run under one hold of `HOST_IDENTITY`, the hold a
/// restore swaps the address under (`apply_host_identity`): a restore of a snapshot
/// taken before this step can run beside it.
pub fn add_boot_host_identity(plan_address: &str) {
    let mut identity = HOST_IDENTITY.lock().unwrap();
    let Some(address) = boot_host_identity_in(&mut identity, plan_address) else {
        return;
    };
    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    for dev in host_identity_devices(&cmdline) {
        let result = std::process::Command::new("ip")
            .args(["addr", "add", &format!("{address}/128"), "dev", dev])
            .args(match host_identity_flags(dev) & IFA_F_DEPRECATED {
                0 => &[][..],
                _ => &["preferred_lft", "0"],
            })
            .output();
        match result {
            Ok(o) if o.status.success() => {
                eprintln!("[fc-agent] added {address} to {dev} for host identity");
            }
            Ok(o) => {
                let stderr = String::from_utf8_lossy(&o.stderr);
                if stderr.contains("File exists") {
                    eprintln!("[fc-agent] {address} already on {dev}");
                }
            }
            Err(e) => eprintln!("[fc-agent] ip addr add failed: {e}"),
        }
    }
}

/// The host identity address the boot adds (`add_boot_host_identity`), given the
/// boot plan's `HOST_IPV6`.
///
/// A clone of a snapshot taken before the container launched restores before
/// the boot reaches this step, and its restore has already set the restoring
/// host's address; the boot plan's, which names the preparing host, must not
/// replace it. Otherwise the plan's address is recorded so a later restore can
/// replace it.
fn boot_host_identity_in(identity: &mut HostIdentity, plan_address: &str) -> Option<String> {
    if identity.restored {
        return identity.address.map(|address| address.to_string());
    }
    match plan_address.parse::<Ipv6Addr>() {
        Ok(address) => identity.address = Some(address),
        Err(_) => eprintln!(
            "[fc-agent] WARNING: HOST_IPV6 {plan_address:?} is not an IPv6 address; a \
             restore cannot replace it"
        ),
    }
    Some(plan_address.to_string())
}

/// The boot plan's environment with `HOST_IPV6` naming the identity this guest
/// holds, for the container the boot launches.
///
/// The plan was captured by the preparing host, so after a restore of a snapshot
/// taken before the container launched its `HOST_IPV6` names the preparing host.
/// The restore moved the guest to the restoring host's address, or to none, and
/// the container must be given the same.
pub fn reconcile_host_ipv6_env(env: &mut std::collections::HashMap<String, String>) {
    let identity = *HOST_IDENTITY.lock().unwrap();
    reconcile_host_ipv6_env_in(env, identity);
}

fn reconcile_host_ipv6_env_in(
    env: &mut std::collections::HashMap<String, String>,
    identity: HostIdentity,
) {
    if !identity.restored {
        return;
    }
    match identity.address {
        Some(address) => {
            env.insert("HOST_IPV6".to_string(), address.to_string());
        }
        None => {
            env.remove("HOST_IPV6");
        }
    }
}

/// The interfaces that carry the host identity address under this kernel
/// command line. A routed guest holds it on lo only, because the namespace answers
/// no NDP for it. The other modes hold it on lo and eth0.
pub fn host_identity_devices(cmdline: &str) -> &'static [&'static str] {
    let routed = cmdline
        .split_whitespace()
        .any(|p| p.starts_with("ipv6=") && p.contains("/128"));
    if routed {
        &["lo"]
    } else {
        &["lo", "eth0"]
    }
}

/// The flags of the host identity address on `device`.
///
/// On eth0 it is deprecated: the guest's network carries what comes from the address it
/// gave the guest, and the TUN stack drops the rest, so the kernel must not send from this
/// one. On lo it is not. The kernel prefers an address of the interface a packet leaves
/// through, and a routed restore removes the deprecated addresses of lo
/// (`retired_address::parse_retired_on_lo`).
fn host_identity_flags(device: &str) -> u8 {
    match device {
        "lo" => IFA_F_NODAD,
        _ => IFA_F_NODAD | IFA_F_DEPRECATED,
    }
}

/// Move the guest's host identity address to `new`, the restoring host's.
///
/// The restore document names the address the restoring host was given, or none.
/// Every interface that carries the identity gets the new address before the old
/// one is deleted from any of them, so a service looking its host up on lo always
/// finds an address. `None` removes the old address: a restore on a host that names
/// no identity must not keep the preparing host's.
///
/// Fails when an add or delete fails, which keeps the clone unpublished: a clone
/// that answers as the preparing host, or as two hosts, is the state this step
/// exists to prevent.
pub async fn apply_host_identity(new: Option<&str>) -> anyhow::Result<()> {
    let new = new
        .map(|address| {
            address
                .parse::<Ipv6Addr>()
                .with_context(|| format!("host-ipv6 {address:?} is not an IPv6 address"))
        })
        .transpose()?;
    let cmdline = std::fs::read_to_string("/proc/cmdline").context("reading /proc/cmdline")?;
    let devices = host_identity_devices(&cmdline);
    // One hold covers the read of the old address, the swap and the record of the
    // new one, so the boot's step (`add_boot_host_identity`) runs wholly before or
    // wholly after it.
    off_the_runtime("the host identity swap", move || {
        let mut identity = HOST_IDENTITY.lock().unwrap();
        let old = identity.address;
        if old == new {
            identity.restored = true;
            return Ok(());
        }
        eprintln!("[fc-agent] moving the host identity from {old:?} to {new:?} on {devices:?}");
        let mut channel = KernelChannel::open(NETLINK_ROUTE, "NETLINK_ROUTE")?;
        let mut indices = Vec::with_capacity(devices.len());
        for device in devices {
            let name = std::ffi::CString::new(*device).expect("interface names hold no NUL");
            // SAFETY: the argument is a NUL-terminated string.
            let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
            if index == 0 {
                return Err(std::io::Error::last_os_error())
                    .with_context(|| format!("{device} has no interface index"));
            }
            indices.push((*device, index));
        }
        swap_host_identity(&mut channel, &indices, old, new)?;
        *identity = HostIdentity {
            address: new,
            restored: true,
        };
        Ok(())
    })
    .await
}

/// Add `new` as a /128 on every interface in `indices`, then delete `old` from
/// every one of them. An interface that already holds `new`, or no longer holds
/// `old`, is the end state already and not an error.
fn swap_host_identity<C: NetlinkChannel>(
    channel: &mut C,
    indices: &[(&str, u32)],
    old: Option<Ipv6Addr>,
    new: Option<Ipv6Addr>,
) -> anyhow::Result<()> {
    let errno = |error: &anyhow::Error| {
        error
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::raw_os_error)
    };
    if let Some(address) = new {
        for (device, index) in indices {
            let prefix = Ipv6Prefix {
                address,
                prefix_len: 128,
            };
            let flags = NLM_F_CREATE | NLM_F_EXCL;
            match change_address(
                channel,
                RTM_NEWADDR,
                flags,
                *index,
                prefix,
                host_identity_flags(device),
            ) {
                Ok(()) => eprintln!("[fc-agent] added host identity {address} to {device}"),
                Err(error) if errno(&error) == Some(libc::EEXIST) => {
                    eprintln!("[fc-agent] host identity {address} already on {device}")
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("adding host identity {address} to {device}"))
                }
            }
        }
    }
    if let Some(address) = old {
        for (device, index) in indices {
            let prefix = Ipv6Prefix {
                address,
                prefix_len: 128,
            };
            match change_address(channel, RTM_DELADDR, 0, *index, prefix, 0) {
                Ok(()) => eprintln!("[fc-agent] removed old host identity {address} from {device}"),
                Err(error) if errno(&error) == Some(libc::EADDRNOTAVAIL) => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("removing old host identity {address} from {device}")
                    })
                }
            }
        }
    }
    Ok(())
}

/// Run blocking netlink work on tokio's blocking pool and wait for it.
///
/// Each receive can block for the socket's five-second timeout, and a guest
/// with one or two vCPUs has that many runtime workers. The exec rebind and
/// the output writer need them while the restore waits on the kernel.
pub(crate) async fn off_the_runtime<T: Send + 'static>(
    work: &str,
    step: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    tokio::task::spawn_blocking(step)
        .await
        .with_context(|| format!("{work} did not finish"))?
}

/// [`off_the_runtime`] for work that a peer can block for good: a FIFO where a
/// file was, a hung mount. The restore stops waiting after `limit` and fails
/// closed; the blocking-pool thread stays in the call, which costs the pool one
/// thread and no runtime worker.
pub(crate) async fn off_the_runtime_within<T: Send + 'static>(
    work: &str,
    limit: std::time::Duration,
    step: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    tokio::time::timeout(limit, off_the_runtime(work, step))
        .await
        .map_err(|_| anyhow::anyhow!("{work} did not finish within {limit:?}"))?
}

/// eth0's interface index and a NETLINK_ROUTE socket to change it with.
fn eth0_route_channel() -> anyhow::Result<(KernelChannel, u32)> {
    // SAFETY: the argument is a NUL-terminated string.
    let index = unsafe { libc::if_nametoindex(c"eth0".as_ptr()) };
    if index == 0 {
        return Err(std::io::Error::last_os_error()).context("eth0 has no interface index");
    }
    Ok((KernelChannel::open(NETLINK_ROUTE, "NETLINK_ROUTE")?, index))
}

/// Remove the first global IPv6 on interface `index`, then add `new_ipv6` as a
/// /128 without duplicate address detection. Every failure is a warning, and a
/// failed lookup or removal still adds the new address. Returns the address it
/// removed.
///
/// A guest that restores with the address it was snapshotted with, already a usable
/// /128, keeps it: the interface ends as the swap would leave it. The removal and the
/// add each wait in the kernel, and so does the solicited-node join after them, about
/// 6 ms of a restore in all.
fn swap_global_ipv6<C: NetlinkChannel>(
    channel: &mut C,
    index: u32,
    new_ipv6: &str,
) -> Option<Ipv6Addr> {
    let old = first_global_ipv6(channel, index).unwrap_or_else(|error| {
        eprintln!("[fc-agent] WARNING: failed to list IPv6 addrs: {error:#}");
        None
    });
    if let Some(held) = old {
        if held.prefix.prefix_len == 128
            && held.flags & IFA_F_NOT_IN_FULL_USE == 0
            && new_ipv6.parse() == Ok(held.prefix.address)
        {
            eprintln!("[fc-agent] eth0 already holds IPv6 {}", held.prefix);
            return None;
        }
    }
    let mut removed = None;
    if let Some(HeldIpv6 { prefix: old, .. }) = old {
        match change_address(channel, RTM_DELADDR, 0, index, old, 0) {
            Ok(()) => {
                eprintln!("[fc-agent] removed old IPv6 {old} from eth0");
                removed = Some(old.address);
            }
            Err(error) => eprintln!("[fc-agent] WARNING: failed to remove old IPv6: {error:#}"),
        }
    }
    // nodad: DAD is pointless on a Firecracker TAP (only one endpoint), and its
    // 1-2 s tentative period keeps the VM from using the address, which fails
    // IPv6 connectivity in tests.
    let added = new_ipv6
        .parse::<Ipv6Addr>()
        .with_context(|| format!("{new_ipv6:?} is not an IPv6 address"))
        .and_then(|address| {
            let address = Ipv6Prefix {
                address,
                prefix_len: 128,
            };
            let flags = NLM_F_CREATE | NLM_F_EXCL;
            change_address(channel, RTM_NEWADDR, flags, index, address, IFA_F_NODAD)
        });
    match added {
        Ok(()) => eprintln!("[fc-agent] added new IPv6 {}/128 to eth0", new_ipv6),
        Err(error) => eprintln!("[fc-agent] WARNING: failed to add new IPv6: {error:#}"),
    }
    removed
}

/// The address `ip -6 addr show dev <index> scope global` lists first: the
/// first global-scope IPv6 on the interface, in the kernel's dump order.
fn first_global_ipv6<C: NetlinkChannel>(
    channel: &mut C,
    index: u32,
) -> anyhow::Result<Option<HeldIpv6>> {
    let sequence = NEXT_NETLINK_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    channel.send(&address_dump_request(sequence))?;
    let mut first = None;
    let interrupted = read_dump(
        channel,
        sequence,
        RTM_GETADDR,
        RTM_NEWADDR,
        OnInterrupt::Keep,
        |_, payload| {
            if first.is_none() {
                first = global_address_on(payload, index)?;
            }
            Ok(())
        },
        |_, _| Ok(()),
    )
    .context("IPv6 address dump failed")?;
    // iproute2 warns about an interrupted dump and keeps what it read.
    if interrupted {
        eprintln!("[fc-agent] WARNING: IPv6 address dump was interrupted");
    }
    Ok(first)
}

/// The address one RTM_NEWADDR record describes, if it is a global IPv6 on
/// interface `index`. That is IFA_LOCAL when the record carries one (an address
/// with a peer) and IFA_ADDRESS otherwise, the address `ip` prints.
fn global_address_on(payload: &[u8], index: u32) -> anyhow::Result<Option<HeldIpv6>> {
    let message: IfAddrMessage = read_unaligned(payload)?;
    if message.family != libc::AF_INET6 as u8
        || message.index != index
        || message.scope != RT_SCOPE_UNIVERSE
    {
        return Ok(None);
    }
    let mut local = None;
    let mut address = None;
    let mut offset = netlink_align(std::mem::size_of::<IfAddrMessage>());
    while offset + 4 <= payload.len() {
        let length = u16::from_ne_bytes([payload[offset], payload[offset + 1]]) as usize;
        let kind = u16::from_ne_bytes([payload[offset + 2], payload[offset + 3]]);
        if length < 4 || offset + length > payload.len() {
            bail!("invalid address attribute length {length} at offset {offset}");
        }
        if let Ok(octets) = <[u8; 16]>::try_from(&payload[offset + 4..offset + length]) {
            match kind {
                IFA_LOCAL => local = Some(Ipv6Addr::from(octets)),
                IFA_ADDRESS => address = Some(Ipv6Addr::from(octets)),
                _ => {}
            }
        }
        offset += netlink_align(length);
    }
    Ok(local.or(address).map(|address| HeldIpv6 {
        prefix: Ipv6Prefix {
            address,
            prefix_len: message.prefix_len,
        },
        flags: message.flags,
    }))
}

/// Send one address request and wait for the kernel's acknowledgement.
fn change_address<C: NetlinkChannel>(
    channel: &mut C,
    message_type: u16,
    flags: u16,
    index: u32,
    address: Ipv6Prefix,
    address_flags: u8,
) -> anyhow::Result<()> {
    let sequence = NEXT_NETLINK_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let request = address_request(
        message_type,
        NLM_F_REQUEST | NLM_F_ACK | flags,
        sequence,
        index,
        address,
        address_flags,
    );
    request_acknowledged(channel, &request, sequence, message_type)
}

/// The request `ip -6 addr add` or `del` sends for `address` on interface
/// `index`: an ifaddrmsg, then IFA_LOCAL and IFA_ADDRESS, both the address. The kernel
/// takes [`IFA_F_DEPRECATED`] from no request and sets it on an address whose preferred
/// lifetime is 0, so for that flag the request also carries the lifetimes.
fn address_request(
    message_type: u16,
    flags: u16,
    sequence: u32,
    index: u32,
    address: Ipv6Prefix,
    address_flags: u8,
) -> Vec<u8> {
    const ATTRIBUTE_LEN: usize = 4 + 16;
    /// `struct ifa_cacheinfo`: the preferred lifetime 0, the valid one without end, and two
    /// times the kernel fills in.
    const DEPRECATED_FOR_GOOD: [u32; 4] = [0, u32::MAX, 0, 0];
    let address_bytes = address.address.octets();
    let lifetimes = DEPRECATED_FOR_GOOD.map(u32::to_ne_bytes).concat();
    let mut attributes = vec![
        (IFA_LOCAL, &address_bytes[..]),
        (IFA_ADDRESS, &address_bytes[..]),
    ];
    if address_flags & IFA_F_DEPRECATED != 0 {
        attributes.push((IFA_CACHEINFO, &lifetimes));
    }
    let length = std::mem::size_of::<NetlinkHeader>()
        + std::mem::size_of::<IfAddrMessage>()
        + attributes.len() * ATTRIBUTE_LEN;
    let mut bytes = Vec::with_capacity(length);
    append_netlink_header(
        &mut bytes,
        NetlinkHeader {
            length: length as u32,
            message_type,
            flags,
            sequence,
            port_id: 0,
        },
    );
    append_ifaddr(
        &mut bytes,
        IfAddrMessage {
            family: libc::AF_INET6 as u8,
            prefix_len: address.prefix_len,
            flags: address_flags,
            scope: RT_SCOPE_UNIVERSE,
            index,
        },
    );
    for (kind, value) in attributes {
        bytes.extend_from_slice(&(ATTRIBUTE_LEN as u16).to_ne_bytes());
        bytes.extend_from_slice(&kind.to_ne_bytes());
        bytes.extend_from_slice(value);
    }
    bytes
}

/// An RTM_GETADDR dump of every IPv6 address, the request behind
/// `ip -6 addr show`.
fn address_dump_request(sequence: u32) -> Vec<u8> {
    let length = std::mem::size_of::<NetlinkHeader>() + std::mem::size_of::<IfAddrMessage>();
    let mut bytes = Vec::with_capacity(length);
    append_netlink_header(
        &mut bytes,
        NetlinkHeader {
            length: length as u32,
            message_type: RTM_GETADDR,
            flags: NLM_F_REQUEST | NLM_F_DUMP,
            sequence,
            port_id: 0,
        },
    );
    append_ifaddr(
        &mut bytes,
        IfAddrMessage {
            family: libc::AF_INET6 as u8,
            prefix_len: 0,
            flags: 0,
            scope: 0,
            index: 0,
        },
    );
    bytes
}

fn append_ifaddr(bytes: &mut Vec<u8>, message: IfAddrMessage) {
    bytes.extend_from_slice(&[
        message.family,
        message.prefix_len,
        message.flags,
        message.scope,
    ]);
    bytes.extend_from_slice(&message.index.to_ne_bytes());
}

/// Forward specific localhost ports to host gateway via TCP proxy.
///
/// iptables DNAT doesn't work with pasta networking: DNAT'd packets retain
/// their 127.0.0.1 source address, which pasta's L4 translation can't handle
/// (loopback source going through an external TAP device). Instead, we spawn
/// a TCP proxy for each port: listen on 127.0.0.1:port and [::1]:port inside
/// the VM and forward connections to 10.0.2.2:port (the gateway). Pasta's
/// default --map-host-loopback maps gateway traffic to the host's 127.0.0.1,
/// and traffic to the IPv6 gateway (fd00::2) to the host's ::1; a connection
/// 10.0.2.2 refuses is retried there, for a host service on ::1 alone. In
/// routed mode fcvm's relay on 10.0.2.2 makes the same fallback itself.
pub fn setup_localhost_forwarding(ports: &[String]) {
    for port_str in ports {
        let port: u16 = match port_str.parse() {
            Ok(p) => p,
            Err(e) => {
                eprintln!(
                    "[fc-agent] WARNING: invalid forward-localhost port '{}': {}",
                    port_str, e
                );
                continue;
            }
        };

        for listener in bind_loopback_listeners(port) {
            listener.set_nonblocking(true).ok();
            let tokio_listener = match tokio::net::TcpListener::from_std(listener) {
                Ok(l) => l,
                Err(e) => {
                    eprintln!(
                        "[fc-agent] WARNING: failed to create async listener for port {}: {}",
                        port, e
                    );
                    continue;
                }
            };

            tokio::spawn(async move {
                loop {
                    match tokio_listener.accept().await {
                        Ok((client, _)) => {
                            tokio::spawn(proxy_connection(client, port));
                        }
                        Err(e) => {
                            eprintln!(
                                "[fc-agent] WARNING: accept failed on localhost:{}: {}",
                                port, e
                            );
                        }
                    }
                }
            });
        }
    }
    if !ports.is_empty() {
        eprintln!(
            "[fc-agent] forwarding localhost ports to host gateway: {:?}",
            ports
        );
    }
}

/// Bind `port` on each loopback address a guest client may dial: 127.0.0.1 and ::1.
/// A client that resolves `localhost` gets ::1 first on a guest with IPv6, and a relay on
/// 127.0.0.1 alone refuses it. A guest without IPv6 cannot bind ::1; that is logged and the
/// IPv4 listener stays.
fn bind_loopback_listeners(port: u16) -> Vec<std::net::TcpListener> {
    let mut listeners = Vec::new();
    for addr in [
        std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port)),
        std::net::SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port)),
    ] {
        match std::net::TcpListener::bind(addr) {
            Ok(l) => {
                eprintln!("[fc-agent] localhost proxy listening on {}", addr);
                listeners.push(l);
            }
            Err(e) => eprintln!("[fc-agent] WARNING: failed to bind {}: {}", addr, e),
        }
    }
    listeners
}

/// The gateway addresses a localhost relay dials, in order: the host's 127.0.0.1, then,
/// when that refuses, the host's ::1 (pasta's mapping of its IPv6 gateway).
const LOCALHOST_RELAY_TARGETS: [&str; 2] = ["10.0.2.2", "[fd00::2]"];

/// Proxy a single TCP connection from localhost to the gateway.
async fn proxy_connection(client: tokio::net::TcpStream, port: u16) {
    let mut upstream = None;
    for target in LOCALHOST_RELAY_TARGETS {
        match tokio::net::TcpStream::connect(format!("{target}:{port}")).await {
            Ok(s) => {
                upstream = Some(s);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => continue,
            Err(e) => {
                eprintln!("[fc-agent] WARNING: failed to connect to gateway {target}:{port}: {e}");
                return;
            }
        }
    }
    let Some(upstream) = upstream else {
        eprintln!(
            "[fc-agent] WARNING: the host refused localhost port {port} on 127.0.0.1 and ::1"
        );
        return;
    };
    relay_localhost_connection(client, upstream, port).await;
}

/// Copy one relayed connection both ways until both directions have ended.
///
/// Both sockets get TCP_NODELAY (`relay_socket`). The buffers are 64 KiB each way, so a
/// bulk transfer still leaves the relay in large writes.
async fn relay_localhost_connection(
    mut client: tokio::net::TcpStream,
    mut upstream: tokio::net::TcpStream,
    port: u16,
) {
    for (side, stream) in [("client", &client), ("upstream", &upstream)] {
        static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        crate::relay_socket::set_relay_nodelay(
            stream,
            &WARNED,
            format_args!("localhost proxy port {port}, {side} socket"),
        );
    }
    const RELAY_BUFFER: usize = 64 * 1024;
    if let Err(e) = tokio::io::copy_bidirectional_with_sizes(
        &mut client,
        &mut upstream,
        RELAY_BUFFER,
        RELAY_BUFFER,
    )
    .await
    {
        if e.kind() != std::io::ErrorKind::ConnectionReset
            && e.kind() != std::io::ErrorKind::BrokenPipe
        {
            eprintln!("[fc-agent] localhost proxy port {}: {}", port, e);
        }
    }
}

/// Guest-side port of the transparent egress proxy.
///
/// IMPORTED, not repeated. An independent literal is a check that cannot fire:
/// move the proxy's listener and the exclusion — and every test asserting on it —
/// stays pointed at the old port while remaining green, which is exactly how the
/// real listener becomes publishable.
use crate::proxy::PROXY_LISTEN_PORT as EGRESS_PROXY_PORT;

/// Make each eligible published TCP port reach a service bound to 127.0.0.1.
///
/// Publication is extended only after containment and `route_localnet` succeed;
/// individual DNAT failures are logged. Port 12345 is always excluded.
///
/// # Why this exists
///
/// `--publish` delivers a packet to the guest's external interface. A service
/// listening on `0.0.0.0` receives it; one listening on `127.0.0.1` does not,
/// and there was no way to reach it — `--forward-localhost` runs the other
/// direction (guest -> host), so aiming it at such a port HIJACKS the guest's own
/// listener rather than exposing it.
///
/// The motivating case is Chromium's DevTools endpoint. Measured on chromium
/// 151.0.7922.71 (Debian bookworm arm64): with `--remote-debugging-address=0.0.0.0`
/// confirmed present in `/proc/<pid>/cmdline`, `/proc/net/tcp` shows
/// `0100007F:2406` (127.0.0.1:9222) and nothing else. The browser ignores the
/// flag, so the only previous route in was a userspace relay running inside the
/// guest. The direct DNAT removes that per-clone process and byte-path hop. The
/// earlier request-path availability A/B was withdrawn because its arms were
/// not comparable, so it does not attribute its observed failures to that relay.
///
/// # Why it is unconditional
///
/// Rewriting the destination breaks one case: a service bound to the guest's OWN
/// address (`10.0.2.100:P`), whose socket stops matching. Netfilter can express
/// the exception — `-m socket --nowildcard -j RETURN` — but the shipped guest
/// kernel cannot run it. Measured in the guest (Kata 6.12.47, iptables 1.8.10 nft):
///
/// ```text
/// # iptables -t nat -A PREROUTING -p tcp --dport N -m socket -j RETURN
/// Warning: Extension socket revision 0 not supported, missing kernel module?
/// RULE_APPEND failed (No such file or directory): rule in chain PREROUTING
/// # modprobe xt_socket
/// FATAL: Module xt_socket not found in directory /lib/modules/6.12.47
/// ```
///
/// `/lib/modules` in the guest holds the ROOTFS's module tree, not the running
/// kernel's, so no netfilter match can be loaded at runtime — the Kata kernel is
/// built-in-only from here. Inferring the exception in userspace instead (poll
/// `/proc/net/tcp`, add/remove the rule as listeners change) was written and
/// rejected: there is no "safe" moment to decide, because the address a service
/// will bind does not exist until it binds, so every such design has a window.
///
/// The exception is also close to unreachable HERE. The guest netns has exactly
/// one external interface with exactly one IPv4 address (measured: `eth0`
/// `10.0.2.100/24` plus `lo`), so binding it and binding the wildcard are
/// equivalent — a specific bind exists to EXCLUDE other interfaces and there are
/// none. The hostname resolves to nothing (`/etc/hosts` has only `127.0.0.1
/// localhost`), so `InetAddress.getLocalHost()` and friends throw rather than
/// returning the guest address. No listener in this repo binds a specific
/// non-loopback address.
///
/// # Known limits
///
/// - **TCP only.** `--publish X:P/udp` to a loopback-bound UDP service stays
///   unreachable.
/// - **`127.0.0.1` exactly.** A service on another `127.0.0.0/8` address
///   (`127.0.1.1`, which Debian's hostname convention and Akka/Pekko produce)
///   is not matched by this rewrite. It is unreachable, exactly as before.
/// - **A service bound to `10.0.2.100:P` loses `--publish`.** See above for why
///   that is not reachable in practice.
///
/// # Why DNAT works HERE and not in `setup_localhost_forwarding`
///
/// That function documents that DNAT is unusable for guest -> host, because the
/// DNAT'd packet keeps its `127.0.0.1` SOURCE and pasta's L4 translation cannot
/// carry a loopback source out through the TAP. This is the opposite direction:
/// the source stays external and only the DESTINATION becomes loopback, and
/// conntrack rewrites the reply's source back to the original destination before
/// it leaves. Nothing downstream ever sees a loopback source address.
///
/// # Security
///
/// `route_localnet=1` is what makes a loopback destination routable for a packet
/// that arrived on `eth0` — and on its own it does that for the guest's ENTIRE
/// loopback listener set, not just the published ports. That is strictly wider
/// than `--publish` and is NOT acceptable on the strength of "the microVM guards
/// ingress", so `install_loopback_containment` closes it: anything arriving on
/// `eth0` addressed to `127.0.0.0/8` is dropped unless conntrack says WE
/// translated it. Only deliberately published ports get through.
///
/// The egress proxy's own port is excluded from publishing entirely. It listens
/// on `127.0.0.1:12345` inside the guest and relays through the host, and a
/// published DNAT would hand external clients a host-side `connect()` with no
/// destination validation and no timeout.
pub fn publish_to_loopback(ports: &[String]) {
    let wanted = wanted_ports(ports);
    if wanted.is_empty() {
        return;
    }

    // ORDER IS LOAD-BEARING, and this is the only order with no exposed window.
    //
    // Containment FIRST: it is inert while route_localnet is off (nothing routes
    // to 127/8 from eth0 yet), so installing it early costs nothing and means the
    // sysctl never turns on exposure that is not already fenced. Doing it the
    // other way round leaves every guest loopback listener reachable for the
    // duration of one iptables call — and leaves it that way permanently if the
    // containment call then fails.
    //
    // Each step is also a PREREQUISITE for the next, so a failure aborts instead
    // of continuing into a half-configured state:
    //   - no containment  -> do not enable route_localnet (would expose everything)
    //   - no route_localnet -> do not add DNATs (127/8 destinations are dropped as
    //     martian, so the rules would break even wildcard-bound services that work
    //     today, converting a working --publish into a refused one)
    if !install_loopback_containment() {
        eprintln!(
            "[fc-agent] NOT publishing ports to loopback: without the containment rule, \
             enabling route_localnet would expose every guest loopback listener — not just \
             the published ports — to the guest's network segment. Published ports still \
             reach services bound to 0.0.0.0 or the guest address, exactly as before."
        );
        return;
    }

    if !enable_route_localnet() {
        eprintln!(
            "[fc-agent] NOT publishing ports to loopback: route_localnet is off, so a packet \
             routed to 127.0.0.0/8 from eth0 is dropped as a martian source. Adding the DNATs \
             anyway would break published ports that work today."
        );
        return;
    }

    for port in wanted {
        match run_iptables(&loopback_dnat_args("-A", port)) {
            Ok(()) => eprintln!("[fc-agent] published port {port} also reaches 127.0.0.1:{port}"),
            Err(e) => eprintln!(
                "[fc-agent] WARNING: DNAT for published port {port} failed: {e}. A service \
                 bound to 127.0.0.1:{port} will not be reachable."
            ),
        }
    }
}

/// Make the published guest ports in `ports` reach their service as a loopback client.
///
/// `publish_to_loopback` DNATs a published port to 127.0.0.1 and keeps the client's
/// address, which is the host side's relay (10.0.2.1 in routed mode), so a service that
/// trusts loopback clients (one that serves `Host: localhost` only to them) refuses it
/// (#1034). For a port published with `/loopback`, a SNAT in the nat table's INPUT
/// chain rewrites the source of those DNAT'd connections to 127.0.0.1 too. fcvm allows
/// `/loopback` only on a host loopback address, in rootless and routed networking,
/// where every IPv4 connection that reaches eth0 comes from fcvm's namespace, so the
/// guest's loopback trust goes no further than the host's. The reply's addresses are
/// restored by conntrack.
///
/// A failure is logged and the port keeps working with the relay's address as client.
pub fn publish_as_loopback_client(ports: &[String]) {
    let wanted = wanted_ports(ports);
    if wanted.is_empty() {
        return;
    }
    // The record first: the snapshot boundary tells these ports' clients from connections
    // inside the guest by it, so a rewrite that is not recorded is not installed.
    if let Err(e) =
        record_loopback_client_ports(std::path::Path::new(LOOPBACK_CLIENT_PORTS_RECORD), &wanted)
    {
        eprintln!(
            "[fc-agent] WARNING: recording the loopback-client ports in \
             {LOOPBACK_CLIENT_PORTS_RECORD} failed: {e}. Their clients reach the service with \
             the relay's address."
        );
        return;
    }
    for port in wanted {
        match run_iptables(&loopback_client_snat_args("-A", port)) {
            Ok(()) => eprintln!(
                "[fc-agent] published port {port} reaches its service as a loopback client"
            ),
            Err(e) => eprintln!(
                "[fc-agent] WARNING: SNAT for loopback-client port {port} failed: {e}. Its \
                 clients reach the service with the relay's address."
            ),
        }
    }
}

/// The source ports a `/loopback` port's clients are given, and nobody else: above the
/// guest's ephemeral range (`ip_local_port_range`, 32768 to 60999), so no connection the
/// guest makes to itself has one unless a process binds it on purpose.
///
/// The snapshot boundary reads the port to tell such a client from a connection inside
/// the guest (`snapshot_network::sockets_leaving_the_guest`). Both are a socket with a
/// 127.0.0.1 peer, and with the client's own port kept a client could make its socket
/// look like the second: from source port P to guest port P it is its own mirror image
/// (#2152). At most 4,536 clients of one `/loopback` port are connected at a time.
pub const LOOPBACK_CLIENT_PORTS: std::ops::RangeInclusive<u16> = 61000..=65535;

/// Where the guest ports published with `/loopback` are recorded, one a line. Under
/// `/run`, so in a snapshot's image: a clone reads its source's.
const LOOPBACK_CLIENT_PORTS_RECORD: &str = "/run/fcvm/loopback-client-ports";

fn record_loopback_client_ports(record: &std::path::Path, ports: &[u16]) -> std::io::Result<()> {
    if let Some(parent) = record.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lines: String = ports.iter().map(|port| format!("{port}\n")).collect();
    // Written beside the record and renamed over it: a write that fails leaves the record
    // that names the rewrites still installed.
    let staged = record.with_extension("staged");
    std::fs::write(&staged, lines)?;
    std::fs::rename(&staged, record)
}

/// The guest ports published with `/loopback`: none when the agent recorded none.
pub fn loopback_client_guest_ports() -> std::io::Result<std::collections::HashSet<u16>> {
    read_loopback_client_ports(std::path::Path::new(LOOPBACK_CLIENT_PORTS_RECORD))
}

fn read_loopback_client_ports(
    record: &std::path::Path,
) -> std::io::Result<std::collections::HashSet<u16>> {
    let text = match std::fs::read_to_string(record) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(error) => return Err(error),
    };
    text.lines()
        .map(|line| {
            line.trim().parse::<u16>().map_err(|error| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("{}: {line:?}: {error}", record.display()),
                )
            })
        })
        .collect()
}

/// `iptables -w -t nat <op> INPUT -i eth0 -p tcp -d 127.0.0.1 --dport P -j SNAT
/// --to-source 127.0.0.1:61000-65535`: the connections `loopback_dnat_args` rewrote,
/// arriving from the host side, take loopback as their source as well, from a port in
/// `LOOPBACK_CLIENT_PORTS`.
fn loopback_client_snat_args(op: &str, port: u16) -> Vec<String> {
    [
        "-w",
        "-t",
        "nat",
        op,
        "INPUT",
        "-i",
        "eth0",
        "-p",
        "tcp",
        "-d",
        "127.0.0.1",
        "--dport",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([port.to_string()])
    .chain(["-j", "SNAT", "--to-source"].iter().map(|s| s.to_string()))
    .chain([format!(
        "127.0.0.1:{}-{}",
        LOOPBACK_CLIENT_PORTS.start(),
        LOOPBACK_CLIENT_PORTS.end()
    )])
    .collect()
}

/// Parse the published-port list and retain only ports that are safe to expose.
///
/// Keeping this selection separate from iptables installation makes the egress
/// proxy exclusion directly testable without booting a VM. Warnings stay here so
/// malformed metadata and refused ports remain visible to operators.
fn wanted_ports(ports: &[String]) -> Vec<u16> {
    let mut wanted = Vec::new();
    for spec in ports {
        match spec.parse::<u16>() {
            Ok(EGRESS_PROXY_PORT) => eprintln!(
                "[fc-agent] WARNING: refusing to publish port {EGRESS_PROXY_PORT} to guest \
                 loopback — it is the transparent egress proxy's listener, and exposing it \
                 would let an external client drive host-side connections. Publish a \
                 different guest port."
            ),
            Ok(p) => wanted.push(p),
            Err(e) => eprintln!("[fc-agent] WARNING: invalid published port '{spec}': {e}"),
        }
    }
    wanted
}

/// `iptables -w -t nat <op> PREROUTING -p tcp --dport P -j DNAT --to 127.0.0.1:P`.
///
/// PREROUTING so the rewrite happens before the routing decision, which is what
/// lets 127.0.0.1 be a valid destination for a packet that arrived on eth0.
/// `-w` takes the xtables lock rather than racing another caller.
fn loopback_dnat_args(op: &str, port: u16) -> Vec<String> {
    vec![
        "-w".into(),
        "-t".into(),
        "nat".into(),
        op.into(),
        "PREROUTING".into(),
        "-p".into(),
        "tcp".into(),
        "--dport".into(),
        port.to_string(),
        "-j".into(),
        "DNAT".into(),
        "--to-destination".into(),
        format!("127.0.0.1:{port}"),
    ]
}

/// Drop anything arriving on `eth0` for `127.0.0.0/8` that we did not translate.
///
/// `route_localnet` is per-interface, not per-port: switching it on makes every
/// loopback listener in the guest reachable from the L2 segment, which is much
/// more than `--publish` opened. `-m conntrack ! --ctstate DNAT` distinguishes the
/// packets our PREROUTING rules rewrote (conntrack records the translation) from
/// ones an attacker addressed to `127.0.0.1` directly. `xt_conntrack` IS built
/// into the Kata kernel — verified in the guest, unlike `xt_socket`.
///
/// Scoped to `-i eth0`: locally-generated traffic re-enters on `lo` and is never
/// matched, so guest-internal loopback use and the egress proxy's `nat OUTPUT`
/// REDIRECT are untouched.
fn install_loopback_containment() -> bool {
    match run_iptables(&containment_install_args()) {
        Ok(()) => {
            eprintln!(
                "[fc-agent] loopback containment installed: only DNAT'd connections reach \
                 127.0.0.0/8 from eth0"
            );
            true
        }
        Err(e) => {
            eprintln!("[fc-agent] WARNING: could not install loopback containment: {e}");
            false
        }
    }
}

/// The production install command is separate from the delete form so the
/// rule-order security property is pinned by a unit test. An appended DROP can
/// be bypassed by any earlier ACCEPT, so installation must always be rule 1.
fn containment_install_args() -> Vec<String> {
    containment_args("-I")
}

fn containment_args(op: &str) -> Vec<String> {
    let mut args = vec!["-w".into(), op.into(), "INPUT".into()];
    // `-I INPUT 1` is the security property: an earlier ACCEPT would bypass an
    // appended DROP. Deletion syntax deliberately has no positional argument.
    if op == "-I" {
        args.push("1".into());
    }
    args.extend([
        "-i".into(),
        "eth0".into(),
        "-d".into(),
        "127.0.0.0/8".into(),
        "-m".into(),
        "conntrack".into(),
        "!".into(),
        "--ctstate".into(),
        "DNAT".into(),
        "-j".into(),
        "DROP".into(),
    ]);
    args
}

fn run_iptables(args: &[String]) -> Result<(), String> {
    match std::process::Command::new("iptables").args(args).output() {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
        Err(e) => Err(e.to_string()),
    }
}

/// Without this the kernel treats a packet routed to 127.0.0.0/8 that arrived on
/// a non-loopback interface as a martian source and drops it.
///
/// `eth0` only, deliberately. `all` would also cover interfaces created LATER —
/// a bridge a nested workload brings up — which is broader than anything
/// `--publish` implies, and the containment rule above is scoped to `eth0`.
fn enable_route_localnet() -> bool {
    let key = "net.ipv4.conf.eth0.route_localnet";
    match std::process::Command::new("sysctl")
        .arg("-w")
        .arg(format!("{key}=1"))
        .output()
    {
        Ok(o) if o.status.success() => true,
        Ok(o) => {
            eprintln!(
                "[fc-agent] WARNING: {key}=1 failed: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            );
            false
        }
        Err(e) => {
            eprintln!("[fc-agent] WARNING: could not run sysctl for {key}: {e}");
            false
        }
    }
}

#[cfg(test)]
mod gateway_arp_tests {
    use super::*;

    /// The boot parameter's optional third part says the gateway is all the guest
    /// reaches (#1026); anything else after the gateway is refused.
    #[test]
    fn the_ipv6_boot_parameter_may_say_local() {
        assert_eq!(
            parse_ipv6_param("fd00::100|fd00::2"),
            Some(("fd00::100", "fd00::2", false))
        );
        assert_eq!(
            parse_ipv6_param("fd00::100|fd00::2|local"),
            Some(("fd00::100", "fd00::2", true))
        );
        assert_eq!(parse_ipv6_param("fd00::100|fd00::2|global"), None);
        assert_eq!(parse_ipv6_param("fd00::100"), None);
    }

    /// #2549: a restore gives eth0 the IPv6 default route the restoring host's mode
    /// needs, whichever mode the snapshot's guest booted in. Rows in the shape of
    /// /proc/net/ipv6_route in a rootless guest: its /64, the default route via the
    /// gateway, and lo's unreachable default.
    #[test]
    fn a_restore_sets_the_ipv6_default_route_from_the_restoring_hosts_mode() {
        const NET: &str = "fd000000000000000000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 00000001     eth0\n";
        const DEFAULT: &str = "00000000000000000000000000000000 00 00000000000000000000000000000000 00 fd000000000000000000000000000002 00000400 00000001 00000000 00000003     eth0\n";
        const LO: &str = "00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 ffffffff 00000001 00000000 00200200       lo\n";
        let gateway: Ipv6Addr = "fd00::2".parse().unwrap();
        let booted_local = format!("{NET}{LO}");
        let booted_global = format!("{NET}{DEFAULT}{LO}");

        assert_eq!(
            ipv6_default_route_gateways(&booted_global, "eth0"),
            vec![gateway]
        );
        assert!(ipv6_default_route_gateways(&booted_local, "eth0").is_empty());

        // Snapshot from a host without global IPv6, restored on one with it.
        assert_eq!(
            ipv6_default_route_change(&booted_local, gateway, true),
            Some(Ipv6RouteChange::Add)
        );
        // Snapshot from a host with global IPv6, restored on one without it.
        assert_eq!(
            ipv6_default_route_change(&booted_global, gateway, false),
            Some(Ipv6RouteChange::Delete)
        );
        // The host's mode is the snapshot's: nothing to change, and no process runs.
        assert_eq!(
            ipv6_default_route_change(&booted_global, gateway, true),
            None
        );
        assert_eq!(
            ipv6_default_route_change(&booted_local, gateway, false),
            None
        );
    }

    #[test]
    fn default_route_parses_from_proc_net_route() {
        // Verbatim shape of /proc/net/route on a bridged Firecracker guest:
        // little-endian hex addresses, default row = zero destination.
        let table = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\n\
                     eth0\t00005EAC\t00000000\t0001\t0\t0\t0\t00FFFFFF\n\
                     eth0\t00000000\t25055EAC\t0003\t0\t0\t0\t00000000\n";
        assert_eq!(
            parse_default_route(table),
            Some(DefaultRoute {
                interface: "eth0".to_string(),
                gateway: Ipv4Addr::new(172, 94, 5, 37),
            })
        );
    }

    #[test]
    fn a_table_without_a_gateway_yields_none() {
        // A connected-only table (destination rows, zero gateways) must not
        // produce a probe target; the caller logs and skips.
        let table = "Iface\tDestination\tGateway \tFlags\n\
                     eth0\t000210AC\t00000000\t0001\n";
        assert_eq!(parse_default_route(table), None);
    }

    #[test]
    fn mac_parse_requires_exactly_six_octets() {
        assert_eq!(
            parse_mac("02:00:00:00:00:01\n"),
            Some([0x02, 0, 0, 0, 0, 0x01])
        );
        assert_eq!(parse_mac("02:00:00:00:00"), None, "five octets");
        assert_eq!(parse_mac("02:00:00:00:00:01:07"), None, "seven octets");
        assert_eq!(parse_mac("02:00:00:00:00:zz"), None, "non-hex octet");
    }

    #[test]
    fn arp_request_frame_matches_the_wire_format_arping_sends() {
        let frame = build_arp_request(
            [0x02, 0x00, 0x00, 0x00, 0x00, 0x01],
            Ipv4Addr::new(10, 0, 2, 100),
            Ipv4Addr::new(10, 0, 2, 2),
        );
        // All 42 bytes, pinned literally: the point of the native probe is
        // byte parity with the frame arping sent, and a partially asserted
        // frame lets a zeroed htype/ptype (which every gateway drops) pass.
        let expected: [u8; 42] = [
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // ethernet destination: broadcast
            0x02, 0x00, 0x00, 0x00, 0x00, 0x01, // ethernet source
            0x08, 0x06, // ethertype: ARP
            0x00, 0x01, // htype: ethernet
            0x08, 0x00, // ptype: IPv4
            0x06, // hlen
            0x04, // plen
            0x00, 0x01, // op: request
            0x02, 0x00, 0x00, 0x00, 0x00, 0x01, // sender MAC
            10, 0, 2, 100, // sender IP
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // target MAC: zero for who-has
            10, 0, 2, 2, // target IP
        ];
        assert_eq!(frame, expected);
    }

    #[test]
    fn a_malformed_route_line_skips_the_line_not_the_table() {
        let table = "Iface\tDestination\tGateway \tFlags\n\
                     \n\
                     eth0\t00005EAC\n\
                     eth0\t00000000\t25055EAC\t0003\n";
        assert_eq!(
            parse_default_route(table),
            Some(DefaultRoute {
                interface: "eth0".to_string(),
                gateway: Ipv4Addr::new(172, 94, 5, 37),
            })
        );
    }
}

#[cfg(test)]
mod ipv6_announce_tests {
    use super::*;

    /// Frames go out through the one socket `packet_sender` keeps open. A
    /// socket opened per send has to be released, and the release waits a
    /// grace period: on the restore's path when inline, and inside the exec
    /// of whatever process was forked meanwhile when on another thread.
    /// Source-pinned: which process pays depends on a fork interleaving no
    /// runtime test can hold.
    #[test]
    fn frames_are_sent_through_the_socket_that_is_never_released() {
        let source = include_str!("network.rs");
        let start = source
            .find("fn send_ethernet_frame(")
            .expect("send_ethernet_frame is in network.rs");
        let end = start + source[start..].find("\n}\n").expect("its body ends");
        let body = &source[start..end];
        assert!(body.contains("packet_sender()"), "{body}");
        assert!(
            !body.contains("open_raw_socket"),
            "send_ethernet_frame opens a socket per send:\n{body}"
        );
    }

    /// The unsolicited advertisement goes out only once eth0 has joined the new
    /// address's solicited-node group (#2631). The kernel joins that group in
    /// `addrconf_dad_work`, a work item queued by the RTM_NEWADDR, so for a moment
    /// after the add the guest drops a Neighbor Solicitation for its own address.
    /// A host whose entry for the address did not exist when the advertisement
    /// arrived ignores it, creates the entry on its next packet and sends a
    /// solicitation; one landing in that moment went unanswered and the next went
    /// out a second later. Source-pinned: the window is a workqueue interleaving no
    /// runtime test can hold open.
    #[test]
    fn the_new_ipv6_is_announced_only_after_eth0_joins_its_solicited_node_group() {
        let source = include_str!("network.rs");
        let start = source
            .find("pub async fn reconfigure_ipv6(")
            .expect("reconfigure_ipv6 is in network.rs");
        let end = start + source[start..].find("\n}\n").expect("its body ends");
        let body = &source[start..end];
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("{needle} is not in reconfigure_ipv6:\n{body}"))
        };
        assert!(
            at("await_solicited_node_group(") < at("announce_ipv6("),
            "reconfigure_ipv6 announces the address before eth0 answers solicitations for it:\n{body}"
        );
    }

    #[test]
    fn the_solicited_node_group_carries_the_low_24_bits() {
        let address: Ipv6Addr = "2001:db8::12:1005".parse().unwrap();
        assert_eq!(
            solicited_node_group(address),
            "ff02::1:ff12:1005".parse::<Ipv6Addr>().unwrap()
        );
    }

    #[test]
    fn igmp6_lists_a_group_only_on_its_own_interface() {
        let igmp6 = "\
1    lo              ff020000000000000000000000000001     1 0000000C 0
2    eth0            ff0200000000000000000001ff001005     1 00000004 0
2    eth0            ff020000000000000000000000000001     1 0000000C 0
3    eth1            ff0200000000000000000001ff001006     1 00000004 0
";
        let group = |s: &str| s.parse::<Ipv6Addr>().unwrap();
        assert!(igmp6_lists(igmp6, "eth0", group("ff02::1:ff00:1005")));
        assert!(!igmp6_lists(igmp6, "eth0", group("ff02::1:ff00:1006")));
        assert!(!igmp6_lists(igmp6, "eth1", group("ff02::1:ff00:1005")));
        assert!(!igmp6_lists("", "eth0", group("ff02::1:ff00:1005")));
    }

    #[test]
    fn the_unsolicited_na_overrides_with_our_link_layer_address() {
        let mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
        let address: Ipv6Addr = "fd00:db8::5".parse().unwrap();
        let frame = build_unsolicited_na(mac, address);
        assert_eq!(&frame[0..6], &ALL_NODES_MAC);
        assert_eq!(&frame[6..12], &mac);
        assert_eq!(&frame[12..14], &[0x86, 0xdd]);
        assert_eq!(frame[14] >> 4, 6);
        assert_eq!(u16::from_be_bytes([frame[18], frame[19]]), 32);
        assert_eq!(frame[20], 58, "next header ICMPv6");
        assert_eq!(frame[21], 255, "receivers drop ND with any other hop limit");
        assert_eq!(&frame[22..38], &address.octets());
        assert_eq!(&frame[38..54], &ALL_NODES.octets());
        assert_eq!(frame[54], 136, "Neighbor Advertisement");
        assert_eq!(frame[55], 0);
        assert_eq!(
            &frame[58..62],
            &[0x20, 0, 0, 0],
            "Override only: an unsolicited advertisement must not claim Solicited"
        );
        assert_eq!(&frame[62..78], &address.octets());
        assert_eq!(&frame[78..80], &[2, 1], "Target Link-Layer Address option");
        assert_eq!(&frame[80..86], &mac);
        // Computed independently over the pseudo-header and message.
        assert_eq!(u16::from_be_bytes([frame[56], frame[57]]), 0x3f23);
    }
}

#[cfg(test)]
mod loopback_publish_tests {
    use super::*;

    /// The command that gets run IS the feature; a typo here is invisible until a
    /// VM silently fails to publish.
    #[test]
    fn dnat_rewrites_only_the_destination_and_keeps_the_port() {
        assert_eq!(
            loopback_dnat_args("-A", 9222).join(" "),
            "-w -t nat -A PREROUTING -p tcp --dport 9222 -j DNAT --to-destination 127.0.0.1:9222"
        );
        // The source is never touched: conntrack un-NATs the reply, so nothing
        // downstream (pasta's L4 translation, the bridged veth) sees a loopback
        // source. See setup_localhost_forwarding for why the reverse direction
        // cannot do this.
        let args = loopback_dnat_args("-A", 9222).join(" ");
        assert!(
            !args.contains("--to-source") && !args.contains("SNAT"),
            "{args}"
        );
    }

    /// A loopback-client port's SNAT matches only the DNAT'd connections from eth0, and
    /// rewrites their source to loopback (#1034), from a port of the range reserved for
    /// them (#2152), which is above the ports the guest gives its own connections.
    #[test]
    fn loopback_client_snat_rewrites_the_source_of_dnatd_connections_from_eth0() {
        assert_eq!(
            loopback_client_snat_args("-A", 8097).join(" "),
            "-w -t nat -A INPUT -i eth0 -p tcp -d 127.0.0.1 --dport 8097 -j SNAT --to-source 127.0.0.1:61000-65535"
        );
        // The kernel's default ephemeral range ends at 60999.
        assert!(*LOOPBACK_CLIENT_PORTS.start() > 60999);
    }

    /// The `/loopback` guest ports are recorded for the snapshot boundary and read back;
    /// no record is no such port, and a record that does not parse is an error, not none.
    #[test]
    fn the_loopback_client_ports_are_recorded_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("run").join("ports");
        assert!(read_loopback_client_ports(&record).unwrap().is_empty());
        record_loopback_client_ports(&record, &[8097, 61000]).unwrap();
        // A write that fails keeps the record of the rewrites still installed: the new
        // content is staged beside the record and renamed over it. (Written in place, the
        // record was truncated first.)
        let staged = record.with_extension("staged");
        std::fs::create_dir(&staged).unwrap();
        assert!(record_loopback_client_ports(&record, &[9000]).is_err());
        assert_eq!(
            read_loopback_client_ports(&record).unwrap(),
            [8097, 61000].into_iter().collect()
        );
        std::fs::remove_dir(&staged).unwrap();
        assert_eq!(
            read_loopback_client_ports(&record).unwrap(),
            [8097, 61000].into_iter().collect()
        );
        std::fs::write(&record, "8097\nnot a port\n").unwrap();
        assert!(read_loopback_client_ports(&record).is_err());
        // The rewrite is installed only once the ports are recorded.
        let source = include_str!("network.rs");
        let publish = &source[source.find("pub fn publish_as_loopback_client(").unwrap()..];
        assert!(
            publish.find("record_loopback_client_ports(").unwrap()
                < publish
                    .find("loopback_client_snat_args(\"-A\", port)")
                    .unwrap()
        );
    }

    /// Containment is the difference between "published ports reach loopback" and
    /// "the guest's whole loopback surface is on the wire". Without `! --ctstate
    /// DNAT` the rule would drop the published traffic too; without `-i eth0` it
    /// would break guest-internal loopback.
    #[test]
    fn containment_is_first_and_drops_only_untranslated_wire_traffic() {
        let args = containment_install_args().join(" ");
        assert_eq!(
            args,
            "-w -I INPUT 1 -i eth0 -d 127.0.0.0/8 -m conntrack ! --ctstate DNAT -j DROP"
        );
        assert!(
            args.starts_with("-w -I INPUT 1 "),
            "the containment DROP must precede any existing ACCEPT rule: {args}"
        );
        assert!(
            args.contains("! --ctstate DNAT"),
            "must let OUR translations through: {args}"
        );
        assert!(
            args.contains("-i eth0"),
            "must not touch locally-generated loopback: {args}"
        );

        let delete = containment_args("-D").join(" ");
        assert_eq!(
            delete,
            "-w -D INPUT -i eth0 -d 127.0.0.0/8 -m conntrack ! --ctstate DNAT -j DROP"
        );
    }

    /// The egress proxy listens on 127.0.0.1:12345 in the guest and relays via the
    /// host. Publishing it hands an external client a host-side connect() with no
    /// destination validation and no timeout, so it must never get a DNAT.
    #[test]
    fn the_egress_proxy_port_is_never_selected_for_publication() {
        assert_eq!(
            EGRESS_PROXY_PORT, 12345,
            "must track proxy.rs::PROXY_LISTEN_PORT; if that moved, this exclusion is dead"
        );
        assert_eq!(
            wanted_ports(&[
                "9222".to_string(),
                EGRESS_PROXY_PORT.to_string(),
                "not-a-port".to_string(),
            ]),
            vec![9222],
            "the real selection path must keep ordinary ports and exclude the egress proxy"
        );
    }
}

#[cfg(test)]
mod resolv_conf_tests {
    use super::*;

    fn restore_dns(servers: &[&str], search: &[&str]) -> crate::types::RestoreDns {
        crate::types::RestoreDns {
            servers: servers.iter().map(|s| s.to_string()).collect(),
            search: search.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// A clone restored on another host is given that host's resolvers and
    /// search domains, and the file the boot wrote from the preparing host's is
    /// replaced with them.
    #[test]
    fn a_restore_rewrites_resolv_conf_with_the_restoring_hosts_resolvers() {
        let cmdline = "ip=172.30.1.2::172.30.1.1:255.255.255.0::eth0:off \
                       fcvm_dns=10.1.0.2 fcvm_dns_search=prep.example";
        let booted = resolv_conf_from_cmdline(cmdline).unwrap();
        assert_eq!(
            restore_resolv_conf(
                Some(&booted),
                &restore_dns(&["10.9.0.2", "10.9.0.3"], &["restore.example"]),
                cmdline
            )
            .as_deref(),
            Some("search restore.example\nnameserver 10.9.0.2\nnameserver 10.9.0.3\n")
        );
    }

    /// A resolv.conf the restore cannot write fails the restore, so the clone is
    /// never published asking the preparing host's resolvers.
    #[test]
    fn a_refused_resolv_conf_write_fails_the_restore() {
        let dir = tempfile::tempdir().unwrap();
        let dns = restore_dns(&["10.9.0.2"], &["restore.example"]);
        let missing = dir.path().join("no-such-dir").join("resolv.conf");
        assert!(
            apply_restore_dns_at(&missing, &dns, "").is_err(),
            "a resolv.conf write that failed must fail the restore"
        );

        let path = dir.path().join("resolv.conf");
        std::fs::write(&path, "nameserver 10.1.0.2\n").unwrap();
        apply_restore_dns_at(&path, &dns, "").expect("a writable resolv.conf is rewritten");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "search restore.example\nnameserver 10.9.0.2\n"
        );
    }

    /// The same resolvers leave the file alone.
    #[test]
    fn a_restore_with_the_same_resolvers_writes_nothing() {
        let cmdline = "fcvm_dns=10.1.0.2|10.1.0.3 fcvm_dns_search=corp.example";
        let booted = resolv_conf_from_cmdline(cmdline).unwrap();
        assert_eq!(
            restore_resolv_conf(
                Some(&booted),
                &restore_dns(&["10.1.0.2", "10.1.0.3"], &["corp.example"]),
                cmdline
            ),
            None
        );
    }

    /// A restoring host with no resolver of its own gives the guest what a boot
    /// on it would: the `ip=` gateway of the snapshot's own command line.
    #[test]
    fn a_restore_with_no_resolvers_falls_back_to_the_gateway() {
        let cmdline = "ip=10.0.2.100::10.0.2.2:255.255.255.0::eth0:off fcvm_dns=10.1.0.2";
        assert_eq!(
            restore_resolv_conf(
                Some("nameserver 10.1.0.2\n"),
                &restore_dns(&[], &[]),
                cmdline
            )
            .as_deref(),
            Some("nameserver 10.0.2.2\n")
        );
    }

    #[test]
    fn fcvm_dns_names_every_server_in_order() {
        let body = resolv_conf_from_cmdline(
            "console=ttyS0 ip=10.1.0.3::10.1.0.2:255.255.255.0::eth0:off:10.1.0.2 \
             fcvm_dns=10.1.0.2|2001:4860:4860::8888 root=/dev/vda",
        )
        .expect("fcvm_dns names two servers");

        assert_eq!(
            body, "nameserver 10.1.0.2\nnameserver 2001:4860:4860::8888\n",
            "fcvm_dns is the only source that can carry more than one server or an \
             IPv6 address, so it wins over the ip= fields"
        );
    }

    #[test]
    fn fcvm_dns_is_read_without_an_ip_parameter() {
        let body = resolv_conf_from_cmdline("console=ttyS0 fcvm_dns=10.1.0.2")
            .expect("fcvm_dns alone configures a resolver");
        assert_eq!(body, "nameserver 10.1.0.2\n");
    }

    #[test]
    fn search_domains_precede_the_nameservers() {
        let body =
            resolv_conf_from_cmdline("fcvm_dns=10.1.0.2 fcvm_dns_search=corp.example|example")
                .expect("a search list and a server");
        assert_eq!(body, "search corp.example example\nnameserver 10.1.0.2\n");
    }

    #[test]
    fn ip_parameter_supplies_the_fallback_server() {
        let dns_field =
            resolv_conf_from_cmdline("ip=172.30.1.2::172.30.1.1:255.255.255.0::eth0:off:8.8.8.8")
                .expect("field 7 is the DNS server");
        assert_eq!(dns_field, "nameserver 8.8.8.8\n");

        let gateway_only =
            resolv_conf_from_cmdline("ip=172.30.1.2::172.30.1.1:255.255.255.0::eth0:off")
                .expect("the gateway forwards DNS in every fcvm network mode");
        assert_eq!(gateway_only, "nameserver 172.30.1.1\n");
    }

    #[test]
    fn an_empty_fcvm_dns_falls_back_instead_of_writing_a_bare_nameserver_line() {
        let body = resolv_conf_from_cmdline(
            "ip=172.30.1.2::172.30.1.1:255.255.255.0::eth0:off:8.8.8.8 fcvm_dns=",
        )
        .expect("an empty list is no list");
        assert_eq!(body, "nameserver 8.8.8.8\n");
    }

    #[test]
    fn a_command_line_with_no_resolver_is_an_error_that_names_why() {
        let no_params = resolv_conf_from_cmdline("console=ttyS0 root=/dev/vda")
            .expect_err("nothing on this command line names a resolver");
        assert!(
            no_params.contains("no fcvm_dns= or ip="),
            "the reason must name what was missing: {no_params}"
        );

        let empty_fields = resolv_conf_from_cmdline("ip=172.30.1.2:::255.255.255.0::eth0:off")
            .expect_err("neither a DNS field nor a gateway");
        assert!(
            empty_fields.contains("neither a DNS server nor a gateway"),
            "the reason must name what was missing: {empty_fields}"
        );
    }

    /// The placeholder in the rootfs (`nameserver 127.0.0.53`) is a resolver
    /// no fcvm guest runs. Every path that configures nothing must replace it
    /// with a file that claims nothing.
    #[test]
    fn the_unconfigured_body_carries_no_nameserver() {
        let body = unconfigured_resolv_conf("no fcvm_dns= or ip= on the kernel command line");
        assert!(
            !body.contains("nameserver"),
            "an unconfigured resolv.conf must not name a server: {body}"
        );
        assert!(
            body.contains("no fcvm_dns= or ip="),
            "it must say why DNS is unconfigured: {body}"
        );
        assert!(
            body.starts_with('#') && body.ends_with('\n'),
            "the reason belongs in a comment, on its own line: {body}"
        );
    }
}

#[cfg(test)]
mod forward_localhost_tests {
    use super::{bind_loopback_listeners, relay_localhost_connection};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpListener, TcpStream};

    /// A client that resolves `localhost` to ::1 first must reach the relay, like one that
    /// dials 127.0.0.1. Where this environment cannot bind ::1 at all, the relay must still
    /// come up on 127.0.0.1 alone.
    #[test]
    fn forward_localhost_listens_on_both_loopback_addresses() {
        let v6_available = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).is_ok();
        let listeners = bind_loopback_listeners(0);
        let addrs: Vec<_> = listeners.iter().map(|l| l.local_addr().unwrap()).collect();
        assert!(
            addrs
                .iter()
                .any(|a| a.ip() == IpAddr::V4(Ipv4Addr::LOCALHOST)),
            "no 127.0.0.1 listener: {addrs:?}"
        );
        assert_eq!(
            addrs
                .iter()
                .any(|a| a.ip() == IpAddr::V6(Ipv6Addr::LOCALHOST)),
            v6_available,
            "a ::1 listener must exist exactly when this environment can bind ::1: {addrs:?}"
        );
        for addr in &addrs {
            TcpStream::connect(addr).unwrap_or_else(|e| panic!("connecting to {addr}: {e}"));
        }
    }

    /// The median time for a message written in two parts (28 bytes, then 1,300) to cross
    /// the relay, toward the guest client or toward the host service. The receiver reads
    /// the first part before the sender writes the second, so the relay always writes the
    /// two parts separately; and the receiver's quick-ACK mode is off, so it acknowledges
    /// the first part only when its delayed-ACK timer fires (40 ms). A relay socket without
    /// TCP_NODELAY holds the second part until then.
    async fn two_part_message_median(toward_client: bool) -> std::time::Duration {
        use crate::relay_socket::two_part::*;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let service = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let service_addr = service.local_addr().unwrap();
        let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = relay.local_addr().unwrap();
        let relay_task = tokio::spawn(async move {
            let (client, _) = relay.accept().await.unwrap();
            let upstream = tokio::net::TcpStream::connect(service_addr).await.unwrap();
            relay_localhost_connection(client, upstream, service_addr.port()).await;
        });
        let client = tokio::net::TcpStream::connect(relay_addr).await.unwrap();
        let (server, _) = service.accept().await.unwrap();
        // Both ends set TCP_NODELAY on their own sockets, as RPC clients and servers do, so
        // only the relay's sockets can hold a part back.
        client.set_nodelay(true).unwrap();
        server.set_nodelay(true).unwrap();
        let (mut writer, mut reader) = if toward_client {
            (server, client)
        } else {
            (client, server)
        };
        let mut took = Vec::with_capacity(ROUNDS);
        let mut buf = vec![0u8; SECOND];
        for _ in 0..ROUNDS {
            quickack_off(&reader);
            let started = std::time::Instant::now();
            writer.write_all(&[1u8; FIRST]).await.unwrap();
            reader.read_exact(&mut buf[..FIRST]).await.unwrap();
            writer.write_all(&[2u8; SECOND]).await.unwrap();
            reader.read_exact(&mut buf[..SECOND]).await.unwrap();
            took.push(started.elapsed());
            tokio::time::sleep(BETWEEN_ROUNDS).await;
        }
        drop(writer);
        drop(reader);
        relay_task.await.unwrap();
        median(took)
    }

    /// A reply the host service writes in two parts reaches the guest client without
    /// waiting for the client to acknowledge the first part (the relay's client socket).
    #[tokio::test]
    async fn a_reply_written_in_two_parts_crosses_the_relay_without_waiting_for_an_ack() {
        let median = two_part_message_median(true).await;
        assert!(
            median < crate::relay_socket::two_part::LIMIT,
            "median {median:?} for a reply in two parts through the relay"
        );
    }

    /// A request the guest client writes in two parts reaches the host service without
    /// waiting for the service to acknowledge the first part (the relay's upstream socket).
    #[tokio::test]
    async fn a_request_written_in_two_parts_crosses_the_relay_without_waiting_for_an_ack() {
        let median = two_part_message_median(false).await;
        assert!(
            median < crate::relay_socket::two_part::LIMIT,
            "median {median:?} for a request in two parts through the relay"
        );
    }
}

#[cfg(test)]
mod ipv6_swap_tests {
    use super::*;
    use crate::netlink::NLMSG_DONE;
    use std::collections::VecDeque;

    const LINK_SCOPE: u8 = 253;
    const NLM_F_MULTI: u16 = 0x2;
    const IFA_FLAGS: u16 = 8;

    /// `ip -6 addr del 2001:db8::5/128 dev lo` from the guest's iproute2 6.1,
    /// captured with `strace -e write=` inside the guest. lo is index 1, and the
    /// request's sequence number was 0x6ab10975.
    const IP_ADDR_DEL: [u8; 64] = [
        0x40, 0x00, 0x00, 0x00, 0x15, 0x00, 0x05, 0x00, 0x75, 0x09, 0xb1, 0x6a, 0x00, 0x00, 0x00,
        0x00, 0x0a, 0x80, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x14, 0x00, 0x02, 0x00, 0x20, 0x01,
        0x0d, 0xb8, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05, 0x14,
        0x00, 0x01, 0x00, 0x20, 0x01, 0x0d, 0xb8, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x05,
    ];

    /// `ip -6 addr add 2001:db8::5/128 dev lo nodad`, captured the same way.
    const IP_ADDR_ADD: [u8; 64] = [
        0x40, 0x00, 0x00, 0x00, 0x14, 0x00, 0x05, 0x06, 0x75, 0x09, 0xb1, 0x6a, 0x00, 0x00, 0x00,
        0x00, 0x0a, 0x80, 0x02, 0x00, 0x01, 0x00, 0x00, 0x00, 0x14, 0x00, 0x02, 0x00, 0x20, 0x01,
        0x0d, 0xb8, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05, 0x14,
        0x00, 0x01, 0x00, 0x20, 0x01, 0x0d, 0xb8, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x05,
    ];
    const IP_SEQUENCE: u32 = 0x6ab10975;

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Entry {
        index: u32,
        address: Ipv6Addr,
        prefix_len: u8,
        scope: u8,
        flags: u8,
    }

    fn entry(index: u32, address: &str, prefix_len: u8, scope: u8) -> Entry {
        Entry {
            index,
            address: address.parse().unwrap(),
            prefix_len,
            scope,
            flags: 0,
        }
    }

    /// The kernel's side of a NETLINK_ROUTE socket for IPv6 addresses. A dump
    /// lists the table one record per datagram and then NLMSG_DONE, the way
    /// inet6_dump_addr fills its records. RTM_DELADDR removes the entry whose
    /// address and prefix length match, RTM_NEWADDR adds one, and both are
    /// acknowledged.
    #[derive(Default)]
    struct ModelRoute {
        table: Vec<Entry>,
        /// Refuse requests of this type with this errno.
        refuse: Option<(u16, i32)>,
        sent: Vec<Vec<u8>>,
        queue: VecDeque<Vec<u8>>,
        current: Vec<u8>,
    }

    fn attribute(bytes: &mut Vec<u8>, kind: u16, value: &[u8]) {
        bytes.extend_from_slice(&((4 + value.len()) as u16).to_ne_bytes());
        bytes.extend_from_slice(&kind.to_ne_bytes());
        bytes.extend_from_slice(value);
        bytes.resize(netlink_align(bytes.len()), 0);
    }

    impl ModelRoute {
        fn acknowledge(&mut self, request: NetlinkHeader, error: i32) {
            let mut bytes = Vec::new();
            append_netlink_header(
                &mut bytes,
                NetlinkHeader {
                    length: 36,
                    message_type: NLMSG_ERROR,
                    flags: 0,
                    sequence: request.sequence,
                    port_id: 0,
                },
            );
            bytes.extend_from_slice(&error.to_ne_bytes());
            append_netlink_header(&mut bytes, request);
            self.queue.push_back(bytes);
        }

        fn record(entry: &Entry, sequence: u32) -> Vec<u8> {
            let mut attributes = Vec::new();
            attribute(&mut attributes, IFA_ADDRESS, &entry.address.octets());
            attribute(&mut attributes, IFA_CACHEINFO, &[0u8; 16]);
            attribute(
                &mut attributes,
                IFA_FLAGS,
                &u32::from(entry.flags).to_ne_bytes(),
            );
            let mut bytes = Vec::new();
            append_netlink_header(
                &mut bytes,
                NetlinkHeader {
                    length: (16 + 8 + attributes.len()) as u32,
                    message_type: RTM_NEWADDR,
                    flags: NLM_F_MULTI,
                    sequence,
                    port_id: 0,
                },
            );
            append_ifaddr(
                &mut bytes,
                IfAddrMessage {
                    family: libc::AF_INET6 as u8,
                    prefix_len: entry.prefix_len,
                    flags: entry.flags,
                    scope: entry.scope,
                    index: entry.index,
                },
            );
            bytes.extend_from_slice(&attributes);
            bytes
        }
    }

    impl NetlinkChannel for ModelRoute {
        fn send(&mut self, datagram: &[u8]) -> anyhow::Result<()> {
            self.sent.push(datagram.to_vec());
            let header: NetlinkHeader = read_unaligned(datagram)?;
            let message: IfAddrMessage = read_unaligned(&datagram[16..])?;
            if let Some((refused, errno)) = self.refuse {
                if refused == header.message_type {
                    self.acknowledge(header, -errno);
                    return Ok(());
                }
            }
            match header.message_type {
                RTM_GETADDR => {
                    assert_eq!(header.flags, NLM_F_REQUEST | NLM_F_DUMP);
                    for entry in &self.table {
                        let record = Self::record(entry, header.sequence);
                        self.queue.push_back(record);
                    }
                    let mut done = Vec::new();
                    append_netlink_header(
                        &mut done,
                        NetlinkHeader {
                            length: 20,
                            message_type: NLMSG_DONE,
                            flags: NLM_F_MULTI,
                            sequence: header.sequence,
                            port_id: 0,
                        },
                    );
                    done.extend_from_slice(&0i32.to_ne_bytes());
                    self.queue.push_back(done);
                }
                RTM_DELADDR | RTM_NEWADDR => {
                    // IFA_LOCAL comes first, as iproute2 sends it.
                    let local: [u8; 16] = datagram[28..44].try_into().unwrap();
                    let address = Ipv6Addr::from(local);
                    let position = self.table.iter().position(|entry| {
                        entry.index == message.index
                            && entry.address == address
                            && entry.prefix_len == message.prefix_len
                    });
                    let error = match (header.message_type, position) {
                        (RTM_DELADDR, Some(position)) => {
                            self.table.remove(position);
                            0
                        }
                        (RTM_DELADDR, None) => -libc::EADDRNOTAVAIL,
                        (_, Some(_)) => -libc::EEXIST,
                        (_, None) => {
                            self.table.push(Entry {
                                index: message.index,
                                address,
                                prefix_len: message.prefix_len,
                                scope: RT_SCOPE_UNIVERSE,
                                flags: message.flags,
                            });
                            0
                        }
                    };
                    self.acknowledge(header, error);
                }
                other => panic!("unexpected request type {other}"),
            }
            Ok(())
        }

        fn receive(&mut self) -> anyhow::Result<&[u8]> {
            // An empty queue is what the socket's receive timeout reports.
            self.current = self.queue.pop_front().context("receive timed out")?;
            Ok(&self.current)
        }

        fn reserve_receive_buffer(&mut self, bytes: usize) -> anyhow::Result<usize> {
            Ok(bytes)
        }
    }

    fn with_sequence(request: &[u8], sequence: u32) -> Vec<u8> {
        let mut request = request.to_vec();
        request[8..12].copy_from_slice(&sequence.to_ne_bytes());
        request
    }

    fn message_types(sent: &[Vec<u8>]) -> Vec<u16> {
        sent.iter()
            .map(|datagram| u16::from_ne_bytes([datagram[4], datagram[5]]))
            .collect()
    }

    #[test]
    fn the_swap_sends_the_requests_ip_sent() {
        // one that failed duplicate address detection, so the same address is swapped
        let mut route = ModelRoute {
            table: vec![Entry {
                flags: 0x08,
                ..entry(1, "2001:db8::5", 128, RT_SCOPE_UNIVERSE)
            }],
            ..Default::default()
        };
        swap_global_ipv6(&mut route, 1, "2001:db8::5");
        assert_eq!(
            message_types(&route.sent),
            vec![RTM_GETADDR, RTM_DELADDR, RTM_NEWADDR]
        );
        assert_eq!(with_sequence(&route.sent[1], IP_SEQUENCE), IP_ADDR_DEL);
        assert_eq!(with_sequence(&route.sent[2], IP_SEQUENCE), IP_ADDR_ADD);
    }

    /// A guest that wakes with its own address changes nothing on the interface. One whose
    /// address is not a usable /128 gets the address added anew.
    #[test]
    fn an_address_the_guest_already_holds_is_kept() {
        for (prefix_len, flags, kept) in [
            (128, IFA_F_NODAD, true),
            (128, 0x80, true),
            (64, IFA_F_NODAD, false),
            (128, 0x08, false),
            (128, 0x20, false),
            (128, 0x40, false),
        ] {
            let held = Entry {
                flags,
                ..entry(2, "2001:db8::1", prefix_len, RT_SCOPE_UNIVERSE)
            };
            let mut route = ModelRoute {
                table: vec![held.clone()],
                ..Default::default()
            };
            let removed = swap_global_ipv6(&mut route, 2, "2001:db8::1");
            let case = format!("/{prefix_len} flags {flags:#x}");
            if kept {
                assert_eq!(message_types(&route.sent), vec![RTM_GETADDR], "{case}");
                assert_eq!(route.table, vec![held], "{case}");
                assert_eq!(removed, None, "{case}");
            } else {
                assert_eq!(
                    message_types(&route.sent),
                    vec![RTM_GETADDR, RTM_DELADDR, RTM_NEWADDR],
                    "{case}"
                );
                assert_eq!(removed, Some(held.address), "{case}");
            }
        }
    }

    #[test]
    fn only_the_first_global_address_on_the_interface_is_replaced() {
        let other_interface = entry(3, "2001:db8:3::1", 64, RT_SCOPE_UNIVERSE);
        let link_local = entry(2, "fe80::1", 64, LINK_SCOPE);
        let second_global = entry(2, "2001:db8:2::1", 64, RT_SCOPE_UNIVERSE);
        let mut route = ModelRoute {
            table: vec![
                other_interface.clone(),
                link_local.clone(),
                entry(2, "2001:db8::1", 128, RT_SCOPE_UNIVERSE),
                second_global.clone(),
            ],
            ..Default::default()
        };
        swap_global_ipv6(&mut route, 2, "2001:db8::2");
        let clone_address = Entry {
            flags: IFA_F_NODAD,
            ..entry(2, "2001:db8::2", 128, RT_SCOPE_UNIVERSE)
        };
        assert_eq!(
            route.table,
            vec![other_interface, link_local, second_global, clone_address]
        );
    }

    #[test]
    fn the_new_address_is_added_when_the_lookup_or_removal_fails() {
        let snapshot_address = entry(2, "2001:db8::1", 128, RT_SCOPE_UNIVERSE);
        let clone_address = Entry {
            flags: IFA_F_NODAD,
            ..entry(2, "2001:db8::2", 128, RT_SCOPE_UNIVERSE)
        };
        for (refuse, requests, table) in [
            (
                None,
                vec![RTM_GETADDR, RTM_NEWADDR],
                vec![entry(2, "fe80::1", 64, LINK_SCOPE)],
            ),
            (
                Some((RTM_GETADDR, libc::EPERM)),
                vec![RTM_GETADDR, RTM_NEWADDR],
                vec![snapshot_address.clone()],
            ),
            (
                Some((RTM_DELADDR, libc::EPERM)),
                vec![RTM_GETADDR, RTM_DELADDR, RTM_NEWADDR],
                vec![snapshot_address.clone()],
            ),
        ] {
            let mut expected = table.clone();
            expected.push(clone_address.clone());
            let mut route = ModelRoute {
                table,
                refuse,
                ..Default::default()
            };
            swap_global_ipv6(&mut route, 2, "2001:db8::2");
            assert_eq!(message_types(&route.sent), requests, "{refuse:?}");
            assert_eq!(route.table, expected, "{refuse:?}");
        }
    }

    /// The host identity address as a restore leaves it on lo (1) or eth0 (2).
    fn identity(index: u32, address: &str) -> Entry {
        Entry {
            flags: match index {
                1 => IFA_F_NODAD,
                _ => IFA_F_NODAD | IFA_F_DEPRECATED,
            },
            ..entry(index, address, 128, RT_SCOPE_UNIVERSE)
        }
    }

    /// A restore on another host adds the restoring host's identity to every
    /// interface before it deletes the preparing host's from any, so lo holds an
    /// identity at every moment.
    #[test]
    fn the_new_host_identity_is_added_everywhere_before_the_old_one_is_deleted() {
        let mut route = ModelRoute {
            table: vec![identity(1, "2001:db8:a::1"), identity(2, "2001:db8:a::1")],
            ..Default::default()
        };
        swap_host_identity(
            &mut route,
            &[("lo", 1), ("eth0", 2)],
            Some("2001:db8:a::1".parse().unwrap()),
            Some("2001:db8:b::1".parse().unwrap()),
        )
        .expect("the swap succeeds");
        assert_eq!(
            message_types(&route.sent),
            vec![RTM_NEWADDR, RTM_NEWADDR, RTM_DELADDR, RTM_DELADDR]
        );
        assert_eq!(
            route.table,
            vec![identity(1, "2001:db8:b::1"), identity(2, "2001:db8:b::1")]
        );
    }

    /// The kernel must not send from the identity address: the guest's network carries what
    /// comes from the guest's own one, and the TUN stack drops the rest. It leaves out an
    /// address of eth0 whose preferred lifetime is 0.
    #[test]
    fn the_host_identity_is_added_to_eth0_with_no_preferred_lifetime() {
        let mut route = ModelRoute::default();
        let address = Some("2001:db8:b::1".parse().unwrap());
        swap_host_identity(&mut route, &[("lo", 1), ("eth0", 2)], None, address)
            .expect("the swap succeeds");
        let [lo, eth0] = &route.sent[..] else {
            panic!("two adds: {:?}", route.sent);
        };
        // lo's request has the two addresses and no lifetimes.
        assert_eq!(lo.len(), 16 + 8 + 2 * 20);
        let mut lifetimes = vec![20, 0, IFA_CACHEINFO as u8, 0];
        lifetimes.extend([0u32, u32::MAX, 0, 0].map(u32::to_le_bytes).concat());
        assert_eq!(eth0[lo.len()..], lifetimes[..]);
    }

    /// A routed restore adds the identity to lo and then removes the addresses earlier
    /// restores retired there, which are the deprecated ones. The identity is none of them.
    #[test]
    fn a_routed_restore_does_not_retire_the_identity_it_added() {
        let mut route = ModelRoute::default();
        let address: Ipv6Addr = "2001:db8:b::1".parse().unwrap();
        swap_host_identity(&mut route, &[("lo", 1)], None, Some(address))
            .expect("the swap succeeds");
        let line = |address: Ipv6Addr, flags: u8| {
            let digits: String = address.octets().map(|b| format!("{b:02x}")).concat();
            format!("{digits} 01 80 00 {flags:02x}       lo\n")
        };
        let retired: Ipv6Addr = "2001:db8:c::1".parse().unwrap();
        let table = line(route.table[0].address, route.table[0].flags)
            + &line(retired, IFA_F_NODAD | IFA_F_DEPRECATED);
        assert_eq!(
            crate::retired_address::parse_retired_on_lo(&table),
            vec![retired]
        );
    }

    /// An add the kernel refuses fails the restore and deletes nothing: the
    /// guest keeps the identity it had rather than none.
    #[test]
    fn a_refused_add_keeps_the_old_identity_and_fails() {
        let mut route = ModelRoute {
            table: vec![identity(1, "2001:db8:a::1")],
            refuse: Some((RTM_NEWADDR, libc::EPERM)),
            ..Default::default()
        };
        let swapped = swap_host_identity(
            &mut route,
            &[("lo", 1)],
            Some("2001:db8:a::1".parse().unwrap()),
            Some("2001:db8:b::1".parse().unwrap()),
        );
        assert!(swapped.is_err(), "a refused add must fail the restore");
        assert_eq!(message_types(&route.sent), vec![RTM_NEWADDR]);
        assert_eq!(route.table, vec![identity(1, "2001:db8:a::1")]);
    }

    /// A restoring host that names no identity removes the preparing host's.
    #[test]
    fn no_new_identity_removes_the_old_one() {
        let mut route = ModelRoute {
            table: vec![identity(1, "2001:db8:a::1")],
            ..Default::default()
        };
        swap_host_identity(
            &mut route,
            &[("lo", 1)],
            Some("2001:db8:a::1".parse().unwrap()),
            None,
        )
        .expect("the removal succeeds");
        assert_eq!(message_types(&route.sent), vec![RTM_DELADDR]);
        assert!(route.table.is_empty());
    }

    /// A clone of a snapshot taken before the container launched restores
    /// before the boot adds the plan's address. The restore's address wins.
    #[test]
    fn the_boot_keeps_an_identity_a_restore_already_set() {
        let mut restored = HostIdentity {
            address: Some("2001:db8:b::1".parse().unwrap()),
            restored: true,
        };
        assert_eq!(
            boot_host_identity_in(&mut restored, "2001:db8:a::1").as_deref(),
            Some("2001:db8:b::1")
        );
        let mut fresh = HostIdentity::default();
        assert_eq!(
            boot_host_identity_in(&mut fresh, "2001:db8:a::1").as_deref(),
            Some("2001:db8:a::1")
        );
        assert_eq!(fresh.address, Some("2001:db8:a::1".parse().unwrap()));
        assert!(!fresh.restored);
    }

    /// The container a restored guest launches is given the identity the restore
    /// set, not the preparing host's that the captured plan names, and none when
    /// the restoring host named none. Without a restore the plan's value stands.
    #[test]
    fn a_restored_host_identity_replaces_host_ipv6_in_the_container_env() {
        let plan_env = || {
            std::collections::HashMap::from([
                ("HOST_IPV6".to_string(), "2001:db8:a::1".to_string()),
                ("OTHER".to_string(), "x".to_string()),
            ])
        };
        let mut moved = plan_env();
        reconcile_host_ipv6_env_in(
            &mut moved,
            HostIdentity {
                address: Some("2001:db8:b::1".parse().unwrap()),
                restored: true,
            },
        );
        assert_eq!(
            moved.get("HOST_IPV6").map(String::as_str),
            Some("2001:db8:b::1")
        );
        assert_eq!(moved.get("OTHER").map(String::as_str), Some("x"));

        let mut removed = plan_env();
        reconcile_host_ipv6_env_in(
            &mut removed,
            HostIdentity {
                address: None,
                restored: true,
            },
        );
        assert_eq!(removed.get("HOST_IPV6"), None);

        let mut added = std::collections::HashMap::new();
        reconcile_host_ipv6_env_in(
            &mut added,
            HostIdentity {
                address: Some("2001:db8:b::1".parse().unwrap()),
                restored: true,
            },
        );
        assert_eq!(
            added.get("HOST_IPV6").map(String::as_str),
            Some("2001:db8:b::1")
        );

        let mut booted = plan_env();
        reconcile_host_ipv6_env_in(
            &mut booted,
            HostIdentity {
                address: Some("2001:db8:a::1".parse().unwrap()),
                restored: false,
            },
        );
        assert_eq!(booted, plan_env());

        // The boot reconciles the plan after a pre-start restore can have run and
        // before it builds the container's arguments from the plan.
        let agent = include_str!("agent.rs");
        let handshake = agent
            .find("container::notify_cache_ready_and_wait(")
            .expect("fc-agent no longer offers the pre-start snapshot");
        let reconciled = agent
            .find("crate::network::reconcile_host_ipv6_env(&mut plan.env);")
            .expect("the boot no longer gives the container the restored host identity");
        let launched = agent
            .find("let podman_args = ")
            .expect("the boot no longer builds the container's arguments");
        assert!(
            handshake < reconciled && reconciled < launched,
            "handshake={handshake} reconciled={reconciled} launched={launched}"
        );
    }

    /// A snapshot can capture a guest between its cache-ready handshake and the
    /// boot's host identity step, and its restore then runs beside that step. The
    /// restore reads the old address, swaps it and records the new one under one
    /// hold of `HOST_IDENTITY`, and the boot decides and adds its address under the
    /// same hold, so neither can add or record an address between the other's read
    /// and write and leave the guest holding one nothing tracks.
    #[test]
    fn the_host_identity_is_read_swapped_and_recorded_under_one_lock() {
        let source = include_str!("network.rs");
        let code = &source[..source.find("\n#[cfg(test)]").unwrap()];
        let body = |start: &str| {
            let at = code
                .find(start)
                .unwrap_or_else(|| panic!("{start} is gone"));
            &code[at..at + code[at..].find("\n}\n").unwrap()]
        };
        let apply = body("pub async fn apply_host_identity(");
        let blocking = apply
            .find("off_the_runtime(")
            .expect("the swap no longer runs off the runtime");
        assert_eq!(
            apply.matches("HOST_IDENTITY.lock()").count(),
            1,
            "the restore takes the identity lock more than once, so the boot can run between"
        );
        assert!(
            apply.find("HOST_IDENTITY.lock()").unwrap() > blocking,
            "the restore reads the old address outside the hold that covers the swap"
        );
        let boot = body("pub fn add_boot_host_identity(");
        let locked = boot
            .find("HOST_IDENTITY.lock()")
            .expect("the boot no longer takes the identity lock");
        let decided = boot.find("boot_host_identity_in(").unwrap();
        let added = boot.find("Command::new(\"ip\")").unwrap();
        assert!(locked < decided && decided < added);
        let agent = include_str!("agent.rs");
        assert!(agent.contains("crate::network::add_boot_host_identity("));
        assert!(!agent.contains("\"addr\", \"add\""));
    }

    #[test]
    fn a_routed_guest_holds_its_host_identity_on_lo_only() {
        assert_eq!(
            host_identity_devices("console=ttyS0 ipv6=2001:db8::5/128|fd00::1"),
            &["lo"]
        );
        assert_eq!(
            host_identity_devices("console=ttyS0 ipv6=fd00::100|fd00::1"),
            &["lo", "eth0"]
        );
        assert_eq!(host_identity_devices("console=ttyS0"), &["lo", "eth0"]);
    }
}

#[cfg(test)]
mod neighbour_tests {
    use super::*;
    use crate::netlink::{for_each_netlink_message, NLMSG_DONE};
    use std::collections::VecDeque;
    use std::net::IpAddr;

    const NUD_INCOMPLETE: u16 = 0x01;
    const NUD_REACHABLE: u16 = 0x02;
    const NUD_STALE: u16 = 0x04;
    const NUD_DELAY: u16 = 0x08;
    const NUD_PROBE: u16 = 0x10;
    const NDA_CACHEINFO: u16 = 3;
    const NDA_PROBES: u16 = 4;
    const NLM_F_MULTI: u16 = 0x2;
    const NLM_F_DUMP_FILTERED: u16 = 0x20;
    /// The port id the kernel gave `ip` in the capture. The kernel stamps it
    /// on the records it dumps, and a flush's deletes carry it back.
    const MODEL_PORT_ID: u32 = 1475;

    /// `ip neigh flush dev eth0` from the guest's iproute2 6.1, captured with
    /// `strace -e write=` inside a restored clone, where eth0 is index 2. The
    /// dump request: iproute2 sends its whole 284-byte buffer, of which the
    /// kernel reads only this message at the start.
    const IP_NEIGH_DUMP: [u8; 36] = [
        0x24, 0x00, 0x00, 0x00, 0x1e, 0x00, 0x01, 0x03, 0x04, 0x19, 0xb1, 0x6a, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0x00,
        0x08, 0x00, 0x02, 0x00, 0x00, 0x00,
    ];

    /// The one datagram of deletes the same flush sent: the three entries it
    /// selected, each the dumped record with its type, flags and sequence
    /// number rewritten.
    const IP_NEIGH_DELETES: [u8; 240] = [
        0x4c, 0x00, 0x00, 0x00, 0x1d, 0x00, 0x01, 0x00, 0x05, 0x19, 0xb1, 0x6a, 0xc3, 0x05, 0x00,
        0x00, 0x02, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x01, 0x08, 0x00,
        0x01, 0x00, 0x0a, 0x00, 0x02, 0x4d, 0x0a, 0x00, 0x02, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00,
        0x77, 0x00, 0x00, 0x08, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x14, 0x00, 0x03, 0x00,
        0x77, 0x17, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x4c, 0x00, 0x00, 0x00, 0x1d, 0x00, 0x01, 0x00, 0x06, 0x19, 0xb1, 0x6a, 0xc3, 0x05,
        0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, 0x08,
        0x00, 0x01, 0x00, 0xa9, 0xfe, 0xa9, 0xfe, 0x0a, 0x00, 0x02, 0x00, 0x06, 0x01, 0x23, 0x45,
        0x67, 0x01, 0x00, 0x00, 0x08, 0x00, 0x04, 0x00, 0x04, 0x00, 0x00, 0x00, 0x14, 0x00, 0x03,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x0d, 0x00, 0x00, 0x00, 0x0d, 0x00, 0x00, 0x00, 0x01, 0x00,
        0x00, 0x00, 0x58, 0x00, 0x00, 0x00, 0x1d, 0x00, 0x01, 0x00, 0x07, 0x19, 0xb1, 0x6a, 0xc3,
        0x05, 0x00, 0x00, 0x0a, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x01,
        0x14, 0x00, 0x01, 0x00, 0xfd, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x77, 0x0a, 0x00, 0x02, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x78,
        0x00, 0x00, 0x08, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x14, 0x00, 0x03, 0x00, 0x77,
        0x17, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];

    /// `ip neigh replace 10.0.2.1 lladdr 02:fc:00:00:02:01 dev eth0 nud
    /// permanent`, captured the same way.
    const IP_NEIGH_REPLACE: [u8; 48] = [
        0x30, 0x00, 0x00, 0x00, 0x1c, 0x00, 0x05, 0x05, 0x04, 0x19, 0xb1, 0x6a, 0x00, 0x00, 0x00,
        0x00, 0x02, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x80, 0x00, 0x00, 0x00, 0x08, 0x00,
        0x01, 0x00, 0x0a, 0x00, 0x02, 0x01, 0x0a, 0x00, 0x02, 0x00, 0x02, 0xfc, 0x00, 0x00, 0x02,
        0x01, 0x00, 0x00,
    ];

    /// `ip -6 neigh replace fd00::1 lladdr 02:fc:00:00:02:01 dev eth0 nud
    /// permanent` (iproute2 6.1, eth0 index 2), captured with
    /// `strace -e trace=sendmsg -e write=3`.
    const IP6_NEIGH_REPLACE: [u8; 60] = [
        0x3c, 0x00, 0x00, 0x00, 0x1c, 0x00, 0x05, 0x05, 0xea, 0xd3, 0xda, 0x6a, 0x00, 0x00, 0x00,
        0x00, 0x0a, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x80, 0x00, 0x00, 0x00, 0x14, 0x00,
        0x01, 0x00, 0xfd, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x01, 0x0a, 0x00, 0x02, 0x00, 0x02, 0xfc, 0x00, 0x00, 0x02, 0x01, 0x00, 0x00,
    ];

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Neighbour {
        family: u8,
        index: i32,
        state: u16,
        flags: u8,
        kind: u8,
        destination: IpAddr,
        lladdr: [u8; 6],
        probes: u32,
        cacheinfo: [u8; 16],
    }

    fn neighbour(destination: &str, lladdr: &str, state: u16) -> Neighbour {
        let destination: IpAddr = destination.parse().unwrap();
        Neighbour {
            family: if destination.is_ipv4() {
                libc::AF_INET as u8
            } else {
                libc::AF_INET6 as u8
            },
            index: 2,
            state,
            flags: 0,
            kind: 1,
            destination,
            lladdr: parse_mac(lladdr).unwrap(),
            probes: 0,
            cacheinfo: [0; 16],
        }
    }

    fn captured(
        destination: &str,
        lladdr: &str,
        state: u16,
        kind: u8,
        probes: u32,
        cacheinfo: &str,
    ) -> Neighbour {
        let mut bytes = [0u8; 16];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&cacheinfo[2 * index..2 * index + 2], 16).unwrap();
        }
        Neighbour {
            kind,
            probes,
            cacheinfo: bytes,
            ..neighbour(destination, lladdr, state)
        }
    }

    /// eth0's table in the restored clone the capture ran in, in dump order.
    fn captured_table() -> Vec<Neighbour> {
        vec![
            captured(
                "10.0.2.77",
                "02:00:00:00:00:77",
                NUD_STALE,
                1,
                0,
                "77170000070000000700000000000000",
            ),
            captured(
                "10.0.2.1",
                "02:fc:00:00:02:01",
                NUD_PERMANENT,
                1,
                0,
                "080000000b020000fc02000000000000",
            ),
            captured(
                "169.254.169.254",
                "06:01:23:45:67:01",
                NUD_REACHABLE,
                1,
                4,
                "000000000d0000000d00000001000000",
            ),
            captured(
                "10.0.2.79",
                "02:00:00:00:00:7a",
                NUD_NOARP,
                1,
                0,
                "06000000060000000600000000000000",
            ),
            captured(
                "10.0.2.78",
                "02:00:00:00:00:79",
                NUD_PERMANENT,
                1,
                0,
                "07000000070000000700000000000000",
            ),
            captured(
                "ff02::1:ffb5:d7ae",
                "33:33:ff:b5:d7:ae",
                NUD_NOARP,
                5,
                0,
                "ee1a00007e0300007e03000000000000",
            ),
            captured(
                "fd00::77",
                "02:00:00:00:00:78",
                NUD_STALE,
                1,
                0,
                "77170000070000000700000000000000",
            ),
            captured(
                "ff02::2",
                "33:33:00:00:00:02",
                NUD_NOARP,
                5,
                0,
                "441a0000d4020000d402000000000000",
            ),
            captured(
                "ff02::1:ff00:1",
                "33:33:ff:00:00:01",
                NUD_NOARP,
                5,
                0,
                "5c1a0000ec020000ec02000000000000",
            ),
            captured(
                "ff02::16",
                "33:33:00:00:00:16",
                NUD_NOARP,
                5,
                0,
                "031b0000930300009303000000000000",
            ),
        ]
    }

    fn attribute(bytes: &mut Vec<u8>, kind: u16, value: &[u8]) {
        bytes.extend_from_slice(&((4 + value.len()) as u16).to_ne_bytes());
        bytes.extend_from_slice(&kind.to_ne_bytes());
        bytes.extend_from_slice(value);
        bytes.resize(netlink_align(bytes.len()), 0);
    }

    fn octets(address: IpAddr) -> Vec<u8> {
        match address {
            IpAddr::V4(address) => address.octets().to_vec(),
            IpAddr::V6(address) => address.octets().to_vec(),
        }
    }

    /// One dumped entry, laid out as neigh_fill_info writes it.
    fn record(entry: &Neighbour, sequence: u32) -> Vec<u8> {
        let mut body = vec![entry.family, 0, 0, 0];
        body.extend_from_slice(&entry.index.to_ne_bytes());
        body.extend_from_slice(&entry.state.to_ne_bytes());
        body.extend_from_slice(&[entry.flags, entry.kind]);
        attribute(&mut body, NDA_DST, &octets(entry.destination));
        attribute(&mut body, NDA_LLADDR, &entry.lladdr);
        attribute(&mut body, NDA_PROBES, &entry.probes.to_ne_bytes());
        attribute(&mut body, NDA_CACHEINFO, &entry.cacheinfo);
        let mut bytes = Vec::new();
        append_netlink_header(
            &mut bytes,
            NetlinkHeader {
                length: (16 + body.len()) as u32,
                message_type: RTM_NEWNEIGH,
                flags: NLM_F_MULTI | NLM_F_DUMP_FILTERED,
                sequence,
                port_id: MODEL_PORT_ID,
            },
        );
        bytes.extend_from_slice(&body);
        bytes
    }

    fn neighbour_attribute(payload: &[u8], kind: u16) -> Option<&[u8]> {
        let mut offset = std::mem::size_of::<NeighbourMessage>();
        while offset + 4 <= payload.len() {
            let length = u16::from_ne_bytes([payload[offset], payload[offset + 1]]) as usize;
            if u16::from_ne_bytes([payload[offset + 2], payload[offset + 3]]) == kind {
                return Some(&payload[offset + 4..offset + length]);
            }
            offset += netlink_align(length);
        }
        None
    }

    fn destination(family: u8, octets: &[u8]) -> IpAddr {
        if family == libc::AF_INET as u8 {
            IpAddr::from(<[u8; 4]>::try_from(octets).unwrap())
        } else {
            IpAddr::from(<[u8; 16]>::try_from(octets).unwrap())
        }
    }

    /// The kernel's side of a NETLINK_ROUTE socket for neighbours. A dump
    /// returns the interface's entries and NLMSG_DONE in one datagram, as the
    /// capture shows. RTM_DELNEIGH removes the entry with that family,
    /// interface and destination and answers only a failure. RTM_NEWNEIGH with
    /// NLM_F_REPLACE creates or replaces the entry and is acknowledged.
    #[derive(Default)]
    struct ModelNeighbours {
        table: Vec<Neighbour>,
        /// A deleted entry comes back in this state, as traffic re-learns it.
        relearned: Option<u16>,
        /// Deletes fail with this errno.
        refuse_deletes: Option<i32>,
        /// Garbage collection removes this entry right after the first dump.
        collected_after_first_dump: Option<IpAddr>,
        /// Traffic learns this entry right after the first dump.
        learned_after_first_dump: Option<Neighbour>,
        dumps: usize,
        sent: Vec<Vec<u8>>,
        queue: VecDeque<Vec<u8>>,
        current: Vec<u8>,
    }

    impl ModelNeighbours {
        fn answer(&mut self, request: NetlinkHeader, errno: i32) {
            let mut bytes = Vec::new();
            append_netlink_header(
                &mut bytes,
                NetlinkHeader {
                    length: 36,
                    message_type: NLMSG_ERROR,
                    flags: 0,
                    sequence: request.sequence,
                    port_id: MODEL_PORT_ID,
                },
            );
            bytes.extend_from_slice(&(-errno).to_ne_bytes());
            append_netlink_header(&mut bytes, request);
            self.queue.push_back(bytes);
        }
    }

    impl NetlinkChannel for ModelNeighbours {
        fn send(&mut self, datagram: &[u8]) -> anyhow::Result<()> {
            self.sent.push(datagram.to_vec());
            for_each_netlink_message(datagram, |header, payload| {
                let message: NeighbourMessage = read_unaligned(payload)?;
                let position = |table: &[Neighbour]| {
                    let wanted = destination(
                        message.family,
                        neighbour_attribute(payload, NDA_DST).unwrap(),
                    );
                    table.iter().position(|entry| {
                        entry.family == message.family
                            && entry.index == message.index
                            && entry.destination == wanted
                    })
                };
                match header.message_type {
                    RTM_GETNEIGH => {
                        assert_eq!(header.flags, NLM_F_REQUEST | NLM_F_DUMP);
                        let index = neighbour_attribute(payload, NDA_IFINDEX)
                            .map(|value| i32::from_ne_bytes(value.try_into().unwrap()));
                        let mut reply = Vec::new();
                        for entry in &self.table {
                            if index.is_none_or(|index| index == entry.index)
                                && (message.family == 0 || message.family == entry.family)
                            {
                                reply.extend(record(entry, header.sequence));
                            }
                        }
                        append_netlink_header(
                            &mut reply,
                            NetlinkHeader {
                                length: 20,
                                message_type: NLMSG_DONE,
                                flags: NLM_F_MULTI,
                                sequence: header.sequence,
                                port_id: MODEL_PORT_ID,
                            },
                        );
                        reply.extend_from_slice(&0i32.to_ne_bytes());
                        self.queue.push_back(reply);
                        self.dumps += 1;
                        if self.dumps == 1 {
                            if let Some(collected) = self.collected_after_first_dump {
                                self.table.retain(|entry| entry.destination != collected);
                            }
                            self.table.extend(self.learned_after_first_dump.take());
                        }
                    }
                    RTM_DELNEIGH => {
                        // A flush's delete asks for no acknowledgement.
                        assert_eq!(header.flags, NLM_F_REQUEST);
                        if let Some(errno) = self.refuse_deletes {
                            self.answer(header, errno);
                        } else if let Some(found) = position(&self.table) {
                            let mut entry = self.table.remove(found);
                            if let Some(state) = self.relearned {
                                entry.state = state;
                                self.table.push(entry);
                            }
                        } else {
                            self.answer(header, libc::ENOENT);
                        }
                    }
                    RTM_NEWNEIGH => {
                        assert_eq!(
                            header.flags,
                            NLM_F_REQUEST | NLM_F_ACK | NLM_F_REPLACE | NLM_F_CREATE
                        );
                        let entry = Neighbour {
                            family: message.family,
                            index: message.index,
                            state: message.state,
                            flags: message.flags,
                            kind: 1,
                            destination: destination(
                                message.family,
                                neighbour_attribute(payload, NDA_DST).unwrap(),
                            ),
                            lladdr: neighbour_attribute(payload, NDA_LLADDR)
                                .unwrap()
                                .try_into()
                                .unwrap(),
                            probes: 0,
                            cacheinfo: [0; 16],
                        };
                        match position(&self.table) {
                            Some(found) => self.table[found] = entry,
                            None => self.table.push(entry),
                        }
                        self.answer(header, 0);
                    }
                    other => panic!("unexpected request type {other}"),
                }
                Ok(false)
            })?;
            Ok(())
        }

        fn receive(&mut self) -> anyhow::Result<&[u8]> {
            // An empty queue is what the socket's receive timeout reports.
            self.current = self.queue.pop_front().context("receive timed out")?;
            Ok(&self.current)
        }

        fn reserve_receive_buffer(&mut self, bytes: usize) -> anyhow::Result<usize> {
            Ok(bytes)
        }
    }

    /// Every message's sequence number zeroed, so a datagram can be compared
    /// with a capture.
    fn sequences_zeroed(datagram: &[u8]) -> Vec<u8> {
        let mut bytes = datagram.to_vec();
        let mut offset = 0;
        while offset + 16 <= bytes.len() {
            let length = u32::from_ne_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
            bytes[offset + 8..offset + 12].fill(0);
            offset += netlink_align(length.max(16));
        }
        bytes
    }

    fn message_types(sent: &[Vec<u8>]) -> Vec<u16> {
        sent.iter()
            .map(|datagram| u16::from_ne_bytes([datagram[4], datagram[5]]))
            .collect()
    }

    #[test]
    fn the_flush_sends_the_requests_ip_sent() {
        let mut model = ModelNeighbours {
            table: captured_table(),
            ..Default::default()
        };
        assert_eq!(flush_neighbours(&mut model, 2).unwrap(), 3);
        assert_eq!(
            message_types(&model.sent),
            vec![RTM_GETNEIGH, RTM_DELNEIGH, RTM_GETNEIGH]
        );
        assert_eq!(
            sequences_zeroed(&model.sent[0]),
            sequences_zeroed(&IP_NEIGH_DUMP)
        );
        assert_eq!(
            sequences_zeroed(&model.sent[1]),
            sequences_zeroed(&IP_NEIGH_DELETES)
        );
        assert_eq!(
            sequences_zeroed(&model.sent[2]),
            sequences_zeroed(&IP_NEIGH_DUMP)
        );
    }

    #[test]
    fn the_flush_deletes_only_what_ip_neigh_flush_deletes() {
        let mut table: Vec<Neighbour> = [
            NUD_INCOMPLETE,
            NUD_REACHABLE,
            NUD_STALE,
            NUD_DELAY,
            NUD_PROBE,
            NUD_FAILED,
            NUD_NOARP,
            NUD_PERMANENT,
            0,
        ]
        .into_iter()
        .zip(11..)
        .map(|(state, host)| {
            neighbour(
                &format!("10.0.2.{host}"),
                &format!("02:00:00:00:00:{host}"),
                state,
            )
        })
        .collect();
        table.push(Neighbour {
            flags: NTF_EXT_LEARNED,
            ..neighbour("10.0.2.30", "02:00:00:00:00:30", NUD_PERMANENT)
        });
        table.push(Neighbour {
            index: 3,
            ..neighbour("10.0.2.31", "02:00:00:00:00:31", NUD_STALE)
        });
        table.push(neighbour("fd00::1", "02:00:00:00:00:32", NUD_REACHABLE));
        let mut model = ModelNeighbours {
            table,
            ..Default::default()
        };
        assert_eq!(flush_neighbours(&mut model, 2).unwrap(), 9);
        let kept: Vec<String> = model
            .table
            .iter()
            .map(|entry| entry.destination.to_string())
            .collect();
        // NOARP and PERMANENT entries on eth0 survive, as does everything on
        // another interface; a permanent entry learned externally does not.
        assert_eq!(kept, vec!["10.0.2.17", "10.0.2.18", "10.0.2.31"]);
    }

    #[test]
    fn a_flush_stops_after_ten_rounds_and_does_not_chase_failed_entries() {
        // An entry traffic keeps re-learning is deleted in every round, and
        // the flush gives up after ten, as `ip` does.
        let mut model = ModelNeighbours {
            table: vec![neighbour("10.0.2.40", "02:00:00:00:00:40", NUD_STALE)],
            relearned: Some(NUD_REACHABLE),
            ..Default::default()
        };
        let error = flush_neighbours(&mut model, 2)
            .expect_err("a table that never empties must not be flushed forever");
        assert!(format!("{error:#}").contains("10 rounds"), "{error:#}");
        let dumps = message_types(&model.sent)
            .into_iter()
            .filter(|kind| *kind == RTM_GETNEIGH)
            .count();
        assert_eq!(dumps, 10);
        // One that comes back FAILED is flushed in the first round only.
        let mut model = ModelNeighbours {
            table: vec![neighbour("10.0.2.41", "02:00:00:00:00:41", NUD_STALE)],
            relearned: Some(NUD_FAILED),
            ..Default::default()
        };
        assert_eq!(flush_neighbours(&mut model, 2).unwrap(), 1);
        assert_eq!(
            message_types(&model.sent),
            vec![RTM_GETNEIGH, RTM_DELNEIGH, RTM_GETNEIGH]
        );
    }

    /// The kernel's neighbour garbage collection can remove an entry between a
    /// dump and the delete made of it. The delete then fails with ENOENT, which
    /// means only that the entry is gone, so the flush carries on and deletes
    /// what was learned since the dump.
    #[test]
    fn an_entry_collected_before_its_delete_does_not_fail_the_flush() {
        let mut model = ModelNeighbours {
            table: vec![
                neighbour("10.0.2.50", "02:00:00:00:00:50", NUD_STALE),
                neighbour("10.0.2.51", "02:00:00:00:00:51", NUD_STALE),
            ],
            collected_after_first_dump: Some("10.0.2.51".parse().unwrap()),
            learned_after_first_dump: Some(neighbour(
                "10.0.2.52",
                "02:00:00:00:00:52",
                NUD_REACHABLE,
            )),
            ..Default::default()
        };
        let deleted = flush_neighbours(&mut model, 2)
            .unwrap_or_else(|error| panic!("an entry already gone failed the flush: {error:#}"));
        assert_eq!(
            deleted, 2,
            "10.0.2.51 was collected, not deleted by the flush"
        );
        assert!(model.table.is_empty(), "left behind: {:?}", model.table);
        assert_eq!(
            message_types(&model.sent),
            vec![
                RTM_GETNEIGH,
                RTM_DELNEIGH,
                RTM_GETNEIGH,
                RTM_DELNEIGH,
                RTM_GETNEIGH
            ]
        );
    }

    #[test]
    fn a_refused_delete_fails_the_flush() {
        let mut model = ModelNeighbours {
            table: vec![neighbour("10.0.2.42", "02:00:00:00:00:42", NUD_STALE)],
            refuse_deletes: Some(libc::EPERM),
            ..Default::default()
        };
        let error = flush_neighbours(&mut model, 2)
            .expect_err("a refused delete must fail the flush, as it fails `ip`");
        assert!(
            format!("{error:#}").contains("Operation not permitted"),
            "{error:#}"
        );
        assert_eq!(model.table.len(), 1);
    }

    #[test]
    fn the_pin_sends_the_request_ip_sent() {
        // The clone inherits an entry for the address, possibly learned from
        // the wrong MAC. The pin replaces it.
        let mut model = ModelNeighbours {
            table: vec![neighbour(NAMESPACE_IP, "9a:55:9a:55:9a:55", NUD_STALE)],
            ..Default::default()
        };
        let address: Ipv4Addr = NAMESPACE_IP.parse().unwrap();
        replace_neighbour(
            &mut model,
            2,
            address.into(),
            parse_mac(NAMESPACE_MAC).unwrap(),
        )
        .unwrap();
        assert_eq!(model.sent.len(), 1);
        assert_eq!(
            sequences_zeroed(&model.sent[0]),
            sequences_zeroed(&IP_NEIGH_REPLACE)
        );
        assert_eq!(model.table.len(), 1);
        assert_eq!(model.table[0].state, NUD_PERMANENT);
        assert_eq!(Some(model.table[0].lladdr), parse_mac(NAMESPACE_MAC));
    }

    #[test]
    fn the_routed_gateway_pin_sends_the_request_ip_sent() {
        let mut model = ModelNeighbours::default();
        let address: Ipv6Addr = ROUTED_GATEWAY_IPV6.parse().unwrap();
        replace_neighbour(
            &mut model,
            2,
            address.into(),
            parse_mac(NAMESPACE_MAC).unwrap(),
        )
        .unwrap();
        assert_eq!(model.sent.len(), 1);
        assert_eq!(
            sequences_zeroed(&model.sent[0]),
            sequences_zeroed(&IP6_NEIGH_REPLACE)
        );
    }
}

#[cfg(test)]
mod runtime_worker_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    /// A NETLINK_ROUTE socket whose kernel is slow: the first receive says it
    /// is waiting, waits a second, and then times out.
    struct StallingChannel {
        stalling: Option<mpsc::Sender<()>>,
    }

    impl NetlinkChannel for StallingChannel {
        fn send(&mut self, _datagram: &[u8]) -> anyhow::Result<()> {
            Ok(())
        }

        fn receive(&mut self) -> anyhow::Result<&[u8]> {
            if let Some(stalling) = self.stalling.take() {
                let _ = stalling.send(());
                std::thread::sleep(Duration::from_secs(1));
            }
            bail!("receive timed out")
        }

        fn reserve_receive_buffer(&mut self, bytes: usize) -> anyhow::Result<usize> {
            Ok(bytes)
        }
    }

    /// Run the restore step `step` builds on a one-worker runtime while its
    /// socket stalls, and check that another task still runs on that worker.
    /// A guest with one vCPU has one runtime worker, and the exec rebind and
    /// the output writer need it while the restore waits on the kernel.
    fn assert_stall_leaves_the_worker_free<Step>(step: impl FnOnce(StallingChannel) -> Step)
    where
        Step: std::future::Future<Output = ()> + Send + 'static,
    {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        let (stalling, stalled) = mpsc::channel();
        let restore = runtime.spawn(step(StallingChannel {
            stalling: Some(stalling),
        }));
        stalled
            .recv_timeout(Duration::from_secs(5))
            .expect("the restore step never waited on the kernel");
        let (ran, has_run) = mpsc::channel();
        runtime.spawn(async move {
            let _ = ran.send(());
        });
        let progressed = has_run.recv_timeout(Duration::from_millis(500));
        runtime.block_on(restore).unwrap();
        assert!(
            progressed.is_ok(),
            "another task could not run while the restore step waited on the kernel"
        );
    }

    #[test]
    fn a_stalled_ipv6_swap_leaves_the_runtime_worker_free() {
        assert_stall_leaves_the_worker_free(|channel| async move {
            reconfigure_ipv6_over(move || Ok((channel, 2)), "2001:db8::2").await;
        });
    }

    #[test]
    fn stalled_neighbour_steps_leave_the_runtime_worker_free() {
        assert_stall_leaves_the_worker_free(|channel| {
            flush_stale_neighbours_over(move || Ok((channel, 2)))
        });
        assert_stall_leaves_the_worker_free(|channel| {
            pin_namespace_neighbour_over(move || Ok((channel, 2)))
        });
    }
}

#[cfg(test)]
mod connection_table_tests {
    use super::*;

    /// A 256 MiB guest's table grows, and a larger guest's stays as the kernel sized it.
    #[test]
    fn the_connection_table_is_raised_and_never_lowered() {
        let dir = tempfile::tempdir().unwrap();
        let buckets = dir.path().join("nf_conntrack_buckets");
        let max = dir.path().join("nf_conntrack_max");
        for (before, after) in [
            ("2048\n", ("16384", "65536")),
            ("262144\n", ("262144\n", "262144\n")),
        ] {
            std::fs::write(&buckets, before).unwrap();
            std::fs::write(&max, before).unwrap();
            widen_connection_table_in(dir.path());
            assert_eq!(std::fs::read_to_string(&buckets).unwrap(), after.0);
            assert_eq!(std::fs::read_to_string(&max).unwrap(), after.1);
        }
    }
}

#[cfg(test)]
mod receive_work_tests {
    use super::{cpu_mask, spread_receive_work_in};

    #[test]
    fn a_cpu_mask_has_groups_of_32_bits() {
        for (cpus, mask) in [
            (1, "1"),
            (2, "3"),
            (8, "ff"),
            (32, "ffffffff"),
            (33, "1,ffffffff"),
            (96, "ffffffff,ffffffff,ffffffff"),
        ] {
            assert_eq!(cpu_mask(cpus), mask);
        }
    }

    /// Every receive queue is spread, a transmit queue has no such file, and one CPU has
    /// nobody to share with.
    #[test]
    fn every_receive_queue_is_spread_over_the_cpus() {
        let dir = tempfile::tempdir().unwrap();
        for queue in ["rx-0", "rx-1", "tx-0"] {
            std::fs::create_dir(dir.path().join(queue)).unwrap();
        }
        let mask = |queue: &str| std::fs::read_to_string(dir.path().join(queue).join("rps_cpus"));
        spread_receive_work_in(dir.path(), 1);
        assert!(mask("rx-0").is_err());
        spread_receive_work_in(dir.path(), 8);
        assert_eq!(
            (mask("rx-0").unwrap(), mask("rx-1").unwrap()),
            ("ff".into(), "ff".into())
        );
        assert!(mask("tx-0").is_err());
    }
}

#[cfg(test)]
mod guest_mtu_tests {
    use super::apply_guest_mtu_on;
    use std::cell::{Cell, RefCell};

    /// eth0 is set when its MTU differs, left alone when it already matches, and a
    /// refused set reports the MTU it kept.
    #[test]
    fn eth0_takes_the_mtu_once_and_keeps_its_own_when_refused() {
        let mtu = Cell::new(1500u32);
        let writes = RefCell::new(Vec::new());
        let read = |_: &str| Some(mtu.get());
        let write = |name: &str, value: u32| {
            writes.borrow_mut().push((name.to_string(), value));
            mtu.set(value);
            Ok(())
        };
        assert_eq!(apply_guest_mtu_on("eth0", 65520, read, write), Some(65520));
        assert_eq!(apply_guest_mtu_on("eth0", 65520, read, write), Some(65520));
        assert_eq!(
            *writes.borrow(),
            [("eth0".to_string(), 65520)],
            "one write, then none"
        );

        let refused = |_: &str, _: u32| Err(std::io::Error::from_raw_os_error(libc::EINVAL));
        assert_eq!(
            apply_guest_mtu_on("eth0", 9000, |_: &str| Some(1500), refused),
            Some(1500)
        );
    }
}
