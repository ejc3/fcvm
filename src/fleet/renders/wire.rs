//! The frame process's connections (fleet/PROTOCOL.md, "The frame socket", "Limits"): every
//! connection is admitted at accept, before any TLS, against a cap on connections of any kind in
//! all and from one source, and every phase of it has a deadline.
//!
//! | phase | deadline | at the deadline |
//! |---|---|---|
//! | TLS handshake | [`HANDSHAKE_DEADLINE`] from accept | closed |
//! | a request's headers, and a kept-alive connection's wait for its next request | [`HEADER_DEADLINE`] (hyper's own header timer) | closed |
//! | any write (a response, an image, a WebSocket message) that makes no progress | [`WRITE_DEADLINE`] ([`Wire`]) | the write fails and the connection closes |
//! | an inbound WebSocket message, from its first byte | [`MESSAGE_DEADLINE`] ([`Inbound`], judged by the viewer's loop) | closed |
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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::extract::ConnectInfo;
use axum::{Extension, Router};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Instant, Sleep};

use crate::fleet::aggregate::tls::CertFile;
use crate::network::source_limit::{Counts, Held, Source};

/// Connections of any kind at once, and from one source.
pub const MAX_OPEN: usize = 2048;
pub const MAX_OPEN_PER_SOURCE: usize = 64;
pub const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(10);
pub const HEADER_DEADLINE: Duration = Duration::from_secs(10);
pub const WRITE_DEADLINE: Duration = Duration::from_secs(20);
pub const MESSAGE_DEADLINE: Duration = Duration::from_secs(10);
/// hyper's read buffer, which bounds a request's head (8 KiB is hyper's least). hyper reads
/// no further while it answers a request, so requests a viewer pipelines wait in this buffer
/// and in the socket's receive buffer, which bound them.
pub const MAX_HEAD_BUFFER: usize = 16 * 1024;
/// Each accepted socket's buffers (SO_SNDBUF, SO_RCVBUF), fixed so the kernel does not grow
/// them (a send buffer autotunes to 4 MiB). The kernel doubles what is set, so a connection's
/// socket memory is at most 2 x 128 KiB + 2 x 16 KiB = 288 KiB. 128 KiB in flight is 1.3 MB/s
/// at 100 ms round trip, an image of 160 KiB in about a tenth of a second more.
pub const SEND_BUFFER: usize = 128 * 1024;
pub const RECEIVE_BUFFER: usize = 16 * 1024;
/// TCP keepalive on each accepted socket: the first probe after 30 s with nothing received,
/// then one every 10 s, and the connection is closed after 3 unanswered. A viewer that went
/// away without a FIN (a laptop closed, a network gone) then holds its slot under
/// [`MAX_OPEN`] and [`MAX_OPEN_PER_SOURCE`] for about 60 s even when nothing is being sent to
/// it. [`USER_TIMEOUT`] bounds a connection with data sent and not acknowledged the same way.
pub const KEEPALIVE_IDLE: Duration = Duration::from_secs(30);
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
pub const KEEPALIVE_PROBES: u32 = 3;
/// TCP_USER_TIMEOUT: data unacknowledged this long closes the connection (and, set, it is
/// also the bound the kernel gives keepalive).
pub const USER_TIMEOUT: Duration = Duration::from_secs(60);
/// New connections from one source: a burst of 64 (eight viewers behind one address each opening
/// its seven connections) and 16 a second after it. The page opens at most 7 connections and
/// reconnects after 0.5 s, doubling to 10 s, so eight viewers reconnecting at once need the
/// burst once and then less than 6 a second at the backoff's cap.
pub const NEW_PER_SECOND: f64 = 16.0;
pub const NEW_BURST: f64 = 64.0;
/// The sources whose rate is remembered; past it the oldest is forgotten.
pub const RATE_SOURCES: usize = 16_384;
/// New connections from all sources together, so that many sources (each IPv6 /64 is one)
/// cannot each spend their own burst: a burst of [`MAX_OPEN`] (every viewer of a full socket,
/// 256 x 7 = 1792 connections, reconnecting at once after the frame process restarts) and 256 a
/// second after it (256 viewers reconnecting at the page's 10 s backoff cap open 179 a second).
/// Past it a connection is closed at accept, before any TLS, as past a source's own rate.
pub const NEW_PER_SECOND_ALL: f64 = 256.0;
pub const NEW_BURST_ALL: f64 = MAX_OPEN as f64;
/// The PROXY protocol v2 header the IPv4 front sends before a viewer's bytes, with the
/// viewer's address: its signature, and the most of it this socket reads.
pub const PROXY_SIGNATURE: [u8; 12] = *b"\r\n\r\n\0\r\nQUIT\n";
pub const MAX_PROXY_HEADER: usize = 16 + 216;
/// The type of the header's TLV that carries the front's token: the first of the types PROXY
/// protocol v2 leaves to applications (0xE0 to 0xEF).
pub const PP2_TYPE_FRONT_TOKEN: u8 = 0xE0;
/// The environment variable that gives the frame process the front's token, in hex. The
/// environment of a process is readable by its own user and root only, unlike its arguments.
pub const FRONT_TOKEN_ENV: &str = "FCVM_FRAMES_FRONT_TOKEN";

/// A secret the IPv4 front and the frame process share, which the front puts in every PROXY
/// header it sends. Any process on the host can connect from the host's own address (a guest's
/// connection through pasta among them) and send a header naming any viewer; one without the
/// token is refused.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FrontToken([u8; 32]);

impl FrontToken {
    pub fn random() -> FrontToken {
        use rand::TryRng;
        let mut k = [0u8; 32];
        rand::rngs::SysRng
            .try_fill_bytes(&mut k)
            .expect("the OS random source failed");
        FrontToken(k)
    }

    pub fn to_hex(self) -> String {
        hex::encode(self.0)
    }

    pub fn from_hex(text: &str) -> anyhow::Result<FrontToken> {
        let bytes = hex::decode(text.trim())
            .map_err(|e| anyhow::anyhow!("the front's token is not hex: {e}"))?;
        let k = <[u8; 32]>::try_from(bytes.as_slice())
            .map_err(|_| anyhow::anyhow!("the front's token is not 32 bytes"))?;
        Ok(FrontToken(k))
    }

    /// The token given to this process in [`FRONT_TOKEN_ENV`].
    pub fn from_env() -> anyhow::Result<FrontToken> {
        let text = std::env::var(FRONT_TOKEN_ENV).map_err(|_| {
            anyhow::anyhow!(
                "a listener behind the IPv4 front needs the front's token in {FRONT_TOKEN_ENV}"
            )
        })?;
        FrontToken::from_hex(&text)
    }

    /// Whether `given` is this token, in time that does not depend on where they differ.
    pub(crate) fn matches(&self, given: &[u8; 32]) -> bool {
        self.0
            .iter()
            .zip(given)
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
    }
}

/// A token the tests share between a front and a frame socket.
#[cfg(test)]
pub(crate) const TEST_TOKEN: FrontToken = FrontToken([7; 32]);

impl std::fmt::Debug for FrontToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FrontToken(..)")
    }
}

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

/// Counts of connections, in all and by source (an IPv4 address or an IPv6 /64), and the rate
/// of new connections by source and in all.
pub struct Admission {
    total: Arc<Counts<()>>,
    per_source: Arc<Counts<Source>>,
    caps: (usize, usize),
    rate: std::sync::Mutex<Buckets>,
}

/// A token bucket per source, `RATE_SOURCES` of them at most: a new source past that evicts
/// the one first seen (one queue entry per source, so O(1)).
struct Buckets {
    per_second: f64,
    burst: f64,
    cap: usize,
    map: std::collections::HashMap<Source, (f64, tokio::time::Instant, u64)>,
    order: std::collections::VecDeque<(Source, u64)>,
    next: u64,
    /// The bucket of all sources together ([`NEW_PER_SECOND_ALL`], [`NEW_BURST_ALL`]): its
    /// tokens and when they were counted.
    all: (f64, Option<tokio::time::Instant>),
}

