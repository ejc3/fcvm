//! The guest's IPv6 on the TUN stack, in a namespace that may not write `/proc/sys`.
//!
//! A kernel forwards IPv6 and answers neighbour solicitations for a proxied address only when
//! sysctls say so, and those have no netlink request. In a container whose `/proc/sys` is
//! read-only they stay off, and the namespace's kernel drops every IPv6 packet the guest sends
//! beyond it. There the holder opens a packet socket on the bridge ([`open`]), which gets a
//! copy of each IPv6 packet the bridge receives, and fcvm does the kernel's part over it
//! ([`Port`]):
//!
//! - it answers solicitations for the gateway with the bridge's MAC;
//! - it takes the packets for addresses beyond the namespace, counts the hop limit down, and
//!   tells the guest when it ran out, as a router does;
//! - it sends the forwarder's packets to the MAC the guest last sent from.
//!
//! The rest of IPv6 stays with the kernel: what the guest sends to the bridge's own addresses,
//! guest TCP, which the namespace's rules take before the kernel would forward it
//! ([`super::tcp_forward`]), and published ports. IPv4 needs none of this: its switches have a
//! netlink request.

use std::io;
use std::net::Ipv6Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use tokio::io::unix::{AsyncFd, AsyncFdReadyGuard};

use super::tun_forward::{
    build_icmp_error, build_ip, parse_ip, transport_checksum, Counters, ForwarderConfig, PacketIo,
    TunIo, PROTO_ICMPV6, PROTO_TCP,
};

type Mac = [u8; 6];

const IPV6_HEADER: usize = 40;
const NEXT_HEADER: usize = 6;
const HOP_LIMIT: usize = 7;
const ND_SOLICIT: u8 = 135;
const ND_ADVERT: u8 = 136;
const TIME_EXCEEDED: u8 = 3;
/// ICMPv6 types below this are errors, which no error is sent about.
const FIRST_INFORMATIONAL: u8 = 128;

/// `struct virtio_net_hdr`, which a socket with `PACKET_VNET_HDR` puts before each packet: the
/// flags, then the offload type, then sizes and offsets.
const VNET_HEADER: usize = 10;
const VNET_GSO_TYPE: usize = 1;
const VNET_GSO_UDP: u8 = 3;
const VNET_GSO_UDP_L4: u8 = 5;

/// An Ethernet header: the destination's MAC, the source's, and the ethertype.
const ETHERNET_HEADER: usize = 14;
/// What comes before the IPv6 packet in everything read from the socket or written to it.
const FRAME_HEADER: usize = VNET_HEADER + ETHERNET_HEADER;

fn check(rc: libc::c_int) -> io::Result<()> {
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_option<T>(
    socket: &OwnedFd,
    level: libc::c_int,
    option: libc::c_int,
    value: &T,
) -> io::Result<()> {
    // SAFETY: setsockopt reads the value it is given, which outlives the call.
    check(unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            level,
            option,
            std::ptr::from_ref(value).cast(),
            size_of::<T>() as libc::socklen_t,
        )
    })
}

fn link_address(index: libc::c_int) -> libc::sockaddr_ll {
    // SAFETY: sockaddr_ll is plain data, valid when zeroed.
    let mut address: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
    address.sll_family = libc::AF_PACKET as u16;
    address.sll_protocol = (libc::ETH_P_IPV6 as u16).to_be();
    address.sll_ifindex = index;
    address
}

