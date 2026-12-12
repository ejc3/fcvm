//! Published UDP ports of a rootless VM on the TUN stack (`--rootless-stack tun`).
//!
//! Under pasta, pasta forwards a published UDP port itself (`-u`). The TUN stack has no
//! pasta, so fcvm forwards it: it binds the mapping's host address, and gives each client
//! address its own socket in the VM's namespace, made by the namespace holder and connected
//! to the guest's port. A client's datagram leaves through its socket; the guest's replies
//! come back to that socket and go to the client from the host socket, so the client sees
//! them come from the address it sent to. A socket bound to a wildcard address learns that
//! address for each datagram from the kernel (`IP_PKTINFO`, `IPV6_RECVPKTINFO`), sends the
//! replies from it, and keeps a client's flows to two of the host's addresses apart.
//!
//! A flow ends when it has carried nothing either way for [`FLOW_IDLE`]. A port holds at
//! most [`MAX_FLOWS`] flows, counting those being opened and those still closing; a
//! datagram from a new client while the table is full takes the place of the flow idle
//! longest, when that one has been idle [`EVICTABLE_IDLE`], and is dropped otherwise, as
//! conntrack drops a new flow it has no room for. A new client's flow is opened in a task
//! of its own, and its first datagrams wait for it ([`PENDING_DATAGRAMS`] at most), so a
//! round trip to the namespace holder never holds up the other clients. A send or receive error on
//! a flow's socket (an ICMP port unreachable from the guest reads as `ECONNREFUSED`) is
//! counted and the flow goes on: the next datagram may find the port open.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::net::UdpSocket;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::tcp_proxy::Relay;
use super::{PortMapping, Protocol};

/// How long a flow lives without a datagram either way: conntrack's timeout for a UDP flow
/// that has seen traffic both ways (`nf_conntrack_udp_timeout_stream`).
pub const FLOW_IDLE: Duration = Duration::from_secs(180);

/// How long a flow must have been idle before a new client may take its place in a full
/// table: conntrack's timeout for a flow that has not seen a reply.
pub const EVICTABLE_IDLE: Duration = Duration::from_secs(30);

/// The flows one published port holds at once. Each holds a socket and a task.
pub const MAX_FLOWS: usize = 4096;

/// How long the namespace holder may take to hand over a flow's socket.
const DIAL_TIMEOUT: Duration = Duration::from_secs(5);

/// The datagrams a new client's flow keeps while its socket is being opened; later ones
/// are dropped.
pub const PENDING_DATAGRAMS: usize = 8;

/// The largest datagram either way.
const MAX_DATAGRAM: usize = 65536;

/// Bind the host socket of every UDP mapping in `mappings`, in order, or of none. A mapping
/// binds the address its HOSTIP names, or `loopback_ip` (the VM's own loopback address).
/// A socket in `handed` bound to a mapping's address is used instead of binding again
/// (`PortListeners`, #1025). An IPv6 socket takes IPv6 clients only, as pasta's do.
pub fn bind_udp_forwards(
    loopback_ip: &str,
    mappings: &[PortMapping],
    handed: &mut super::tcp_proxy::PortListeners,
) -> Result<Vec<std::net::UdpSocket>> {
    mappings
        .iter()
        .filter(|mapping| mapping.proto == Protocol::Udp)
        .map(|mapping| {
            let addr = super::tcp_proxy::port_forward_bind_addr(mapping, loopback_ip)?;
            if let Some(socket) = handed.take_udp(addr) {
                info!(listen = %addr, guest_port = mapping.guest_port, "port forwarding UDP via fcvm, on the socket the torn-down VM handed over");
                return Ok(socket);
            }
            let socket =
                bind_udp(addr).with_context(|| format!("binding UDP port forward on {addr}"))?;
            info!(listen = %addr, guest_port = mapping.guest_port, "port forwarding UDP via fcvm");
            Ok(socket)
        })
        .collect()
}