impl Buckets {
    /// A token from the bucket of all sources.
    fn take_all(&mut self, now: tokio::time::Instant) -> bool {
        let (tokens, at) = &mut self.all;
        if let Some(at) = at {
            let refill = now.saturating_duration_since(*at).as_secs_f64() * NEW_PER_SECOND_ALL;
            *tokens = (*tokens + refill).min(NEW_BURST_ALL);
        }
        *at = Some(now);
        if *tokens >= 1.0 {
            *tokens -= 1.0;
            return true;
        }
        false
    }

    fn take(&mut self, source: Source, now: tokio::time::Instant) -> bool {
        if let Some((tokens, at, _)) = self.map.get_mut(&source) {
            let refill = now.saturating_duration_since(*at).as_secs_f64() * self.per_second;
            *tokens = (*tokens + refill).min(self.burst);
            *at = now;
            if *tokens >= 1.0 {
                *tokens -= 1.0;
                return true;
            }
            return false;
        }
        while self.map.len() >= self.cap {
            let Some((old, generation)) = self.order.pop_front() else {
                break;
            };
            if self.map.get(&old).is_some_and(|e| e.2 == generation) {
                self.map.remove(&old);
            }
        }
        self.next += 1;
        self.map.insert(source, (self.burst - 1.0, now, self.next));
        self.order.push_back((source, self.next));
        true
    }
}

/// A connection's places in an [`Admission`], given back when the last holder drops them.
pub struct Places {
    _total: Option<Held<()>>,
    _source: Option<Held<Source>>,
}

impl Admission {
    pub fn new(total: usize, per_source: usize) -> Arc<Admission> {
        Admission::with_rate(total, per_source, NEW_PER_SECOND, NEW_BURST, RATE_SOURCES)
    }

    pub fn with_rate(
        total: usize,
        per_source: usize,
        per_second: f64,
        burst: f64,
        sources: usize,
    ) -> Arc<Admission> {
        Arc::new(Admission {
            total: Counts::new(),
            per_source: Counts::new(),
            caps: (total, per_source),
            rate: std::sync::Mutex::new(Buckets {
                per_second,
                burst,
                cap: sources.max(1),
                map: Default::default(),
                order: Default::default(),
                next: 0,
                all: (NEW_BURST_ALL, None),
            }),
        })
    }

    /// Places for a connection from `ip`, or why there are none.
    pub fn admit(&self, ip: IpAddr) -> Result<Places, Full> {
        self.admit_at(ip, tokio::time::Instant::now())
    }

    pub fn admit_at(&self, ip: IpAddr, now: tokio::time::Instant) -> Result<Places, Full> {
        let source = self.admit_source(ip, now)?;
        let total = self.admit_total(now)?;
        Ok(Places {
            _total: total._total,
            _source: source._source,
        })
    }

    /// A place in the total alone, and a token of the rate across sources: a connection from
    /// this host's own address, whose source is known once its PROXY header (or its first
    /// bytes) is read, takes only this at accept.
    pub fn admit_total(&self, now: tokio::time::Instant) -> Result<Places, Full> {
        let mut rate = self.rate.lock().unwrap_or_else(|e| e.into_inner());
        if !rate.take_all(now) {
            return Err(Full::RateAll);
        }
        drop(rate);
        let total = self.total.take((), self.caps.0).ok_or(Full::Total)?;
        Ok(Places {
            _total: Some(total),
            _source: None,
        })
    }

    /// The rate and per-source place of a connection from `ip`.
    pub fn admit_source(&self, ip: IpAddr, now: tokio::time::Instant) -> Result<Places, Full> {
        if !counted_by_source(ip) {
            return Ok(Places {
                _total: None,
                _source: None,
            });
        }
        let mut rate = self.rate.lock().unwrap_or_else(|e| e.into_inner());
        if !rate.take(Source::of(ip), now) {
            return Err(Full::Rate);
        }
        drop(rate);
        let held = self
            .per_source
            .take(Source::of(ip), self.caps.1)
            .ok_or(Full::Source)?;
        Ok(Places {
            _total: None,
            _source: Some(held),
        })
    }
}

/// Which cap a connection was over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Full {
    Total,
    Source,
    /// The source opened connections faster than [`NEW_PER_SECOND`] past [`NEW_BURST`].
    Rate,
    /// All sources together opened connections faster than [`NEW_PER_SECOND_ALL`] past
    /// [`NEW_BURST_ALL`].
    RateAll,
}

/// The PROXY protocol v2 header for a connection from `src` to `dst` (IPv4 when both are, an
/// IPv4 address written as IPv4-mapped beside an IPv6 one), carrying `token` in a TLV of type
/// [`PP2_TYPE_FRONT_TOKEN`].
pub fn proxy_header(src: SocketAddr, dst: SocketAddr, token: &FrontToken) -> Vec<u8> {
    proxy_header_with(src, dst, Some(&token.0))
}

/// [`proxy_header`] with any token TLV or none (the tests send headers the front does not).
fn proxy_header_with(src: SocketAddr, dst: SocketAddr, token: Option<&[u8]>) -> Vec<u8> {
    let tlv = token.map_or(0, |t| 3 + t.len());
    let mut out = PROXY_SIGNATURE.to_vec();
    out.push(0x21); // version 2, PROXY
    match (src.ip(), dst.ip()) {
        (IpAddr::V4(s), IpAddr::V4(d)) => {
            out.push(0x11);
            out.extend_from_slice(&((12 + tlv) as u16).to_be_bytes());
            out.extend_from_slice(&s.octets());
            out.extend_from_slice(&d.octets());
        }
        (s, d) => {
            let v6 = |ip: IpAddr| match ip {
                IpAddr::V4(a) => a.to_ipv6_mapped(),
                IpAddr::V6(a) => a,
            };
            out.push(0x21);
            out.extend_from_slice(&((36 + tlv) as u16).to_be_bytes());
            out.extend_from_slice(&v6(s).octets());
            out.extend_from_slice(&v6(d).octets());
        }
    }
    out.extend_from_slice(&src.port().to_be_bytes());
    out.extend_from_slice(&dst.port().to_be_bytes());
    if let Some(t) = token {
        out.push(PP2_TYPE_FRONT_TOKEN);
        out.extend_from_slice(&(t.len() as u16).to_be_bytes());
        out.extend_from_slice(t);
    }
    out
}

/// What the start of a connection says of a PROXY protocol v2 header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Proxy {
    /// The bytes are not a header (or not yet enough to say).
    None,
    /// More bytes are needed: the header is this long in all.
    Need(usize),
    /// A whole header, `len` bytes, naming the connection's source (none for LOCAL), and the
    /// front's token when it carries one ([`PP2_TYPE_FRONT_TOKEN`]).
    Header {
        len: usize,
        src: Option<SocketAddr>,
        token: Option<[u8; 32]>,
    },
    /// A header this socket does not take.
    Invalid(&'static str),
}