/// A packet socket on the bridge `index` of the calling process's network namespace, for
/// [`Port`]. It gets every IPv6 packet the bridge receives, and with `without_tcp` none that
/// is TCP: the rules take those, and copying a guest's bulk traffic here to drop it would cost
/// a wakeup for each packet. It takes `CAP_NET_RAW` in the namespace.
pub fn open(index: u32, without_tcp: bool) -> io::Result<OwnedFd> {
    // No protocol, so nothing is received before the options are set and the socket is bound.
    // SAFETY: socket takes no pointers.
    let raw = unsafe {
        libc::socket(
            libc::AF_PACKET,
            libc::SOCK_RAW | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    check(raw)?;
    // SAFETY: socket returned a new descriptor nothing else owns.
    let socket = unsafe { OwnedFd::from_raw_fd(raw) };
    // The largest packet is 65520 bytes, and the default buffer holds two or three of them.
    // The kernel caps this at net.core.rmem_max.
    set_option(&socket, libc::SOL_SOCKET, libc::SO_RCVBUF, &(4i32 << 20))?;
    // A packet may arrive with an offload its sender left to the device. This says which.
    set_option(&socket, libc::SOL_PACKET, libc::PACKET_VNET_HDR, &1i32)?;
    if without_tcp {
        let instruction = |code: u32, k: u32, jt: u8, jf: u8| libc::sock_filter {
            code: code as u16,
            jt,
            jf,
            k,
        };
        let mut program = [
            instruction(
                libc::BPF_LD | libc::BPF_B | libc::BPF_ABS,
                (ETHERNET_HEADER + NEXT_HEADER) as u32,
                0,
                0,
            ),
            instruction(
                libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K,
                PROTO_TCP.into(),
                0,
                1,
            ),
            instruction(libc::BPF_RET | libc::BPF_K, 0, 0, 0),
            instruction(libc::BPF_RET | libc::BPF_K, u32::MAX, 0, 0),
        ];
        let filter = libc::sock_fprog {
            len: program.len() as u16,
            filter: program.as_mut_ptr(),
        };
        set_option(&socket, libc::SOL_SOCKET, libc::SO_ATTACH_FILTER, &filter)?;
    }
    let address = link_address(index as libc::c_int);
    // SAFETY: the address is a sockaddr_ll of the length given and outlives the call.
    check(unsafe {
        libc::bind(
            socket.as_raw_fd(),
            (&raw const address).cast(),
            size_of_val(&address) as libc::socklen_t,
        )
    })?;
    Ok(socket)
}

/// What becomes of an IPv6 packet the bridge received.
#[derive(Debug, PartialEq, Eq)]
enum Taken {
    /// It goes to the forwarder, its hop limit counted down.
    Forward,
    /// The namespace answers it with this packet.
    Answer(Vec<u8>),
    /// It is not for an address beyond the namespace.
    Leave,
}

/// The addresses of the namespace, as [`ForwarderConfig`] gives them.
#[derive(Debug, Clone)]
struct Addresses {
    guest: Ipv6Addr,
    gateway: Ipv6Addr,
    bridge: Ipv6Addr,
    mac: Mac,
}

fn address_at(packet: &[u8], at: usize) -> Ipv6Addr {
    let octets: [u8; 16] = packet[at..at + 16].try_into().expect("16 bytes");
    octets.into()
}

/// Decide what becomes of `packet`, and count its hop limit down when it is forwarded.
/// `to_bridge` is whether it was sent to the bridge's own MAC, as a packet for a router is.
fn take(packet: &mut [u8], to_bridge: bool, addresses: &Addresses) -> Taken {
    if packet.len() < IPV6_HEADER || packet[0] >> 4 != 6 {
        return Taken::Leave;
    }
    let source = address_at(packet, 8);
    let destination = address_at(packet, 24);
    if solicits(packet, addresses.gateway) {
        // A solicitation from no address is a guest looking for a duplicate of its own.
        if source.is_unspecified() {
            return Taken::Leave;
        }
        return advert(source, addresses).map_or(Taken::Leave, Taken::Answer);
    }
    let stays = destination.is_multicast()
        || destination.is_unicast_link_local()
        || destination.is_loopback()
        || destination.is_unspecified()
        || destination == addresses.bridge
        || destination == addresses.guest;
    // What the packet carries, past any extension headers.
    let (protocol, kind) = parse_ip(packet)
        .map(|packet| (packet.protocol, packet.payload.first().copied()))
        .unwrap_or_default();
    // The rules take TCP behind extension headers too, which the filter of [`open`] does not
    // look past. The forwarder would reset the connection they are serving. Where they did not
    // load, such a segment gets no reset, as plain TCP would.
    let hidden_tcp = protocol == PROTO_TCP && packet[NEXT_HEADER] != PROTO_TCP;
    if !to_bridge || stays || hidden_tcp {
        return Taken::Leave;
    }
    if packet[HOP_LIMIT] <= 1 {
        let about_an_error =
            protocol == PROTO_ICMPV6 && kind.is_none_or(|kind| kind < FIRST_INFORMATIONAL);
        if source != addresses.guest || about_an_error {
            return Taken::Leave;
        }
        let (bridge, guest) = (addresses.bridge.into(), addresses.guest.into());
        return build_icmp_error(bridge, guest, (TIME_EXCEEDED, 0, 0), packet)
            .map_or(Taken::Leave, Taken::Answer);
    }
    packet[HOP_LIMIT] -= 1;
    Taken::Forward
}

/// Whether `packet` is a neighbour solicitation for `target` from the same link.
fn solicits(packet: &[u8], target: Ipv6Addr) -> bool {
    let message = &packet[IPV6_HEADER..];
    packet[NEXT_HEADER] == PROTO_ICMPV6
        && packet[HOP_LIMIT] == 255
        && message.len() >= 24
        && message[0] == ND_SOLICIT
        && message[1] == 0
        && address_at(message, 8) == target
}

/// The advertisement that the gateway is at the bridge's MAC, as the kernel's proxy sends it:
/// solicited, and not overriding what the guest has.
fn advert(to: Ipv6Addr, addresses: &Addresses) -> Option<Vec<u8>> {
    const SOLICITED: u8 = 0x40;
    const TARGET_LINK_LAYER_ADDRESS: u8 = 2;
    let gateway = addresses.gateway.into();
    let mut message = vec![ND_ADVERT, 0, 0, 0, SOLICITED, 0, 0, 0];
    message.extend_from_slice(&addresses.gateway.octets());
    message.extend_from_slice(&[TARGET_LINK_LAYER_ADDRESS, 1]);
    message.extend_from_slice(&addresses.mac);
    let sum = transport_checksum(gateway, to.into(), PROTO_ICMPV6, &message);
    message[2..4].copy_from_slice(&sum.to_be_bytes());
    let mut packet = build_ip(gateway, to.into(), PROTO_ICMPV6, &message)?;
    packet[HOP_LIMIT] = 255;
    Some(packet)
}

/// A packet and where it came from, as [`Port::receive`] reads it.
struct Received {
    len: usize,
    from: Mac,
    to_bridge: bool,
}

/// The bridge's IPv6, over the socket of [`open`].
pub struct Port {
    socket: AsyncFd<OwnedFd>,
    /// The bridge.
    index: libc::c_int,
    addresses: Addresses,
    /// The MAC the guest last sent from, in the low 6 bytes; 0 until it has sent.
    guest_mac: AtomicU64,
    counters: Arc<Counters>,
}

impl Port {
    pub(super) fn new(
        socket: OwnedFd,
        config: &ForwarderConfig,
        counters: Arc<Counters>,
    ) -> io::Result<Self> {
        let mut bound = link_address(0);
        let mut len = size_of_val(&bound) as libc::socklen_t;
        // SAFETY: getsockname writes at most `len` bytes of the address, which is a sockaddr_ll.
        check(unsafe {
            libc::getsockname(socket.as_raw_fd(), (&raw mut bound).cast(), &raw mut len)
        })?;
        // SAFETY: the `AsyncFd` owns the descriptor, which closes only on drop, and nothing
        // replaces it through `get_mut`.
        let socket = unsafe { AsyncFd::register(socket) }.map_err(io::Error::from)?;
        Ok(Self {
            socket,
            index: bound.sll_ifindex,
            addresses: Addresses {
                guest: config.guest_v6,
                gateway: config.gateway_v6,
                bridge: config.bridge_v6,
                mac: config.bridge_mac,
            },
            guest_mac: AtomicU64::new(0),
            counters,
        })
    }

    async fn readable(&self) -> io::Result<AsyncFdReadyGuard<'_, OwnedFd>> {
        self.socket.readable().await
    }

    /// Read one packet into `buf` and do the namespace's part for it. The length of a packet
    /// for the forwarder, or `None` when there is none.
    fn try_read(&self, mut ready: AsyncFdReadyGuard<'_, OwnedFd>, buf: &mut [u8]) -> Option<usize> {
        let received = match ready.try_io(|socket| receive(socket.get_ref(), buf)) {
            Ok(Ok(Some(received))) => received,
            // A UDP packet the guest left for the device to cut up. The kernel cannot describe
            // the older kind (EINVAL), and has taken it off the queue. Linux guests send
            // neither: they stopped using that kind in 4.14, and no VMM here offers the newer.
            Ok(_) => {
                Counters::bump(&self.counters.dropped_unsupported);
                return None;
            }
            Err(_would_block) => return None,
        };
        let packet = &mut buf[..received.len];
        let taken = take(packet, received.to_bridge, &self.addresses);
        if taken != Taken::Leave && address_at(packet, 8) == self.addresses.guest {
            let mut mac = [0u8; 8];
            mac[2..].copy_from_slice(&received.from);
            self.guest_mac
                .store(u64::from_be_bytes(mac), Ordering::Relaxed);
        }
        match taken {
            Taken::Forward => Some(received.len),
            Taken::Answer(answer) => {
                self.send_to(&answer, received.from);
                None
            }
            Taken::Leave => None,
        }
    }

    /// Send the guest an IPv6 packet. One the bridge does not take is dropped and counted, as
    /// the kernel drops a packet for a full queue.
    fn send(&self, packet: &[u8]) {
        let mac = self.guest_mac.load(Ordering::Relaxed).to_be_bytes();
        if mac == [0; 8] {
            Counters::bump(&self.counters.dropped_to_guest);
            return;
        }
        self.send_to(packet, mac[2..].try_into().expect("6 bytes"));
    }

    fn send_to(&self, packet: &[u8], mac: Mac) {
        let mut address = link_address(self.index);
        // No offload: the packet is whole and its checksum is set.
        let mut header = [0u8; FRAME_HEADER];
        let (to, from) = (VNET_HEADER, VNET_HEADER + mac.len());
        header[to..from].copy_from_slice(&mac);
        header[from..from + mac.len()].copy_from_slice(&self.addresses.mac);
        header[FRAME_HEADER - 2..].copy_from_slice(&(libc::ETH_P_IPV6 as u16).to_be_bytes());
        let mut parts = [
            libc::iovec {
                iov_base: header.as_mut_ptr().cast(),
                iov_len: header.len(),
            },
            libc::iovec {
                iov_base: packet.as_ptr().cast_mut().cast(),
                iov_len: packet.len(),
            },
        ];
        let message = message_for(&mut address, &mut parts);
        // SAFETY: `message` names live buffers of the lengths given, which sendmsg only reads.
        let sent = unsafe {
            libc::sendmsg(
                self.socket.as_raw_fd(),
                &raw const message,
                libc::MSG_DONTWAIT,
            )
        };
        if sent < 0 {
            let error = io::Error::last_os_error();
            tracing::debug!(%error, "the bridge did not take an IPv6 packet for the guest");
            Counters::bump(&self.counters.dropped_to_guest);
        }
    }
}

fn message_for(address: &mut libc::sockaddr_ll, parts: &mut [libc::iovec; 2]) -> libc::msghdr {
    // SAFETY: msghdr is plain data, valid when zeroed.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_name = std::ptr::from_mut(address).cast();
    message.msg_namelen = size_of::<libc::sockaddr_ll>() as libc::socklen_t;
    message.msg_iov = parts.as_mut_ptr();
    message.msg_iovlen = parts.len() as _;
    message
}

/// Read one packet into `buf`. `None` for one that is not a whole packet of the guest's: a UDP
/// packet still to be cut up, or one longer than `buf`.
///
/// A checksum the guest left to the device is not completed. The forwarder reads none: a
/// datagram and an echo request leave from host sockets, whose kernel makes a new one.
fn receive(socket: &OwnedFd, buf: &mut [u8]) -> io::Result<Option<Received>> {
    let mut from = link_address(0);
    let mut header = [0u8; FRAME_HEADER];
    let mut parts = [
        libc::iovec {
            iov_base: header.as_mut_ptr().cast(),
            iov_len: header.len(),
        },
        libc::iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: buf.len(),
        },
    ];
    let mut message = message_for(&mut from, &mut parts);
    // SAFETY: `message` names live buffers of the lengths given, borrowed for the call.
    let n = unsafe { libc::recvmsg(socket.as_raw_fd(), &raw mut message, libc::MSG_DONTWAIT) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let cut = message.msg_flags & libc::MSG_TRUNC != 0;
    let to_be_split = matches!(header[VNET_GSO_TYPE], VNET_GSO_UDP | VNET_GSO_UDP_L4);
    if cut || to_be_split || (n as usize) < FRAME_HEADER {
        return Ok(None);
    }
    Ok(Some(Received {
        len: n as usize - FRAME_HEADER,
        from: header[VNET_HEADER + size_of::<Mac>()..][..size_of::<Mac>()]
            .try_into()
            .expect("6 bytes"),
        to_bridge: from.sll_pkttype == libc::PACKET_HOST,
    }))
}

/// The namespace's TUN for IPv4 and its bridge for IPv6, as one source and sink.
pub(super) struct TunAndBridge {
    pub tun: TunIo,
    pub bridge: Port,
}

#[async_trait::async_trait]
impl PacketIo for TunAndBridge {
    async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            tokio::select! {
                ready = self.tun.readable() => match TunIo::try_recv(ready?, buf) {
                    // The bridge's socket has a copy of this one. A namespace can start with
                    // forwarding on (net.core.devconf_inherit_init_net).
                    Some(Ok(1..)) if buf[0] >> 4 == 6 => {}
                    Some(read) => return read,
                    None => {}
                },
                ready = self.bridge.readable() => {
                    if let Some(len) = self.bridge.try_read(ready?, buf) {
                        return Ok(len);
                    }
                }
            }
        }
    }

    async fn send(&self, packet: &[u8]) -> io::Result<()> {
        if packet.first().is_some_and(|first| first >> 4 == 6) {
            self.bridge.send(packet);
            return Ok(());
        }
        self.tun.send(packet).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::netns_agent::{build, Shape};
    use crate::network::PastaNetwork;
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::{Duration, Instant};

    const GUEST_MAC: Mac = [0x02, 0xaa, 0, 0, 0, 1];
    const GUEST_V4: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 100);
    const GATEWAY_V4: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
    const PROTO_UDP: u8 = 17;
    const DESTINATION_OPTIONS: u8 = 60;
    const ETHERTYPE_ARP: u16 = libc::ETH_P_ARP as u16;
    const ETHERTYPE_IPV4: u16 = libc::ETH_P_IP as u16;
    const ETHERTYPE_IPV6: u16 = libc::ETH_P_IPV6 as u16;

    fn addresses() -> Addresses {
        let config = ForwarderConfig::default();
        Addresses {
            guest: config.guest_v6,
            gateway: config.gateway_v6,
            bridge: config.bridge_v6,
            mac: config.bridge_mac,
        }
    }

    fn v6(text: &str) -> Ipv6Addr {
        text.parse().unwrap()
    }

    /// An IPv6 packet from the guest.
    fn from_guest(to: Ipv6Addr, protocol: u8, message: &[u8]) -> Vec<u8> {
        build_ip(addresses().guest.into(), to.into(), protocol, message).unwrap()
    }

    fn icmpv6(from: Ipv6Addr, to: Ipv6Addr, mut message: Vec<u8>) -> Vec<u8> {
        let sum = transport_checksum(from.into(), to.into(), PROTO_ICMPV6, &message);
        message[2..4].copy_from_slice(&sum.to_be_bytes());
        let mut packet = build_ip(from.into(), to.into(), PROTO_ICMPV6, &message).unwrap();
        packet[HOP_LIMIT] = 255;
        packet
    }

    fn solicitation(target: Ipv6Addr) -> Vec<u8> {
        let mut message = vec![ND_SOLICIT, 0, 0, 0, 0, 0, 0, 0];
        message.extend_from_slice(&target.octets());
        message.extend_from_slice(&[1, 1]);
        message.extend_from_slice(&GUEST_MAC);
        icmpv6(addresses().guest, v6("ff02::1:ff00:2"), message)
    }

    fn udp(from: IpAddr, to: IpAddr, port: u16, data: &[u8]) -> Vec<u8> {
        let mut segment = 4000u16.to_be_bytes().to_vec();
        segment.extend_from_slice(&port.to_be_bytes());
        segment.extend_from_slice(&(8 + data.len() as u16).to_be_bytes());
        segment.extend_from_slice(&[0, 0]);
        segment.extend_from_slice(data);
        let sum = transport_checksum(from, to, PROTO_UDP, &segment);
        segment[6..8].copy_from_slice(&sum.to_be_bytes());
        build_ip(from, to, PROTO_UDP, &segment).unwrap()
    }

    /// Only a packet a router would send on reaches the forwarder. The guest reaches this
    /// host's `::1` through the gateway, where `--host-loopback-ports` applies, and never by
    /// naming it.
    #[test]
    fn only_packets_for_addresses_beyond_the_namespace_are_taken() {
        let addresses = addresses();
        let away = v6("2001:db8::1");
        let mut packet = from_guest(away, PROTO_UDP, b"data");
        assert_eq!(take(&mut packet, true, &addresses), Taken::Forward);
        assert_eq!(packet[HOP_LIMIT], 63, "the hop limit was not counted down");
        assert_eq!(
            take(&mut packet, false, &addresses),
            Taken::Leave,
            "a packet for another station"
        );
        for stays in ["::1", "::", "fe80::1", "ff02::1", "fd00::1", "fd00::100"] {
            let mut packet = from_guest(v6(stays), PROTO_UDP, b"data");
            assert_eq!(take(&mut packet, true, &addresses), Taken::Leave, "{stays}");
        }
        for short in [0, 1, IPV6_HEADER - 1] {
            assert_eq!(take(&mut vec![0x60; short], true, &addresses), Taken::Leave);
        }
    }

    /// TCP behind an extension header does not reach the forwarder, which resets every segment
    /// it gets: the namespace's rules relay the same segment. UDP behind one does.
    #[test]
    fn tcp_behind_an_extension_header_is_left_to_the_rules() {
        for (protocol, expected) in [(PROTO_TCP, Taken::Leave), (PROTO_UDP, Taken::Forward)] {
            let mut message = vec![protocol, 0, 1, 4, 0, 0, 0, 0];
            message.extend_from_slice(&[0; 20]);
            let mut packet = from_guest(v6("2001:db8::1"), DESTINATION_OPTIONS, &message);
            assert_eq!(take(&mut packet, true, &addresses()), expected);
        }
    }

    /// A packet whose hop limit runs out here is answered as the first router on its way, so
    /// a traceroute in the guest shows the namespace first. An ICMPv6 error is not.
    #[test]
    fn a_hop_limit_that_runs_out_is_reported_to_the_guest() {
        let addresses = addresses();
        for hop_limit in [0, 1] {
            let mut packet = from_guest(v6("2001:db8::1"), PROTO_UDP, b"data");
            packet[HOP_LIMIT] = hop_limit;
            let Taken::Answer(answer) = take(&mut packet, true, &addresses) else {
                panic!("no answer for a hop limit of {hop_limit}");
            };
            assert_eq!(address_at(&answer, 8), addresses.bridge);
            assert_eq!(address_at(&answer, 24), addresses.guest);
            assert_eq!(answer[IPV6_HEADER..][..2], [TIME_EXCEEDED, 0]);
            assert_eq!(answer[IPV6_HEADER + 8..], packet[..], "the quoted packet");
        }
        let error = [1, 4, 0, 0, 0, 0, 0, 0];
        let behind_options = [[PROTO_ICMPV6, 0, 1, 4, 0, 0, 0, 0], error].concat();
        for (header, message) in [
            (PROTO_ICMPV6, &error[..]),
            (DESTINATION_OPTIONS, &behind_options),
        ] {
            let mut packet = from_guest(v6("2001:db8::1"), header, message);
            packet[HOP_LIMIT] = 1;
            assert_eq!(take(&mut packet, true, &addresses), Taken::Leave);
        }
    }

    /// Tells the helper it runs in namespaces of its own, and which rules load there: "all",
    /// "no tproxy" or "none".
    const HELPER_ENV: &str = "FCVM_READ_ONLY_SYSCTL_HELPER_RULES";

    /// Run [`read_only_sysctl_helper`] in namespaces of its own, with `/proc/sys` read-only and
    /// `path` as its `PATH`. On a host with `br_netfilter` loaded, the bridge's calls into the
    /// rules are turned off first: that they cannot be afterwards is another test's subject
    /// (`tcp_forward`).
    fn run_helper(rules: &str, path: &str) {
        let exe = std::env::current_exe().expect("this test binary");
        let mut command = std::process::Command::new("unshare");
        command
            .args(["--user", "--map-root-user", "--net", "--mount", "sh", "-c"])
            .arg(
                "for call in /proc/sys/net/bridge/bridge-nf-call-ip*tables; do \
                 [ ! -e \"$call\" ] || echo 0 > \"$call\"; done; \
                 mount --rbind /proc/sys /proc/sys && \
                 mount -o remount,bind,ro,nosuid,nodev,noexec /proc/sys && exec \"$@\"",
            )
            .arg("sh")
            .arg(exe)
            .args([
                "--exact",
                "network::packet6::tests::read_only_sysctl_helper",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(HELPER_ENV, rules)
            .env("PATH", path);
        crate::test_child::die_with_the_spawning_thread(&mut command);
        let output = command.output().expect("running unshare");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "stdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Whether `rtnl`'s namespace has `address`'s route in its local table.
    fn local_route6(rtnl: &mut crate::network::rtnl::Rtnl, address: Ipv6Addr) -> bool {
        use crate::network::rtnl::RTM_GETROUTE;
        const LOCAL_TABLE: u8 = 255;
        let mut header = [0u8; 12];
        header[0] = libc::AF_INET6 as u8;
        let routes = rtnl.dump(RTM_GETROUTE, &header).expect("listing routes");
        routes.iter().any(|route| {
            route.payload[1] == 128
                && route.payload[4] == LOCAL_TABLE
                && route
                    .attrs(12)
                    .iter()
                    .any(|(kind, value)| *kind == libc::RTA_DST && *value == address.octets())
        })
    }

    /// Wait until the local table has the route of each of `addresses`. The kernel adds that
    /// route from a work queue after the address is added, also with no duplicate detection,
    /// so a fingerprint taken at once can lack it (#3149).
    fn wait_for_local_routes6(addresses: &[Ipv6Addr]) {
        use crate::network::rtnl::Rtnl;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        // SAFETY: socket takes no pointers.
        let fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                libc::NETLINK_ROUTE,
            )
        };
        assert!(fd >= 0, "{}", std::io::Error::last_os_error());
        // SAFETY: socket returned a new descriptor nothing else owns.
        let events = unsafe { OwnedFd::from_raw_fd(fd) };
        let set = |level, name, value: *const libc::c_void, length: usize| {
            // SAFETY: the option value outlives the call and is `length` bytes long.
            let done = unsafe {
                libc::setsockopt(
                    events.as_raw_fd(),
                    level,
                    name,
                    value,
                    length as libc::socklen_t,
                )
            };
            assert_eq!(done, 0, "{}", std::io::Error::last_os_error());
        };
        // Bound before it joins the group: the kernel sends no multicast to a netlink socket
        // that has no port. Subscribed before the first look, so a route added after that
        // look is not missed.
        // SAFETY: an all-zero sockaddr_nl is valid; port 0 lets the kernel pick one.
        let mut local: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        local.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        // SAFETY: the address outlives the call and its length is the one given.
        let bound = unsafe {
            libc::bind(
                events.as_raw_fd(),
                (&local as *const libc::sockaddr_nl).cast(),
                std::mem::size_of_val(&local) as libc::socklen_t,
            )
        };
        assert_eq!(bound, 0, "{}", std::io::Error::last_os_error());
        let group = libc::RTNLGRP_IPV6_ROUTE;
        set(
            libc::SOL_NETLINK,
            libc::NETLINK_ADD_MEMBERSHIP,
            (&group as *const libc::c_uint).cast(),
            std::mem::size_of_val(&group),
        );
        // A hang guard, shorter than the test runner's so that it names what was missing.
        let guard = libc::timeval {
            tv_sec: 90,
            tv_usec: 0,
        };
        set(
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&guard as *const libc::timeval).cast(),
            std::mem::size_of_val(&guard),
        );

        let mut rtnl = Rtnl::open().expect("opening a netlink socket");
        loop {
            let missing = addresses
                .iter()
                .find(|address| !local_route6(&mut rtnl, **address));
            let Some(missing) = missing else { return };
            let mut event = [0u8; 4096];
            // SAFETY: the buffer is writable for its whole length.
            let got = unsafe {
                libc::recv(
                    events.as_raw_fd(),
                    event.as_mut_ptr().cast(),
                    event.len(),
                    0,
                )
            };
            let error = std::io::Error::last_os_error();
            assert!(
                got >= 0 || error.kind() == std::io::ErrorKind::Interrupted,
                "no local route for {missing}: {error}"
            );
        }
    }

    const LOCAL_ROUTE_HELPER_ENV: &str = "FCVM_LOCAL_ROUTE_HELPER";

    /// Addresses added one after another, each looked for once its wait returns: its local
    /// route is there every time. With no wait it is missing for some of them (4 and 13 of
    /// 200 in two runs on one host).
    #[test]
    fn an_added_addresss_local_route_is_waited_for() {
        let exe = std::env::current_exe().expect("this test binary");
        let mut command = std::process::Command::new("unshare");
        command
            .args(["--user", "--map-root-user", "--net"])
            .arg(exe)
            .args([
                "--exact",
                "network::packet6::tests::local_route_helper",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(LOCAL_ROUTE_HELPER_ENV, "1");
        crate::test_child::die_with_the_spawning_thread(&mut command);
        let output = command.output().expect("running unshare");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "stdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[ignore = "run by an_added_addresss_local_route_is_waited_for, in namespaces of its own"]
    fn local_route_helper() {
        use crate::network::rtnl::{link_index, LinkChange, Rtnl};
        if std::env::var_os(LOCAL_ROUTE_HELPER_ENV).is_none() {
            return;
        }
        let mut rtnl = Rtnl::open().expect("opening a netlink socket");
        rtnl.add_bridge("br0", None).expect("creating a bridge");
        let index = link_index("br0").expect("finding br0");
        rtnl.set_link(
            index,
            &LinkChange {
                up: true,
                ..Default::default()
            },
        )
        .expect("bringing br0 up");
        for host in 1..=200u16 {
            let address = Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, host);
            rtnl.add_address6(index, address, 128)
                .expect("adding an address");
            wait_for_local_routes6(&[address]);
            assert!(
                local_route6(&mut rtnl, address),
                "no local route for {address}"
            );
        }
    }

    /// Where `/proc/sys` is read-only, as in a rootless container, the TUN namespace is built
    /// and carries the guest's IPv4 and IPv6.
    ///
    /// RED before the packet socket: "setting net.ipv4.conf.all.forwarding to 1: Read-only file
    /// system (os error 30)".
    #[test]
    fn a_tun_namespace_works_with_a_read_only_proc_sys() {
        run_helper("all", &std::env::var("PATH").unwrap());
    }

    /// The same where the kernel refuses the TPROXY rules (here an `nft` that does): guest TCP
    /// is not taken, and the namespace still takes no settings from its guest. The rule against
    /// that was in the refused load, and is loaded again without the others.
    #[test]
    fn a_read_only_namespace_without_tproxy_takes_no_settings_from_its_guest() {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::var("PATH").unwrap();
        let stubs = tempfile::tempdir().unwrap();
        let nft = stubs.path().join("nft");
        std::fs::write(
            &nft,
            format!(
                "#!/bin/sh\nPATH='{path}'\nrules=$(cat)\ncase \"$rules\" in\n\
                 *tproxy*) echo 'no tproxy here' >&2; exit 1;;\nesac\n\
                 printf '%s\\n' \"$rules\" | nft \"$@\"\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&nft, std::fs::Permissions::from_mode(0o755)).unwrap();
        run_helper("no tproxy", &format!("{}:{path}", stubs.path().display()));
    }

    /// Without a working `nft` nothing drops a guest's router advertisement. fcvm says so, and
    /// what the guest changed is in the namespace's fingerprint, so the pool does not lend the
    /// namespace again: here the timers alone, which leave no route, address or
    /// `net.ipv6.conf` value behind.
    #[test]
    fn a_read_only_namespace_without_nft_shows_what_its_guest_changed() {
        use std::os::unix::fs::PermissionsExt;
        let stubs = tempfile::tempdir().unwrap();
        let nft = stubs.path().join("nft");
        std::fs::write(&nft, "#!/bin/sh\necho 'no nft here' >&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&nft, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::var("PATH").unwrap();
        run_helper("none", &format!("{}:{path}", stubs.path().display()));
    }

    /// The guest's side of the VMM's TAP, one Ethernet frame at a time.
    struct Guest {
        queue: OwnedFd,
        bridge_mac: Mac,
    }

    impl Guest {
        fn send(&self, to: Mac, ethertype: u16, packet: &[u8]) {
            self.send_offloaded([0; VNET_HEADER], to, ethertype, packet);
        }

        fn send_offloaded(
            &self,
            offload: [u8; VNET_HEADER],
            to: Mac,
            ethertype: u16,
            packet: &[u8],
        ) {
            let ethertype = ethertype.to_be_bytes();
            let frame = [&offload[..], &to, &GUEST_MAC, &ethertype, packet].concat();
            // SAFETY: writing from a live buffer of the length given.
            let sent =
                unsafe { libc::write(self.queue.as_raw_fd(), frame.as_ptr().cast(), frame.len()) };
            assert_eq!(sent, frame.len() as isize, "{}", io::Error::last_os_error());
        }

        /// The next packet to the guest that `wanted` accepts, by its ethertype. Requests for
        /// the guest's own IPv4 address are answered on the way, as its kernel would.
        fn next(&self, what: &str, wanted: impl Fn(u16, &[u8]) -> bool) -> Vec<u8> {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut frame = [0u8; 65536 + 64];
            loop {
                assert!(Instant::now() < deadline, "the guest never got {what}");
                let mut ready = libc::pollfd {
                    fd: self.queue.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: one live pollfd.
                unsafe { libc::poll(&mut ready, 1, 100) };
                // SAFETY: reading into a live buffer of the length given; non-blocking.
                let n = unsafe {
                    libc::read(
                        self.queue.as_raw_fd(),
                        frame.as_mut_ptr().cast(),
                        frame.len(),
                    )
                };
                if n < FRAME_HEADER as isize {
                    continue;
                }
                let frame = &frame[VNET_HEADER..n as usize];
                let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
                let packet = &frame[ETHERNET_HEADER..];
                if ethertype == ETHERTYPE_ARP
                    && packet[7] == 1
                    && packet[24..28] == GUEST_V4.octets()
                {
                    let asker =
                        std::net::Ipv4Addr::new(packet[14], packet[15], packet[16], packet[17]);
                    self.arp(2, GUEST_V4, self.bridge_mac, asker);
                }
                if frame[..6] == GUEST_MAC && wanted(ethertype, packet) {
                    assert_eq!(
                        frame[6..12],
                        self.bridge_mac,
                        "{what} came from another MAC"
                    );
                    return packet.to_vec();
                }
            }
        }

        fn arp(&self, operation: u8, from: Ipv4Addr, target_mac: Mac, target: Ipv4Addr) {
            let mut packet = vec![0, 1, 8, 0, 6, 4, 0, operation];
            packet.extend_from_slice(&GUEST_MAC);
            packet.extend_from_slice(&from.octets());
            packet.extend_from_slice(&target_mac);
            packet.extend_from_slice(&target.octets());
            let to = if operation == 1 {
                [0xff; 6]
            } else {
                target_mac
            };
            self.send(to, ETHERTYPE_ARP, &packet);
        }

        /// Send `packet`, a UDP datagram, and wait for the echo of `data`.
        fn exchange(&self, offload: [u8; VNET_HEADER], packet: &[u8], data: &[u8]) {
            let ethertype = if packet[0] >> 4 == 6 {
                ETHERTYPE_IPV6
            } else {
                ETHERTYPE_IPV4
            };
            self.send_offloaded(offload, self.bridge_mac, ethertype, packet);
            let what = format!("an echo of {:?}", String::from_utf8_lossy(data));
            let echo = self.next(&what, |kind, packet| {
                kind == ethertype && packet.ends_with(data)
            });
            let header = if ethertype == ETHERTYPE_IPV6 { 40 } else { 20 };
            assert_eq!(
                echo[header..][..4],
                [&packet[header + 2..][..2], &packet[header..][..2]].concat()
            );
        }
    }

    /// Answer every datagram that reaches `address` with itself, on a thread that lives as
    /// long as the process.
    fn echo_service(address: &str) -> u16 {
        let socket = std::net::UdpSocket::bind(address).unwrap();
        let port = socket.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 65536];
            while let Ok((n, from)) = socket.recv_from(&mut buf) {
                let _ = socket.send_to(&buf[..n], from);
            }
        });
        port
    }

    #[test]
    #[ignore = "run by run_helper, in namespaces of its own"]
    fn read_only_sysctl_helper() {
        let Ok(rules) = std::env::var(HELPER_ENV) else {
            return;
        };
        let forwarding = "/proc/sys/net/ipv6/conf/all/forwarding";
        let refused = std::fs::write(forwarding, "1").unwrap_err();
        assert_eq!(refused.raw_os_error(), Some(libc::EROFS));

        let shape = Shape {
            tap_attached: true,
            ..PastaNetwork::new("vm-readonly".into(), "tap-fc".into(), vec![])
                .with_tun_stack()
                .shape()
        };
        let built = build(&shape).expect("building the namespace");
        assert_eq!(std::fs::read_to_string(forwarding).unwrap().trim(), "0");
        match (rules.as_str(), &built.tcp_forward) {
            ("all", Some(Ok(()))) => {}
            ("no tproxy", Some(Err(why)))
                if why == "nft failed (exit status: 1): no tproxy here" => {}
            ("none", Some(Err(why))) if why.contains("nothing drops the guest's IPv6 router") => {}
            (rules, taken) => panic!("with rules {rules:?}, taking guest TCP: {taken:?}"),
        }
        let packet6 = built.packet6.expect("a packet socket for IPv6");
        let guest = Guest {
            queue: built.queue.unwrap(),
            bridge_mac: shape.bridge_mac,
        };

        // Before the first fingerprint: the build does not wait for these routes.
        wait_for_local_routes6(&[Ipv6Addr::LOCALHOST, addresses().bridge]);

        let forwarder = crate::network::tun_forward::Forwarder::new(ForwarderConfig::default());
        let counters = forwarder.counters();
        let tun = built.tun.unwrap();
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(forwarder.run(tun, Some(packet6), Default::default()))
        });
        let (port4, port6) = (echo_service("127.0.0.1:0"), echo_service("[::1]:0"));
        let addresses = addresses();
        let (guest6, gateway6) = (addresses.guest.into(), addresses.gateway.into());

        // Both gateways are at the bridge's MAC, and answer at once.
        let asked = Instant::now();
        guest.arp(1, GUEST_V4, [0; 6], GATEWAY_V4);
        let reply = guest.next("an ARP reply from the gateway", |kind, packet| {
            kind == ETHERTYPE_ARP && packet[7] == 2 && packet[14..18] == GATEWAY_V4.octets()
        });
        assert_eq!(reply[8..14], shape.bridge_mac);
        guest.send(
            [0x33, 0x33, 0xff, 0, 0, 2],
            ETHERTYPE_IPV6,
            &solicitation(addresses.gateway),
        );
        let advert = guest.next("an advertisement from the gateway", |kind, packet| {
            kind == ETHERTYPE_IPV6 && packet[IPV6_HEADER] == ND_ADVERT
        });
        assert_eq!(address_at(&advert, IPV6_HEADER + 8), addresses.gateway);
        assert_eq!(advert[IPV6_HEADER + 26..], shape.bridge_mac);
        let sum = transport_checksum(gateway6, guest6, PROTO_ICMPV6, &advert[IPV6_HEADER..]);
        assert_eq!(sum, 0, "the advertisement's checksum");
        eprintln!("both gateways answered in {:?}", asked.elapsed());

        // UDP to the gateways reaches the host's loopback and comes back.
        let none = [0; VNET_HEADER];
        let four = udp(GUEST_V4.into(), GATEWAY_V4.into(), port4, b"four");
        guest.exchange(none, &four, b"four");
        let six = udp(guest6, gateway6, port6, b"six");
        guest.exchange(none, &six, b"six");
        let large = vec![b'x'; 60000];
        guest.exchange(none, &udp(guest6, gateway6, port6, &large), &large);

        // A checksum left to the device: the field holds the pseudo-header's sum only.
        let mut partial = udp(guest6, gateway6, port6, b"partial");
        partial[IPV6_HEADER + 6..][..2].copy_from_slice(&[0x12, 0x34]);
        let mut offload = none;
        offload[0] = 1; // VIRTIO_NET_HDR_F_NEEDS_CSUM
        offload[6..8].copy_from_slice(&((ETHERNET_HEADER + IPV6_HEADER) as u16).to_ne_bytes());
        offload[8..10].copy_from_slice(&6u16.to_ne_bytes());
        guest.exchange(offload, &partial, b"partial");

        // A datagram left to the device to cut up is dropped and counted, and the forwarder
        // goes on.
        for (kind, count) in [(VNET_GSO_UDP, 1), (VNET_GSO_UDP_L4, 2)] {
            let mut offload = offload;
            offload[VNET_GSO_TYPE] = kind;
            offload[2..4]
                .copy_from_slice(&((ETHERNET_HEADER + IPV6_HEADER) as u16 + 8).to_ne_bytes());
            offload[4..6].copy_from_slice(&1000u16.to_ne_bytes());
            let packet = udp(guest6, gateway6, port6, &[b'y'; 3000]);
            guest.send_offloaded(offload, shape.bridge_mac, ETHERTYPE_IPV6, &packet);
            guest.exchange(none, &six, b"six");
            assert_eq!(
                counters.dropped_unsupported.load(Ordering::Relaxed),
                count,
                "after a packet of offload type {kind}"
            );
        }

        // The hop limit runs out at the namespace.
        let mut last_hop = udp(guest6, v6("2001:db8::1").into(), 33434, b"trace");
        last_hop[HOP_LIMIT] = 1;
        guest.send(shape.bridge_mac, ETHERTYPE_IPV6, &last_hop);
        let exceeded = guest.next("a time exceeded", |kind, packet| {
            kind == ETHERTYPE_IPV6 && packet[IPV6_HEADER] == TIME_EXCEEDED
        });
        assert_eq!(address_at(&exceeded, 8), addresses.bridge);

        // A guest that says it is a router. First two timers alone, with no lifetime: how long
        // a neighbour counts as reachable, and an hour between solicitations. Then a hop limit
        // of 1, an MTU of 1280 and a prefix to make an address from.
        let gained_from = |message: Vec<u8>| {
            let before = crate::network::fingerprint::fingerprint("tap-fc").unwrap();
            let advertisement = icmpv6(v6("fe80::aa"), v6("ff02::1"), message);
            guest.send([0x33, 0x33, 0, 0, 0, 1], ETHERTYPE_IPV6, &advertisement);
            guest.exchange(none, &six, b"six");
            let after = crate::network::fingerprint::fingerprint("tap-fc").unwrap();
            let gained = after
                .lines()
                .filter(|line| !before.lines().any(|had| had == *line));
            gained.map(str::to_string).collect::<Vec<_>>()
        };
        let mut timers = vec![134, 0, 0, 0, 0, 0, 0, 0];
        timers.extend_from_slice(&60_000u32.to_be_bytes());
        timers.extend_from_slice(&3_600_000u32.to_be_bytes());
        let mut settings = vec![134, 0, 0, 0, 1, 0, 0x07, 0x08, 0, 0, 0, 0, 0, 0, 0, 0];
        settings.extend_from_slice(&[5, 1, 0, 0, 0, 0, 5, 0]);
        let prefix = [
            3, 4, 64, 0xc0, 0, 0, 0x0e, 0x10, 0, 0, 0x0e, 0x10, 0, 0, 0, 0,
        ];
        settings.extend_from_slice(&prefix);
        settings.extend_from_slice(&v6("2001:db8:1::").octets());
        for (what, message) in [("timers", timers), ("settings", settings)] {
            let gained = gained_from(message);
            if rules == "none" {
                assert!(
                    !gained.is_empty(),
                    "the fingerprint does not show the {what}"
                );
            } else {
                assert!(gained.is_empty(), "the namespace took {what}: {gained:?}");
            }
        }
    }
}
