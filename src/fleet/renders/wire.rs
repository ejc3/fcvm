//! The frame process's connections (fleet/PROTOCOL.md, "The frame socket", "Limits"): every
//! connection is admitted at accept, before any TLS, against a cap on connections of any kind in
//! all and from one source, and every phase of it has a deadline.
//!
//! | phase | deadline | at the deadline |
//! |---|---|---|
//! | TLS handshake | [`HANDSHAKE_DEADLINE`] from accept | closed |
//! | a request's headers, and a kept-alive connection's wait for its next request | [`HEADER_DEADLINE`] (hyper's own header timer) | closed |
//! | any write (a response, an image, a WebSocket message) that makes no progress | [`WRITE_DEADLINE`] ([`Wire`]) | the write fails and the connection closes |
//! | an inbound WebSocket message, from its first byte | [`MESSAGE_DEADLINE`] (the viewer's loop) | closed |
//!
//! The caps come from the page: a viewer holds one WebSocket and at most six image connections
//! (a browser's parallel HTTP/1.1 connections to one host), so 7 connections. The WebSocket
//! limits admit 256 viewers in all and 8 from one source; the connection caps are those times 7
//! with a margin for handshakes in progress and a reloading page's old connections:
//! [`MAX_OPEN`] 2048 (256 x 7 = 1792) and [`MAX_OPEN_PER_SOURCE`] 64 (8 x 7 = 56). Over a cap a
//! connection is closed at accept, before any handshake costs anything.

use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::extract::ConnectInfo;
use axum::{Extension, Router};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Sleep;

use crate::fleet::aggregate::tls::CertFile;
use crate::network::source_limit::{Counts, Held, Source};

/// Connections of any kind at once, and from one source.
pub const MAX_OPEN: usize = 2048;
pub const MAX_OPEN_PER_SOURCE: usize = 64;
pub const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(10);
pub const HEADER_DEADLINE: Duration = Duration::from_secs(10);
pub const WRITE_DEADLINE: Duration = Duration::from_secs(20);
pub const MESSAGE_DEADLINE: Duration = Duration::from_secs(10);
/// hyper's read buffer, which bounds a request's head (8 KiB is hyper's least).
pub const MAX_HEAD_BUFFER: usize = 16 * 1024;

/// The deadlines of a connection's phases.
#[derive(Debug, Clone, Copy)]
pub struct Deadlines {
    pub handshake: Duration,
    pub header: Duration,
    pub write: Duration,
    pub message: Duration,
}

pub const DEADLINES: Deadlines = Deadlines {
    handshake: HANDSHAKE_DEADLINE,
    header: HEADER_DEADLINE,
    write: WRITE_DEADLINE,
    message: MESSAGE_DEADLINE,
};

/// A connection's peer address.
#[derive(Debug, Clone, Copy)]
pub struct Peer(pub SocketAddr);

/// Whether connections from `ip` are counted by their source. Relay addresses (private and
/// link-local) are the host's own: the IPv4 front connects from the host's private address for
/// every IPv4 viewer and counts them by source itself. Loopback is counted: nothing relays
/// viewers to this socket over it.
pub fn counted_by_source(ip: IpAddr) -> bool {
    let ip = match ip {
        IpAddr::V6(a) => a.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    };
    ip.is_loopback() || !crate::network::source_limit::is_relay_address(ip)
}

/// Counts of connections, in all and by source (an IPv4 address or an IPv6 /64).
pub struct Admission {
    total: Arc<Counts<()>>,
    per_source: Arc<Counts<Source>>,
    caps: (usize, usize),
}

/// A connection's places in an [`Admission`], given back when the last holder drops them.
pub struct Places {
    _total: Held<()>,
    _source: Option<Held<Source>>,
}

impl Admission {
    pub fn new(total: usize, per_source: usize) -> Arc<Admission> {
        Arc::new(Admission {
            total: Counts::new(),
            per_source: Counts::new(),
            caps: (total, per_source),
        })
    }

    /// Places for a connection from `ip`, or why there are none.
    pub fn admit(&self, ip: IpAddr) -> Result<Places, Full> {
        let source = if counted_by_source(ip) {
            Some(
                self.per_source
                    .take(Source::of(ip), self.caps.1)
                    .ok_or(Full::Source)?,
            )
        } else {
            None
        };
        let total = self.total.take((), self.caps.0).ok_or(Full::Total)?;
        Ok(Places {
            _total: total,
            _source: source,
        })
    }
}

/// Which cap a connection was over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Full {
    Total,
    Source,
}

/// Bytes read on one connection, for the inbound message deadline.
#[derive(Debug, Clone, Default)]
pub struct Reads(Arc<AtomicU64>);