fn bind_udp(addr: SocketAddr) -> std::io::Result<std::net::UdpSocket> {
    use nix::sys::socket::{bind, setsockopt, socket, sockopt, AddressFamily, SockFlag, SockType};
    let family = if addr.is_ipv4() {
        AddressFamily::Inet
    } else {
        AddressFamily::Inet6
    };
    let socket = socket(
        family,
        SockType::Datagram,
        SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC,
        None,
    )?;
    if addr.is_ipv6() {
        setsockopt(&socket, sockopt::Ipv6V6Only, &true)?;
    }
    // A wildcard socket is told the address each datagram was sent to, so the replies go
    // out from it (`recv_from_to`, `send_from`). Otherwise the kernel picks their source,
    // and a client that sent to another of the host's addresses discards them.
    if addr.ip().is_unspecified() {
        if addr.is_ipv4() {
            setsockopt(&socket, sockopt::Ipv4PacketInfo, &true)?;
        } else {
            setsockopt(&socket, sockopt::Ipv6RecvPacketInfo, &true)?;
        }
    }
    bind(
        std::os::fd::AsRawFd::as_raw_fd(&socket),
        &nix::sys::socket::SockaddrStorage::from(addr),
    )?;
    Ok(std::net::UdpSocket::from(socket))
}

/// Start forwarding on `sockets` (`bind_udp_forwards` of the same `mappings`), one relay per
/// UDP mapping. `guest_addr` names each mapping's guest address and `dial` makes an unbound
/// socket in the VM's namespace for that address's family. Each relay works on a duplicate
/// of its socket, so the caller's copy stays bound after the relays stop.
pub fn start_udp_forwards_with<D, Fut>(
    sockets: &[std::net::UdpSocket],
    mappings: &[PortMapping],
    guest_addr: impl Fn(&PortMapping) -> SocketAddr,
    dial: D,
) -> Result<Vec<Relay>>
where
    D: Fn(SocketAddr) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<UdpSocket>> + Send + 'static,
{
    start(sockets, mappings, guest_addr, dial, FLOW_IDLE)
}

