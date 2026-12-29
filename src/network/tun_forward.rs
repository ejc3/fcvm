//! The UDP and ICMP forwarder of the rootless TUN stack (`--network rootless --rootless-stack
//! tun`): fcvm's replacement for pasta's datagram paths.
//!
//! The VM's namespace routes everything it does not deliver locally into a TUN device whose
//! descriptor this module holds. Where the namespace may not forward IPv6, the guest's IPv6
//! packets come from a packet socket on the bridge instead ([`super::packet6`]). Each packet
//! is one of:
//!
//! - UDP: a flow, keyed by the guest's source and the destination, carried on a host UDP
//!   socket connected to the destination. Replies come back as IP packets from the original
//!   destination.
//! - ICMP echo: a flow on a host ping socket (`SOCK_DGRAM` with `IPPROTO_ICMP` or
//!   `IPPROTO_ICMPV6`). The kernel picks the echo identifier on the host, so a reply gets the
//!   guest's identifier back before it is written to the TUN.
//! - TCP: never expected, because guest TCP is taken in the namespace
//!   ([`super::tcp_forward`]) or leaves through the vsock egress proxy. A segment that
//!   arrives anyway gets a reset, so the guest fails at once instead of retransmitting
//!   into nothing.
//! - Anything else (other protocols, fragments): dropped and counted, as pasta does. IPv6
//!   extension headers other than the fragment header are stepped over.
//!
//! A flow's packets leave the host with the TTL they had here, and an ICMP error the host
//! gets for one (a refused port, a hop that let the TTL run out, a path with a smaller MTU)
//! goes to the guest as if from the host that sent it, so path MTU discovery and traceroute
//! work in the guest.
//!
//! The gateway addresses stand for host loopback, as pasta's `--map-host-loopback` does:
//! a datagram to 10.0.2.2 goes to 127.0.0.1 and one to fd00::2 to ::1, and the replies come
//! back from the gateway address the guest used.
//!
//! Memory is bounded. The flow table has a fixed size; a new flow past it is dropped and
//! counted after idle flows are reaped. Every reply goes through one bounded queue to the
//! task that writes the TUN, and a flow's receive task waits on that queue, so a guest that
//! does not read leaves datagrams in the host sockets' buffers, where the kernel drops them.
//! Idle flows are reaped on a timer.
//!
//! Flows hold nothing the guest depends on: a snapshot restore starts a new forwarder with an
//! empty table, and the guest's next datagram opens a new flow.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::io::unix::{AsyncFd, AsyncFdReadyGuard};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

const PROTO_ICMP: u8 = 1;
pub(super) const PROTO_TCP: u8 = 6;
const PROTO_UDP: u8 = 17;
pub(super) const PROTO_ICMPV6: u8 = 58;

const ICMP_ECHO_REPLY: u8 = 0;
const ICMP_DEST_UNREACH: u8 = 3;
const ICMP_PORT_UNREACH: u8 = 3;
const ICMP_ECHO_REQUEST: u8 = 8;
const ICMPV6_DEST_UNREACH: u8 = 1;
const ICMPV6_PORT_UNREACH: u8 = 4;
const ICMPV6_ECHO_REQUEST: u8 = 128;
const ICMPV6_ECHO_REPLY: u8 = 129;
const ICMP_FRAG_NEEDED: u8 = 4;
const ICMPV6_PACKET_TOO_BIG: u8 = 2;

const TCP_FIN: u8 = 0x01;
const TCP_SYN: u8 = 0x02;
const TCP_RST: u8 = 0x04;
const TCP_ACK: u8 = 0x10;

/// How much of the offending packet an ICMP error quotes: the most that keeps the error
/// within the minimum MTU of each family (576 and 1280 bytes), as a kernel does.
const ICMPV4_QUOTE_MAX: usize = 576 - 20 - 8;
const ICMPV6_QUOTE_MAX: usize = 1280 - 40 - 8;

/// Packets waiting for the task that writes the TUN, across every flow.
const OUTBOUND_QUEUE: usize = 1024;

/// The largest datagram a host socket can hand back.
const RECV_BUFFER: usize = 65536;

/// What the forwarder needs to know about the namespace it serves.
#[derive(Debug, Clone)]
pub struct ForwarderConfig {
    /// The guest's IPv4 address. Packets from any other IPv4 source are dropped.
    pub guest_v4: Ipv4Addr,
    /// The guest's IPv6 address. Packets from any other IPv6 source are dropped.
    pub guest_v6: Ipv6Addr,
    /// The IPv4 gateway the guest routes through, which stands for `host_loopback_v4`.
    pub gateway_v4: Ipv4Addr,
    pub host_loopback_v4: Ipv4Addr,
    /// The IPv6 gateway the guest routes through, which stands for `host_loopback_v6`.
    pub gateway_v6: Ipv6Addr,
    pub host_loopback_v6: Ipv6Addr,
    /// A UDP flow that has not become a stream ([`Self::udp_stream_idle`]) is closed after
    /// this long with no datagram either way: conntrack's 30 s for UDP. A resolver uses a
    /// new source port for every query, so each query is a flow of one exchange, and at
    /// the stream timeout a few dozen lookups a second would fill [`Self::max_flows`].
    pub udp_idle: Duration,
    /// A UDP flow is a stream once the host has replied and the guest has sent a second
    /// datagram (conntrack's assured flow), and is closed after this long idle (pasta's and
    /// conntrack's stream timeout, 180 s).
    pub udp_stream_idle: Duration,
    /// An echo flow with no request or reply for this long is closed.
    pub icmp_idle: Duration,
    /// How often idle flows are looked for.
    pub reap_interval: Duration,
    /// The most flows open at once.
    pub max_flows: usize,
    /// The bridge's IPv6 address and MAC, for the packets of [`super::packet6`] that come from
    /// the namespace itself.
    pub bridge_v6: Ipv6Addr,
    pub bridge_mac: [u8; 6],
    /// The TUN's MTU: no packet longer than this is written to it.
    pub mtu: usize,
    /// The VM's `--host-loopback-ports`: a datagram or echo request it refuses opens no flow.
    pub host_loopback_ports: Option<super::HostLoopbackPorts>,
}

impl Default for ForwarderConfig {
    fn default() -> Self {
        Self {
            guest_v4: Ipv4Addr::new(10, 0, 2, 100),
            guest_v6: "fd00::100".parse().expect("a valid IPv6 address"),
            gateway_v4: Ipv4Addr::new(10, 0, 2, 2),
            host_loopback_v4: Ipv4Addr::LOCALHOST,
            gateway_v6: "fd00::2".parse().expect("a valid IPv6 address"),
            host_loopback_v6: Ipv6Addr::LOCALHOST,
            udp_idle: Duration::from_secs(30),
            udp_stream_idle: Duration::from_secs(180),
            icmp_idle: Duration::from_secs(60),
            reap_interval: Duration::from_secs(5),
            max_flows: 4096,
            bridge_v6: "fd00::1".parse().expect("a valid IPv6 address"),
            bridge_mac: [0x02, 0xfc, 0x00, 0x00, 0x02, 0x01],
            mtu: 65520,
            host_loopback_ports: None,
        }
    }
}

/// What the forwarder did, for the caller to log when the VM ends.
#[derive(Debug, Default)]
pub struct Counters {
    pub flows_opened: AtomicU64,
    pub flows_reaped: AtomicU64,
    pub flows_active: AtomicU64,
    pub udp_to_host: AtomicU64,
    pub udp_to_guest: AtomicU64,
    pub echo_requests: AtomicU64,
    pub echo_replies: AtomicU64,
    pub icmp_errors_sent: AtomicU64,
    pub tcp_resets: AtomicU64,
    pub dropped_malformed: AtomicU64,
    pub dropped_unsupported: AtomicU64,
    pub dropped_foreign_source: AtomicU64,
    pub dropped_flow_limit: AtomicU64,
    pub dropped_host_errors: AtomicU64,
    pub dropped_oversize: AtomicU64,
    pub dropped_stray_echo: AtomicU64,
    pub dropped_to_guest: AtomicU64,
    pub refused_by_limit: AtomicU64,
}

impl Counters {
    pub(super) fn bump(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    /// Every counter by name, for one log line.
    pub fn snapshot(&self) -> Vec<(&'static str, u64)> {
        let read = |c: &AtomicU64| c.load(Ordering::Relaxed);
        vec![
            ("flows_opened", read(&self.flows_opened)),
            ("flows_reaped", read(&self.flows_reaped)),
            ("flows_active", read(&self.flows_active)),
            ("udp_to_host", read(&self.udp_to_host)),
            ("udp_to_guest", read(&self.udp_to_guest)),
            ("echo_requests", read(&self.echo_requests)),
            ("echo_replies", read(&self.echo_replies)),
            ("icmp_errors_sent", read(&self.icmp_errors_sent)),
            ("tcp_resets", read(&self.tcp_resets)),
            ("dropped_malformed", read(&self.dropped_malformed)),
            ("dropped_unsupported", read(&self.dropped_unsupported)),
            ("dropped_foreign_source", read(&self.dropped_foreign_source)),
            ("dropped_flow_limit", read(&self.dropped_flow_limit)),
            ("dropped_host_errors", read(&self.dropped_host_errors)),
            ("dropped_oversize", read(&self.dropped_oversize)),
            ("dropped_stray_echo", read(&self.dropped_stray_echo)),
            ("dropped_to_guest", read(&self.dropped_to_guest)),
            ("refused_by_limit", read(&self.refused_by_limit)),
        ]
    }
}

/// Where the forwarder reads the guest's packets and writes packets for it. The TUN in
/// production ([`TunIo`]), with a packet socket for IPv6 where the namespace needs one
/// ([`super::packet6::TunAndBridge`]); a pair of channels in tests.
#[async_trait::async_trait]
pub trait PacketIo: Send + Sync {
    /// Read one IP packet into `buf`, returning its length. Must be cancel safe: the
    /// forwarder selects on it.
    async fn recv(&self, buf: &mut [u8]) -> io::Result<usize>;
    /// Write one IP packet.
    async fn send(&self, packet: &[u8]) -> io::Result<()>;
}

/// A TUN device opened with `IFF_TUN | IFF_NO_PI`: one read or write is one IP packet.
pub struct TunIo {
    fd: AsyncFd<OwnedFd>,
}

impl TunIo {
    /// Take the TUN's descriptor, making it non-blocking.
    pub fn new(tun: OwnedFd) -> io::Result<Self> {
        let raw = tun.as_raw_fd();
        // SAFETY: fcntl on a descriptor this function owns.
        let flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: as above.
        if unsafe { libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the `AsyncFd` owns the descriptor, which closes only on drop, and nothing
        // replaces it through `get_mut`.
        let fd = unsafe { AsyncFd::register(tun) }.map_err(io::Error::from)?;
        Ok(Self { fd })
    }

    /// Wait until a packet can be read, for [`Self::try_recv`].
    pub(super) async fn readable(&self) -> io::Result<AsyncFdReadyGuard<'_, OwnedFd>> {
        self.fd.readable().await
    }

    /// Read one packet, or `None` when there is none after all.
    pub(super) fn try_recv(
        mut ready: AsyncFdReadyGuard<'_, OwnedFd>,
        buf: &mut [u8],
    ) -> Option<io::Result<usize>> {
        ready
            .try_io(|fd| {
                // SAFETY: reading into a buffer this function borrows mutably.
                let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            })
            .ok()
    }
}

#[async_trait::async_trait]
impl PacketIo for TunIo {
    async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if let Some(read) = Self::try_recv(self.readable().await?, buf) {
                return read;
            }
        }
    }

    async fn send(&self, packet: &[u8]) -> io::Result<()> {
        loop {
            let mut guard = self.fd.writable().await?;
            match guard.try_io(|fd| {
                // SAFETY: writing from a buffer this function borrows.
                let n =
                    unsafe { libc::write(fd.as_raw_fd(), packet.as_ptr().cast(), packet.len()) };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            }) {
                Ok(result) => return result,
                Err(_would_block) => continue,
            }
        }
    }
}

/// Serve the TUN `tun`, and `packet6` in a namespace that has one, until `cancel` fires or
/// the TUN fails.
pub async fn run(
    tun: OwnedFd,
    packet6: Option<OwnedFd>,
    config: ForwarderConfig,
    cancel: CancellationToken,
) -> Result<()> {
    Forwarder::new(config).run(tun, packet6, cancel).await
}

/// The forwarder, with its counters readable while it runs and after it ends.
pub struct Forwarder {
    config: ForwarderConfig,
    counters: Arc<Counters>,
}

impl Forwarder {
    pub fn new(config: ForwarderConfig) -> Self {
        Self {
            config,
            counters: Arc::new(Counters::default()),
        }
    }

    pub fn counters(&self) -> Arc<Counters> {
        self.counters.clone()
    }