/// Read a PROXY protocol v2 header at the start of `buf`. Reads no byte past `buf` and past
/// [`MAX_PROXY_HEADER`].
pub fn parse_proxy(buf: &[u8]) -> Proxy {
    let n = buf.len().min(PROXY_SIGNATURE.len());
    if buf[..n] != PROXY_SIGNATURE[..n] {
        return Proxy::None;
    }
    let Some(head) = buf.get(..16) else {
        return Proxy::Need(16);
    };
    let len = 16 + u16::from_be_bytes([head[14], head[15]]) as usize;
    if len > MAX_PROXY_HEADER {
        return Proxy::Invalid("a PROXY header longer than this socket reads");
    }
    let Some(body) = buf.get(16..len) else {
        return Proxy::Need(len);
    };
    if head[12] >> 4 != 2 {
        return Proxy::Invalid("a PROXY header of another version");
    }
    match head[12] & 0x0f {
        // LOCAL: the front's own check
        0 => {
            return Proxy::Header {
                len,
                src: None,
                token: None,
            }
        }
        1 => {}
        _ => return Proxy::Invalid("a PROXY header with an unknown command"),
    }
    let addr = |at: &[u8], port: &[u8]| -> Option<SocketAddr> {
        let port = u16::from_be_bytes([*port.first()?, *port.get(1)?]);
        let ip = match at.len() {
            4 => IpAddr::from(<[u8; 4]>::try_from(at).ok()?),
            16 => IpAddr::from(<[u8; 16]>::try_from(at).ok()?),
            _ => return None,
        };
        Some(SocketAddr::new(ip, port))
    };
    let (src, mut tlvs) = match head[13] {
        0x11 if body.len() >= 12 => (addr(&body[0..4], &body[8..10]), &body[12..]),
        0x21 if body.len() >= 36 => (addr(&body[0..16], &body[32..34]), &body[36..]),
        0x11 | 0x21 => return Proxy::Invalid("a PROXY header shorter than its addresses"),
        _ => return Proxy::Invalid("a PROXY header of another family or protocol"),
    };
    let Some(src) = src else {
        return Proxy::Invalid("a PROXY header whose source does not parse");
    };
    // The TLVs after the addresses: a type, a two-byte length and that many bytes each.
    let mut token = None;
    while !tlvs.is_empty() {
        let Some(&[kind, hi, lo]) = tlvs.get(..3) else {
            return Proxy::Invalid("a PROXY header whose TLVs do not parse");
        };
        let n = u16::from_be_bytes([hi, lo]) as usize;
        let Some(value) = tlvs.get(3..3 + n) else {
            return Proxy::Invalid("a PROXY header whose TLVs do not parse");
        };
        if kind == PP2_TYPE_FRONT_TOKEN {
            match <[u8; 32]>::try_from(value) {
                Ok(t) if token.is_none() => token = Some(t),
                _ => return Proxy::Invalid("a PROXY header with a token that is not one"),
            }
        }
        tlvs = &tlvs[3 + n..];
    }
    Proxy::Header {
        len,
        src: Some(src),
        token,
    }
}