/// [`start_udp_forwards_with`] with flows that end after `idle`.
fn start<D, Fut>(
    sockets: &[std::net::UdpSocket],
    mappings: &[PortMapping],
    guest_addr: impl Fn(&PortMapping) -> SocketAddr,
    dial: D,
    idle: Duration,
) -> Result<Vec<Relay>>
where
    D: Fn(SocketAddr) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<UdpSocket>> + Send + 'static,
{
    let udp: Vec<&PortMapping> = mappings
        .iter()
        .filter(|mapping| mapping.proto == Protocol::Udp)
        .collect();
    anyhow::ensure!(
        sockets.len() == udp.len(),
        "{} UDP port forward sockets for {} UDP mappings",
        sockets.len(),
        udp.len()
    );
    // Every duplicate before any relay starts, so an error starts none.
    let hosts = sockets
        .iter()
        .map(|socket| {
            socket
                .try_clone()
                .and_then(UdpSocket::from_std)
                .context("duplicating a UDP port forward socket for its relay")
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(hosts
        .into_iter()
        .zip(udp)
        .map(|(host, mapping)| {
            let stop = CancellationToken::new();
            let task = tokio::spawn(relay(
                Arc::new(host),
                guest_addr(mapping),
                dial.clone(),
                stop.clone(),
                idle,
            ));
            Relay::new(stop, task)
        })
        .collect())
}

/// A flow's key: the client's address, and the host address it sent to when the host socket
/// is bound to a wildcard address.
type Peer = (SocketAddr, Option<IpAddr>);

/// One client's flow: its socket in the namespace, and what it shares with its reply task.
struct Flow {
    /// Tells this flow from a later one of the same client, when its reply task ends.
    id: u64,
    socket: Arc<UdpSocket>,
    /// A second handle on the socket, for the client's datagrams. A send on the tokio handle
    /// consults readiness tokio has not observed yet on a new socket and would refuse the
    /// flow's first datagram with `WouldBlock`; the socket is non-blocking either way.
    sender: std::net::UdpSocket,
    shared: Arc<FlowState>,
    stop: CancellationToken,
}

impl Flow {
    /// A flow on `socket`, numbered `id`, last used at `now_ms`, stopped with `stop`.
    fn new(id: u64, socket: UdpSocket, now_ms: u64, stop: &CancellationToken) -> Result<Flow> {
        let sender = std::os::fd::AsFd::as_fd(&socket)
            .try_clone_to_owned()
            .context("duplicating a UDP flow's socket")?;
        Ok(Flow {
            id,
            socket: Arc::new(socket),
            sender: std::net::UdpSocket::from(sender),
            shared: Arc::new(FlowState {
                last: AtomicU64::new(now_ms),
                ..Default::default()
            }),
            stop: stop.child_token(),
        })
    }

    /// Send a client's datagram to the guest.
    fn send(&self, datagram: &[u8], counts: &std::sync::Mutex<Counts>, client: SocketAddr) {
        match self.sender.send(datagram) {
            Ok(_) => counts.lock().unwrap().to_guest += 1,
            Err(error) => {
                debug!(error = %error, %client, "UDP port forward send to the guest failed");
                counts.lock().unwrap().errors += 1;
            }
        }
    }
}

/// What a flow's relay loop and its reply task both read and write.
#[derive(Default)]
struct FlowState {
    /// When the flow last carried a datagram either way, in milliseconds since the relay
    /// started.
    last: AtomicU64,
    /// Set by the reply task once it has found the flow idle: the relay loop then opens a
    /// new flow for the client's next datagram instead of sending on this one.
    closing: std::sync::atomic::AtomicBool,
}

/// What a relay counted, logged when it stops.
#[derive(Default, Debug)]
struct Counts {
    flows: u64,
    to_guest: u64,
    to_client: u64,
    dropped_full: u64,
    dropped_dial: u64,
    errors: u64,
}

async fn relay<D, Fut>(
    host: Arc<UdpSocket>,
    target: SocketAddr,
    dial: D,
    stop: CancellationToken,
    idle: Duration,
) where
    D: Fn(SocketAddr) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<UdpSocket>> + Send + 'static,
{
    let started = tokio::time::Instant::now();
    let now_ms = move || started.elapsed().as_millis() as u64;
    let mut flows: HashMap<Peer, Flow> = HashMap::new();
    let mut next_id = 0u64;
    // Each flow's reply task returns its client and the flow's id when it ends.
    let mut replies: tokio::task::JoinSet<(Peer, u64)> = tokio::task::JoinSet::new();
    // The flows being opened, and the datagrams waiting for each.
    let mut opening: tokio::task::JoinSet<(Peer, Result<UdpSocket>)> = tokio::task::JoinSet::new();
    let mut pending: HashMap<Peer, Vec<Vec<u8>>> = HashMap::new();
    let counts = Arc::new(std::sync::Mutex::new(Counts::default()));
    let mut buffer = vec![0u8; MAX_DATAGRAM];
    loop {
        let (len, client, local) = tokio::select! {
            _ = stop.cancelled() => break,
            Some(ended) = replies.join_next() => {
                // The client may have a newer flow by now, which stays.
                if let Ok((peer, id)) = ended {
                    if flows.get(&peer).is_some_and(|flow| flow.id == id) {
                        flows.remove(&peer);
                    }
                }
                continue;
            }
            Some(opened) = opening.join_next() => {
                let Ok((peer, opened)) = opened else { continue };
                let waiting = pending.remove(&peer).unwrap_or_default();
                let flow = match opened.and_then(|socket| Flow::new(next_id + 1, socket, now_ms(), &stop)) {
                    Ok(flow) => flow,
                    Err(error) => {
                        warn!(error = %format!("{error:#}"), %target, "could not open a UDP flow to the guest");
                        counts.lock().unwrap().dropped_dial += waiting.len() as u64;
                        continue;
                    }
                };
                next_id += 1;
                replies.spawn(reply(
                    Arc::clone(&flow.socket),
                    Arc::clone(&host),
                    (peer, flow.id),
                    Arc::clone(&flow.shared),
                    (flow.stop.clone(), idle),
                    now_ms,
                    Arc::clone(&counts),
                ));
                counts.lock().unwrap().flows += 1;
                for datagram in &waiting {
                    flow.send(datagram, &counts, peer.0);
                }
                flows.insert(peer, flow);
                continue;
            }
            received = recv_from_to(&host, &mut buffer) => match received {
                Ok(received) => received,
                Err(error) => {
                    // An ICMP error for an earlier reply to a client is reported on the
                    // next receive; it says nothing about this socket.
                    debug!(error = %error, "UDP port forward receive error");
                    counts.lock().unwrap().errors += 1;
                    continue;
                }
            },
        };
        let client = canonical(client);
        let peer = (client, local);
        let datagram = &buffer[..len];
        // A flow whose reply task found it idle takes no more datagrams. Marked before the
        // time is stored, as the reply task marks it before reading the time again, so one
        // of the two always sees the other (`reply`).
        if let Some(flow) = flows.get(&peer) {
            flow.shared.last.store(now_ms(), Ordering::SeqCst);
            if flow.shared.closing.load(Ordering::SeqCst) {
                flows.remove(&peer);
            } else {
                flow.send(datagram, &counts, client);
                continue;
            }
        }
        if let Some(waiting) = pending.get_mut(&peer) {
            if waiting.len() < PENDING_DATAGRAMS {
                waiting.push(datagram.to_vec());
            } else {
                counts.lock().unwrap().dropped_full += 1;
            }
            continue;
        }
        // Every flow with a task counts, a closing one included, and so does every flow
        // being opened.
        if replies.len() + opening.len() >= MAX_FLOWS && !evict_idlest(&mut flows, now_ms()) {
            counts.lock().unwrap().dropped_full += 1;
            continue;
        }
        pending.insert(peer, vec![datagram.to_vec()]);
        let dial = dial.clone();
        opening.spawn(async move {
            let opened = match tokio::time::timeout(DIAL_TIMEOUT, open_flow(dial, target)).await {
                Ok(opened) => opened,
                Err(_) => Err(anyhow::anyhow!(
                    "the namespace holder did not hand over a UDP socket in {DIAL_TIMEOUT:?}"
                )),
            };
            (peer, opened)
        });
    }
    for flow in flows.values() {
        flow.stop.cancel();
    }
    opening.shutdown().await;
    replies.shutdown().await;
    info!(%target, counts = ?*counts.lock().unwrap(), "UDP port forward stopped");
}

async fn open_flow<D, Fut>(dial: D, target: SocketAddr) -> Result<UdpSocket>
where
    D: Fn(SocketAddr) -> Fut,
    Fut: std::future::Future<Output = Result<UdpSocket>>,
{
    let socket = dial(target).await?;
    socket
        .connect(target)
        .await
        .with_context(|| format!("connecting a UDP socket to the guest at {target}"))?;
    Ok(socket)
}

/// Make room in a full table: stop the flow idle longest, when it has been idle at least
/// [`EVICTABLE_IDLE`]. Its reply task ends and is reaped like any other.
fn evict_idlest(flows: &mut HashMap<Peer, Flow>, now_ms: u64) -> bool {
    let Some((peer, last)) = flows
        .iter()
        .map(|(peer, flow)| (*peer, flow.shared.last.load(Ordering::SeqCst)))
        .min_by_key(|(_, last)| *last)
    else {
        return false;
    };
    if now_ms.saturating_sub(last) < EVICTABLE_IDLE.as_millis() as u64 {
        return false;
    }
    if let Some(flow) = flows.remove(&peer) {
        flow.stop.cancel();
    }
    true
}

/// Carry the guest's replies on one flow to its client, until the flow has been idle for
/// `idle` ([`FLOW_IDLE`]) or `stop` is cancelled. Returns `flow` (its key and its id), so the
/// relay can drop its entry. A reply goes out from the host address the client sent to,
/// when the key names one.
///
/// An idle flow is marked closing first, and its time is read again after: a datagram the
/// relay loop sent on the flow in between moved the time, and the flow then serves one
/// more idle period so the reply to that datagram still reaches the client. The loop stores
/// the time before it reads the mark, so a datagram it sent after the second read finds
/// the mark and goes on a new flow.
async fn reply(
    socket: Arc<UdpSocket>,
    host: Arc<UdpSocket>,
    flow: (Peer, u64),
    shared: Arc<FlowState>,
    (stop, idle): (CancellationToken, Duration),
    now_ms: impl Fn() -> u64,
    counts: Arc<std::sync::Mutex<Counts>>,
) -> (Peer, u64) {
    let (client, local) = flow.0;
    let mut buffer = vec![0u8; MAX_DATAGRAM];
    let mut marked = false;
    loop {
        let last = shared.last.load(Ordering::SeqCst);
        let idle_for = Duration::from_millis(now_ms().saturating_sub(last));
        let left = idle.saturating_sub(idle_for);
        if left.is_zero() {
            // Marked before and idle again since: the flow ends.
            if marked {
                return flow;
            }
            shared.closing.store(true, Ordering::SeqCst);
            if shared.last.load(Ordering::SeqCst) == last {
                return flow;
            }
            marked = true;
            continue;
        }
        tokio::select! {
            _ = stop.cancelled() => return flow,
            _ = tokio::time::sleep(left) => continue,
            received = socket.recv(&mut buffer) => match received {
                Ok(len) => {
                    shared.last.store(now_ms(), Ordering::SeqCst);
                    match send_from(&host, &buffer[..len], client, local).await {
                        Ok(_) => counts.lock().unwrap().to_client += 1,
                        Err(error) => {
                            debug!(error = %error, %client, "UDP port forward send to the client failed");
                            counts.lock().unwrap().errors += 1;
                        }
                    }
                }
                Err(error) => {
                    debug!(error = %error, %client, "UDP port forward receive from the guest failed");
                    counts.lock().unwrap().errors += 1;
                }
            },
        }
    }
}

/// Receive one datagram on `socket`: its length, its sender, and the address it was sent to
/// when the socket is bound to a wildcard address (the packet information `bind_udp` asks
/// the kernel for), `None` otherwise.
async fn recv_from_to(
    socket: &UdpSocket,
    buffer: &mut [u8],
) -> std::io::Result<(usize, SocketAddr, Option<IpAddr>)> {
    use nix::sys::socket::{recvmsg, ControlMessageOwned, MsgFlags, SockaddrStorage};
    socket
        .async_io(tokio::io::Interest::READABLE, || {
            let mut control = nix::cmsg_space!(libc::in6_pktinfo);
            let mut iov = [std::io::IoSliceMut::new(&mut *buffer)];
            let message = recvmsg::<SockaddrStorage>(
                socket.as_raw_fd(),
                &mut iov,
                Some(&mut control),
                MsgFlags::empty(),
            )?;
            let from = message
                .address
                .and_then(|address| {
                    if let Some(v4) = address.as_sockaddr_in() {
                        Some(SocketAddr::from(std::net::SocketAddrV4::from(*v4)))
                    } else {
                        address
                            .as_sockaddr_in6()
                            .map(|v6| SocketAddr::from(std::net::SocketAddrV6::from(*v6)))
                    }
                })
                .ok_or_else(|| std::io::Error::other("a datagram without its sender's address"))?;
            let mut to = None;
            for control in message.cmsgs()? {
                match control {
                    ControlMessageOwned::Ipv4PacketInfo(info) => {
                        to = Some(IpAddr::from(
                            u32::from_be(info.ipi_spec_dst.s_addr).to_be_bytes(),
                        ))
                    }
                    ControlMessageOwned::Ipv6PacketInfo(info) => {
                        to = Some(IpAddr::from(info.ipi6_addr.s6_addr))
                    }
                    _ => {}
                }
            }
            Ok((message.bytes, from, to))
        })
        .await
}

/// Send `datagram` to `to` on `socket`, from the host address `from` when it is given (a
/// wildcard socket's reply), from the address the kernel picks otherwise.
async fn send_from(
    socket: &UdpSocket,
    datagram: &[u8],
    to: SocketAddr,
    from: Option<IpAddr>,
) -> std::io::Result<usize> {
    use nix::sys::socket::{sendmsg, ControlMessage, MsgFlags, SockaddrStorage};
    let Some(from) = from else {
        return socket.send_to(datagram, to).await;
    };
    let destination = SockaddrStorage::from(to);
    socket
        .async_io(tokio::io::Interest::WRITABLE, || {
            let iov = [std::io::IoSlice::new(datagram)];
            let sent = match from {
                IpAddr::V4(ip) => {
                    let info = libc::in_pktinfo {
                        ipi_ifindex: 0,
                        ipi_spec_dst: libc::in_addr {
                            s_addr: u32::from(ip).to_be(),
                        },
                        ipi_addr: libc::in_addr { s_addr: 0 },
                    };
                    sendmsg(
                        socket.as_raw_fd(),
                        &iov,
                        &[ControlMessage::Ipv4PacketInfo(&info)],
                        MsgFlags::empty(),
                        Some(&destination),
                    )
                }
                IpAddr::V6(ip) => {
                    let info = libc::in6_pktinfo {
                        ipi6_addr: libc::in6_addr {
                            s6_addr: ip.octets(),
                        },
                        ipi6_ifindex: 0,
                    };
                    sendmsg(
                        socket.as_raw_fd(),
                        &iov,
                        &[ControlMessage::Ipv6PacketInfo(&info)],
                        MsgFlags::empty(),
                        Some(&destination),
                    )
                }
            };
            Ok(sent?)
        })
        .await
}

/// An IPv4 client of a dual-stack socket arrives as an IPv4-mapped IPv6 address; it is one
/// client either way. A native IPv6 address is kept whole: a link-local client's scope ID
/// names the interface its replies leave through.
fn canonical(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V6(v6) => match v6.ip().to_ipv4_mapped() {
            Some(v4) => SocketAddr::new(IpAddr::V4(v4), v6.port()),
            None => addr,
        },
        SocketAddr::V4(_) => addr,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in guest: echoes each datagram, prefixed with the address it came from.
    async fn echo_guest() -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let guest = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = guest.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut buffer = [0u8; 2048];
            loop {
                let Ok((len, from)) = guest.recv_from(&mut buffer).await else {
                    return;
                };
                let mut answer = format!("{from} ").into_bytes();
                answer.extend_from_slice(&buffer[..len]);
                let _ = guest.send_to(&answer, from).await;
            }
        });
        (addr, task)
    }

    fn forward(guest: SocketAddr) -> (SocketAddr, Vec<std::net::UdpSocket>, Vec<Relay>) {
        let mapping = PortMapping::parse(&format!("127.0.0.1:0:{}/udp", guest.port())).unwrap();
        let sockets = bind_udp_forwards(
            "127.0.0.1",
            std::slice::from_ref(&mapping),
            &mut Default::default(),
        )
        .unwrap();
        let host = sockets[0].local_addr().unwrap();
        let relays = start_udp_forwards_with(
            &sockets,
            &[mapping],
            move |_| guest,
            |_| async { Ok(UdpSocket::bind("127.0.0.1:0").await?) },
        )
        .unwrap();
        (host, sockets, relays)
    }

    async fn ask(client: &UdpSocket, host: SocketAddr, what: &[u8]) -> String {
        client.send_to(what, host).await.unwrap();
        let mut buffer = [0u8; 2048];
        let (len, from) =
            tokio::time::timeout(Duration::from_secs(5), client.recv_from(&mut buffer))
                .await
                .expect("a reply within 5 s")
                .unwrap();
        assert_eq!(from, host, "the reply came from the published address");
        String::from_utf8_lossy(&buffer[..len]).into_owned()
    }

    /// A mapping on a wildcard address answers a client from the address the client sent
    /// to. Without the packet information the kernel picked the source of the reply, here
    /// 127.0.0.1, and the client, connected to another of the host's loopback addresses,
    /// discarded it.
    #[tokio::test]
    async fn a_wildcard_mapping_replies_from_the_address_the_client_sent_to() {
        let (guest, _guest) = echo_guest().await;
        let mapping = PortMapping::parse(&format!("0.0.0.0:0:{}/udp", guest.port())).unwrap();
        let sockets = bind_udp_forwards(
            "127.0.0.1",
            std::slice::from_ref(&mapping),
            &mut Default::default(),
        )
        .unwrap();
        let port = sockets[0].local_addr().unwrap().port();
        let _relays = start_udp_forwards_with(
            &sockets,
            &[mapping],
            move |_| guest,
            |_| async { Ok(UdpSocket::bind("127.0.0.1:0").await?) },
        )
        .unwrap();
        let pid = std::process::id();
        let other = std::net::Ipv4Addr::new(127, 77, (pid >> 8) as u8, pid as u8);
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.connect((other, port)).await.unwrap();
        client.send(b"hello").await.unwrap();
        let mut buffer = [0u8; 2048];
        let len = tokio::time::timeout(Duration::from_secs(5), client.recv(&mut buffer))
            .await
            .expect("a reply from the address the client sent to, within 5 s")
            .unwrap();
        assert!(
            String::from_utf8_lossy(&buffer[..len]).ends_with(" hello"),
            "{:?}",
            String::from_utf8_lossy(&buffer[..len])
        );
    }

    /// Each client gets its own flow, so the guest sees two sources and each client gets
    /// its own answers, and a client's second datagram reuses its flow.
    #[tokio::test]
    async fn each_client_gets_its_own_flow_and_its_own_replies() {
        let (guest, _task) = echo_guest().await;
        let (host, _sockets, relays) = forward(guest);
        let a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let a1 = ask(&a, host, b"a1").await;
        let b1 = ask(&b, host, b"b1").await;
        let a2 = ask(&a, host, b"a2").await;
        let source = |answer: &str| answer.split(' ').next().unwrap().to_string();
        assert!(a1.ends_with(" a1") && b1.ends_with(" b1") && a2.ends_with(" a2"));
        assert_ne!(source(&a1), source(&b1), "two clients shared one flow");
        assert_eq!(
            source(&a1),
            source(&a2),
            "one client's datagrams took two flows"
        );
        super::super::tcp_proxy::stop_relays(relays).await;
    }

    /// A flow that carried nothing for its idle time ends, and the client's next datagram
    /// goes out on a new flow, from another source port; a flow kept busy lives on.
    #[tokio::test]
    async fn an_idle_flow_ends_and_the_next_datagram_opens_a_new_one() {
        let idle = Duration::from_millis(600);
        let (guest, _task) = echo_guest().await;
        let mapping = PortMapping::parse(&format!("127.0.0.1:0:{}/udp", guest.port())).unwrap();
        let sockets = bind_udp_forwards(
            "127.0.0.1",
            std::slice::from_ref(&mapping),
            &mut Default::default(),
        )
        .unwrap();
        let host = sockets[0].local_addr().unwrap();
        let relays = start(
            &sockets,
            &[mapping],
            move |_| guest,
            |_| async { Ok(UdpSocket::bind("127.0.0.1:0").await?) },
            idle,
        )
        .unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let source = |answer: String| answer.split(' ').next().unwrap().to_string();
        let first = source(ask(&client, host, b"one").await);
        for _ in 0..4 {
            tokio::time::sleep(idle / 3).await;
            let busy = source(ask(&client, host, b"busy").await);
            assert_eq!(first, busy, "a flow used within its idle time was replaced");
        }
        tokio::time::sleep(idle * 3).await;
        let after = source(ask(&client, host, b"after").await);
        assert_ne!(first, after, "an idle flow was not replaced");
        super::super::tcp_proxy::stop_relays(relays).await;
    }

    /// A stopped relay leaves the caller's socket bound, so a restore in this process can
    /// forward on it again, and closes its flows.
    #[tokio::test]
    async fn the_socket_outlives_a_stopped_relay() {
        let (guest, _task) = echo_guest().await;
        let (host, sockets, relays) = forward(guest);
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        ask(&client, host, b"before").await;
        super::super::tcp_proxy::stop_relays(relays).await;
        assert_eq!(sockets[0].local_addr().unwrap(), host);
        let mapping =
            PortMapping::parse(&format!("127.0.0.1:{}:{}/udp", host.port(), guest.port())).unwrap();
        let relays = start_udp_forwards_with(
            &sockets,
            &[mapping],
            move |_| guest,
            |_| async { Ok(UdpSocket::bind("127.0.0.1:0").await?) },
        )
        .unwrap();
        assert!(ask(&client, host, b"after").await.ends_with(" after"));
        super::super::tcp_proxy::stop_relays(relays).await;
    }

    /// A closed guest port answers with ICMP port unreachable, which the flow's socket
    /// reports as an error; the flow goes on and carries the next exchange once the port is
    /// open.
    #[tokio::test]
    async fn a_refusal_does_not_end_the_flow() {
        // Nothing is bound at the reserved address until the test binds it.
        let (_held, guest) = crate::test_ports::reserved_port();
        let guest = SocketAddr::V4(guest);
        let (host, _sockets, relays) = forward(guest);
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.send_to(b"nobody", host).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let reopened = UdpSocket::bind(guest).await.unwrap();
        client.send_to(b"hello", host).await.unwrap();
        let mut buffer = [0u8; 64];
        let (len, from) =
            tokio::time::timeout(Duration::from_secs(5), reopened.recv_from(&mut buffer))
                .await
                .expect("the guest got the second datagram")
                .unwrap();
        assert_eq!(&buffer[..len], b"hello");
        reopened.send_to(b"back", from).await.unwrap();
        let (len, _) = tokio::time::timeout(Duration::from_secs(5), client.recv_from(&mut buffer))
            .await
            .expect("the client got the reply")
            .unwrap();
        assert_eq!(&buffer[..len], b"back");
        super::super::tcp_proxy::stop_relays(relays).await;
    }

    /// A full table takes a new client in place of a flow idle at least EVICTABLE_IDLE, and
    /// refuses it while every flow is busier than that.
    #[test]
    fn a_native_ipv6_client_keeps_its_scope_id() {
        let link_local: SocketAddr = "[fe80::1234%7]:5353".parse().unwrap();
        assert_eq!(
            canonical(link_local),
            link_local,
            "a link-local client lost its scope ID, so its replies have no interface"
        );
        let mapped: SocketAddr = "[::ffff:127.0.0.1]:5353".parse().unwrap();
        assert_eq!(canonical(mapped), "127.0.0.1:5353".parse().unwrap());
    }

    #[test]
    fn a_full_table_evicts_only_a_flow_idle_long_enough() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            let flow = |last: u64| Flow {
                id: last,
                socket: Arc::clone(&socket),
                sender: std::net::UdpSocket::bind("127.0.0.1:0").unwrap(),
                shared: Arc::new(FlowState {
                    last: AtomicU64::new(last),
                    ..Default::default()
                }),
                stop: CancellationToken::new(),
            };
            let evictable = EVICTABLE_IDLE.as_millis() as u64;
            let mut flows = HashMap::new();
            flows.insert(("127.0.0.1:1".parse().unwrap(), None), flow(1_000));
            flows.insert(("127.0.0.1:2".parse().unwrap(), None), flow(2_000));
            assert!(!evict_idlest(&mut flows, 1_000 + evictable - 1));
            assert_eq!(flows.len(), 2);
            let now = 1_000 + evictable;
            assert!(evict_idlest(&mut flows, now));
            assert_eq!(
                flows.keys().collect::<Vec<_>>(),
                [&("127.0.0.1:2".parse::<SocketAddr>().unwrap(), None)]
            );
        });
    }
}