impl Reads {
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// A connection's stream with a deadline on its writes: a write (or flush) that makes no
/// progress for `deadline` fails with `TimedOut`. It counts the bytes read.
pub struct Wire<T> {
    io: T,
    deadline: Duration,
    stalled: Option<Pin<Box<Sleep>>>,
    reads: Reads,
}

impl<T> Wire<T> {
    pub fn new(io: T, deadline: Duration) -> Self {
        Wire {
            io,
            deadline,
            stalled: None,
            reads: Reads::default(),
        }
    }

    pub fn reads(&self) -> Reads {
        self.reads.clone()
    }

    fn deadline<R>(&mut self, cx: &mut Context<'_>, r: Poll<io::Result<R>>) -> Poll<io::Result<R>> {
        match r {
            Poll::Ready(r) => {
                self.stalled = None;
                Poll::Ready(r)
            }
            Poll::Pending => {
                let deadline = self.deadline;
                let stalled = self
                    .stalled
                    .get_or_insert_with(|| Box::pin(tokio::time::sleep(deadline)));
                if stalled.as_mut().poll(cx).is_ready() {
                    self.stalled = None;
                    Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "a write made no progress within its deadline",
                    )))
                } else {
                    Poll::Pending
                }
            }
        }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for Wire<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let r = Pin::new(&mut self.io).poll_read(cx, buf);
        let read = buf.filled().len().saturating_sub(before) as u64;
        self.reads.0.fetch_add(read, Ordering::Relaxed);
        r
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Wire<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let r = Pin::new(&mut self.io).poll_write(cx, buf);
        self.deadline(cx, r)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let r = Pin::new(&mut self.io).poll_flush(cx);
        self.deadline(cx, r)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let r = Pin::new(&mut self.io).poll_shutdown(cx);
        self.deadline(cx, r)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let r = Pin::new(&mut self.io).poll_write_vectored(cx, bufs);
        self.deadline(cx, r)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }
}