    /// Serve a TUN device, and the packet socket for the guest's IPv6 when there is one.
    pub async fn run(
        self,
        tun: OwnedFd,
        packet6: Option<OwnedFd>,
        cancel: CancellationToken,
    ) -> Result<()> {
        let tun = TunIo::new(tun).context("registering the TUN with the runtime")?;
        let Some(socket) = packet6 else {
            return self.run_io(tun, cancel).await;
        };
        let bridge = super::packet6::Port::new(socket, &self.config, self.counters())
            .context("registering the IPv6 packet socket with the runtime")?;
        self.run_io(super::packet6::TunAndBridge { tun, bridge }, cancel)
            .await
    }

    /// Serve any packet source and sink.
    pub async fn run_io<I: PacketIo>(self, io: I, cancel: CancellationToken) -> Result<()> {
        let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(OUTBOUND_QUEUE);
        // Every reply reaches the TUN through `out_tx`: the TUN has one writer, this loop.
        // Published ports do not pass through the forwarder; they reach the guest through
        // sockets in the namespace (`udp_publish`, `tcp_proxy`).
        let mut state = State {
            config: self.config.clone(),
            counters: self.counters.clone(),
            out_tx,
            flows: HashMap::new(),
            start: Instant::now(),
            ping_refused_logged: Arc::new(AtomicBool::new(false)),
            flow_limit_logged: false,
            foreign_logged: 0,
            refused_logged: 0,
            admission_reaped_at: None,
        };
        let mut reap = tokio::time::interval(self.config.reap_interval);
        reap.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut buf = vec![0u8; self.config.mtu.max(1500) + 64];
        let result = loop {
            tokio::select! {
                _ = cancel.cancelled() => break Ok(()),
                read = io.recv(&mut buf) => match read {
                    Ok(n) => {
                        if let Some(reply) = state.handle_guest_packet(&buf[..n]).await {
                            match write_unless_cancelled(&io, &reply, &cancel).await {
                                Some(Ok(())) => {}
                                Some(Err(error)) => break Err(error),
                                None => break Ok(()),
                            }
                        }
                    }
                    Err(error) => break Err(anyhow::Error::from(error).context("reading the TUN")),
                },
                Some(packet) = out_rx.recv() => {
                    if packet.len() > self.config.mtu {
                        Counters::bump(&self.counters.dropped_oversize);
                        continue;
                    }
                    match write_unless_cancelled(&io, &packet, &cancel).await {
                        Some(Ok(())) => {}
                        Some(Err(error)) => break Err(error),
                        None => break Ok(()),
                    }
                }
                _ = reap.tick() => state.reap_idle(),
            }
        };
        state.close_all();
        info!(counters = ?self.counters.snapshot(), "TUN forwarder stopped");
        result
    }
}