/// Set a socket's SO_SNDBUF and SO_RCVBUF to `send` and `receive` bytes (the kernel doubles
/// each), which also stops the kernel from growing them.
pub fn set_buffers(fd: std::os::fd::BorrowedFd<'_>, send: usize, receive: usize) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    for (option, size) in [(libc::SO_SNDBUF, send), (libc::SO_RCVBUF, receive)] {
        let size = libc::c_int::try_from(size).map_err(io::Error::other)?;
        // SAFETY: an int option of the size given, on a descriptor the caller holds open.
        let r = unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                option,
                (&size as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Set an int socket option.
fn set_int(
    fd: std::os::fd::BorrowedFd<'_>,
    level: libc::c_int,
    option: libc::c_int,
    value: u64,
) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let value = libc::c_int::try_from(value).map_err(io::Error::other)?;
    // SAFETY: an int option of the size given, on a descriptor the caller holds open.
    let r = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            level,
            option,
            (&value as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Fix an accepted socket's buffers at [`SEND_BUFFER`] and [`RECEIVE_BUFFER`], and turn on
/// keepalive ([`KEEPALIVE_IDLE`], [`KEEPALIVE_INTERVAL`], [`KEEPALIVE_PROBES`]) and
/// [`USER_TIMEOUT`].
fn fix_buffers(tcp: &TcpStream) -> io::Result<()> {
    use std::os::fd::AsFd;
    let fd = tcp.as_fd();
    set_buffers(fd, SEND_BUFFER, RECEIVE_BUFFER)?;
    set_int(fd, libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1)?;
    set_int(
        fd,
        libc::IPPROTO_TCP,
        libc::TCP_KEEPIDLE,
        KEEPALIVE_IDLE.as_secs(),
    )?;
    set_int(
        fd,
        libc::IPPROTO_TCP,
        libc::TCP_KEEPINTVL,
        KEEPALIVE_INTERVAL.as_secs(),
    )?;
    set_int(
        fd,
        libc::IPPROTO_TCP,
        libc::TCP_KEEPCNT,
        KEEPALIVE_PROBES.into(),
    )?;
    set_int(
        fd,
        libc::IPPROTO_TCP,
        libc::TCP_USER_TIMEOUT,
        USER_TIMEOUT.as_millis() as u64,
    )
}

/// The connection's viewer and the bytes read past any PROXY header, which the connection is
/// served from first. Behind the IPv4 front (`proxied`, its token) every connection begins with
/// a header naming its viewer and carrying the front's token; on any other listener none
/// begins with a header. A connection that breaks that rule, or whose header does not parse,
/// is an error.
async fn proxy_source(
    tcp: &mut TcpStream,
    peer: SocketAddr,
    proxied: Option<&FrontToken>,
) -> io::Result<(SocketAddr, Vec<u8>)> {
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::with_capacity(64);
    loop {
        match (parse_proxy(&buf), proxied) {
            (Proxy::None, Some(_)) => {
                return Err(io::Error::other(
                    "no PROXY header on the IPv4 front's listener",
                ))
            }
            (Proxy::None, None) => return Ok((peer, buf)),
            (Proxy::Invalid(why), _) => return Err(io::Error::other(why)),
            (Proxy::Header { .. }, None) => {
                return Err(io::Error::other(
                    "a PROXY header on a listener the IPv4 front does not relay to",
                ))
            }
            (Proxy::Header { token, .. }, Some(want))
                if !token.is_some_and(|t| want.matches(&t)) =>
            {
                return Err(io::Error::other(
                    "a PROXY header without the IPv4 front's token",
                ))
            }
            (Proxy::Header { src: None, .. }, Some(_)) => {
                return Err(io::Error::other("a PROXY header that names no viewer"))
            }
            (
                Proxy::Header {
                    len,
                    src: Some(src),
                    ..
                },
                Some(_),
            ) => return Ok((src, buf.split_off(len))),
            (Proxy::Need(_), _) => {}
        }
        let mut chunk = [0u8; 64];
        let n = tcp.read(&mut chunk).await?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// Where a WebSocket's inbound bytes stand in its frames (RFC 6455, 5.2). It reads the headers
/// alone, for the message deadline; tungstenite reads the same bytes after it and refuses what is
/// not allowed.
#[derive(Debug, Default)]
struct FrameState {
    /// The header so far, 14 bytes at most.
    head: [u8; 14],
    have: usize,
    /// The payload still to come of the frame whose header is whole.
    left: u64,
    /// The last data frame was not its message's final one.
    fragmented: bool,
}

impl FrameState {
    /// Whether a message has begun and is not whole.
    fn open(&self) -> bool {
        self.have > 0 || self.left > 0 || self.fragmented
    }

    /// The length of the header whose first two bytes are held.
    fn head_len(&self) -> usize {
        let length = match self.head[1] & 0x7f {
            126 => 2,
            127 => 8,
            _ => 0,
        };
        2 + length + if self.head[1] & 0x80 != 0 { 4 } else { 0 }
    }

    /// Take the next `bytes`; whether no message was open at some point after the first of them,
    /// so that one open now began in them.
    fn take(&mut self, mut bytes: &[u8]) -> bool {
        let mut whole = false;
        while !bytes.is_empty() {
            if self.left > 0 {
                let n = self.left.min(bytes.len() as u64);
                self.left -= n;
                bytes = &bytes[n as usize..];
            } else {
                self.head[self.have] = bytes[0];
                self.have += 1;
                bytes = &bytes[1..];
                if self.have < 2 || self.have < self.head_len() {
                    continue;
                }
                self.have = 0;
                self.left = match self.head[1] & 0x7f {
                    126 => u16::from_be_bytes([self.head[2], self.head[3]]).into(),
                    127 => {
                        let mut n = [0; 8];
                        n.copy_from_slice(&self.head[2..10]);
                        u64::from_be_bytes(n)
                    }
                    n => n.into(),
                };
                // A control frame may come between a message's frames and ends none.
                if self.head[0] & 0x08 == 0 {
                    self.fragmented = self.head[0] & 0x80 == 0;
                }
            }
            whole |= !self.open();
        }
        whole
    }
}

/// An upgraded connection's stream, which knows since when a message of the peer has been
/// arriving. It sees the WebSocket's own bytes: a TLS record that carries none of them (a key
/// update) begins no message.
pub struct Inbound<T> {
    io: T,
    frames: FrameState,
    since: Option<Instant>,
}

impl<T> Inbound<T> {
    pub fn new(io: T) -> Self {
        Inbound {
            io,
            frames: FrameState::default(),
            since: None,
        }
    }

    /// When the first byte of the message that is not whole yet was read; None between messages.
    pub fn arriving_since(&self) -> Option<Instant> {
        self.since
    }

    fn took(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let whole = self.frames.take(bytes);
        if !self.frames.open() {
            self.since = None;
        } else if whole || self.since.is_none() {
            self.since = Some(Instant::now());
        }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for Inbound<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let r = Pin::new(&mut self.io).poll_read(cx, buf);
        self.took(&buf.filled()[before..]);
        r
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Inbound<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

/// A connection's stream with a deadline on its writes: a write (or flush) that makes no
/// progress for `deadline` fails with `TimedOut` and resets the underlying socket when a reset
/// hook is installed.
pub struct Wire<T> {
    io: T,
    /// Bytes read before the stream was wrapped (looking for a PROXY header), read first.
    prefix: Vec<u8>,
    deadline: Duration,
    stalled: Option<Pin<Box<Sleep>>>,
    on_reset: Option<fn(&T)>,
    reset_on_drop: Arc<AtomicBool>,
}

impl<T> Wire<T> {
    pub fn new(io: T, deadline: Duration) -> Self {
        Wire {
            io,
            prefix: Vec::new(),
            deadline,
            stalled: None,
            on_reset: None,
            reset_on_drop: Arc::new(AtomicBool::new(false)),
        }
    }

    fn with_reset(io: T, deadline: Duration, on_reset: fn(&T)) -> Self {
        let mut wire = Self::new(io, deadline);
        wire.on_reset = Some(on_reset);
        wire
    }

    fn reset_flag(&self) -> Arc<AtomicBool> {
        self.reset_on_drop.clone()
    }

    fn reset_now(&self) {
        if let Some(reset) = self.on_reset {
            reset(&self.io);
        }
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
                    self.reset_on_drop.store(true, Ordering::Release);
                    self.reset_now();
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

impl<T> Drop for Wire<T> {
    fn drop(&mut self) {
        if self.stalled.is_some() || self.reset_on_drop.load(Ordering::Acquire) {
            self.reset_now();
        }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for Wire<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.prefix.is_empty() {
            let n = self.prefix.len().min(buf.remaining());
            buf.put_slice(&self.prefix[..n]);
            self.prefix.drain(..n);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.io).poll_read(cx, buf)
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
/// request's extensions carry [`ConnectInfo<Peer>`] and the connection's
/// [`Places`], which an upgraded WebSocket holds for its life. A `proxied` listener (given the
/// front's token) is the one the IPv4 front relays to: it takes connections only from this
/// host's own address, each beginning with a PROXY header that names its viewer and carries
/// the token, and admits the viewer by that address.
pub async fn serve(
    listener: TcpListener,
    tls: Option<Arc<CertFile>>,
    proxied: Option<FrontToken>,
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
        if let Err(e) = fix_buffers(&tcp) {
            tracing::debug!(target: "renders", %peer, error = %e, "frame socket: closed, its buffers could not be fixed");
            continue; // dropping `tcp` closes it
        }
        // Behind the front a connection counts against the total at accept and against its
        // viewer's caps once the header names the viewer; elsewhere against its peer's at once.
        let admitted = if proxied.is_some() {
            if !tcp.local_addr().is_ok_and(|l| l.ip() == peer.ip()) {
                tracing::debug!(target: "renders", %peer, "frame socket: closed, the front's listener takes only this host's connections");
                continue;
            }
            admission.admit_total(tokio::time::Instant::now())
        } else {
            admission.admit(peer.ip())
        };
        let first = match admitted {
            Ok(p) => p,
            Err(full) => {
                tracing::debug!(target: "renders", %peer, ?full, "frame socket: closed at accept");
                continue; // dropping `tcp` closes it
            }
        };
        let (tls, app, admission) = (tls.clone(), app.clone(), admission.clone());
        tokio::spawn(async move {
            let mut tcp = tcp;
            // One deadline for the PROXY header and the TLS handshake together.
            let handshake_by = tokio::time::Instant::now() + deadlines.handshake;
            let (viewer, read) = match tokio::time::timeout_at(
                handshake_by,
                proxy_source(&mut tcp, peer, proxied.as_ref()),
            )
            .await
            {
                Ok(Ok(v)) => v,
                Ok(Err(e)) => {
                    tracing::debug!(target: "renders", %peer, error = %e, "frame socket: closed");
                    return;
                }
                Err(_) => return,
            };
            let places = if proxied.is_some() {
                match admission.admit_source(viewer.ip(), tokio::time::Instant::now()) {
                    Ok(source) => Arc::new(Places {
                        _total: first._total,
                        _source: source._source,
                    }),
                    Err(full) => {
                        tracing::debug!(target: "renders", %viewer, ?full, "frame socket: closed at admission");
                        return;
                    }
                }
            } else {
                Arc::new(first)
            };
            connection(tcp, read, viewer, tls, app, places, deadlines, handshake_by).await
        });
    }
}

#[allow(clippy::too_many_arguments)]
async fn connection(
    tcp: TcpStream,
    read: Vec<u8>,
    peer: SocketAddr,
    tls: Option<Arc<CertFile>>,
    app: Router,
    places: Arc<Places>,
    deadlines: Deadlines,
    handshake_by: tokio::time::Instant,
) {
    let mut wire = Wire::with_reset(tcp, deadlines.write, |tcp| {
        // Reset on error or write stall: a socket closed with data queued for a peer that
        // stopped reading would otherwise keep its send buffer in an orphaned FIN_WAIT1 socket
        // charged to this cgroup after admission is released.
        let _ = tcp.set_zero_linger();
    });
    wire.prefix = read;
    let reset = wire.reset_flag();
    // Held until after the socket has been reset and closed (an upgraded WebSocket holds its
    // own clone for its life).
    let _places = places.clone();
    let app = app
        .layer(Extension(places))
        .layer(Extension(ConnectInfo(Peer(peer))));
    match tls {
        None => http(wire, app, deadlines.header, reset).await,
        Some(certs) => {
            let acceptor = tokio_rustls::TlsAcceptor::from(certs.config());
            let accepted = {
                let mut accept = std::pin::pin!(acceptor.accept(wire));
                match tokio::time::timeout_at(handshake_by, &mut accept).await {
                    Ok(Ok(stream)) => Some(stream),
                    Ok(Err(e)) => {
                        reset.store(true, Ordering::Release);
                        tracing::debug!(target: "renders", %peer, error = %e, "TLS handshake failed");
                        None
                    }
                    Err(_) => {
                        reset.store(true, Ordering::Release);
                        tracing::debug!(target: "renders", %peer, "TLS handshake timed out");
                        None
                    }
                }
            };
            if let Some(stream) = accepted {
                http(stream, app, deadlines.header, reset).await;
            }
        }
    }
}

/// HTTP/1.1 on `io`, with hyper's own timer for the head of every request.
async fn http<I>(io: I, app: Router, header: Duration, reset: Arc<AtomicBool>)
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
    let mut conn = builder
        .serve_connection(hyper_util::rt::TokioIo::new(io), service)
        .with_upgrades();
    if let Err(e) = (&mut conn).await {
        reset.store(true, Ordering::Release);
        tracing::debug!(target: "renders", error = %e, "frame socket connection ended");
    }
    drop(conn);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::renders::frames::tests::{
        admission, connect, granted, masked_text, next, pages, render, serve, serve_proxied,
    };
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
            idle.push(tcp_from(addr, "127.0.0.5").await);
        }
        let mut over = tcp_from(addr, "127.0.0.5").await;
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
        let limits = Limits {
            open_per_source: 1,
            deadlines: Deadlines {
                header: Duration::from_secs(10),
                ..SHORT
            },
            ..LIMITS
        };
        let (frames, _store) = frames(limits);
        let (_session, grant) = granted(&frames, &vec![0x5a; 32 << 20]);
        let addr = serve(&frames).await;
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(4096).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let mut c = socket.connect(addr).await.unwrap();
        c.write_all(
            format!("GET /shot HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {grant}\r\n\r\n")
                .as_bytes(),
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

    /// A stalled direct image response (plain or TLS) resets its TCP socket before releasing
    /// admission, so queued response bytes are dropped rather than left in an orphaned
    /// FIN_WAIT1 socket charged to the frame process's memory cgroup.
    #[tokio::test]
    async fn a_stalled_image_response_resets_its_socket_before_releasing_admission() {
        let limits = Limits {
            open_per_source: 1,
            deadlines: Deadlines {
                header: Duration::from_secs(10),
                ..SHORT
            },
            ..LIMITS
        };
        let (frames, _store) = frames(limits);

        let dir = tempfile::tempdir().unwrap();
        let (certs, client_tls) = tls_pair(dir.path());

        for use_tls in [false, true] {
            let (_session, grant) = granted(&frames, &vec![0x5a; 32 << 20]);
            let request =
                format!("GET /shot HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {grant}\r\n\r\n");
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let admission = Admission::new(limits.open, limits.open_per_source);
            let app = frames.router();
            let deadlines = limits.deadlines;
            let server_tls = use_tls.then(|| certs.clone());
            tokio::spawn(super::serve(
                listener, server_tls, None, admission, app, deadlines,
            ));

            let socket = tokio::net::TcpSocket::new_v4().unwrap();
            socket.set_recv_buffer_size(4096).unwrap();
            socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let mut tcp = socket.connect(addr).await.unwrap();

            let ended = if use_tls {
                let mut stream = tokio_rustls::TlsConnector::from(client_tls.clone())
                    .connect("frames.example.test".try_into().unwrap(), tcp)
                    .await
                    .unwrap();
                stream.write_all(request.as_bytes()).await.unwrap();
                stream.flush().await.unwrap();
                // Wait until admission is released so a second connection from the same source
                // succeeds with a TLS handshake.
                let until = tokio::time::Instant::now() + Duration::from_secs(5);
                loop {
                    let next_tcp = tcp_from(addr, "127.0.0.1").await;
                    let ok = tokio_rustls::TlsConnector::from(client_tls.clone())
                        .connect("frames.example.test".try_into().unwrap(), next_tcp)
                        .await
                        .is_ok();
                    if ok {
                        break;
                    }
                    assert!(
                        tokio::time::Instant::now() < until,
                        "stalled TLS response never released admission"
                    );
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                let (mut raw, _) = stream.into_inner();
                let mut buf = vec![0u8; 65536];
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        match raw.read(&mut buf).await {
                            Ok(0) => break Ok(()),
                            Err(e) => break Err(e.kind()),
                            Ok(_) => {}
                        }
                    }
                })
                .await
                .expect("stalled TLS socket did not end")
            } else {
                tcp.write_all(request.as_bytes()).await.unwrap();
                assert!(
                    served_again(addr, "127.0.0.1").await,
                    "stalled plain response never released admission"
                );
                let mut buf = vec![0u8; 65536];
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        match tcp.read(&mut buf).await {
                            Ok(0) => break Ok(()),
                            Err(e) => break Err(e.kind()),
                            Ok(_) => {}
                        }
                    }
                })
                .await
                .expect("stalled plain socket did not end")
            };
            assert_eq!(
                ended,
                Err(std::io::ErrorKind::ConnectionReset),
                "use_tls={use_tls}: stalled direct connection closed cleanly (FIN) instead of RST"
            );
        }
    }

    /// A certificate for `frames.example.test` in a file in `dir`, and a client that trusts it.
    fn tls_pair(dir: &std::path::Path) -> (Arc<CertFile>, Arc<rustls::ClientConfig>) {
        let ck = rcgen::generate_simple_self_signed(vec!["frames.example.test".into()]).unwrap();
        let tls_file = dir.join("tls.json");
        std::fs::write(
            &tls_file,
            serde_json::json!({
                "cert": ck.cert.pem(),
                "key": ck.signing_key.serialize_pem(),
            })
            .to_string(),
        )
        .unwrap();
        let certs = CertFile::load(&tls_file).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(ck.cert.der().clone()).unwrap();
        let client = Arc::new(
            rustls::ClientConfig::builder_with_provider(Arc::new(crate::tls_provider::provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        );
        (certs, client)
    }

    /// The WebSocket upgrade with a raw socket: the request, the 101's head, then the admission.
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
        c.write_all(&masked_text(&admission())).await.unwrap();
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

    /// A message that follows a whole one in the same bytes has the deadline too.
    #[tokio::test]
    async fn a_message_begun_behind_a_whole_one_has_the_deadline_too() {
        let (frames, _store) = frames(Limits {
            deadlines: Deadlines {
                header: Duration::from_secs(10),
                ..SHORT
            },
            ..LIMITS
        });
        let addr = serve(&frames).await;
        let mut c = upgraded(addr).await;
        let mut bytes = masked_text(r#"{"type":"want","per_tile_ms":100}"#);
        bytes.extend_from_slice(&[0x81, 0x80 | 100, 1, 2, 3, 4, b'x']);
        c.write_all(&bytes).await.unwrap();
        assert!(
            closed_within(&mut c, Duration::from_secs(20)).await,
            "a message begun in the same bytes as a whole one was given no deadline"
        );
    }

    /// A TLS record that carries no WebSocket byte (a key update) begins no message: the viewer
    /// is still served past the message deadline.
    #[tokio::test]
    async fn a_tls_key_update_is_not_a_message() {
        let deadlines = Deadlines {
            message: SHORT.message,
            ..DEADLINES
        };
        let (frames, _store) = frames(Limits {
            deadlines,
            ..LIMITS
        });
        serve(&frames).await; // gives the socket its admission key
        let dir = tempfile::tempdir().unwrap();
        let (certs, client) = tls_pair(dir.path());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(super::serve(
            listener,
            Some(certs),
            None,
            Admission::new(8, 8),
            frames.router(),
            deadlines,
        ));
        let tls = tokio_rustls::TlsConnector::from(client)
            .connect(
                "frames.example.test".try_into().unwrap(),
                TcpStream::connect(addr).await.unwrap(),
            )
            .await
            .unwrap();
        let (mut ws, _) = tokio_tungstenite::client_async("ws://frames.example.test/frames", tls)
            .await
            .unwrap();
        use futures_util::{SinkExt, StreamExt};
        ws.send(admission().into()).await.unwrap();
        assert!(ws.next().await.unwrap().unwrap().is_text(), "the hello");
        let stream = ws.get_mut();
        stream.get_mut().1.refresh_traffic_keys().unwrap();
        stream.flush().await.unwrap();
        // Stats sent on either side of the deadline: the first has the loop look at what it read,
        // the later ones are not sent on a connection the deadline ended.
        for at in 1..=3 {
            frames.apply(Feed::Stats {
                at,
                report: serde_json::json!({}),
            });
            let got = tokio::time::timeout(Duration::from_secs(20), ws.next())
                .await
                .expect("no stats");
            assert!(
                matches!(&got, Some(Ok(m)) if m.is_text()),
                "the key update ended the connection: {got:?}"
            );
            tokio::time::sleep(SHORT.message * 2).await;
        }
    }

    /// Where the bytes stand, for every way of cutting them in two, against the frames written.
    #[test]
    fn frame_state_follows_messages_through_any_cut() {
        let frame = |first: u8, len: usize, mask: bool| {
            let bit = if mask { 0x80 } else { 0 };
            let mut f = vec![first];
            match len {
                0..=125 => f.push(bit | len as u8),
                126..=0xffff => {
                    f.push(bit | 126);
                    f.extend_from_slice(&(len as u16).to_be_bytes());
                }
                _ => {
                    f.push(bit | 127);
                    f.extend_from_slice(&(len as u64).to_be_bytes());
                }
            }
            if mask {
                f.extend_from_slice(&[0x81; 4]);
            }
            f.resize(f.len() + len, 0x01);
            f
        };
        // The frames, and whether a message is whole at the end of each.
        let frames = [
            (frame(0x81, 5, true), true),
            (frame(0x81, 0, true), true),
            (frame(0x89, 0, true), true),
            (frame(0x01, 3, true), false), // a text's first fragment
            (frame(0x89, 4, true), false), // a ping between its fragments
            (frame(0x00, 0, true), false),
            (frame(0x80, 2, true), true), // its last
            (frame(0x82, 200, true), true),
            (frame(0x81, 5, false), true),
            (frame(0x82, 70_000, true), true),
        ];
        let bytes: Vec<u8> = frames.iter().flat_map(|(f, _)| f.clone()).collect();
        let mut ends = vec![0];
        let mut at = 0;
        for (f, whole) in &frames {
            at += f.len();
            if *whole {
                ends.push(at);
            }
        }
        for cut in (0..1000).chain(bytes.len() - 20..=bytes.len()) {
            let mut state = FrameState::default();
            let first = state.take(&bytes[..cut]);
            assert_eq!(state.open(), !ends.contains(&cut), "cut at {cut}");
            assert_eq!(
                first,
                ends.iter().any(|e| (1..=cut).contains(e)),
                "cut at {cut}"
            );
            assert!(state.take(&bytes[cut..]) || cut == bytes.len());
            assert!(!state.open(), "cut at {cut}");
        }
        // One byte at a time.
        let mut state = FrameState::default();
        for (i, byte) in bytes.iter().enumerate() {
            let whole = state.take(std::slice::from_ref(byte));
            assert_eq!(whole, ends.contains(&(i + 1)), "byte {i}");
            assert_eq!(state.open(), !whole, "byte {i}");
        }
        // The longest length a header can declare, and little of it.
        let mut state = FrameState::default();
        let mut huge = vec![0x82, 0x80 | 127];
        huge.extend_from_slice(&[0xff; 8]);
        huge.extend_from_slice(&[0x81; 4]);
        assert!(!state.take(&huge));
        assert!(!state.take(&[0x81; 100]));
        assert_eq!((state.open(), state.left), (true, u64::MAX - 100));
    }

    /// The time held is of the message that is open now: a read with the end of one and the
    /// start of the next restarts it, and one with a ping between two fragments does not.
    #[tokio::test(start_paused = true)]
    async fn a_messages_time_is_from_its_own_first_byte() {
        let step = Duration::from_secs(1);
        let mut inbound = Inbound::new(tokio::io::empty());
        assert_eq!(inbound.arriving_since(), None);
        let a = masked_text("one");
        inbound.took(&a[..4]);
        let first = Instant::now();
        assert_eq!(inbound.arriving_since(), Some(first));
        tokio::time::advance(step).await;
        inbound.took(&a[4..6]);
        assert_eq!(inbound.arriving_since(), Some(first), "more of the same");
        // the end of it, and the start of a fragmented one
        let mut bytes = a[6..].to_vec();
        let fragment = [0x01, 0x81, 0, 0, 0, 0, b'x'];
        bytes.extend_from_slice(&fragment);
        inbound.took(&bytes);
        let second = Instant::now();
        assert_eq!(inbound.arriving_since(), Some(second), "the next one's");
        tokio::time::advance(step).await;
        inbound.took(&[0x89, 0x80, 0, 0, 0, 0]);
        assert_eq!(inbound.arriving_since(), Some(second), "a ping between");
        inbound.took(&[0x80, 0x80, 0, 0, 0, 0]);
        assert_eq!(inbound.arriving_since(), None, "its last fragment");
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

    /// A PROXY v2 header round-trips, and every malformed one is named, needs more bytes, or is
    /// not a header: never a panic, never a read past the buffer or the bound.
    #[test]
    fn proxy_headers_are_parsed_or_refused_without_panic() {
        let v4 = proxy_header(
            "198.51.100.7:51000".parse().unwrap(),
            "10.1.2.3:20217".parse().unwrap(),
            &TEST_TOKEN,
        );
        assert_eq!(
            parse_proxy(&v4),
            Proxy::Header {
                len: 28 + 35,
                src: Some("198.51.100.7:51000".parse().unwrap()),
                token: Some(TEST_TOKEN.0),
            }
        );
        let v6 = proxy_header(
            "[2001:db8::7]:443".parse().unwrap(),
            "[2001:db8::1]:443".parse().unwrap(),
            &TEST_TOKEN,
        );
        assert_eq!(
            parse_proxy(&v6),
            Proxy::Header {
                len: 52 + 35,
                src: Some("[2001:db8::7]:443".parse().unwrap()),
                token: Some(TEST_TOKEN.0),
            }
        );
        // the TLVs: none, one of another type passed over, a token of another length or a
        // second token refused, one cut short refused
        let (src, dst) = (
            "198.51.100.7:1".parse().unwrap(),
            "10.1.2.3:2".parse().unwrap(),
        );
        assert_eq!(
            parse_proxy(&proxy_header_with(src, dst, None)),
            Proxy::Header {
                len: 28,
                src: Some(src),
                token: None
            }
        );
        let mut other = proxy_header_with(src, dst, None);
        other.extend_from_slice(&[0x04, 0, 2, 9, 9]); // PP2_TYPE_NOOP
        other[15] += 5;
        let mut tail = proxy_header(src, dst, &TEST_TOKEN);
        tail.extend_from_slice(&[0x04, 0, 0]);
        tail[15] += 3;
        assert_eq!(
            parse_proxy(&other),
            Proxy::Header {
                len: 33,
                src: Some(src),
                token: None
            }
        );
        assert!(matches!(
            parse_proxy(&tail),
            Proxy::Header { token: Some(_), .. }
        ));
        let mut twice = proxy_header(src, dst, &TEST_TOKEN);
        twice.extend_from_within(28..);
        twice[15] += 35;
        for (what, h) in [
            ("a short token", proxy_header_with(src, dst, Some(&[7; 31]))),
            ("two tokens", twice),
            ("a TLV cut short", {
                let mut h = proxy_header_with(src, dst, None);
                h.extend_from_slice(&[0xE0, 0, 32, 1]);
                h[15] += 4;
                h
            }),
        ] {
            assert!(matches!(parse_proxy(&h), Proxy::Invalid(_)), "{what}");
        }
        // bytes after the header are not the header's
        let mut more = v4.clone();
        more.extend_from_slice(&[22, 3, 1]);
        assert_eq!(parse_proxy(&more), parse_proxy(&v4));
        for n in 0..v4.len() {
            assert!(matches!(parse_proxy(&v4[..n]), Proxy::Need(_)), "{n} bytes");
        }
        let with = |at: usize, byte: u8| {
            let mut h = v4.clone();
            h[at] = byte;
            h
        };
        let mut local = v4.clone();
        local[12] = 0x20;
        assert_eq!(
            parse_proxy(&local),
            Proxy::Header {
                len: 28 + 35,
                src: None,
                token: None
            }
        );
        for (what, h) in [
            ("version 1", with(12, 0x11)),
            ("unknown command", with(12, 0x22)),
            ("unknown family", with(13, 0x31)),
            ("UDP", with(13, 0x12)),
        ] {
            assert!(matches!(parse_proxy(&h), Proxy::Invalid(_)), "{what}");
        }
        let mut short = v4[..16].to_vec();
        short[14] = 0;
        short[15] = 4;
        short.extend_from_slice(&[1, 2, 3, 4]);
        assert!(
            matches!(parse_proxy(&short), Proxy::Invalid(_)),
            "addresses cut short"
        );
        let mut long = v4[..16].to_vec();
        long[14] = 0x03;
        assert!(
            matches!(parse_proxy(&long), Proxy::Invalid(_)),
            "longer than the bound"
        );
        assert_eq!(parse_proxy(&[22, 3, 1, 0, 200]), Proxy::None);
        assert_eq!(parse_proxy(b"GET / HTTP/1.1"), Proxy::None);
        // random tails behind the signature, and random bytes
        use rand::RngExt;
        let mut r = rand::rng();
        for _ in 0..20_000 {
            let mut b = if r.random_bool(0.8) {
                PROXY_SIGNATURE.to_vec()
            } else {
                vec![]
            };
            let n = r.random_range(0..300);
            b.extend((0..n).map(|_| r.random::<u8>()));
            match parse_proxy(&b) {
                Proxy::Header { len, .. } => assert!(len <= b.len() && len <= MAX_PROXY_HEADER),
                Proxy::Need(len) => assert!(len > b.len() && len <= MAX_PROXY_HEADER),
                Proxy::None | Proxy::Invalid(_) => {}
            }
        }
    }

    /// On the front's listener a connection is counted by the address its PROXY header names;
    /// one from anywhere but this host is closed.
    #[tokio::test]
    async fn the_per_source_cap_counts_the_address_a_proxy_header_names() {
        let (frames, _store) = frames(Limits {
            open_per_source: 1,
            ..LIMITS
        });
        let addr = serve_proxied(&frames).await;
        let header = |src: &str| proxy_header(src.parse().unwrap(), addr, &TEST_TOKEN);
        let mut held = tcp_from(addr, "127.0.0.1").await;
        held.write_all(&header("198.51.100.7:40000")).await.unwrap();
        assert!(!closed_within(&mut held, Duration::from_millis(300)).await);
        let mut same = tcp_from(addr, "127.0.0.1").await;
        same.write_all(&header("198.51.100.7:40001")).await.unwrap();
        assert!(
            closed_within(&mut same, Duration::from_secs(2)).await,
            "the named source holds its place"
        );
        let mut other = tcp_from(addr, "127.0.0.1").await;
        other
            .write_all(&header("198.51.100.8:40000"))
            .await
            .unwrap();
        other
            .write_all(b"GET /nothing HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut out = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), other.read_to_end(&mut out))
            .await
            .unwrap()
            .unwrap();
        assert!(
            out.starts_with(b"HTTP/1.1 404"),
            "{}",
            String::from_utf8_lossy(&out)
        );
        // from an address that is not this host's own: refused
        let mut forged = tcp_from(addr, "127.0.0.2").await;
        forged
            .write_all(&header("198.51.100.9:40000"))
            .await
            .unwrap();
        assert!(closed_within(&mut forged, Duration::from_secs(2)).await);
        // and a malformed one from the host
        let mut bad = tcp_from(addr, "127.0.0.1").await;
        let mut h = header("198.51.100.10:1");
        h[12] = 0x11;
        bad.write_all(&h).await.unwrap();
        assert!(closed_within(&mut bad, Duration::from_secs(2)).await);
        drop(held);
    }

    /// On the front's listener a PROXY header from this host's own address that does not carry
    /// the front's token is refused: any process on the host can connect from that address (a
    /// guest's connection through pasta among them), and such a header could name any viewer.
    #[tokio::test]
    async fn a_proxy_header_without_the_fronts_token_is_refused() {
        let (frames, _store) = frames(LIMITS);
        let addr = serve_proxied(&frames).await;
        let request = b"GET /nothing HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
        let answer = |mut c: TcpStream, first: Vec<u8>| async move {
            c.write_all(&first).await.unwrap();
            c.write_all(request).await.unwrap();
            let mut out = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(2), c.read_to_end(&mut out)).await;
            out
        };
        let src: SocketAddr = "198.51.100.7:40000".parse().unwrap();
        let from_host = || tcp_from(addr, "127.0.0.1");
        let without = answer(from_host().await, proxy_header_with(src, addr, None)).await;
        assert!(
            without.is_empty(),
            "a header with no token was served: {}",
            String::from_utf8_lossy(&without)
        );
        let wrong = proxy_header(src, addr, &FrontToken([8; 32]));
        let wrong = answer(from_host().await, wrong).await;
        assert!(
            wrong.is_empty(),
            "a header with another token was served: {}",
            String::from_utf8_lossy(&wrong)
        );
        let right = answer(from_host().await, proxy_header(src, addr, &TEST_TOKEN)).await;
        assert!(
            right.starts_with(b"HTTP/1.1 404"),
            "{}",
            String::from_utf8_lossy(&right)
        );
    }

    /// New connections from many sources together are limited too: past a burst of 2048 at one
    /// instant, a connection from a source never seen before is refused, whatever its own
    /// bucket holds.
    #[test]
    fn new_connections_past_the_rate_across_sources_are_refused() {
        let a = Admission::new(100_000, 64);
        let t0 = tokio::time::Instant::now();
        let ip = |i: u32| -> IpAddr {
            format!("2001:db8:{:x}:{:x}::1", i >> 16, i & 0xffff)
                .parse()
                .unwrap()
        };
        let mut held = Vec::new();
        for i in 0..2048 {
            held.push(a.admit_at(ip(i), t0).expect("within the burst"));
        }
        assert_eq!((NEW_PER_SECOND_ALL, NEW_BURST_ALL), (256.0, 2048.0));
        assert!(
            matches!(a.admit_at(ip(2048), t0), Err(Full::RateAll)),
            "a connection from a new source past the burst across sources was admitted"
        );
        // 256 a second after it: 1/256 s later one more, and not two
        let t1 = t0 + Duration::from_micros(1_000_000 / 256 + 1);
        held.push(a.admit_at(ip(2049), t1).expect("refilled"));
        assert!(matches!(a.admit_at(ip(2050), t1), Err(Full::RateAll)));
        // the proxied listener's admission at accept takes from the same bucket
        assert!(matches!(a.admit_total(t1), Err(Full::RateAll)));
    }

    /// A source opens a burst of connections and then at its rate; past it a connection is
    /// refused. A table of sources full forgets the first seen.
    #[test]
    fn new_connections_past_a_sources_rate_are_refused() {
        assert_eq!((NEW_PER_SECOND, NEW_BURST), (16.0, 64.0));
        let a = Admission::with_rate(1000, 1000, 2.0, 3.0, 2);
        let t0 = tokio::time::Instant::now();
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let mut held = Vec::new();
        for _ in 0..3 {
            held.push(a.admit_at(ip("198.51.100.1"), t0).unwrap());
        }
        assert_eq!(a.admit_at(ip("198.51.100.1"), t0).err(), Some(Full::Rate));
        // half a second at 2 a second is one more
        held.push(
            a.admit_at(ip("198.51.100.1"), t0 + Duration::from_millis(500))
                .unwrap(),
        );
        assert_eq!(
            a.admit_at(ip("198.51.100.1"), t0 + Duration::from_millis(500))
                .err(),
            Some(Full::Rate)
        );
        // one /64 is one source
        held.push(a.admit_at(ip("2001:db8:1:2::1"), t0).unwrap());
        held.push(a.admit_at(ip("2001:db8:1:2::2"), t0).unwrap());
        held.push(a.admit_at(ip("2001:db8:1:2::3"), t0).unwrap());
        assert_eq!(
            a.admit_at(ip("2001:db8:1:2::4"), t0).err(),
            Some(Full::Rate)
        );
        // two sources remembered: a third forgets the first
        held.push(a.admit_at(ip("198.51.100.3"), t0).unwrap());
        assert!(a.rate.lock().unwrap().map.len() <= 2);
        assert!(a
            .admit_at(ip("198.51.100.1"), t0 + Duration::from_millis(500))
            .is_ok());
        // relay addresses are not rated (the front names its viewers)
        for _ in 0..10 {
            held.push(a.admit_at(ip("10.0.0.1"), t0).unwrap());
        }
    }

    /// Each accepted socket's buffers are fixed; the kernel doubles what is set.
    #[tokio::test]
    async fn an_accepted_sockets_buffers_are_fixed() {
        use std::os::fd::AsRawFd;
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let _c = TcpStream::connect(l.local_addr().unwrap()).await.unwrap();
        let (s, _) = l.accept().await.unwrap();
        fix_buffers(&s).unwrap();
        let get_at = |level, option| {
            let mut v: libc::c_int = 0;
            let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            // SAFETY: an int option into an int of the length given.
            let r = unsafe {
                libc::getsockopt(
                    s.as_raw_fd(),
                    level,
                    option,
                    (&mut v as *mut libc::c_int).cast(),
                    &mut len,
                )
            };
            assert_eq!(r, 0, "{}", io::Error::last_os_error());
            v as usize
        };
        let get = |option| get_at(libc::SOL_SOCKET, option);
        assert_eq!(get(libc::SO_SNDBUF), 2 * SEND_BUFFER);
        assert_eq!(get(libc::SO_RCVBUF), 2 * RECEIVE_BUFFER);
        // a viewer gone without a FIN is found by keepalive, not only by a send that stalls
        // (#2160)
        assert_eq!(get(libc::SO_KEEPALIVE), 1);
        let tcp = |option| get_at(libc::IPPROTO_TCP, option);
        assert_eq!(tcp(libc::TCP_KEEPIDLE) as u64, KEEPALIVE_IDLE.as_secs());
        assert_eq!(
            tcp(libc::TCP_KEEPINTVL) as u64,
            KEEPALIVE_INTERVAL.as_secs()
        );
        assert_eq!(tcp(libc::TCP_KEEPCNT) as u32, KEEPALIVE_PROBES);
        assert_eq!(
            tcp(libc::TCP_USER_TIMEOUT) as u128,
            USER_TIMEOUT.as_millis()
        );
        // the accept loop fixes them before it admits anything
        let source = include_str!("wire.rs");
        let serve = &source[source.find("pub async fn serve(").unwrap()..];
        assert!(
            serve.find("if let Err(e) = fix_buffers(&tcp) {").unwrap()
                < serve.find("admission.admit_total(").unwrap()
        );
        // a setsockopt that fails is an error, and the accept loop closes that connection
        let (r, _w) = nix::unistd::pipe().unwrap();
        use std::os::fd::AsFd;
        assert!(set_buffers(r.as_fd(), SEND_BUFFER, RECEIVE_BUFFER).is_err());
        let refused = &serve[serve.find("if let Err(e) = fix_buffers(&tcp) {").unwrap()..];
        assert!(refused[..refused.find('}').unwrap()].contains("continue;"));
    }

    /// The front's listener takes a connection only from this host and only with a PROXY
    /// header naming a viewer; any other listener takes none, and counts a connection from this
    /// host by its own address like any other.
    #[tokio::test]
    async fn only_the_fronts_listener_takes_a_proxy_header_and_it_takes_nothing_else() {
        let (frames, _store) = frames(Limits {
            open_per_source: 1,
            ..LIMITS
        });
        let get = b"GET /nothing HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
        let proxied = serve_proxied(&frames).await;
        // no header from this host
        let mut bare = tcp_from(proxied, "127.0.0.1").await;
        bare.write_all(get).await.unwrap();
        let mut out = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(2), bare.read_to_end(&mut out)).await;
        assert!(
            out.is_empty(),
            "answered without a header: {}",
            String::from_utf8_lossy(&out)
        );
        // a LOCAL header (no viewer)
        let mut local = tcp_from(proxied, "127.0.0.1").await;
        let mut h = proxy_header("198.51.100.7:1".parse().unwrap(), proxied, &TEST_TOKEN);
        h[12] = 0x20;
        local.write_all(&h).await.unwrap();
        assert!(closed_within(&mut local, Duration::from_secs(2)).await);
        // the plain listener: a header from this host is refused
        let plain = serve(&frames).await;
        let mut with = tcp_from(plain, "127.0.0.1").await;
        with.write_all(&proxy_header(
            "198.51.100.7:1".parse().unwrap(),
            plain,
            &TEST_TOKEN,
        ))
        .await
        .unwrap();
        assert!(closed_within(&mut with, Duration::from_secs(2)).await);
        // and without one it is served, counted against its own address's cap of 1
        let mut held = tcp_from(plain, "127.0.0.1").await;
        held.write_all(b"GET /nothing HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let mut b = [0u8; 12];
        held.read_exact(&mut b).await.unwrap();
        assert_eq!(&b, b"HTTP/1.1 404");
        let mut second = tcp_from(plain, "127.0.0.1").await;
        assert!(
            closed_within(&mut second, Duration::from_secs(2)).await,
            "a second connection from this host's address past its cap was kept"
        );
        drop(held);
    }

    /// The PROXY header and the TLS handshake share one deadline: a header sent at 0.6 of it
    /// leaves the handshake the rest.
    #[tokio::test]
    async fn the_header_and_the_handshake_share_one_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let ck = rcgen::generate_simple_self_signed(vec!["frames.example.test".into()]).unwrap();
        let file = dir.path().join("tls.json");
        std::fs::write(
            &file,
            serde_json::json!({"cert": ck.cert.pem(), "key": ck.signing_key.serialize_pem()})
                .to_string(),
        )
        .unwrap();
        let certs = crate::fleet::renders::frames::load_certificate(&file).unwrap();
        let (frames, _store) = frames(Limits {
            deadlines: Deadlines {
                handshake: Duration::from_secs(1),
                ..DEADLINES
            },
            ..LIMITS
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { frames.serve(listener, Some(certs), Some(TEST_TOKEN)).await });
        let started = tokio::time::Instant::now();
        let mut c = tcp_from(addr, "127.0.0.1").await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        c.write_all(&proxy_header(
            "198.51.100.7:1".parse().unwrap(),
            addr,
            &TEST_TOKEN,
        ))
        .await
        .unwrap();
        // the ClientHello's first bytes, then nothing
        c.write_all(&[0x16, 0x03, 0x01]).await.unwrap();
        assert!(closed_within(&mut c, Duration::from_secs(3)).await);
        let took = started.elapsed();
        assert!(
            took < Duration::from_millis(1400),
            "closed after {took:?}: the handshake had a deadline of its own"
        );
        assert_eq!(DEADLINES.handshake, Duration::from_secs(10));
    }
}