/// Accept on `listener` for as long as the task runs: admit each connection or close it at
/// once, then serve `app` on it (with TLS when `tls` is given) under the deadlines above. The
/// request's extensions carry [`ConnectInfo<Peer>`], the connection's [`Reads`] and its
/// [`Places`], which an upgraded WebSocket holds for its life.
pub async fn serve(
    listener: TcpListener,
    tls: Option<Arc<CertFile>>,
    admission: Arc<Admission>,
    app: Router,
    deadlines: Deadlines,
) {
    loop {
        let (tcp, peer) = match listener.accept().await {
            Ok(c) => c,
            Err(e) => {
                // Out of descriptors, mostly: wait for some to close.
                tracing::warn!(target: "renders", error = %e, "frame socket: accept failed");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let places = match admission.admit(peer.ip()) {
            Ok(p) => Arc::new(p),
            Err(full) => {
                tracing::debug!(target: "renders", %peer, ?full, "frame socket: closed at accept");
                continue; // dropping `tcp` closes it
            }
        };
        let (tls, app) = (tls.clone(), app.clone());
        tokio::spawn(connection(tcp, peer, tls, app, places, deadlines));
    }
}

async fn connection(
    tcp: TcpStream,
    peer: SocketAddr,
    tls: Option<Arc<CertFile>>,
    app: Router,
    places: Arc<Places>,
    deadlines: Deadlines,
) {
    let wire = Wire::new(tcp, deadlines.write);
    let reads = wire.reads();
    let app = app
        .layer(Extension(places))
        .layer(Extension(reads))
        .layer(Extension(ConnectInfo(Peer(peer))));
    match tls {
        None => http(wire, app, deadlines.header).await,
        Some(certs) => {
            let acceptor = tokio_rustls::TlsAcceptor::from(certs.config());
            match tokio::time::timeout(deadlines.handshake, acceptor.accept(wire)).await {
                Ok(Ok(stream)) => http(stream, app, deadlines.header).await,
                Ok(Err(e)) => {
                    tracing::debug!(target: "renders", %peer, error = %e, "TLS handshake failed")
                }
                Err(_) => tracing::debug!(target: "renders", %peer, "TLS handshake timed out"),
            }
        }
    }
}

/// HTTP/1.1 on `io`, with hyper's own timer for the head of every request.
async fn http<I>(io: I, app: Router, header: Duration)
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let service = hyper_util::service::TowerToHyperService::new(app);
    let mut builder = hyper::server::conn::http1::Builder::new();
    builder
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(header)
        .max_buf_size(MAX_HEAD_BUFFER)
        .keep_alive(true);
    let conn = builder
        .serve_connection(hyper_util::rt::TokioIo::new(io), service)
        .with_upgrades();
    if let Err(e) = conn.await {
        tracing::debug!(target: "renders", error = %e, "frame socket connection ended");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::renders::frames::tests::{connect, next, pages, render, serve};
    use crate::fleet::renders::frames::{Feed, Frames, Limits, LIMITS};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const SHORT: Deadlines = Deadlines {
        handshake: Duration::from_millis(300),
        header: Duration::from_millis(300),
        write: Duration::from_millis(300),
        message: Duration::from_millis(300),
    };

    fn frames(limits: Limits) -> (Arc<Frames>, tempfile::TempDir) {
        let store = tempfile::tempdir().unwrap();
        (
            Frames::new(pages(1), store.path().to_path_buf(), limits),
            store,
        )
    }

    async fn tcp_from(addr: SocketAddr, from: &str) -> TcpStream {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind(format!("{from}:0").parse().unwrap()).unwrap();
        socket.connect(addr).await.unwrap()
    }

    /// Whether the server closed `c` within `within` (reading and dropping what it sent).
    async fn closed_within(c: &mut TcpStream, within: Duration) -> bool {
        let until = tokio::time::Instant::now() + within;
        let mut buf = [0u8; 4096];
        loop {
            match tokio::time::timeout_at(until, c.read(&mut buf)).await {
                Err(_) => return false,
                Ok(Ok(0)) | Ok(Err(_)) => return true,
                Ok(Ok(_)) => {}
            }
        }
    }

    /// Wait until a fresh connection from `from` is served (its request answered).
    async fn served_again(addr: SocketAddr, from: &str) -> bool {
        let until = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < until {
            let mut c = tcp_from(addr, from).await;
            let _ = c
                .write_all(b"GET /nothing HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
                .await;
            let mut out = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(2), c.read_to_end(&mut out)).await;
            if out.starts_with(b"HTTP/1.1 404") {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    /// One source is an IPv4 address or an IPv6 /64: two addresses of one /64 share a count,
    /// for connections and for WebSockets.
    #[test]
    fn two_addresses_in_one_ipv6_64_share_a_count() {
        let a = Admission::new(10, 1);
        let one = a.admit("2001:db8:1:2::a".parse().unwrap()).unwrap();
        assert_eq!(
            a.admit("2001:db8:1:2:ffff::b".parse().unwrap()).err(),
            Some(Full::Source)
        );
        let other = a.admit("2001:db8:1:3::a".parse().unwrap()).unwrap();
        drop(one);
        assert!(a.admit("2001:db8:1:2::b".parse().unwrap()).is_ok());
        drop(other);
        let a = Admission::new(1, 10);
        let _held = a.admit("192.0.2.1".parse().unwrap()).unwrap();
        assert_eq!(
            a.admit("192.0.2.2".parse().unwrap()).err(),
            Some(Full::Total)
        );
    }

    /// Connections of any kind past the per-source cap and past the total are closed at accept,
    /// before any request; a viewer already connected is still sent renders; and a connection
    /// that ends gives its places back.
    #[tokio::test]
    async fn connections_past_the_caps_are_closed_at_accept_and_a_viewer_is_still_served() {
        assert_eq!((MAX_OPEN, MAX_OPEN_PER_SOURCE), (2048, 64));
        let (frames, _store) = frames(Limits {
            open: 6,
            open_per_source: 3,
            ..LIMITS
        });
        let addr = serve(&frames).await;
        let mut viewer = connect(addr, Some("127.0.0.9"), None).await.unwrap();
        assert_eq!(next(&mut viewer).await["type"], "hello");
        let mut idle = Vec::new();
        for _ in 0..3 {
            idle.push(tcp_from(addr, "127.0.0.1").await);
        }
        let mut over = tcp_from(addr, "127.0.0.1").await;
        assert!(
            closed_within(&mut over, Duration::from_secs(2)).await,
            "past the per-source cap"
        );
        for c in idle.iter_mut() {
            assert!(!closed_within(c, Duration::from_millis(200)).await);
        }
        // the viewer's and three idle ones: two more fill the total
        idle.push(tcp_from(addr, "127.0.0.2").await);
        idle.push(tcp_from(addr, "127.0.0.3").await);
        let mut over = tcp_from(addr, "127.0.0.4").await;
        assert!(
            closed_within(&mut over, Duration::from_secs(2)).await,
            "past the total"
        );
        frames.apply(Feed::Render {
            n: 1,
            render: render(0, &pages(1)[0], 7, true),
        });
        let r = next(&mut viewer).await;
        assert_eq!(
            (r["type"].as_str(), r["seq"].as_u64()),
            (Some("render"), Some(7))
        );
        drop(idle.remove(0));
        assert!(
            served_again(addr, "127.0.0.4").await,
            "a place was not given back"
        );
    }

    /// A connection that sends no request, and a kept-alive one that sends no next request,
    /// is closed at the header deadline, and gives its place back.
    #[tokio::test]
    async fn a_connection_that_sends_no_request_is_closed_at_the_header_deadline() {
        let (frames, _store) = frames(Limits {
            open_per_source: 1,
            deadlines: SHORT,
            ..LIMITS
        });
        let addr = serve(&frames).await;
        let mut silent = tcp_from(addr, "127.0.0.1").await;
        assert!(closed_within(&mut silent, Duration::from_secs(2)).await);
        drop(silent);
        let mut kept = tcp_from(addr, "127.0.0.1").await;
        kept.write_all(b"GET /nothing HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let mut head = [0u8; 12];
        kept.read_exact(&mut head).await.unwrap();
        assert_eq!(&head, b"HTTP/1.1 404");
        assert!(
            closed_within(&mut kept, Duration::from_secs(2)).await,
            "kept alive past the deadline"
        );
        drop(kept);
        assert!(served_again(addr, "127.0.0.1").await);
    }

    /// An image whose response is never read is closed at the write deadline, and gives its
    /// place back.
    #[tokio::test]
    async fn an_image_response_that_is_never_read_is_closed_at_the_write_deadline() {
        let (frames, store) = frames(Limits {
            open_per_source: 1,
            deadlines: Deadlines {
                header: Duration::from_secs(10),
                ..SHORT
            },
            ..LIMITS
        });
        let id = &pages(1)[0].id;
        let sha = "ab".repeat(32);
        let path = crate::fleet::renders::shots::image_path(store.path(), "fcvm", id, &sha);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, vec![0x5a; 32 << 20]).unwrap();
        let addr = serve(&frames).await;
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(4096).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let mut c = socket.connect(addr).await.unwrap();
        c.write_all(
            format!("GET /shot/fcvm/{id}/{sha}.jpg HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();
        // never read: the server's writes stall, and its deadline ends the connection
        let started = std::time::Instant::now();
        assert!(
            served_again(addr, "127.0.0.1").await,
            "the stalled response kept its place"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(c);
    }

    /// The WebSocket upgrade with a raw socket: the request, then the 101's head.
    async fn upgraded(addr: SocketAddr) -> TcpStream {
        let mut c = tcp_from(addr, "127.0.0.1").await;
        c.write_all(
            b"GET /frames HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
              Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
        )
        .await
        .unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut b = [0u8; 1];
            c.read_exact(&mut b).await.unwrap();
            head.push(b[0]);
        }
        assert!(
            head.starts_with(b"HTTP/1.1 101"),
            "{}",
            String::from_utf8_lossy(&head)
        );
        c
    }

    /// A frame whose header declares more than 4 KiB is refused at its header: the connection
    /// ends without its payload, well before any deadline.
    #[tokio::test]
    async fn a_frame_header_over_4_kib_is_refused_before_its_payload() {
        let (frames, _store) = frames(LIMITS);
        let addr = serve(&frames).await;
        let mut c = upgraded(addr).await;
        // a masked text frame declaring 1 MiB, and none of it
        let mut frame = vec![0x81, 0x80 | 127];
        frame.extend_from_slice(&(1u64 << 20).to_be_bytes());
        frame.extend_from_slice(&[1, 2, 3, 4]);
        c.write_all(&frame).await.unwrap();
        assert!(closed_within(&mut c, Duration::from_secs(3)).await);
    }

    /// A message that has begun and is not whole within the message deadline ends the
    /// connection.
    #[tokio::test]
    async fn an_inbound_message_not_whole_within_its_deadline_ends_the_connection() {
        let (frames, _store) = frames(Limits {
            deadlines: Deadlines {
                header: Duration::from_secs(10),
                ..SHORT
            },
            ..LIMITS
        });
        let addr = serve(&frames).await;
        let mut c = upgraded(addr).await;
        // 100 bytes declared, 10 sent
        let mut frame = vec![0x81, 0x80 | 100, 1, 2, 3, 4];
        frame.extend_from_slice(&[b'x'; 10]);
        c.write_all(&frame).await.unwrap();
        assert!(closed_within(&mut c, Duration::from_secs(3)).await);
        // a connection that sends nothing stays (the module's stats wake it)
        let mut quiet = upgraded(addr).await;
        assert!(!closed_within(&mut quiet, Duration::from_secs(1)).await);
    }

    /// Every response the router makes may be read by a page of any origin: the 101, a
    /// rejection of a request that is not an upgrade, and a 404.
    #[tokio::test]
    async fn every_response_the_router_makes_allows_any_origin() {
        let (frames, _store) = frames(LIMITS);
        let addr = serve(&frames).await;
        for request in [
            "GET /frames HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
            "GET /frames HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
            "GET /nothing HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
        ] {
            let mut c = tcp_from(addr, "127.0.0.1").await;
            c.write_all(request.as_bytes()).await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                let mut b = [0u8; 1];
                c.read_exact(&mut b).await.unwrap();
                head.push(b[0]);
            }
            let head = String::from_utf8_lossy(&head).to_lowercase();
            assert!(head.contains("access-control-allow-origin: *"), "{head}");
        }
    }
}