/// Write one packet to the TUN, or `None` once `cancel` fires: a write that waits (a sink
/// that is not being read) does not hold the forwarder past a stop.
async fn write_unless_cancelled<I: PacketIo>(
    io: &I,
    packet: &[u8],
    cancel: &CancellationToken,
) -> Option<Result<()>> {
    tokio::select! {
        _ = cancel.cancelled() => None,
        sent = io.send(packet) => {
            Some(sent.map_err(|error| anyhow::Error::from(error).context("writing to the TUN")))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum FlowKey {
    Udp {
        guest: SocketAddr,
        dest: SocketAddr,
    },
    Echo {
        guest: IpAddr,
        dest: IpAddr,
        id: u16,
    },
}

struct Flow {
    last_used: Arc<AtomicU64>,
    task: JoinHandle<()>,
    send: FlowSender,
    idle: Duration,
    /// The idle timeout once the flow is a stream: the host has replied (`replied`) and
    /// the guest has sent more than one datagram (`guest_sends`).
    stream_idle: Duration,
    replied: Arc<AtomicBool>,
    guest_sends: u32,
    /// The TTL the host socket sends with, 0 while it is the host's default.
    ttl: u8,
}

impl Flow {
    /// Have the flow's socket send with the TTL of the guest's packet.
    fn use_ttl(&mut self, dest: IpAddr, ttl: u8) {
        if self.ttl == ttl || ttl == 0 {
            return;
        }
        let fd = match &self.send {
            FlowSender::Udp { socket } => socket.as_raw_fd(),
            FlowSender::Echo { socket } => socket.get_ref().as_raw_fd(),
        };
        let (level, option) = match dest {
            IpAddr::V4(_) => (libc::IPPROTO_IP, libc::IP_TTL),
            IpAddr::V6(_) => (libc::IPPROTO_IPV6, libc::IPV6_UNICAST_HOPS),
        };
        match set_int_option(fd, level, option, ttl.into()) {
            Ok(()) => self.ttl = ttl,
            Err(error) => debug!(%dest, ttl, %error, "could not set a flow's TTL"),
        }
    }

    fn idle_limit(&self) -> Duration {
        if self.guest_sends > 1 && self.replied.load(Ordering::Relaxed) {
            self.stream_idle
        } else {
            self.idle
        }
    }
}

enum FlowSender {
    Udp {
        /// A second handle on the flow's socket, for sends. A send on the tokio handle
        /// consults readiness tokio has not observed yet on a new socket and would refuse the
        /// first datagram with `WouldBlock`; the socket is non-blocking either way.
        socket: std::net::UdpSocket,
    },
    Echo {
        socket: Arc<AsyncFd<OwnedFd>>,
    },
}

struct State {
    config: ForwarderConfig,
    counters: Arc<Counters>,
    out_tx: mpsc::Sender<Vec<u8>>,
    flows: HashMap<FlowKey, Flow>,
    start: Instant,
    ping_refused_logged: Arc<AtomicBool>,
    flow_limit_logged: bool,
    // How many dropped foreign-source packets have been logged at warn (`FOREIGN_LOG_LIMIT`).
    foreign_logged: u32,
    // The same for destinations `host_loopback_ports` refused.
    refused_logged: u32,
    /// When a full table last scanned for idle flows to admit a new one
    /// (`ADMISSION_REAP_SPACING`), in milliseconds since `start`.
    admission_reaped_at: Option<u64>,
}

/// The least time between two scans of a full flow table for a new flow. Without it a
/// guest that keeps opening flows makes every rejected packet scan every flow; the
/// periodic reaper still runs every `reap_interval`.
const ADMISSION_REAP_SPACING: Duration = Duration::from_secs(1);

/// The dropped foreign-source packets logged at warn, with their addresses, before the rest
/// go to debug: a guest that sends from an address it was not given loses that traffic, and
/// the first few name the address. The destinations `--host-loopback-ports` refuses have the
/// same bound.
const FOREIGN_LOG_LIMIT: u32 = 8;

/// Answer the guest's `packet` with an ICMP port unreachable, as a closed port does.
fn send_port_unreachable(out_tx: &mpsc::Sender<Vec<u8>>, counters: &Counters, packet: &[u8]) {
    if let Some(error_packet) = build_port_unreachable(packet) {
        if out_tx.try_send(error_packet).is_ok() {
            Counters::bump(&counters.icmp_errors_sent);
        }
    }
}

fn set_int_option(fd: RawFd, level: i32, option: i32, value: i32) -> io::Result<()> {
    // SAFETY: setsockopt reads the integer it is given, which outlives the call.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            level,
            option,
            (&raw const value).cast(),
            size_of::<i32>() as libc::socklen_t,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Have the kernel queue the ICMP errors it gets for `fd`'s packets, for [`read_icmp_error`].
fn queue_icmp_errors(fd: RawFd, dest: IpAddr) -> io::Result<()> {
    match dest {
        IpAddr::V4(_) => set_int_option(fd, libc::IPPROTO_IP, libc::IP_RECVERR, 1),
        IpAddr::V6(_) => set_int_option(fd, libc::IPPROTO_IPV6, libc::IPV6_RECVERR, 1),
    }
}

/// An ICMP error the host received for a packet a flow sent.
#[derive(Debug, PartialEq, Eq)]
struct IcmpError {
    kind: u8,
    code: u8,
    /// The path's MTU, where the error reports one.
    info: u32,
    /// Who sent it.
    from: Option<IpAddr>,
    /// What the error quoted of the flow's packet, after the UDP header for a datagram and
    /// from the ICMP header for an echo request.
    quoted: Vec<u8>,
}

/// Send a guest's packet on its flow's socket. The kernel gives a send the report of an earlier
/// packet's ICMP error in place of sending: that error goes to the guest, and the packet is
/// sent again. A send that failed for itself fails again.
fn send_to_host(
    fd: RawFd,
    data: &[u8],
    quote: &Quote,
    out_tx: &mpsc::Sender<Vec<u8>>,
    counters: &Counters,
) -> io::Result<()> {
    let send = || {
        // SAFETY: sending from a buffer this function borrows.
        let n = unsafe { libc::send(fd, data.as_ptr().cast(), data.len(), libc::MSG_DONTWAIT) };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    };
    send().or_else(|_| {
        report_icmp_errors(fd, quote, out_tx, counters);
        send()
    })
}

/// The next entry of a socket's error queue: `None` when it is empty, and `Some(None)` for an
/// error this host made itself, for which there is no ICMP message.
fn read_icmp_error(fd: RawFd) -> Option<Option<IcmpError>> {
    #[repr(C)]
    union Control {
        _align: libc::cmsghdr,
        bytes: [u8; 512],
    }
    let mut quoted = vec![0u8; ICMPV6_QUOTE_MAX];
    let mut control = Control { bytes: [0; 512] };
    let mut iov = libc::iovec {
        iov_base: quoted.as_mut_ptr().cast(),
        iov_len: quoted.len(),
    };
    // SAFETY: all zeroes is a valid msghdr.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &raw mut iov;
    message.msg_iovlen = 1;
    message.msg_control = (&raw mut control).cast();
    message.msg_controllen = size_of::<Control>() as _;
    // SAFETY: every pointer in `message` is to a live local of the length given beside it.
    let n = unsafe {
        libc::recvmsg(
            fd,
            &raw mut message,
            libc::MSG_ERRQUEUE | libc::MSG_DONTWAIT,
        )
    };
    if n < 0 {
        return None;
    }
    quoted.truncate(n as usize);
    // SAFETY: the CMSG macros walk the control buffer recvmsg filled, within the length it set.
    let mut header = unsafe { libc::CMSG_FIRSTHDR(&raw const message) };
    while !header.is_null() {
        // SAFETY: `header` is not null, so it points at a whole header in the buffer.
        let (level, kind, len) = unsafe {
            (
                (*header).cmsg_level,
                (*header).cmsg_type,
                (*header).cmsg_len,
            )
        };
        // SAFETY: arithmetic on a constant.
        let data_len = len - unsafe { libc::CMSG_LEN(0) } as usize;
        let ours = matches!(
            (level, kind),
            (libc::IPPROTO_IP, libc::IP_RECVERR) | (libc::IPPROTO_IPV6, libc::IPV6_RECVERR)
        );
        if ours && data_len >= size_of::<libc::sock_extended_err>() {
            // SAFETY: the length was just checked; the read does not need the alignment.
            let data = unsafe { libc::CMSG_DATA(header) };
            let error: libc::sock_extended_err = unsafe { std::ptr::read_unaligned(data.cast()) };
            if !matches!(
                error.ee_origin,
                libc::SO_EE_ORIGIN_ICMP | libc::SO_EE_ORIGIN_ICMP6
            ) {
                return Some(None);
            }
            // The sender's address follows the error: a sockaddr_in or a sockaddr_in6.
            // SAFETY: `data_len` bytes of the buffer start at `data`.
            let sender = unsafe {
                std::slice::from_raw_parts(
                    data.add(size_of::<libc::sock_extended_err>()),
                    data_len - size_of::<libc::sock_extended_err>(),
                )
            };
            let family = sender
                .first_chunk::<2>()
                .map(|b| i32::from(u16::from_ne_bytes(*b)));
            let from = match family {
                Some(libc::AF_INET) => sender
                    .get(4..8)
                    .and_then(|b| <[u8; 4]>::try_from(b).ok())
                    .map(IpAddr::from),
                Some(libc::AF_INET6) => sender
                    .get(8..24)
                    .and_then(|b| <[u8; 16]>::try_from(b).ok())
                    .map(IpAddr::from),
                _ => None,
            };
            return Some(Some(IcmpError {
                kind: error.ee_type,
                code: error.ee_code,
                info: error.ee_info,
                from,
                quoted,
            }));
        }
        // SAFETY: as for CMSG_FIRSTHDR.
        header = unsafe { libc::CMSG_NXTHDR(&raw const message, header) };
    }
    Some(None)
}

/// What a flow's ICMP errors quote: the packet as the guest sent it.
#[derive(Clone, Copy)]
enum Quote {
    Udp {
        guest: SocketAddr,
        dest: SocketAddr,
    },
    Echo {
        guest: IpAddr,
        dest: IpAddr,
        id: u16,
    },
}

impl Quote {
    fn addresses(&self) -> (IpAddr, IpAddr) {
        match self {
            Quote::Udp { guest, dest } => (guest.ip(), dest.ip()),
            Quote::Echo { guest, dest, .. } => (*guest, *dest),
        }
    }

    fn packet(&self, quoted: &[u8]) -> Option<Vec<u8>> {
        match *self {
            Quote::Udp { guest, dest } => build_udp_packet(guest, dest, quoted),
            Quote::Echo { guest, dest, id } => {
                let mut request = quoted.to_vec();
                request.get_mut(4..6)?.copy_from_slice(&id.to_be_bytes());
                let protocol = match dest {
                    IpAddr::V4(_) => PROTO_ICMP,
                    IpAddr::V6(_) => PROTO_ICMPV6,
                };
                build_ip(guest, dest, protocol, &request)
            }
        }
    }
}

/// The packet that tells the guest of `error`. The sender is the host that sent the error,
/// except that host loopback is the gateway to the guest, which is the flow's destination.
fn build_reported_error(quote: &Quote, error: &IcmpError) -> Option<Vec<u8>> {
    let (guest, dest) = quote.addresses();
    let from = match error.from {
        Some(from) if from.is_ipv4() == dest.is_ipv4() && !from.is_loopback() => from,
        _ => dest,
    };
    let rest = match (dest, error.kind, error.code) {
        (IpAddr::V4(_), ICMP_DEST_UNREACH, ICMP_FRAG_NEEDED) => {
            u32::from(u16::try_from(error.info).unwrap_or(u16::MAX))
        }
        (IpAddr::V6(_), ICMPV6_PACKET_TOO_BIG, _) => error.info,
        _ => 0,
    };
    build_icmp_error(
        from,
        guest,
        (error.kind, error.code, rest),
        &quote.packet(&error.quoted)?,
    )
}

/// Empty a flow's error queue, giving the guest each ICMP error in it. Returns how many
/// entries it held. Whoever sees the socket fail calls this, the flow's receiver or a send:
/// the kernel hands each entry to one of them.
fn report_icmp_errors(
    fd: RawFd,
    quote: &Quote,
    out_tx: &mpsc::Sender<Vec<u8>>,
    counters: &Counters,
) -> usize {
    let mut entries = 0;
    while let Some(entry) = read_icmp_error(fd) {
        entries += 1;
        let packet = entry.and_then(|error| build_reported_error(quote, &error));
        // Not worth a wait: a router limits the rate of its ICMP errors too.
        if packet.is_some_and(|packet| out_tx.try_send(packet).is_ok()) {
            Counters::bump(&counters.icmp_errors_sent);
        }
    }
    entries
}

fn millis_since(start: Instant) -> u64 {
    start.elapsed().as_millis() as u64
}

impl State {
    /// Handle one packet from the guest. Returns a packet to write back at once (a TCP reset).
    async fn handle_guest_packet(&mut self, packet: &[u8]) -> Option<Vec<u8>> {
        let ip = match parse_ip(packet) {
            Ok(ip) => ip,
            Err(ParseError::Malformed) => {
                Counters::bump(&self.counters.dropped_malformed);
                return None;
            }
            Err(ParseError::Unsupported) => {
                Counters::bump(&self.counters.dropped_unsupported);
                return None;
            }
        };
        let from_guest = match ip.src {
            IpAddr::V4(a) => a == self.config.guest_v4,
            IpAddr::V6(a) => a == self.config.guest_v6,
        };
        if !from_guest {
            Counters::bump(&self.counters.dropped_foreign_source);
            if self.foreign_logged < FOREIGN_LOG_LIMIT {
                self.foreign_logged += 1;
                warn!(
                    src = %ip.src,
                    dst = %ip.dst,
                    protocol = ip.protocol,
                    "TUN forwarder: dropped a packet from an address the guest was not given"
                );
            } else {
                debug!(src = %ip.src, dst = %ip.dst, protocol = ip.protocol, "TUN forwarder: dropped a foreign-source packet");
            }
            return None;
        }
        match (ip.protocol, ip.src) {
            (PROTO_UDP, _) => {
                self.handle_udp(&ip, packet);
                None
            }
            (PROTO_ICMP, IpAddr::V4(_)) | (PROTO_ICMPV6, IpAddr::V6(_)) => {
                self.handle_echo(&ip);
                None
            }
            (PROTO_TCP, _) => {
                let reset = build_tcp_reset(&ip);
                if reset.is_some() {
                    Counters::bump(&self.counters.tcp_resets);
                } else {
                    Counters::bump(&self.counters.dropped_malformed);
                }
                reset
            }
            _ => {
                Counters::bump(&self.counters.dropped_unsupported);
                None
            }
        }
    }

    /// Where a datagram to `dest` goes on the host: the gateway is host loopback.
    fn host_destination(&self, dest: IpAddr) -> IpAddr {
        match dest {
            IpAddr::V4(a) if a == self.config.gateway_v4 => {
                IpAddr::V4(self.config.host_loopback_v4)
            }
            IpAddr::V6(a) if a == self.config.gateway_v6 => {
                IpAddr::V6(self.config.host_loopback_v6)
            }
            other => other,
        }
    }

    /// Whether the VM's `--host-loopback-ports` refuses a new flow to `dest` on `port` (`None`
    /// for echo).
    fn refused(&mut self, dest: IpAddr, port: Option<u16>) -> bool {
        let Some(limit) = &self.config.host_loopback_ports else {
            return false;
        };
        let Err(why) = limit.check(dest, port) else {
            return false;
        };
        Counters::bump(&self.counters.refused_by_limit);
        // An address with no route is the usual end of a guest's IPv4 on an IPv6-only host, as
        // it is without the limit, and must not use up the lines that name a refusal.
        let named = !matches!(why, super::host_access::Refused::Unknown(_));
        if named && self.refused_logged < FOREIGN_LOG_LIMIT {
            self.refused_logged += 1;
            warn!(%dest, port, %why, "TUN forwarder: refused by --host-loopback-ports");
        } else {
            debug!(%dest, port, %why, "TUN forwarder: refused by --host-loopback-ports");
        }
        true
    }

    /// Make room for one more flow: true when there is room.
    fn admit_flow(&mut self) -> bool {
        if self.flows.len() < self.config.max_flows {
            return true;
        }
        let now = millis_since(self.start);
        let spacing = ADMISSION_REAP_SPACING.as_millis() as u64;
        if self
            .admission_reaped_at
            .is_none_or(|at| now.saturating_sub(at) >= spacing)
        {
            self.admission_reaped_at = Some(now);
            self.reap_idle();
            if self.flows.len() < self.config.max_flows {
                return true;
            }
        }
        Counters::bump(&self.counters.dropped_flow_limit);
        if !self.flow_limit_logged {
            self.flow_limit_logged = true;
            warn!(
                max_flows = self.config.max_flows,
                "TUN forwarder flow table full; dropping packets that would open a new flow"
            );
        } else {
            debug!("TUN forwarder flow table full; dropped a new flow");
        }
        false
    }

    fn handle_udp(&mut self, ip: &IpPacket<'_>, packet: &[u8]) {
        let Some(udp) = parse_udp(ip.payload) else {
            Counters::bump(&self.counters.dropped_malformed);
            return;
        };
        let guest = SocketAddr::new(ip.src, udp.src_port);
        let dest = SocketAddr::new(ip.dst, udp.dst_port);
        let key = FlowKey::Udp { guest, dest };
        self.drop_if_ended(&key);
        if !self.flows.contains_key(&key) {
            if self.refused(ip.dst, Some(udp.dst_port)) {
                send_port_unreachable(&self.out_tx, &self.counters, packet);
                return;
            }
            if !self.admit_flow() {
                return;
            }
            match self.open_udp_flow(guest, dest) {
                Ok(flow) => {
                    self.flows.insert(key, flow);
                    Counters::bump(&self.counters.flows_opened);
                    self.counters
                        .flows_active
                        .store(self.flows.len() as u64, Ordering::Relaxed);
                }
                Err(error) => {
                    debug!(%dest, error = %error, "could not open a UDP flow");
                    Counters::bump(&self.counters.dropped_host_errors);
                    return;
                }
            }
        }
        let flow = self.flows.get_mut(&key).expect("the flow was just made");
        flow.last_used
            .store(millis_since(self.start), Ordering::Relaxed);
        flow.guest_sends = flow.guest_sends.saturating_add(1);
        flow.use_ttl(ip.dst, ip.ttl);
        let FlowSender::Udp { socket } = &flow.send else {
            return;
        };
        let quote = Quote::Udp { guest, dest };
        let fd = socket.as_raw_fd();
        match send_to_host(fd, udp.data, &quote, &self.out_tx, &self.counters) {
            Ok(()) => Counters::bump(&self.counters.udp_to_host),
            Err(error) => {
                debug!(%dest, error = %error, "a UDP send to the host failed");
                Counters::bump(&self.counters.dropped_host_errors);
            }
        }
    }

    fn open_udp_flow(&self, guest: SocketAddr, dest: SocketAddr) -> io::Result<Flow> {
        let host_dest = SocketAddr::new(self.host_destination(dest.ip()), dest.port());
        let bind: SocketAddr = match host_dest {
            SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
            SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
        };
        let std_socket = std::net::UdpSocket::bind(bind)?;
        std_socket.set_nonblocking(true)?;
        queue_icmp_errors(std_socket.as_raw_fd(), host_dest.ip())?;
        std_socket.connect(host_dest)?;
        let sender = std_socket.try_clone()?;
        let socket = Arc::new(tokio::net::UdpSocket::from_std(std_socket)?);
        let last_used = Arc::new(AtomicU64::new(millis_since(self.start)));
        let replied = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(udp_flow_receiver(
            socket.clone(),
            guest,
            dest,
            FlowActivity {
                last_used: last_used.clone(),
                replied: replied.clone(),
                start: self.start,
            },
            self.out_tx.clone(),
            self.counters.clone(),
        ));
        Ok(Flow {
            last_used,
            task,
            send: FlowSender::Udp { socket: sender },
            idle: self.config.udp_idle,
            stream_idle: self.config.udp_stream_idle,
            replied,
            guest_sends: 0,
            ttl: 0,
        })
    }

    fn handle_echo(&mut self, ip: &IpPacket<'_>) {
        let Some(echo) = parse_echo_request(ip) else {
            // An ICMP message other than an echo request, or a short one.
            Counters::bump(&self.counters.dropped_unsupported);
            return;
        };
        let key = FlowKey::Echo {
            guest: ip.src,
            dest: ip.dst,
            id: echo.id,
        };
        self.drop_if_ended(&key);
        if !self.flows.contains_key(&key) {
            if self.refused(ip.dst, None) || !self.admit_flow() {
                return;
            }
            match self.open_echo_flow(ip.src, ip.dst, echo.id) {
                Ok(flow) => {
                    self.flows.insert(key, flow);
                    Counters::bump(&self.counters.flows_opened);
                    self.counters
                        .flows_active
                        .store(self.flows.len() as u64, Ordering::Relaxed);
                }
                Err(error) => {
                    let refused =
                        matches!(error.raw_os_error(), Some(libc::EACCES) | Some(libc::EPERM));
                    if refused && !self.ping_refused_logged.swap(true, Ordering::Relaxed) {
                        warn!(
                            error = %error,
                            "this host refuses unprivileged ping sockets \
                             (net.ipv4.ping_group_range); the guest's echo requests are dropped"
                        );
                    } else {
                        debug!(error = %error, "could not open an echo flow");
                    }
                    Counters::bump(&self.counters.dropped_host_errors);
                    return;
                }
            }
        }
        let flow = self.flows.get_mut(&key).expect("the flow was just made");
        flow.last_used
            .store(millis_since(self.start), Ordering::Relaxed);
        flow.use_ttl(ip.dst, ip.ttl);
        let FlowSender::Echo { socket } = &flow.send else {
            return;
        };
        // The request goes out as the guest sent it; the kernel sets the identifier and the
        // checksum for the ping socket.
        let quote = Quote::Echo {
            guest: ip.src,
            dest: ip.dst,
            id: echo.id,
        };
        let fd = socket.get_ref().as_raw_fd();
        let sent = send_to_host(fd, ip.payload, &quote, &self.out_tx, &self.counters);
        if let Err(error) = sent {
            debug!(error = %error, "an echo request to the host failed");
            Counters::bump(&self.counters.dropped_host_errors);
        } else {
            Counters::bump(&self.counters.echo_requests);
        }
    }

    fn open_echo_flow(&self, guest: IpAddr, dest: IpAddr, guest_id: u16) -> io::Result<Flow> {
        let host_dest = self.host_destination(dest);
        // SAFETY: as in `TunIo::new`: the `AsyncFd` owns the socket and nothing replaces it.
        let socket = Arc::new(
            unsafe { AsyncFd::register(open_ping_socket(host_dest)?) }.map_err(io::Error::from)?,
        );
        let last_used = Arc::new(AtomicU64::new(millis_since(self.start)));
        let task = tokio::spawn(echo_flow_receiver(
            socket.clone(),
            guest,
            dest,
            host_dest,
            guest_id,
            last_used.clone(),
            self.start,
            self.out_tx.clone(),
            self.counters.clone(),
        ));
        Ok(Flow {
            last_used,
            task,
            send: FlowSender::Echo { socket },
            idle: self.config.icmp_idle,
            stream_idle: self.config.icmp_idle,
            replied: Arc::new(AtomicBool::new(false)),
            guest_sends: 0,
            ttl: 0,
        })
    }

    /// Drop the flow at `key` if its receiver has ended, so the guest datagram that found
    /// it opens a new one. A receiver keeps going after a host socket error, so this is a
    /// backstop: a flow whose replies have stopped must not keep accepting the guest's
    /// datagrams, refreshed by them, until it has been idle for a whole timeout.
    fn drop_if_ended(&mut self, key: &FlowKey) {
        if self
            .flows
            .get(key)
            .is_some_and(|flow| flow.task.is_finished())
        {
            self.flows.remove(key);
            Counters::bump(&self.counters.flows_reaped);
            self.counters
                .flows_active
                .store(self.flows.len() as u64, Ordering::Relaxed);
        }
    }

    fn reap_idle(&mut self) {
        let now = millis_since(self.start);
        let before = self.flows.len();
        self.flows.retain(|_, flow| {
            let idle_for = now.saturating_sub(flow.last_used.load(Ordering::Relaxed));
            let keep = !flow.task.is_finished() && idle_for < flow.idle_limit().as_millis() as u64;
            if !keep {
                flow.task.abort();
            }
            keep
        });
        let reaped = before - self.flows.len();
        if reaped > 0 {
            self.counters
                .flows_reaped
                .fetch_add(reaped as u64, Ordering::Relaxed);
        }
        self.counters
            .flows_active
            .store(self.flows.len() as u64, Ordering::Relaxed);
    }

    fn close_all(&mut self) {
        for (_, flow) in self.flows.drain() {
            flow.task.abort();
        }
        self.counters.flows_active.store(0, Ordering::Relaxed);
    }
}

/// What a flow's receiver records for the reaper: when the flow was last used, and whether
/// the host has replied.
struct FlowActivity {
    last_used: Arc<AtomicU64>,
    replied: Arc<AtomicBool>,
    start: Instant,
}

impl FlowActivity {
    fn reply(&self) {
        self.last_used
            .store(millis_since(self.start), Ordering::Relaxed);
        self.replied.store(true, Ordering::Relaxed);
    }
}

/// Carry a UDP flow's replies to the guest. The receive buffer is allocated once a datagram
/// is ready, so an idle flow holds none. A host socket error is the report of an ICMP error
/// for an earlier datagram, which the guest gets from the error queue; the flow goes on.
async fn udp_flow_receiver(
    socket: Arc<tokio::net::UdpSocket>,
    guest: SocketAddr,
    dest: SocketAddr,
    activity: FlowActivity,
    out_tx: mpsc::Sender<Vec<u8>>,
    counters: Arc<Counters>,
) {
    loop {
        // Wait with a zero-length peek, which returns once a datagram or an error is queued
        // and needs no buffer. It waits as `recv` does: a refusal raises only the socket's
        // error readiness, which `try_recv` answers with `WouldBlock` without reading it.
        let received = match socket.peek(&mut []).await {
            Ok(_) => {
                let mut buf = vec![0u8; RECV_BUFFER];
                socket.recv(&mut buf).await.map(|n| {
                    buf.truncate(n);
                    buf
                })
            }
            Err(error) => Err(error),
        };
        let packet = match received {
            Ok(buf) => {
                activity.reply();
                match build_udp_packet(dest, guest, &buf) {
                    Some(packet) => {
                        Counters::bump(&counters.udp_to_guest);
                        packet
                    }
                    None => {
                        Counters::bump(&counters.dropped_oversize);
                        continue;
                    }
                }
            }
            Err(error) => {
                let quote = Quote::Udp { guest, dest };
                if report_icmp_errors(socket.as_raw_fd(), &quote, &out_tx, &counters) == 0 {
                    debug!(%dest, error = %error, "a UDP flow's host socket reported an error");
                    Counters::bump(&counters.dropped_host_errors);
                }
                continue;
            }
        };
        if out_tx.send(packet).await.is_err() {
            return;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn echo_flow_receiver(
    socket: Arc<AsyncFd<OwnedFd>>,
    guest: IpAddr,
    dest: IpAddr,
    host_dest: IpAddr,
    guest_id: u16,
    last_used: Arc<AtomicU64>,
    start: Instant,
    out_tx: mpsc::Sender<Vec<u8>>,
    counters: Arc<Counters>,
) {
    loop {
        let mut buf = Vec::new();
        let read = loop {
            let mut guard = match socket.readable().await {
                Ok(guard) => guard,
                Err(_) => return,
            };
            // Allocated once the socket is readable, so an idle flow holds no buffer.
            buf.resize(RECV_BUFFER, 0);
            match guard.try_io(|fd| {
                nix::sys::socket::recvfrom::<nix::sys::socket::SockaddrStorage>(
                    fd.as_raw_fd(),
                    &mut buf,
                )
                .map_err(io::Error::from)
            }) {
                Ok(result) => break result,
                Err(_would_block) => continue,
            }
        };
        let (n, source) = match read {
            Ok(read) => read,
            Err(error) => {
                // The report of an ICMP error for an earlier request.
                let quote = Quote::Echo {
                    guest,
                    dest,
                    id: guest_id,
                };
                if report_icmp_errors(socket.as_raw_fd(), &quote, &out_tx, &counters) == 0 {
                    debug!(%dest, error = %error, "an echo flow's ping socket reported an error");
                    Counters::bump(&counters.dropped_host_errors);
                }
                continue;
            }
        };
        let from = source.and_then(|addr| {
            addr.as_sockaddr_in()
                .map(|a| IpAddr::V4(a.ip()))
                .or_else(|| addr.as_sockaddr_in6().map(|a| IpAddr::V6(a.ip())))
        });
        if from != Some(host_dest) {
            debug!(%dest, ?from, "dropped an echo reply from an address the flow did not ping");
            Counters::bump(&counters.dropped_stray_echo);
            continue;
        }
        last_used.store(millis_since(start), Ordering::Relaxed);
        let Some(packet) = build_echo_reply(dest, guest, guest_id, &buf[..n]) else {
            continue;
        };
        Counters::bump(&counters.echo_replies);
        if out_tx.send(packet).await.is_err() {
            return;
        }
    }
}

/// A connected unprivileged ping socket to `dest`.
fn open_ping_socket(dest: IpAddr) -> io::Result<OwnedFd> {
    let (domain, protocol) = match dest {
        IpAddr::V4(_) => (libc::AF_INET, libc::IPPROTO_ICMP),
        IpAddr::V6(_) => (libc::AF_INET6, libc::IPPROTO_ICMPV6),
    };
    // SAFETY: plain socket(2); the result is checked and owned below.
    let raw = unsafe {
        libc::socket(
            domain,
            libc::SOCK_DGRAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            protocol,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a descriptor this function just made.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    queue_icmp_errors(raw, dest)?;
    let addr = nix::sys::socket::SockaddrStorage::from(SocketAddr::new(dest, 0));
    nix::sys::socket::connect(fd.as_raw_fd(), &addr).map_err(io::Error::from)?;
    Ok(fd)
}

// ---------------------------------------------------------------------------------------
// Packets

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ParseError {
    Malformed,
    Unsupported,
}

#[derive(Debug)]
pub(super) struct IpPacket<'a> {
    src: IpAddr,
    dst: IpAddr,
    pub(super) protocol: u8,
    /// The TTL, or IPv6's hop limit.
    ttl: u8,
    /// The transport header and data, cut to the length the IP header gives.
    pub(super) payload: &'a [u8],
}

pub(super) fn parse_ip(packet: &[u8]) -> std::result::Result<IpPacket<'_>, ParseError> {
    let first = *packet.first().ok_or(ParseError::Malformed)?;
    match first >> 4 {
        4 => {
            if packet.len() < 20 {
                return Err(ParseError::Malformed);
            }
            let header_len = usize::from(first & 0x0f) * 4;
            let total_len = usize::from(u16::from_be_bytes([packet[2], packet[3]]));
            if header_len < 20 || total_len < header_len || total_len > packet.len() {
                return Err(ParseError::Malformed);
            }
            let fragment = u16::from_be_bytes([packet[6], packet[7]]);
            let more_fragments = fragment & 0x2000 != 0;
            let offset = fragment & 0x1fff;
            if more_fragments || offset != 0 {
                return Err(ParseError::Unsupported);
            }
            let src = Ipv4Addr::new(packet[12], packet[13], packet[14], packet[15]);
            let dst = Ipv4Addr::new(packet[16], packet[17], packet[18], packet[19]);
            Ok(IpPacket {
                src: IpAddr::V4(src),
                dst: IpAddr::V4(dst),
                protocol: packet[9],
                ttl: packet[8],
                payload: &packet[header_len..total_len],
            })
        }
        6 => {
            if packet.len() < 40 {
                return Err(ParseError::Malformed);
            }
            let payload_len = usize::from(u16::from_be_bytes([packet[4], packet[5]]));
            if 40 + payload_len > packet.len() {
                return Err(ParseError::Malformed);
            }
            let (protocol, payload) = skip_ipv6_options(packet[6], &packet[40..40 + payload_len])?;
            let mut src = [0u8; 16];
            src.copy_from_slice(&packet[8..24]);
            let mut dst = [0u8; 16];
            dst.copy_from_slice(&packet[24..40]);
            Ok(IpPacket {
                src: IpAddr::V6(Ipv6Addr::from(src)),
                dst: IpAddr::V6(Ipv6Addr::from(dst)),
                protocol,
                ttl: packet[7],
                payload,
            })
        }
        _ => Err(ParseError::Malformed),
    }
}

/// The transport protocol of an IPv6 packet and its segment: what follows the hop-by-hop,
/// routing and destination options headers, the first of which is of type `next`.
fn skip_ipv6_options(
    mut next: u8,
    mut data: &[u8],
) -> std::result::Result<(u8, &[u8]), ParseError> {
    const HOP_BY_HOP: u8 = 0;
    const ROUTING: u8 = 43;
    const DESTINATION: u8 = 60;
    loop {
        match next {
            PROTO_UDP | PROTO_TCP | PROTO_ICMPV6 => return Ok((next, data)),
            HOP_BY_HOP | ROUTING | DESTINATION => {
                let [following, length, ..] = *data else {
                    return Err(ParseError::Malformed);
                };
                // In units of 8 bytes, the first not counted.
                let length = (usize::from(length) + 1) * 8;
                data = data.get(length..).ok_or(ParseError::Malformed)?;
                next = following;
            }
            _ => return Err(ParseError::Unsupported),
        }
    }
}

#[derive(Debug)]
struct UdpDatagram<'a> {
    src_port: u16,
    dst_port: u16,
    data: &'a [u8],
}

fn parse_udp(segment: &[u8]) -> Option<UdpDatagram<'_>> {
    if segment.len() < 8 {
        return None;
    }
    let len = usize::from(u16::from_be_bytes([segment[4], segment[5]]));
    if len < 8 || len > segment.len() {
        return None;
    }
    Some(UdpDatagram {
        src_port: u16::from_be_bytes([segment[0], segment[1]]),
        dst_port: u16::from_be_bytes([segment[2], segment[3]]),
        data: &segment[8..len],
    })
}

#[derive(Debug)]
struct EchoRequest {
    id: u16,
}

fn parse_echo_request(ip: &IpPacket<'_>) -> Option<EchoRequest> {
    let message = ip.payload;
    if message.len() < 8 {
        return None;
    }
    let request = match ip.src {
        IpAddr::V4(_) => ICMP_ECHO_REQUEST,
        IpAddr::V6(_) => ICMPV6_ECHO_REQUEST,
    };
    (message[0] == request && message[1] == 0).then(|| EchoRequest {
        id: u16::from_be_bytes([message[4], message[5]]),
    })
}

/// The one's complement sum of `data` as 16-bit big-endian words, unfolded.
fn sum_words(data: &[u8], mut sum: u32) -> u32 {
    let (words, rest) = data.as_chunks::<2>();
    for word in words {
        sum += u32::from(u16::from_be_bytes(*word));
    }
    if let [last] = rest {
        sum += u32::from(*last) << 8;
    }
    sum
}

fn fold(mut sum: u32) -> u16 {
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// The Internet checksum of `data`.
fn checksum(data: &[u8]) -> u16 {
    fold(sum_words(data, 0))
}

/// The checksum of a transport segment with its pseudo-header.
pub(super) fn transport_checksum(src: IpAddr, dst: IpAddr, protocol: u8, segment: &[u8]) -> u16 {
    let mut sum = 0u32;
    match (src, dst) {
        (IpAddr::V4(s), IpAddr::V4(d)) => {
            sum = sum_words(&s.octets(), sum);
            sum = sum_words(&d.octets(), sum);
            sum += u32::from(protocol);
            sum += segment.len() as u32;
        }
        (IpAddr::V6(s), IpAddr::V6(d)) => {
            sum = sum_words(&s.octets(), sum);
            sum = sum_words(&d.octets(), sum);
            let len = segment.len() as u32;
            sum += len >> 16;
            sum += len & 0xffff;
            sum += u32::from(protocol);
        }
        _ => unreachable!("a packet's addresses share a family"),
    }
    fold(sum_words(segment, sum))
}

/// An IP packet from `src` to `dst` carrying `segment` (whose checksum, if any, is already
/// set). `None` when it would not fit an IP length field.
pub(super) fn build_ip(src: IpAddr, dst: IpAddr, protocol: u8, segment: &[u8]) -> Option<Vec<u8>> {
    match (src, dst) {
        (IpAddr::V4(s), IpAddr::V4(d)) => {
            let total = 20 + segment.len();
            let total16 = u16::try_from(total).ok()?;
            let mut packet = Vec::with_capacity(total);
            packet.extend_from_slice(&[0x45, 0]);
            packet.extend_from_slice(&total16.to_be_bytes());
            // Identification 0, don't fragment, TTL 64.
            packet.extend_from_slice(&[0, 0, 0x40, 0, 64, protocol, 0, 0]);
            packet.extend_from_slice(&s.octets());
            packet.extend_from_slice(&d.octets());
            let sum = checksum(&packet[..20]);
            packet[10..12].copy_from_slice(&sum.to_be_bytes());
            packet.extend_from_slice(segment);
            Some(packet)
        }
        (IpAddr::V6(s), IpAddr::V6(d)) => {
            let payload16 = u16::try_from(segment.len()).ok()?;
            let mut packet = Vec::with_capacity(40 + segment.len());
            packet.extend_from_slice(&[0x60, 0, 0, 0]);
            packet.extend_from_slice(&payload16.to_be_bytes());
            packet.extend_from_slice(&[protocol, 64]);
            packet.extend_from_slice(&s.octets());
            packet.extend_from_slice(&d.octets());
            packet.extend_from_slice(segment);
            Some(packet)
        }
        _ => None,
    }
}

/// A UDP datagram from `src` to `dst` as an IP packet.
fn build_udp_packet(src: SocketAddr, dst: SocketAddr, data: &[u8]) -> Option<Vec<u8>> {
    let len = u16::try_from(8 + data.len()).ok()?;
    let mut segment = Vec::with_capacity(8 + data.len());
    segment.extend_from_slice(&src.port().to_be_bytes());
    segment.extend_from_slice(&dst.port().to_be_bytes());
    segment.extend_from_slice(&len.to_be_bytes());
    segment.extend_from_slice(&[0, 0]);
    segment.extend_from_slice(data);
    let mut sum = transport_checksum(src.ip(), dst.ip(), PROTO_UDP, &segment);
    if sum == 0 {
        // Zero means "no checksum" in UDP; the computed value is sent as all ones.
        sum = 0xffff;
    }
    segment[6..8].copy_from_slice(&sum.to_be_bytes());
    build_ip(src.ip(), dst.ip(), PROTO_UDP, &segment)
}

/// The ICMP port unreachable a router or host would send for `offending`, an IP packet the
/// guest sent: from the packet's destination back to its source, quoting the packet.
fn build_port_unreachable(offending: &[u8]) -> Option<Vec<u8>> {
    let ip = parse_ip(offending).ok()?;
    let (kind, code) = match ip.src {
        IpAddr::V4(_) => (ICMP_DEST_UNREACH, ICMP_PORT_UNREACH),
        IpAddr::V6(_) => (ICMPV6_DEST_UNREACH, ICMPV6_PORT_UNREACH),
    };
    build_icmp_error(ip.dst, ip.src, (kind, code, 0), offending)
}

/// The ICMP error `(type, code, rest of header)` from `from` to `to`, quoting `offending`.
pub(super) fn build_icmp_error(
    from: IpAddr,
    to: IpAddr,
    (kind, code, rest): (u8, u8, u32),
    offending: &[u8],
) -> Option<Vec<u8>> {
    let (protocol, quote_max) = match to {
        IpAddr::V4(_) => (PROTO_ICMP, ICMPV4_QUOTE_MAX),
        IpAddr::V6(_) => (PROTO_ICMPV6, ICMPV6_QUOTE_MAX),
    };
    let quote = &offending[..offending.len().min(quote_max)];
    let mut message = Vec::with_capacity(8 + quote.len());
    message.extend_from_slice(&[kind, code, 0, 0]);
    message.extend_from_slice(&rest.to_be_bytes());
    message.extend_from_slice(quote);
    let sum = match to {
        IpAddr::V4(_) => checksum(&message),
        IpAddr::V6(_) => transport_checksum(from, to, PROTO_ICMPV6, &message),
    };
    message[2..4].copy_from_slice(&sum.to_be_bytes());
    build_ip(from, to, protocol, &message)
}

/// An echo reply from `src` to `dst` with the guest's identifier, from the reply the host's
/// ping socket received (an ICMP message without its IP header, the identifier the host's).
fn build_echo_reply(src: IpAddr, dst: IpAddr, guest_id: u16, received: &[u8]) -> Option<Vec<u8>> {
    if received.len() < 8 {
        return None;
    }
    let (reply, protocol) = match src {
        IpAddr::V4(_) => (ICMP_ECHO_REPLY, PROTO_ICMP),
        IpAddr::V6(_) => (ICMPV6_ECHO_REPLY, PROTO_ICMPV6),
    };
    if received[0] != reply {
        return None;
    }
    let mut message = received.to_vec();
    message[2..4].copy_from_slice(&[0, 0]);
    message[4..6].copy_from_slice(&guest_id.to_be_bytes());
    let sum = match src {
        IpAddr::V4(_) => checksum(&message),
        IpAddr::V6(_) => transport_checksum(src, dst, PROTO_ICMPV6, &message),
    };
    message[2..4].copy_from_slice(&sum.to_be_bytes());
    build_ip(src, dst, protocol, &message)
}

/// The reset RFC 9293 (3.10.7.1) has a closed port send for the TCP segment in `ip`. `None`
/// for a reset (never answered) or a malformed segment.
fn build_tcp_reset(ip: &IpPacket<'_>) -> Option<Vec<u8>> {
    let segment = ip.payload;
    if segment.len() < 20 {
        return None;
    }
    let data_offset = usize::from(segment[12] >> 4) * 4;
    if data_offset < 20 || data_offset > segment.len() {
        return None;
    }
    let flags = segment[13];
    if flags & TCP_RST != 0 {
        return None;
    }
    let src_port = u16::from_be_bytes([segment[0], segment[1]]);
    let dst_port = u16::from_be_bytes([segment[2], segment[3]]);
    let seq = u32::from_be_bytes([segment[4], segment[5], segment[6], segment[7]]);
    let ack = u32::from_be_bytes([segment[8], segment[9], segment[10], segment[11]]);
    let (reset_seq, reset_ack, reset_flags) = if flags & TCP_ACK != 0 {
        (ack, 0, TCP_RST)
    } else {
        let data_len = (segment.len() - data_offset) as u32;
        let syn = u32::from(flags & TCP_SYN != 0);
        let fin = u32::from(flags & TCP_FIN != 0);
        (0, seq.wrapping_add(data_len + syn + fin), TCP_RST | TCP_ACK)
    };
    let mut reset = Vec::with_capacity(20);
    reset.extend_from_slice(&dst_port.to_be_bytes());
    reset.extend_from_slice(&src_port.to_be_bytes());
    reset.extend_from_slice(&reset_seq.to_be_bytes());
    reset.extend_from_slice(&reset_ack.to_be_bytes());
    reset.extend_from_slice(&[5 << 4, reset_flags, 0, 0, 0, 0, 0, 0]);
    let sum = transport_checksum(ip.dst, ip.src, PROTO_TCP, &reset);
    reset[16..18].copy_from_slice(&sum.to_be_bytes());
    build_ip(ip.dst, ip.src, PROTO_TCP, &reset)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GUEST4: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 100);
    const GATEWAY4: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);

    fn guest6() -> Ipv6Addr {
        "fd00::100".parse().unwrap()
    }
    fn gateway6() -> Ipv6Addr {
        "fd00::2".parse().unwrap()
    }

    /// A packet source and sink made of two channels: the test is the guest.
    struct ChannelIo {
        from_guest: tokio::sync::Mutex<mpsc::Receiver<Vec<u8>>>,
        to_guest: mpsc::Sender<Vec<u8>>,
    }

    #[async_trait::async_trait]
    impl PacketIo for ChannelIo {
        async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
            let packet = self
                .from_guest
                .lock()
                .await
                .recv()
                .await
                .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "guest gone"))?;
            buf[..packet.len()].copy_from_slice(&packet);
            Ok(packet.len())
        }
        async fn send(&self, packet: &[u8]) -> io::Result<()> {
            self.to_guest
                .send(packet.to_vec())
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "guest gone"))
        }
    }

    struct Harness {
        to_forwarder: mpsc::Sender<Vec<u8>>,
        from_forwarder: mpsc::Receiver<Vec<u8>>,
        counters: Arc<Counters>,
        cancel: CancellationToken,
        task: JoinHandle<Result<()>>,
    }

    impl Harness {
        fn start(config: ForwarderConfig) -> Self {
            let (to_forwarder, from_guest) = mpsc::channel(64);
            let (to_guest, from_forwarder) = mpsc::channel(64);
            let forwarder = Forwarder::new(config);
            let counters = forwarder.counters();
            let cancel = CancellationToken::new();
            let io = ChannelIo {
                from_guest: tokio::sync::Mutex::new(from_guest),
                to_guest,
            };
            let task = tokio::spawn(forwarder.run_io(io, cancel.clone()));
            Self {
                to_forwarder,
                from_forwarder,
                counters,
                cancel,
                task,
            }
        }

        async fn send(&self, packet: Vec<u8>) {
            self.to_forwarder.send(packet).await.unwrap();
        }

        async fn next(&mut self) -> Vec<u8> {
            tokio::time::timeout(Duration::from_secs(5), self.from_forwarder.recv())
                .await
                .expect("the forwarder answered within 5 s")
                .expect("the forwarder is running")
        }

        async fn nothing_within(&mut self, wait: Duration) {
            if let Ok(Some(packet)) = tokio::time::timeout(wait, self.from_forwarder.recv()).await {
                panic!("expected no packet, got {packet:02x?}");
            }
        }

        async fn stop(self) {
            self.cancel.cancel();
            self.task.await.unwrap().unwrap();
        }
    }

    fn read(counter: &AtomicU64) -> u64 {
        counter.load(Ordering::Relaxed)
    }

    fn udp4(src_port: u16, dst: Ipv4Addr, dst_port: u16, data: &[u8]) -> Vec<u8> {
        build_udp_packet(
            SocketAddr::new(GUEST4.into(), src_port),
            SocketAddr::new(dst.into(), dst_port),
            data,
        )
        .unwrap()
    }

    fn udp6(src_port: u16, dst: Ipv6Addr, dst_port: u16, data: &[u8]) -> Vec<u8> {
        build_udp_packet(
            SocketAddr::new(guest6().into(), src_port),
            SocketAddr::new(dst.into(), dst_port),
            data,
        )
        .unwrap()
    }

    /// A UDP server that sends every datagram back, prefixed, until the test ends.
    async fn echo_server(addr: &str) -> (SocketAddr, JoinHandle<()>) {
        let socket = tokio::net::UdpSocket::bind(addr).await.unwrap();
        let local = socket.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            while let Ok((n, peer)) = socket.recv_from(&mut buf).await {
                let mut reply = b"echo:".to_vec();
                reply.extend_from_slice(&buf[..n]);
                let _ = socket.send_to(&reply, peer).await;
            }
        });
        (local, task)
    }

    fn assert_udp_checksum_valid(packet: &[u8]) {
        let ip = parse_ip(packet).unwrap();
        assert_eq!(
            transport_checksum(ip.src, ip.dst, PROTO_UDP, ip.payload),
            0,
            "UDP checksum of {packet:02x?}"
        );
    }

    #[test]
    fn tun_forward_ipv4_header_checksum_matches_a_published_vector() {
        // The worked example of RFC 791 headers often quoted with checksum b861
        // (192.168.0.1 -> 192.168.0.199, total length 0x73, UDP).
        let header: [u8; 20] = [
            0x45, 0x00, 0x00, 0x73, 0x00, 0x00, 0x40, 0x00, 0x40, 0x11, 0x00, 0x00, 0xc0, 0xa8,
            0x00, 0x01, 0xc0, 0xa8, 0x00, 0xc7,
        ];
        assert_eq!(checksum(&header), 0xb861);
    }

    #[test]
    fn tun_forward_udp_and_icmpv6_checksums_match_independent_vectors() {
        // Both values computed with a separate Python implementation of RFC 1071 over the
        // same pseudo-header and segment.
        let packet = build_udp_packet(
            SocketAddr::new(GATEWAY4.into(), 53),
            SocketAddr::new(GUEST4.into(), 40000),
            b"hello",
        )
        .unwrap();
        assert_eq!(&packet[20 + 6..20 + 8], &0x0727u16.to_be_bytes());

        let mut received = vec![ICMPV6_ECHO_REPLY, 0, 0, 0, 0xab, 0xcd, 0, 7];
        received.extend_from_slice(b"ping");
        let reply =
            build_echo_reply(gateway6().into(), guest6().into(), 0x1234, &received).unwrap();
        assert_eq!(&reply[40 + 2..40 + 4], &0x92a9u16.to_be_bytes());
    }

    #[test]
    fn tun_forward_udp_v4_packet_round_trips() {
        let packet = udp4(40000, Ipv4Addr::new(192, 0, 2, 53), 53, b"query");
        assert_eq!(checksum(&packet[..20]), 0, "IPv4 header checksum");
        let ip = parse_ip(&packet).unwrap();
        assert_eq!(ip.src, IpAddr::V4(GUEST4));
        assert_eq!(ip.dst, IpAddr::V4(Ipv4Addr::new(192, 0, 2, 53)));
        assert_eq!(ip.protocol, PROTO_UDP);
        let udp = parse_udp(ip.payload).unwrap();
        assert_eq!(
            (udp.src_port, udp.dst_port, udp.data),
            (40000, 53, &b"query"[..])
        );
        assert_udp_checksum_valid(&packet);
    }

    #[test]
    fn tun_forward_udp_v6_packet_round_trips() {
        let dst: Ipv6Addr = "2001:db8::53".parse().unwrap();
        let packet = udp6(40000, dst, 53, b"query");
        let ip = parse_ip(&packet).unwrap();
        assert_eq!(ip.src, IpAddr::V6(guest6()));
        assert_eq!(ip.dst, IpAddr::V6(dst));
        let udp = parse_udp(ip.payload).unwrap();
        assert_eq!(
            (udp.src_port, udp.dst_port, udp.data),
            (40000, 53, &b"query"[..])
        );
        assert_udp_checksum_valid(&packet);
    }

    #[tokio::test]
    async fn tun_forward_gateway_v4_reaches_host_loopback_and_replies_from_the_gateway() {
        let (server, _task) = echo_server("127.0.0.1:0").await;
        let mut h = Harness::start(ForwarderConfig::default());
        h.send(udp4(40000, GATEWAY4, server.port(), b"hi")).await;
        let reply = h.next().await;
        let ip = parse_ip(&reply).unwrap();
        assert_eq!(
            ip.src,
            IpAddr::V4(GATEWAY4),
            "the reply comes from the gateway"
        );
        assert_eq!(ip.dst, IpAddr::V4(GUEST4));
        let udp = parse_udp(ip.payload).unwrap();
        assert_eq!((udp.src_port, udp.dst_port), (server.port(), 40000));
        assert_eq!(udp.data, b"echo:hi");
        assert_udp_checksum_valid(&reply);
        assert_eq!(checksum(&reply[..20]), 0);
        assert_eq!(read(&h.counters.udp_to_host), 1);
        assert_eq!(read(&h.counters.udp_to_guest), 1);
        h.stop().await;
    }

    #[tokio::test]
    async fn tun_forward_gateway_v6_reaches_host_loopback_and_replies_from_the_gateway() {
        let (server, _task) = echo_server("[::1]:0").await;
        let mut h = Harness::start(ForwarderConfig::default());
        h.send(udp6(40001, gateway6(), server.port(), b"hi6")).await;
        let reply = h.next().await;
        let ip = parse_ip(&reply).unwrap();
        assert_eq!(ip.src, IpAddr::V6(gateway6()));
        assert_eq!(ip.dst, IpAddr::V6(guest6()));
        let udp = parse_udp(ip.payload).unwrap();
        assert_eq!((udp.src_port, udp.dst_port), (server.port(), 40001));
        assert_eq!(udp.data, b"echo:hi6");
        assert_udp_checksum_valid(&reply);
        h.stop().await;
    }

    #[tokio::test]
    async fn tun_forward_a_refused_datagram_gets_a_port_unreachable_quoting_it() {
        // An address no socket is bound to, which nothing else can take while the test
        // holds `_held`: the gateway stands for it here, as it stands for 127.0.0.1.
        let (_held, refused) = crate::test_ports::reserved_port();
        let mut h = Harness::start(ForwarderConfig {
            host_loopback_v4: *refused.ip(),
            ..Default::default()
        });
        let sent = udp4(40002, GATEWAY4, refused.port(), b"anyone?");
        h.send(sent.clone()).await;
        let error = h.next().await;
        let ip = parse_ip(&error).unwrap();
        assert_eq!(ip.protocol, PROTO_ICMP);
        assert_eq!((ip.src, ip.dst), (IpAddr::V4(GATEWAY4), IpAddr::V4(GUEST4)));
        assert_eq!(
            (ip.payload[0], ip.payload[1]),
            (ICMP_DEST_UNREACH, ICMP_PORT_UNREACH)
        );
        assert_eq!(checksum(ip.payload), 0, "ICMP checksum");
        assert_eq!(&ip.payload[8..], &sent[..], "the error quotes the datagram");
        h.stop().await;
    }

    /// An IPv6 datagram behind option headers reaches its server; one behind a fragment
    /// header, or cut short inside an option, does not.
    #[tokio::test]
    async fn tun_forward_steps_over_ipv6_option_headers() {
        let (server, _task) = echo_server("[::1]:0").await;
        let mut h = Harness::start(ForwarderConfig::default());
        let plain = udp6(40010, gateway6(), server.port(), b"opt");
        // Hop-by-hop (8 bytes), then destination options (16 bytes), each PadN.
        let mut options = vec![60, 0, 1, 4, 0, 0, 0, 0];
        options.extend_from_slice(&[PROTO_UDP, 1, 1, 12, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let with = |first: u8, headers: &[u8]| {
            let mut packet = plain[..40].to_vec();
            packet[6] = first;
            let length = (headers.len() + plain.len() - 40) as u16;
            packet[4..6].copy_from_slice(&length.to_be_bytes());
            packet.extend_from_slice(headers);
            packet.extend_from_slice(&plain[40..]);
            packet
        };
        h.send(with(44, &[PROTO_UDP, 0, 0, 0, 0, 0, 0, 1])).await;
        h.send(with(0, &[PROTO_UDP, 200, 0, 0, 0, 0, 0, 0])).await;
        h.send(with(0, &options)).await;
        let reply = h.next().await;
        assert_eq!(
            parse_udp(parse_ip(&reply).unwrap().payload).unwrap().data,
            b"echo:opt"
        );
        assert_eq!(read(&h.counters.udp_to_host), 1);
        assert_eq!(read(&h.counters.dropped_unsupported), 1);
        assert_eq!(read(&h.counters.dropped_malformed), 1);
        h.stop().await;
    }

    /// A datagram leaves the host with the TTL the guest gave it, and the next one with its own.
    #[tokio::test]
    async fn tun_forward_datagrams_keep_the_guests_ttl() {
        for v6 in [false, true] {
            let server = std::net::UdpSocket::bind(if v6 { "[::1]:0" } else { "127.0.0.1:0" });
            let server = server.unwrap();
            server
                .set_read_timeout(Some(Duration::from_secs(120)))
                .unwrap();
            let port = server.local_addr().unwrap().port();
            let on = nix::sys::socket::sockopt::Ipv4RecvTtl;
            let on6 = nix::sys::socket::sockopt::Ipv6RecvHopLimit;
            if v6 {
                nix::sys::socket::setsockopt(&server, on6, &true).unwrap();
            } else {
                nix::sys::socket::setsockopt(&server, on, &true).unwrap();
            }
            let h = Harness::start(ForwarderConfig::default());
            for ttl in [7u8, 9] {
                let packet = if v6 {
                    let mut packet = udp6(40011, gateway6(), port, b"ttl");
                    packet[7] = ttl;
                    packet
                } else {
                    let mut packet = udp4(40011, GATEWAY4, port, b"ttl");
                    packet[8] = ttl;
                    packet
                };
                h.send(packet).await;
                let raw = server.as_raw_fd();
                let received = tokio::task::spawn_blocking(move || {
                    use nix::sys::socket::{recvmsg, ControlMessageOwned, MsgFlags};
                    let mut data = [0u8; 16];
                    let mut iov = [io::IoSliceMut::new(&mut data)];
                    let mut control = nix::cmsg_space!(i32);
                    let message =
                        recvmsg::<()>(raw, &mut iov, Some(&mut control), MsgFlags::empty());
                    let message = message.expect("a datagram arrived");
                    let found = message.cmsgs().unwrap().find_map(|c| match c {
                        ControlMessageOwned::Ipv4Ttl(ttl) => Some(ttl),
                        ControlMessageOwned::Ipv6HopLimit(ttl) => Some(ttl),
                        _ => None,
                    });
                    found
                });
                assert_eq!(received.await.unwrap(), Some(i32::from(ttl)));
            }
            h.stop().await;
        }
    }

    /// Every refused datagram of a burst is answered, each error quoting its own datagram, in
    /// both families: the report of one never costs the next its send.
    #[tokio::test]
    async fn tun_forward_every_refused_datagram_is_answered_with_its_own_quote() {
        let (_held, refused) = crate::test_ports::reserved_port();
        let mut h = Harness::start(ForwarderConfig {
            host_loopback_v4: *refused.ip(),
            ..Default::default()
        });
        let sent: Vec<_> = (0..5u8)
            .map(|i| udp4(40012, GATEWAY4, refused.port(), &[b'a' + i; 9]))
            .collect();
        for packet in &sent {
            h.send(packet.clone()).await;
        }
        for packet in &sent {
            let error = h.next().await;
            let ip = parse_ip(&error).unwrap();
            assert_eq!((ip.src, ip.protocol), (GATEWAY4.into(), PROTO_ICMP));
            assert_eq!(&ip.payload[8..], &packet[..]);
        }
        assert_eq!(read(&h.counters.udp_to_host), 5);
        h.stop().await;

        let mut h = Harness::start(ForwarderConfig::default());
        let (_held, port) = crate::test_ports::reserved_ipv6_loopback_port();
        let packet = udp6(40013, gateway6(), port, b"six");
        h.send(packet.clone()).await;
        let error = h.next().await;
        let ip = parse_ip(&error).unwrap();
        assert_eq!((ip.src, ip.protocol), (gateway6().into(), PROTO_ICMPV6));
        assert_eq!(
            (ip.payload[0], ip.payload[1]),
            (ICMPV6_DEST_UNREACH, ICMPV6_PORT_UNREACH)
        );
        assert_eq!(&ip.payload[8..], &packet[..]);
        h.stop().await;
    }

    /// A ping sent after an earlier one was refused, before anyone read the refusal, goes out
    /// and the guest gets the refusal. A UDP socket stands in for the ping socket, whose error
    /// queue and send work the same way.
    #[tokio::test]
    async fn tun_forward_a_ping_after_a_refused_one_is_sent() {
        let (_held, refused) = crate::test_ports::reserved_port();
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let fd = socket.as_raw_fd();
        queue_icmp_errors(fd, (*refused.ip()).into()).unwrap();
        socket.connect(refused).unwrap();
        let (out_tx, mut out_rx) = mpsc::channel(8);
        let counters = Counters::default();
        let quote = Quote::Echo {
            guest: GUEST4.into(),
            dest: GATEWAY4.into(),
            id: 0x1234,
        };
        let ping = |sequence| [ICMP_ECHO_REQUEST, 0, 0, 0, 0xab, 0xcd, 0, sequence];
        // Loopback answers within the send, so the refusal is queued when it returns.
        send_to_host(fd, &ping(1), &quote, &out_tx, &counters).unwrap();
        assert!(out_rx.try_recv().is_err());
        send_to_host(fd, &ping(2), &quote, &out_tx, &counters).unwrap();
        let error = out_rx.try_recv().expect("the first ping's refusal");
        let ip = parse_ip(&error).unwrap();
        let quoted = parse_ip(&ip.payload[8..]).unwrap();
        assert_eq!(quoted.payload[4..8], [0x12, 0x34, 0, 1]);
        // The second was sent: it is refused in its turn.
        assert_eq!(report_icmp_errors(fd, &quote, &out_tx, &counters), 1);
    }

    /// What the guest is told of an error from the path: the router that sent it, its type and
    /// code, the MTU it gave, and the guest's own packet.
    #[test]
    fn tun_forward_errors_from_the_path_name_their_sender_and_its_mtu() {
        let router: IpAddr = "198.51.100.1".parse().unwrap();
        let router6: IpAddr = "2001:db8:1::1".parse().unwrap();
        let udp = Quote::Udp {
            guest: "10.0.2.100:4000".parse().unwrap(),
            dest: "192.0.2.9:33434".parse().unwrap(),
        };
        let udp6 = Quote::Udp {
            guest: "[fd00::100]:4000".parse().unwrap(),
            dest: "[2001:db8::9]:33434".parse().unwrap(),
        };
        let ping = Quote::Echo {
            guest: GUEST4.into(),
            dest: "192.0.2.9".parse().unwrap(),
            id: 0x1234,
        };
        let request = [ICMP_ECHO_REQUEST, 0, 0, 0, 0xab, 0xcd, 0, 3, b'x'];
        for (quote, from, kind, code, info, rest, quoted) in [
            (udp, router, 11, 0, 0, 0, &b"probe"[..]),
            (udp, router, 3, 4, 1400, 1400, &b"probe"[..]),
            (udp6, router6, 2, 0, 1280, 1280, &b"probe"[..]),
            (ping, router, 11, 0, 0, 0, &request[..]),
        ] {
            let error = IcmpError {
                kind,
                code,
                info,
                from: Some(from),
                quoted: quoted.to_vec(),
            };
            let packet = build_reported_error(&quote, &error).unwrap();
            let ip = parse_ip(&packet).unwrap();
            let (guest, dest) = quote.addresses();
            assert_eq!((ip.src, ip.dst), (from, guest));
            assert_eq!((ip.payload[0], ip.payload[1]), (kind, code));
            assert_eq!(ip.payload[4..8], u32::to_be_bytes(rest));
            let sum = match guest {
                IpAddr::V4(_) => checksum(ip.payload),
                IpAddr::V6(_) => transport_checksum(from, guest, PROTO_ICMPV6, ip.payload),
            };
            assert_eq!(sum, 0);
            let original = parse_ip(&ip.payload[8..]).unwrap();
            assert_eq!((original.src, original.dst), (guest, dest));
            if let Quote::Echo { id, .. } = quote {
                assert_eq!(original.payload[4..6], id.to_be_bytes());
            } else {
                assert_eq!(parse_udp(original.payload).unwrap().data, quoted);
            }
        }
        // Host loopback is the gateway to the guest.
        let refused = IcmpError {
            kind: 3,
            code: 3,
            info: 0,
            from: Some(Ipv4Addr::LOCALHOST.into()),
            quoted: b"probe".to_vec(),
        };
        let packet = build_reported_error(&udp, &refused).unwrap();
        assert_eq!(parse_ip(&packet).unwrap().src, udp.addresses().1);
    }

    /// With --host-loopback-ports, a datagram reaches a listed port through the gateway. An
    /// unlisted port, and a listed one by a loopback address, are answered as closed ports and
    /// open no flow. The namespace never routes a loopback destination to the TUN, so those
    /// two packets are what a guest could send only if it did.
    #[tokio::test]
    async fn tun_forward_a_limited_guest_reaches_only_the_listed_ports() {
        let (server4, _task4) = echo_server("127.0.0.1:0").await;
        let (server6, _task6) = echo_server("[::1]:0").await;
        // 127.0.0.1 and ::1 can each have a socket on one port number.
        let (unlisted, _other) = loop {
            let (unlisted, task) = echo_server("127.0.0.1:0").await;
            if unlisted.port() != server6.port() {
                break (unlisted, task);
            }
        };
        let listed = format!("{},{}", server4.port(), server6.port());
        let mut h = Harness::start(ForwarderConfig {
            host_loopback_ports: Some(listed.parse().unwrap()),
            ..Default::default()
        });
        for refused in [
            udp4(40000, GATEWAY4, unlisted.port(), b"no"),
            udp4(40000, Ipv4Addr::LOCALHOST, server4.port(), b"no"),
            udp6(40000, Ipv6Addr::LOCALHOST, server6.port(), b"no"),
        ] {
            h.send(refused.clone()).await;
            let error = h.next().await;
            let ip = parse_ip(&error).unwrap();
            assert!(matches!(ip.protocol, PROTO_ICMP | PROTO_ICMPV6));
            assert_eq!(&ip.payload[8..], &refused[..]);
        }
        assert_eq!(read(&h.counters.flows_opened), 0);
        assert_eq!(read(&h.counters.refused_by_limit), 3);
        let mut echo = vec![ICMP_ECHO_REQUEST, 0, 0, 0, 0x12, 0x34, 0, 7];
        let sum = checksum(&echo);
        echo[2..4].copy_from_slice(&sum.to_be_bytes());
        let ping = build_ip(GUEST4.into(), GATEWAY4.into(), PROTO_ICMP, &echo).unwrap();
        h.send(ping).await;
        for listed in [
            udp4(40000, GATEWAY4, server4.port(), b"yes"),
            udp6(40000, gateway6(), server6.port(), b"yes"),
        ] {
            h.send(listed).await;
            let reply = h.next().await;
            let ip = parse_ip(&reply).unwrap();
            assert_eq!(parse_udp(ip.payload).unwrap().data, b"echo:yes");
        }
        assert_eq!(read(&h.counters.refused_by_limit), 4, "the ping is refused");
        h.stop().await;
    }

    async fn echo_round_trip(dst: IpAddr) -> Option<Vec<u8>> {
        // Ping sockets are a host policy (net.ipv4.ping_group_range); a host that refuses
        // them cannot run this test, and says so.
        if let Err(error) = open_ping_socket(match dst {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        }) {
            eprintln!("SKIPPED: this host refuses unprivileged ping sockets: {error}");
            return None;
        }
        let mut h = Harness::start(ForwarderConfig::default());
        let (src, kind) = match dst {
            IpAddr::V4(_) => (IpAddr::V4(GUEST4), ICMP_ECHO_REQUEST),
            IpAddr::V6(_) => (IpAddr::V6(guest6()), ICMPV6_ECHO_REQUEST),
        };
        let mut message = vec![kind, 0, 0, 0, 0x12, 0x34, 0x00, 0x07];
        message.extend_from_slice(b"payload");
        let sum = match dst {
            IpAddr::V4(_) => checksum(&message),
            IpAddr::V6(_) => transport_checksum(src, dst, PROTO_ICMPV6, &message),
        };
        message[2..4].copy_from_slice(&sum.to_be_bytes());
        let protocol = if dst.is_ipv4() {
            PROTO_ICMP
        } else {
            PROTO_ICMPV6
        };
        h.send(build_ip(src, dst, protocol, &message).unwrap())
            .await;
        let reply = h.next().await;
        assert_eq!(read(&h.counters.echo_replies), 1);
        h.stop().await;
        Some(reply)
    }

    /// A ping socket takes any echo reply that carries its identifier, from any host (Linux
    /// matches the identifier, not the connected address), so an echo flow forwards only the
    /// replies whose source is the address it pinged. A UDP socket stands in for the ping
    /// socket: the receiver reads the ICMP message and its source the same way from both.
    #[tokio::test]
    async fn tun_forward_an_echo_reply_from_another_host_is_dropped() {
        let receiving = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        receiving.set_nonblocking(true).unwrap();
        let at = receiving.local_addr().unwrap();
        // SAFETY: as in `TunIo::new`: the `AsyncFd` owns the socket and nothing replaces it.
        let socket = Arc::new(
            unsafe { AsyncFd::register(OwnedFd::from(receiving)) }
                .map_err(io::Error::from)
                .unwrap(),
        );
        let (out_tx, mut out_rx) = mpsc::channel(8);
        let counters = Arc::new(Counters::default());
        let start = Instant::now();
        let _task = tokio::spawn(echo_flow_receiver(
            socket,
            GUEST4.into(),
            GATEWAY4.into(),
            Ipv4Addr::LOCALHOST.into(),
            7,
            Arc::new(AtomicU64::new(0)),
            start,
            out_tx,
            counters.clone(),
        ));
        // An echo reply: type 0, code 0, checksum, identifier, sequence 1, data.
        let reply = [0u8, 0, 0, 0, 0x12, 0x34, 0, 1, b'p', b'i', b'n', b'g'];
        let stray = std::net::UdpSocket::bind("127.0.0.3:0").unwrap();
        stray.send_to(&reply, at).unwrap();
        let pinged = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        pinged.send_to(&reply, at).unwrap();

        let first = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
            .await
            .expect("the reply from the pinged address within 5 s")
            .unwrap();
        let ip = parse_ip(&first).unwrap();
        assert_eq!(ip.src, IpAddr::from(GATEWAY4));
        assert_eq!(read(&counters.dropped_stray_echo), 1);
        assert_eq!(read(&counters.echo_replies), 1);
    }

    #[tokio::test]
    async fn tun_forward_echo_v4_reply_carries_the_guests_identifier() {
        let Some(reply) = echo_round_trip(IpAddr::V4(GATEWAY4)).await else {
            return;
        };
        let ip = parse_ip(&reply).unwrap();
        assert_eq!((ip.src, ip.dst), (IpAddr::V4(GATEWAY4), IpAddr::V4(GUEST4)));
        assert_eq!(ip.payload[0], ICMP_ECHO_REPLY);
        assert_eq!(&ip.payload[4..6], &[0x12, 0x34], "the guest's identifier");
        assert_eq!(
            &ip.payload[6..8],
            &[0x00, 0x07],
            "the guest's sequence number"
        );
        assert_eq!(&ip.payload[8..], b"payload");
        assert_eq!(checksum(ip.payload), 0, "ICMP checksum");
    }

    #[tokio::test]
    async fn tun_forward_echo_v6_reply_carries_the_guests_identifier() {
        let Some(reply) = echo_round_trip(IpAddr::V6(gateway6())).await else {
            return;
        };
        let ip = parse_ip(&reply).unwrap();
        assert_eq!(
            (ip.src, ip.dst),
            (IpAddr::V6(gateway6()), IpAddr::V6(guest6()))
        );
        assert_eq!(ip.payload[0], ICMPV6_ECHO_REPLY);
        assert_eq!(&ip.payload[4..6], &[0x12, 0x34]);
        assert_eq!(&ip.payload[6..8], &[0x00, 0x07]);
        assert_eq!(
            transport_checksum(ip.src, ip.dst, PROTO_ICMPV6, ip.payload),
            0,
            "ICMPv6 checksum"
        );
    }

    fn tcp_segment(
        src: IpAddr,
        dst: IpAddr,
        flags: u8,
        seq: u32,
        ack: u32,
        data: &[u8],
    ) -> Vec<u8> {
        let mut segment = Vec::new();
        segment.extend_from_slice(&40000u16.to_be_bytes());
        segment.extend_from_slice(&443u16.to_be_bytes());
        segment.extend_from_slice(&seq.to_be_bytes());
        segment.extend_from_slice(&ack.to_be_bytes());
        segment.extend_from_slice(&[5 << 4, flags, 0xff, 0xff, 0, 0, 0, 0]);
        segment.extend_from_slice(data);
        let sum = transport_checksum(src, dst, PROTO_TCP, &segment);
        segment[16..18].copy_from_slice(&sum.to_be_bytes());
        build_ip(src, dst, PROTO_TCP, &segment).unwrap()
    }

    fn reset_fields(packet: &[u8]) -> (IpAddr, IpAddr, u16, u16, u32, u32, u8) {
        let ip = parse_ip(packet).unwrap();
        assert_eq!(ip.protocol, PROTO_TCP);
        assert_eq!(
            transport_checksum(ip.src, ip.dst, PROTO_TCP, ip.payload),
            0,
            "TCP checksum"
        );
        let s = ip.payload;
        (
            ip.src,
            ip.dst,
            u16::from_be_bytes([s[0], s[1]]),
            u16::from_be_bytes([s[2], s[3]]),
            u32::from_be_bytes([s[4], s[5], s[6], s[7]]),
            u32::from_be_bytes([s[8], s[9], s[10], s[11]]),
            s[13],
        )
    }

    #[tokio::test]
    async fn tun_forward_a_tcp_syn_gets_a_reset_acknowledging_it() {
        let dst = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
        let mut h = Harness::start(ForwarderConfig::default());
        h.send(tcp_segment(GUEST4.into(), dst, TCP_SYN, 1000, 0, b""))
            .await;
        let (src, to, sport, dport, seq, ack, flags) = reset_fields(&h.next().await);
        assert_eq!((src, to), (dst, IpAddr::V4(GUEST4)));
        assert_eq!((sport, dport), (443, 40000));
        assert_eq!((seq, ack, flags), (0, 1001, TCP_RST | TCP_ACK));
        assert_eq!(read(&h.counters.tcp_resets), 1);
        h.stop().await;
    }

    /// A stop is not held by a reply write that waits: here the 65th reset waits on a reply
    /// queue of 64 that nothing reads.
    #[tokio::test]
    async fn tun_forward_stops_while_a_reply_write_waits() {
        let dst = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
        let h = Harness::start(ForwarderConfig::default());
        for seq in 0..65 {
            h.send(tcp_segment(GUEST4.into(), dst, TCP_SYN, 1000 + seq, 0, b""))
                .await;
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while read(&h.counters.tcp_resets) < 65 {
            assert!(
                Instant::now() < deadline,
                "the forwarder read the 65 segments"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        h.cancel.cancel();
        tokio::time::timeout(Duration::from_secs(2), h.task)
            .await
            .expect("the forwarder stopped within 2 s of the cancel")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn tun_forward_a_tcp_ack_gets_a_reset_at_its_acknowledgment_number() {
        let dst: IpAddr = "2001:db8::1".parse().unwrap();
        let mut h = Harness::start(ForwarderConfig::default());
        h.send(tcp_segment(
            guest6().into(),
            dst,
            TCP_ACK,
            77,
            5555,
            b"0123456789",
        ))
        .await;
        let (src, to, _, _, seq, _, flags) = reset_fields(&h.next().await);
        assert_eq!((src, to), (dst, IpAddr::V6(guest6())));
        assert_eq!((seq, flags), (5555, TCP_RST));
        // A reset is never answered.
        h.send(tcp_segment(guest6().into(), dst, TCP_RST, 5555, 0, b""))
            .await;
        h.nothing_within(Duration::from_millis(200)).await;
        h.stop().await;
    }

    #[tokio::test]
    async fn tun_forward_flows_past_the_limit_are_dropped_and_counted() {
        let (a, _ta) = echo_server("127.0.0.1:0").await;
        let (b, _tb) = echo_server("127.0.0.1:0").await;
        let (c, _tc) = echo_server("127.0.0.1:0").await;
        let mut h = Harness::start(ForwarderConfig {
            max_flows: 2,
            ..Default::default()
        });
        for server in [a, b] {
            h.send(udp4(40010, GATEWAY4, server.port(), b"x")).await;
            h.next().await;
        }
        h.send(udp4(40010, GATEWAY4, c.port(), b"x")).await;
        h.nothing_within(Duration::from_millis(300)).await;
        assert_eq!(read(&h.counters.dropped_flow_limit), 1);
        assert_eq!(read(&h.counters.flows_active), 2);
        h.stop().await;
    }

    #[tokio::test]
    async fn tun_forward_idle_flows_are_reaped_and_free_their_slot() {
        let (a, _ta) = echo_server("127.0.0.1:0").await;
        let (b, _tb) = echo_server("127.0.0.1:0").await;
        let mut h = Harness::start(ForwarderConfig {
            max_flows: 1,
            udp_idle: Duration::from_millis(200),
            reap_interval: Duration::from_millis(50),
            ..Default::default()
        });
        h.send(udp4(40020, GATEWAY4, a.port(), b"x")).await;
        h.next().await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(read(&h.counters.flows_reaped), 1);
        assert_eq!(read(&h.counters.flows_active), 0);
        // The slot is free again.
        h.send(udp4(40020, GATEWAY4, b.port(), b"y")).await;
        let reply = h.next().await;
        assert_eq!(
            parse_udp(parse_ip(&reply).unwrap().payload).unwrap().data,
            b"echo:y"
        );
        h.stop().await;
    }

    /// A flow whose receiver has ended is replaced by the guest's next datagram, which gets
    /// its reply through the new flow. Kept, the flow would take the guest's datagrams with
    /// nothing to carry the replies back, and each datagram would refresh it, so it would
    /// never go idle.
    #[tokio::test]
    async fn tun_forward_a_flow_whose_receiver_ended_is_replaced_by_the_next_datagram() {
        let (server, _ts) = echo_server("127.0.0.1:0").await;
        let (out_tx, mut out_rx) = mpsc::channel(8);
        let mut state = State {
            config: ForwarderConfig::default(),
            counters: Arc::new(Counters::default()),
            out_tx,
            flows: HashMap::new(),
            start: Instant::now(),
            ping_refused_logged: Arc::new(AtomicBool::new(false)),
            flow_limit_logged: false,
            foreign_logged: 0,
            refused_logged: 0,
            admission_reaped_at: None,
        };
        let reply_data = |packet: Vec<u8>| {
            parse_udp(parse_ip(&packet).unwrap().payload)
                .unwrap()
                .data
                .to_vec()
        };

        assert!(state
            .handle_guest_packet(&udp4(40030, GATEWAY4, server.port(), b"a"))
            .await
            .is_none());
        let reply = tokio::time::timeout(Duration::from_secs(5), out_rx.recv()).await;
        assert_eq!(reply_data(reply.unwrap().unwrap()), b"echo:a");

        let key = FlowKey::Udp {
            guest: SocketAddr::new(GUEST4.into(), 40030),
            dest: SocketAddr::new(GATEWAY4.into(), server.port()),
        };
        let flow = state.flows.get(&key).expect("the flow is open");
        flow.task.abort();
        while !flow.task.is_finished() {
            tokio::task::yield_now().await;
        }

        state
            .handle_guest_packet(&udp4(40030, GATEWAY4, server.port(), b"b"))
            .await;
        let reply = tokio::time::timeout(Duration::from_secs(5), out_rx.recv()).await;
        assert_eq!(
            reply_data(
                reply
                    .expect("a reply through a new flow within 5 s")
                    .unwrap()
            ),
            b"echo:b"
        );
        assert_eq!(read(&state.counters.flows_opened), 2);
    }

    /// A full flow table scans for idle flows at most once per `ADMISSION_REAP_SPACING` to
    /// admit a new flow, not once per rejected packet; a slot freed in between is taken at
    /// the next scan.
    #[tokio::test]
    async fn tun_forward_a_full_table_scans_for_room_at_most_once_a_second() {
        let (server, _ts) = echo_server("127.0.0.1:0").await;
        let (out_tx, _out_rx) = mpsc::channel(8);
        let mut state = State {
            config: ForwarderConfig {
                max_flows: 1,
                ..Default::default()
            },
            counters: Arc::new(Counters::default()),
            out_tx,
            flows: HashMap::new(),
            start: Instant::now(),
            ping_refused_logged: Arc::new(AtomicBool::new(false)),
            flow_limit_logged: false,
            foreign_logged: 0,
            refused_logged: 0,
            admission_reaped_at: None,
        };
        let send = |port| udp4(port, GATEWAY4, server.port(), b"x");
        state.handle_guest_packet(&send(40040)).await;
        assert_eq!(read(&state.counters.flows_opened), 1);
        state.handle_guest_packet(&send(40041)).await;
        assert_eq!(read(&state.counters.dropped_flow_limit), 1);

        // The open flow ends, so the next scan frees its slot.
        let flow = state.flows.values().next().expect("one flow is open");
        flow.task.abort();
        while !flow.task.is_finished() {
            tokio::task::yield_now().await;
        }
        state.handle_guest_packet(&send(40042)).await;
        assert_eq!(
            (
                read(&state.counters.flows_opened),
                read(&state.counters.dropped_flow_limit)
            ),
            (1, 2),
            "a packet within a second of the last scan is dropped without another scan"
        );

        tokio::time::sleep(ADMISSION_REAP_SPACING + Duration::from_millis(100)).await;
        state.handle_guest_packet(&send(40043)).await;
        assert_eq!(read(&state.counters.flows_opened), 2);
    }

    /// A UDP flow of one exchange (a DNS query) is closed after `udp_idle`; one that has
    /// become a stream (a reply, then a second guest datagram) is kept until
    /// `udp_stream_idle`.
    #[tokio::test]
    async fn tun_forward_a_one_exchange_flow_closes_sooner_than_a_stream() {
        let (server, _ts) = echo_server("127.0.0.1:0").await;
        let mut h = Harness::start(ForwarderConfig {
            udp_idle: Duration::from_millis(300),
            udp_stream_idle: Duration::from_secs(30),
            reap_interval: Duration::from_millis(50),
            ..Default::default()
        });
        // A stream: request, reply, request, reply.
        for data in [&b"s1"[..], b"s2"] {
            h.send(udp4(40040, GATEWAY4, server.port(), data)).await;
            h.next().await;
        }
        // One exchange.
        h.send(udp4(40041, GATEWAY4, server.port(), b"q")).await;
        h.next().await;
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert_eq!(
            read(&h.counters.flows_reaped),
            1,
            "only the one-exchange flow closed"
        );
        assert_eq!(read(&h.counters.flows_active), 1);
        h.stop().await;
    }

    #[tokio::test]
    async fn tun_forward_packets_not_from_the_guest_or_not_carried_are_dropped() {
        let mut h = Harness::start(ForwarderConfig::default());
        // From another address.
        let foreign = build_udp_packet(
            "10.0.2.99:1000".parse().unwrap(),
            "192.0.2.1:53".parse().unwrap(),
            b"x",
        )
        .unwrap();
        h.send(foreign).await;
        // An IPv4 fragment.
        let mut fragment = udp4(1000, Ipv4Addr::new(192, 0, 2, 1), 53, b"x");
        fragment[6] |= 0x20;
        h.send(fragment).await;
        // An IPv6 fragment.
        let mut fragment = udp6(1000, "2001:db8::1".parse().unwrap(), 53, b"x");
        fragment[6] = 44;
        h.send(fragment).await;
        h.nothing_within(Duration::from_millis(200)).await;
        assert_eq!(read(&h.counters.dropped_foreign_source), 1);
        assert_eq!(read(&h.counters.dropped_unsupported), 2);
        h.stop().await;
    }

    #[tokio::test]
    async fn tun_forward_malformed_packets_do_not_stop_the_forwarder() {
        let (server, _task) = echo_server("127.0.0.1:0").await;
        let mut h = Harness::start(ForwarderConfig::default());
        let good = udp4(40030, GATEWAY4, server.port(), b"ok");
        let mut cases: Vec<Vec<u8>> = vec![
            vec![],
            vec![0x45],
            vec![0x4f; 20],
            good[..good.len() - 1].to_vec(),
            vec![0x60; 39],
        ];
        // A UDP length below its header, and one past the packet.
        let mut short = good.clone();
        short[24..26].copy_from_slice(&4u16.to_be_bytes());
        cases.push(short);
        let mut long = good.clone();
        long[24..26].copy_from_slice(&999u16.to_be_bytes());
        cases.push(long);
        // An IPv6 payload length past the packet.
        let mut v6 = udp6(1, "2001:db8::1".parse().unwrap(), 2, b"x");
        v6[4..6].copy_from_slice(&0xffffu16.to_be_bytes());
        cases.push(v6);
        // A TCP data offset past the segment.
        let mut tcp = tcp_segment(
            GUEST4.into(),
            Ipv4Addr::new(192, 0, 2, 1).into(),
            TCP_SYN,
            1,
            0,
            b"",
        );
        tcp[20 + 12] = 15 << 4;
        cases.push(tcp);
        // Deterministic noise, every first byte a v4 or v6 version nibble.
        let mut state = 0x2545_f491_4f6c_dd1du64;
        for i in 0..2000 {
            let len = (i * 7) % 120;
            let mut packet = Vec::with_capacity(len);
            for _ in 0..len {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                packet.push(state as u8);
            }
            if let Some(first) = packet.first_mut() {
                *first = if i % 2 == 0 { 0x45 } else { 0x60 };
            }
            cases.push(packet);
        }
        for case in cases {
            h.send(case).await;
        }
        h.send(good).await;
        // Noise can open flows to random addresses or get resets; drain to the echo reply.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline, "no echo reply after the noise");
            let packet = h.next().await;
            let ip = parse_ip(&packet).unwrap();
            if ip.protocol == PROTO_UDP {
                if let Some(udp) = parse_udp(ip.payload) {
                    if udp.data == b"echo:ok" {
                        break;
                    }
                }
            }
        }
        assert!(read(&h.counters.dropped_malformed) >= 8);
        h.stop().await;
    }
}
