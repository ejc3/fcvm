//! Transparent egress proxy: intercepts outbound TCP via iptables REDIRECT,
//! tunnels over a single multiplexed vsock connection to host-side relay.
//!
//! Architecture:
//!   Guest app → kernel TCP → iptables REDIRECT → this proxy → vsock mux → host relay → internet
//!
//! All TCP connections share ONE vsock connection, multiplexed by stream_id.
//! Frame format: [stream_id(4)][type(1)][flags(1)][payload_len(4)] + payload
//!
//! Supports both IPv4 and IPv6:
//!   - IPv4: iptables REDIRECT + SO_ORIGINAL_DST
//!   - IPv6: ip6tables REDIRECT + IP6T_SO_ORIGINAL_DST
//!
//! Backpressure: The writer channel is bounded. When the vsock is congested,
//! send_frame().await blocks, which blocks the TCP read loop, which triggers
//! TCP flow control back to the source. This prevents unbounded memory growth.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use dashmap::DashMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

use crate::vsock::{VsockReadHalf, VsockStream, VsockWriteHalf, EGRESS_PROXY_PORT, HOST_CID};

/// How long the start of the agent waits for the proxy's first connection before it gives the
/// launch up. A proxy that cannot start ends the wait at once, so this bounds only a program or
/// a connect that hangs. What the wait takes is the guest's share of the host's CPUs: in 60
/// guests of two vCPUs that boot at once on 16 host CPUs it was 1.4 to 2.0 s at the median and
/// 6.4 s in the slowest of 2,400 boots. This is about five times that.
pub const FIRST_CONNECT_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Wait for egress proxy generation to exceed `threshold`, with timeout.
///
/// Used after snapshot restore to confirm the proxy has reconnected its vsock.
/// If the proxy already reconnected, `wait_for` returns immediately (watch retains value).
pub async fn wait_for_egress_gen(
    rx: &watch::Receiver<u64>,
    threshold: u64,
    timeout: std::time::Duration,
    context: &str,
) -> anyhow::Result<()> {
    let mut rx = rx.clone();
    match tokio::time::timeout(timeout, async {
        rx.wait_for(|&v| v > threshold).await.map(|_| ())
    })
    .await
    {
        Ok(Ok(())) => {
            // `wait_for` may return the retained matching value even after every
            // sender has gone away. A matching generation from a dead proxy is
            // not readiness: the restored workload would publish with no owner
            // left to carry its next egress stream.
            if rx.has_changed().is_err() {
                anyhow::bail!(
                    "egress proxy generation publisher stopped after reaching generation {} ({context})",
                    *rx.borrow()
                );
            }
            eprintln!("[fc-agent] egress proxy {} (gen={})", context, *rx.borrow());
            Ok(())
        }
        Ok(Err(_)) => anyhow::bail!(
            "egress proxy generation publisher stopped before generation exceeded {threshold} ({context})"
        ),
        Err(_) => anyhow::bail!(
            "egress proxy {context} timed out after {:?} waiting for generation to exceed {threshold} (current={})",
            timeout,
            *rx.borrow()
        ),
    }
}

/// Guest-side iptables REDIRECT target port.
///
/// `pub(crate)` because network.rs must EXCLUDE it from `--publish`: a DNAT to
/// this port hands external clients the host-side relay. Importing it rather
/// than repeating the literal means moving this value moves the exclusion too.
pub(crate) const PROXY_LISTEN_PORT: u16 = 12345;

/// Linux SO_ORIGINAL_DST constant (from linux/netfilter_ipv4.h).
const SO_ORIGINAL_DST: libc::c_int = 80;

/// Linux IP6T_SO_ORIGINAL_DST constant (from linux/netfilter_ipv6/ip6_tables.h).
/// Same numeric value as SO_ORIGINAL_DST but used with SOL_IPV6.
const IP6T_SO_ORIGINAL_DST: libc::c_int = 80;

/// Frame header size: stream_id(4) + type(1) + flags(1) + payload_len(4) = 10
const FRAME_HEADER_SIZE: usize = 10;

/// Max DATA frame payload — 32KB prevents head-of-line blocking.
const MAX_DATA_PAYLOAD: usize = 32 * 1024;

/// Writer channel capacity. At 32KB per DATA frame, 1024 slots = max 32MB buffered.
/// Provides enough burst capacity while preventing unbounded memory growth.
const WRITER_CHANNEL_CAPACITY: usize = 1024;

/// Max frame payload we'll accept. Anything larger is a protocol error
/// (prevents OOM from malformed frames claiming enormous payloads).
const MAX_FRAME_PAYLOAD: usize = MAX_DATA_PAYLOAD + 1024;

// Frame types
const FRAME_OPEN: u8 = 1;
const FRAME_DATA: u8 = 2;
const FRAME_CLOSE: u8 = 3;
const FRAME_RST: u8 = 4;
const FRAME_OPEN_OK: u8 = 5;
const FRAME_OPEN_FAIL: u8 = 6;

// Address family constants for OPEN frame
const AF_INET: u8 = 0x04;
const AF_INET6: u8 = 0x06;

/// Per-stream channel sender for routing incoming frames from vsock reader.
/// Unbounded because the vsock reader must never block (would cause HOL blocking
/// across all streams). Backpressure comes from the bounded writer channel upstream.
type StreamSender = mpsc::UnboundedSender<(u8, Vec<u8>)>; // (frame_type, payload)

/// Shared state for the multiplexed proxy.
struct ProxyState {
    /// Maps stream_id → sender for routing incoming frames to per-stream handlers.
    streams: DashMap<u32, StreamSender>,
    /// Bounded channel to the single vsock writer task. When full, send_frame()
    /// blocks, propagating backpressure to TCP reads via flow control.
    writer_tx: mpsc::Sender<Vec<u8>>,
    /// Monotonically increasing stream ID counter.
    next_stream_id: AtomicU32,
}

impl ProxyState {
    /// Serialize and send a frame via the bounded writer channel.
    /// Blocks when the channel is full, providing backpressure.
    /// Returns false if the channel is closed (vsock writer died).
    async fn send_frame(&self, stream_id: u32, frame_type: u8, payload: &[u8]) -> bool {
        self.writer_tx
            .send(encode_frame(stream_id, frame_type, payload))
            .await
            .is_ok()
    }
}

fn encode_frame(stream_id: u32, frame_type: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(FRAME_HEADER_SIZE + payload.len());
    frame.extend_from_slice(&stream_id.to_le_bytes());
    frame.push(frame_type);
    frame.push(0); // flags
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(payload);
    frame
}

/// The payload of an OPEN frame: the destination the host dials for a stream.
fn open_payload(address: IpAddr, port: u16) -> Vec<u8> {
    match address {
        IpAddr::V4(ip) => {
            // [family(1)][ip(4)][port(2)] = 7 bytes
            let mut buf = [0u8; 7];
            buf[0] = AF_INET;
            buf[1..5].copy_from_slice(&ip.octets());
            buf[5..7].copy_from_slice(&port.to_be_bytes());
            buf.to_vec()
        }
        IpAddr::V6(ip) => {
            // [family(1)][ip(16)][port(2)] = 19 bytes
            let mut buf = [0u8; 19];
            buf[0] = AF_INET6;
            buf[1..17].copy_from_slice(&ip.octets());
            buf[17..19].copy_from_slice(&port.to_be_bytes());
            buf.to_vec()
        }
    }
}

/// Milliseconds since fc-agent first asked, the clock the stream records use.
pub(crate) fn activity_now_ms() -> u64 {
    static EPOCH: std::sync::LazyLock<std::time::Instant> =
        std::sync::LazyLock::new(std::time::Instant::now);
    EPOCH.elapsed().as_millis() as u64
}

/// What one redirected connection has carried, so a stalled pull can say whether its
/// request left the guest and whether a reply came back. On 2026-11-13 a CI pull printed
/// "Trying to pull" and then nothing for 117 s, and no log recorded where its request was.
/// Times are `activity_now_ms() + 1`; 0 means never.
pub(crate) struct StreamActivity {
    stream_id: u32,
    dest: SocketAddr,
    opened_ms: u64,
    open_ok: std::sync::atomic::AtomicBool,
    to_host: std::sync::atomic::AtomicU64,
    from_host: std::sync::atomic::AtomicU64,
    last_to_host_ms: std::sync::atomic::AtomicU64,
    last_from_host_ms: std::sync::atomic::AtomicU64,
    /// Which way the latest bytes went ([`SENT`] or [`RECEIVED`], 0 before any). The
    /// millisecond stamps cannot order a request written in the millisecond its
    /// predecessor's reply arrived.
    last_direction: std::sync::atomic::AtomicU8,
}

/// [`StreamActivity::last_direction`]: bytes went to the host.
const SENT: u8 = 1;
/// [`StreamActivity::last_direction`]: bytes came back from the host.
const RECEIVED: u8 = 2;

/// Every redirected connection that is still open, across sessions.
static OPEN_STREAMS: std::sync::LazyLock<DashMap<u64, Arc<StreamActivity>>> =
    std::sync::LazyLock::new(DashMap::new);
static NEXT_ACTIVITY_KEY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Removes its stream from `OPEN_STREAMS` on every exit path of the connection.
struct OpenStream {
    key: u64,
    activity: Arc<StreamActivity>,
}

impl OpenStream {
    fn register(stream_id: u32, dest: SocketAddr) -> Self {
        let activity = Arc::new(StreamActivity {
            stream_id,
            dest,
            opened_ms: activity_now_ms() + 1,
            open_ok: Default::default(),
            to_host: Default::default(),
            from_host: Default::default(),
            last_to_host_ms: Default::default(),
            last_from_host_ms: Default::default(),
            last_direction: Default::default(),
        });
        let key = NEXT_ACTIVITY_KEY.fetch_add(1, Ordering::Relaxed);
        OPEN_STREAMS.insert(key, activity.clone());
        Self { key, activity }
    }
}

impl Drop for OpenStream {
    fn drop(&mut self) {
        OPEN_STREAMS.remove(&self.key);
    }
}

impl StreamActivity {
    fn record(&self, direction: u8, n: usize) {
        let (counter, last) = if direction == SENT {
            (&self.to_host, &self.last_to_host_ms)
        } else {
            (&self.from_host, &self.last_from_host_ms)
        };
        counter.fetch_add(n as u64, Ordering::Relaxed);
        last.store(activity_now_ms() + 1, Ordering::Relaxed);
        self.last_direction.store(direction, Ordering::Relaxed);
    }

    fn describe(&self, now_ms: u64) -> String {
        let ago = |stamp: u64| {
            if stamp == 0 {
                "never".to_string()
            } else {
                format!(
                    "{:.1}s ago",
                    now_ms.saturating_sub(stamp - 1) as f64 / 1000.0
                )
            }
        };
        let to_host_ms = self.last_to_host_ms.load(Ordering::Relaxed);
        let from_host_ms = self.last_from_host_ms.load(Ordering::Relaxed);
        let state = if !self.open_ok.load(Ordering::Relaxed) {
            "awaiting OPEN_OK"
        } else if self.last_direction.load(Ordering::Relaxed) == SENT {
            "awaiting a reply"
        } else {
            "relaying"
        };
        format!(
            "stream {} to {} {state} for {:.1}s: sent {} B (last {}), received {} B (last {})",
            self.stream_id,
            self.dest,
            now_ms.saturating_sub(self.opened_ms - 1) as f64 / 1000.0,
            self.to_host.load(Ordering::Relaxed),
            ago(to_host_ms),
            self.from_host.load(Ordering::Relaxed),
            ago(from_host_ms),
        )
    }
}

/// One line describing every open egress stream, oldest first and at most eight, or
/// saying there are none: the guest half of what a stalled pull reports.
pub(crate) fn open_streams_report(now_ms: u64) -> String {
    const SHOWN: usize = 8;
    let mut streams: Vec<Arc<StreamActivity>> = OPEN_STREAMS
        .iter()
        .map(|entry| entry.value().clone())
        .collect();
    if streams.is_empty() {
        return "no egress proxy stream is open".to_string();
    }
    streams.sort_by_key(|stream| stream.opened_ms);
    let total = streams.len();
    let mut line = format!("{total} egress proxy stream(s) open: ");
    let described: Vec<String> = streams
        .iter()
        .take(SHOWN)
        .map(|stream| stream.describe(now_ms))
        .collect();
    line.push_str(&described.join("; "));
    if total > SHOWN {
        line.push_str(&format!("; and {} more", total - SHOWN));
    }
    line
}

/// Set up iptables/ip6tables REDIRECT rules and start the transparent proxy listener.
///
/// `gen_tx` is a watch channel sender incremented after each successful vsock connect.
/// Waiters use `wait_for(|&v| v > captured)` to detect reconnection — if the proxy
/// already reconnected, the check returns immediately (watch retains latest value).
///
/// No external reconnect signal is needed: after snapshot restore, the kernel sets
/// EPOLLERR on all vsock fds. `VsockStream::wait_for_error()` detects this via
/// `Interest::ERROR`, which fires the select! arm and ends the session naturally.
pub async fn run_egress_proxy(gen_tx: watch::Sender<u64>, gateway: GatewayAtStart) {
    // Bind on both IPv4 and IPv6 loopback so we catch redirected traffic from both stacks.
    // ip6tables REDIRECT sends IPv6 traffic to [::1]:PROXY_LISTEN_PORT.
    //
    // Bind BEFORE installing any REDIRECT rule: a rule pointing at a port nothing
    // listens on turns every redirected guest connection into an immediate refusal.
    //
    // Use TcpSocket to set a large listen backlog (8192 instead of default 128).
    // With 8000+ concurrent connections, the default backlog causes accept queue
    // overflow and connection drops under load.
    //
    // The listeners outlive the agent: an agent before this one may have left them in
    // systemd's descriptor store, and one this agent binds goes there (`crate::fdstore`),
    // so a connection made while no agent runs waits for the next one instead of meeting
    // a REDIRECT to a port nothing listens on (#2305).
    let listener_v4 = match kept_listener(
        &SystemdStore,
        crate::fdstore::EGRESS_PROXY_V4,
        "127.0.0.1",
        PROXY_LISTEN_PORT,
        false,
    )
    .await
    {
        Ok(l) => {
            eprintln!(
                "[fc-agent] egress proxy listening on 127.0.0.1:{} (backlog=8192)",
                PROXY_LISTEN_PORT
            );
            l
        }
        Err(e) => {
            eprintln!(
                "[fc-agent] WARNING: failed to bind egress proxy on 127.0.0.1:{}: {} (egress proxy disabled)",
                PROXY_LISTEN_PORT, e
            );
            return;
        }
    };

    if let Err(error) = start_family(Family::V4, gateway, &crate::retired_address::run) {
        eprintln!("[fc-agent] WARNING: {error:#}, egress proxy disabled");
        return;
    }

    let listener_v6 = match kept_listener(
        &SystemdStore,
        crate::fdstore::EGRESS_PROXY_V6,
        "::1",
        PROXY_LISTEN_PORT,
        true,
    )
    .await
    {
        Ok(l) => {
            eprintln!(
                "[fc-agent] egress proxy listening on [::1]:{} (backlog=8192)",
                PROXY_LISTEN_PORT
            );
            // Only redirect IPv6 once its listener exists; failure leaves IPv6 unproxied
            // rather than redirected to a port nothing listens on.
            if let Err(error) = start_family(Family::V6, gateway, &crate::retired_address::run) {
                eprintln!("[fc-agent] WARNING: {error:#} (IPv6 proxy disabled)");
            }
            Some(l)
        }
        Err(e) => {
            eprintln!(
                "[fc-agent] WARNING: failed to bind egress proxy on [::1]:{}: {} (IPv6 proxy disabled)",
                PROXY_LISTEN_PORT, e
            );
            None
        }
    };

    let mut count: u64 = 0;

    failpoint::hit_async("launch.egress_pre_connect").await;
    loop {
        // Connect vsock and run multiplexed proxy until connection dies
        let vsock = match VsockStream::connect(HOST_CID, EGRESS_PROXY_PORT) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[fc-agent] egress proxy vsock connect failed: {}", e);
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
        };
        count += 1;
        eprintln!("[fc-agent] egress proxy vsock connected (gen={})", count);
        let _ = gen_tx.send(count);

        let ended = run_mux_session(&listener_v4, listener_v6.as_ref(), vsock).await;

        eprintln!("[fc-agent] egress proxy vsock disconnected, reconnecting...");
        reset_in_background(ended);
    }
}

/// Start the reset of an ended session's streams and return at once. Returns whether there
/// was anything to reset.
///
/// A restore waits 5 s for the reconnect that follows this call and fails closed without
/// it, and a restored clone can hold thousands of streams: the walk over about 4,500 of
/// them has taken up to 31 s there. The reset runs on a thread of its own and not on the
/// blocking pool, where it would queue behind exec handshakes and where a thread the pool
/// cannot start panics the proxy's task.
fn reset_in_background(ended: Arc<ProxyState>) -> bool {
    // A session that opened no stream has none to reset. The counter is read, not the
    // map: asking the map takes its locks.
    if ended.next_stream_id.load(Ordering::Relaxed) == 1 {
        return false;
    }
    let inline = ended.clone();
    let reset = move || {
        let started = std::time::Instant::now();
        let reset = reset_streams(&ended);
        eprintln!(
            "[fc-agent] egress proxy reset {reset} streams of the ended session in {}ms",
            started.elapsed().as_millis()
        );
    };
    let thread = std::thread::Builder::new().name("egress-reset".to_string());
    if let Err(e) = thread.spawn(reset) {
        eprintln!(
            "[fc-agent] WARNING: no thread for the egress proxy's stream reset ({e}); resetting before the reconnect"
        );
        reset_streams(&inline);
    }
    true
}

/// Send RST to every stream of a session whose vsock connection has died, and forget them.
/// Returns how many there were.
fn reset_streams(state: &ProxyState) -> usize {
    take_streams(state, |stream| {
        let _ = stream.send((FRAME_RST, Vec::new()));
    })
}

/// Remove every stream from the map and hand each to `each`, with no lock of the map held
/// while `each` runs. Returns how many there were.
///
/// A handler that ends on its own removes its entry (`handle_redirected_connection`), on a
/// runtime worker, and waits for the entry's shard if this walk holds it. So the ids are
/// read first and each stream is then removed by id: iterating the map would keep a shard
/// locked across every stream in it.
fn take_streams(state: &ProxyState, mut each: impl FnMut(StreamSender)) -> usize {
    let ids: Vec<u32> = state.streams.iter().map(|entry| *entry.key()).collect();
    let mut taken = 0;
    for id in ids {
        if let Some((_, stream)) = state.streams.remove(&id) {
            each(stream);
            taken += 1;
        }
    }
    taken
}

/// Run a single multiplexed session over one vsock connection.
/// Returns the session's state when the vsock connection dies (reader/writer error or
/// EPOLLERR). Its streams are still open: the caller starts their reset
/// ([`reset_in_background`]).
async fn run_mux_session(
    listener_v4: &TcpListener,
    listener_v6: Option<&TcpListener>,
    vsock: VsockStream,
) -> Arc<ProxyState> {
    let (writer_tx, writer_rx) = mpsc::channel::<Vec<u8>>(WRITER_CHANNEL_CAPACITY);
    let state = Arc::new(ProxyState {
        streams: DashMap::new(),
        writer_tx,
        next_stream_id: AtomicU32::new(1),
    });

    let (vsock_read, vsock_write) = vsock.split();

    // Writer task: drains channel and writes frames to vsock
    let writer_handle = tokio::spawn(vsock_writer(writer_rx, vsock_write));

    // Reader task: reads frames from vsock and routes to per-stream handlers
    let reader_state = state.clone();
    let reader_handle = tokio::spawn(vsock_reader(vsock_read, reader_state));

    // Accept loop: runs inline until vsock dies (via select!)
    let accept_state = state.clone();
    let accept_loop = async {
        loop {
            // Accept from both IPv4 and IPv6 listeners
            let client = if let Some(v6) = listener_v6 {
                tokio::select! {
                    result = listener_v4.accept() => result,
                    result = v6.accept() => result,
                }
            } else {
                listener_v4.accept().await
            };

            match client {
                Ok((client, _)) => {
                    let s = accept_state.clone();
                    tokio::spawn(async move {
                        if let Err(e) = handle_redirected_connection(client, s).await {
                            eprintln!("[fc-agent] egress proxy connection error: {}", e);
                        }
                    });
                }
                Err(e) => {
                    eprintln!("[fc-agent] WARNING: egress proxy accept error: {}", e);
                }
            }
        }
    };

    // Wait for reader/writer to finish (vsock died) or EPOLLERR (transport reset).
    // After snapshot restore, the kernel sets EPOLLERR on all vsock fds.
    // wait_for_error() detects this via Interest::ERROR — tokio's poll_read_ready
    // misses EPOLLERR (Direction::Read mask excludes ERROR), but Interest::ERROR
    // catches it natively. This fires before the reader/writer notice, providing
    // instant session teardown without external signals.
    let session_start = std::time::Instant::now();
    tokio::select! {
        _ = reader_handle => {
            eprintln!("[fc-agent] egress proxy session ended: reader exited ({}ms since session start)", session_start.elapsed().as_millis());
        },
        _ = writer_handle => {
            eprintln!("[fc-agent] egress proxy session ended: writer exited ({}ms since session start)", session_start.elapsed().as_millis());
        },
        _ = accept_loop => {
            eprintln!("[fc-agent] egress proxy session ended: accept loop exited ({}ms since session start)", session_start.elapsed().as_millis());
        },
        _ = vsock.wait_for_error() => {
            eprintln!("[fc-agent] egress proxy session ended: vsock EPOLLERR (transport reset) ({}ms since session start)", session_start.elapsed().as_millis());
        },
    }

    state
}

/// Writer task: reads serialized frames from channel and writes to vsock.
async fn vsock_writer(mut rx: mpsc::Receiver<Vec<u8>>, mut writer: VsockWriteHalf) {
    while let Some(frame) = rx.recv().await {
        if let Err(e) = writer.write_all(&frame).await {
            eprintln!("[fc-agent] egress proxy writer error: {}", e);
            break;
        }
    }
}

/// Reader task: reads frames from vsock and dispatches to per-stream handlers.
async fn vsock_reader(mut reader: VsockReadHalf, state: Arc<ProxyState>) {
    let mut header_buf = [0u8; FRAME_HEADER_SIZE];

    loop {
        // Read frame header
        if let Err(e) = reader.read_exact(&mut header_buf).await {
            eprintln!("[fc-agent] egress proxy reader error: {}", e);
            break;
        }

        let stream_id =
            u32::from_le_bytes([header_buf[0], header_buf[1], header_buf[2], header_buf[3]]);
        let frame_type = header_buf[4];
        // header_buf[5] = flags (reserved)
        let payload_len =
            u32::from_le_bytes([header_buf[6], header_buf[7], header_buf[8], header_buf[9]])
                as usize;

        // Reject oversized payloads to prevent OOM from malformed frames
        if payload_len > MAX_FRAME_PAYLOAD {
            eprintln!(
                "[fc-agent] egress proxy: rejecting frame with payload_len={}, max={}",
                payload_len, MAX_FRAME_PAYLOAD
            );
            break;
        }

        // Read payload
        let payload = if payload_len > 0 {
            let mut buf = vec![0u8; payload_len];
            if reader.read_exact(&mut buf).await.is_err() {
                break;
            }
            buf
        } else {
            Vec::new()
        };

        // Route to stream handler
        if let Some(sender) = state.streams.get(&stream_id) {
            let _ = sender.send((frame_type, payload));
        }
        // If stream not found, drop the frame (stream already closed)

        // Clean up on CLOSE/RST
        if frame_type == FRAME_CLOSE || frame_type == FRAME_RST {
            state.streams.remove(&stream_id);
        }
    }
}

/// Handle a single redirected TCP connection: get original destination,
/// open a multiplexed stream, relay data bidirectionally.
async fn handle_redirected_connection(
    client: tokio::net::TcpStream,
    state: Arc<ProxyState>,
) -> anyhow::Result<()> {
    // Determine if this is an IPv4 or IPv6 connection from the local address
    let local_addr = client.local_addr()?;
    let (dest_addr, dest_port) = match local_addr {
        SocketAddr::V4(_) => {
            let (ip, port) = get_original_dst_v4(client.as_raw_fd())?;
            (IpAddr::V4(ip), port)
        }
        SocketAddr::V6(_) => {
            let (ip, port) = get_original_dst_v6(client.as_raw_fd())?;
            (IpAddr::V6(ip), port)
        }
    };
    relay_connection(client, dest_addr, dest_port, state).await
}

/// Open a multiplexed stream to `dest_addr:dest_port` for `client` and relay it.
async fn relay_connection(
    mut client: tokio::net::TcpStream,
    dest_addr: IpAddr,
    dest_port: u16,
    state: Arc<ProxyState>,
) -> anyhow::Result<()> {
    // DATA frames from the host are written to the application as they arrive.
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    crate::relay_socket::set_relay_nodelay(
        &client,
        &WARNED,
        format_args!("egress proxy, application socket"),
    );
    // Assign stream ID
    let stream_id = state.next_stream_id.fetch_add(1, Ordering::Relaxed);
    let open_stream = OpenStream::register(stream_id, SocketAddr::new(dest_addr, dest_port));
    let activity = open_stream.activity.clone();

    // Create per-stream channel for receiving frames from vsock reader
    let (stream_tx, mut stream_rx) = mpsc::unbounded_channel();
    state.streams.insert(stream_id, stream_tx);

    // Send OPEN frame with address family
    let payload = open_payload(dest_addr, dest_port);
    state.send_frame(stream_id, FRAME_OPEN, &payload).await;

    // Wait for OPEN_OK or OPEN_FAIL
    let answer = tokio::time::timeout(std::time::Duration::from_secs(30), stream_rx.recv());
    let response = tokio::select! {
        response = answer => response,
        () = closed_by_application(&client, SocketAddr::new(dest_addr, dest_port)) => {
            state.streams.remove(&stream_id);
            drop(client);
            state.send_frame(stream_id, FRAME_RST, &[]).await;
            return Ok(());
        }
    };

    match response {
        Ok(Some((FRAME_OPEN_OK, _))) => activity.open_ok.store(true, Ordering::Relaxed),
        Ok(Some((FRAME_OPEN_FAIL, _))) | Ok(Some((FRAME_RST, _))) => {
            state.streams.remove(&stream_id);
            anyhow::bail!("host refused connection to {}:{}", dest_addr, dest_port);
        }
        _ => {
            state.streams.remove(&stream_id);
            // The send can wait for room in the writer's queue. The application does not.
            drop(client);
            state.send_frame(stream_id, FRAME_RST, &[]).await;
            anyhow::bail!(
                "timeout waiting for OPEN_OK for {}:{}",
                dest_addr,
                dest_port
            );
        }
    }

    // Bidirectional relay
    let (mut client_rd, mut client_wr) = client.split();

    // TCP → vsock: read from client, send DATA frames.
    // send_frame().await blocks when writer channel is full → backpressure to TCP read.
    let writer_state = state.clone();
    let up = activity.clone();
    let tcp_to_vsock = async move {
        let mut buf = vec![0u8; MAX_DATA_PAYLOAD];
        loop {
            let n = match client_rd.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            // Recorded before the send, so a frame the host has received is always counted.
            up.record(SENT, n);
            if !writer_state
                .send_frame(stream_id, FRAME_DATA, &buf[..n])
                .await
            {
                break; // Writer channel closed (vsock died)
            }
        }
        // Client closed — send CLOSE (best-effort, channel may be dead)
        writer_state.send_frame(stream_id, FRAME_CLOSE, &[]).await;
    };

    // vsock → TCP: receive DATA frames from per-stream channel, write to client
    let vsock_to_tcp = async move {
        while let Some((frame_type, payload)) = stream_rx.recv().await {
            match frame_type {
                FRAME_DATA => {
                    let (payload, end) = crate::relay_socket::take_queued_data(
                        payload,
                        &mut stream_rx,
                        FRAME_DATA,
                        &[FRAME_CLOSE, FRAME_RST],
                    );
                    // Recorded on arrival from the host, before the client takes it.
                    activity.record(RECEIVED, payload.len());
                    if client_wr.write_all(&payload).await.is_err() || end.is_some() {
                        break;
                    }
                }
                FRAME_CLOSE | FRAME_RST => break,
                _ => {}
            }
        }
        let _ = client_wr.shutdown().await;
    };

    tokio::join!(tcp_to_vsock, vsock_to_tcp);

    state.streams.remove(&stream_id);
    drop(open_stream);
    Ok(())
}

/// How often a stream whose dial is in progress looks for its application.
const APPLICATION_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

/// Returns once the application has closed the connection accepted as `client`, which it
/// made to `destination`.
///
/// The application's end of stream alone does not say that. One that sends a request, ends
/// its sending side and waits for the reply looks the same from here, so the kernel is
/// asked whether a process still holds the socket.
async fn closed_by_application(client: &tokio::net::TcpStream, destination: SocketAddr) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let Ok(application) = client.peer_addr() else {
        return;
    };
    let start = tokio::time::Instant::now() + APPLICATION_CHECK_INTERVAL;
    let mut checks = tokio::time::interval_at(start, APPLICATION_CHECK_INTERVAL);
    loop {
        checks.tick().await;
        let gone = match crate::snapshot_network::tcp_state(client.as_raw_fd()) {
            Ok(crate::snapshot_network::TCP_CLOSE) => Ok(true),
            Ok(crate::snapshot_network::TCP_CLOSE_WAIT) => {
                crate::snapshot_network::tcp_socket_has_no_owner(application, destination)
            }
            Ok(_) => Ok(false),
            Err(e) => Err(e.into()),
        };
        match gone {
            Ok(true) => return,
            Ok(false) => {}
            Err(e) => {
                if !WARNED.swap(true, Ordering::Relaxed) {
                    eprintln!("[fc-agent] WARNING: egress proxy cannot tell whether an application closed its connection, so its dial goes on: {e:#}");
                }
            }
        }
    }
}

/// Listen backlog for the proxy listener. With 8000+ concurrent connections,
/// the default backlog of 128 causes accept queue overflow under load.
const LISTEN_BACKLOG: u32 = 8192;

/// Where the egress listeners are kept between agents: systemd's descriptor store, or a
/// test's stand-in.
trait ListenerStore {
    fn take(&self, name: &str) -> Vec<std::os::fd::OwnedFd>;
    /// Remove `name`, store `replacement` under it in its place when there is one, and
    /// wait until the store has read both.
    async fn forget(&self, name: &str, replacement: Option<&TcpListener>) -> anyhow::Result<()>;
    fn keep(&self, name: &str, listener: &TcpListener) -> anyhow::Result<()>;
}

/// systemd's descriptor store (`crate::fdstore`).
struct SystemdStore;

impl ListenerStore for SystemdStore {
    fn take(&self, name: &str) -> Vec<std::os::fd::OwnedFd> {
        crate::fdstore::take(name)
    }
    async fn forget(&self, name: &str, replacement: Option<&TcpListener>) -> anyhow::Result<()> {
        // It waits for systemd: off the runtime's workers, with a copy of the replacement
        // the blocking thread owns.
        let name = name.to_string();
        let replacement = replacement
            .map(|listener| {
                use std::os::fd::AsFd;
                listener.as_fd().try_clone_to_owned()
            })
            .transpose()?;
        tokio::task::spawn_blocking(move || {
            use std::os::fd::AsRawFd;
            crate::fdstore::forget(&name, replacement.as_ref().map(|fd| fd.as_raw_fd()))
        })
        .await
        .map_err(|e| anyhow::anyhow!("the removal's thread: {e}"))?
    }
    fn keep(&self, name: &str, listener: &TcpListener) -> anyhow::Result<()> {
        crate::fdstore::keep(name, listener)
    }
}

/// The listener on `addr`:`port` the store kept under `name` for this agent, or a new one,
/// which goes into the store. The first descriptor passed under `name` that is a socket
/// listening on that address is the listener. When anything passed under `name` is not
/// used, the name is removed from the store: systemd still holds its own copy of each, which
/// would keep the port from the bind, take a slot of the store, and be passed to the next
/// agent again beside the listener. An adopted listener is stored again in the same request,
/// so the store never lacks it; with none adopted, the removal is read before the bind.
async fn kept_listener(
    store: &impl ListenerStore,
    name: &str,
    addr: &str,
    port: u16,
    ipv6: bool,
) -> Result<TcpListener, std::io::Error> {
    let passed = store.take(name);
    let passed_count = passed.len();
    let mut adopted = None;
    for fd in passed {
        // A descriptor not adopted is closed below, and a socket stays bound until its
        // last copy closes: systemd holds one until the removal, and so does any child the
        // agent spawns meanwhile, from its fork to its exec. Marked reusable first, it no
        // longer keeps the bind below off the port while a copy of it is open. A listening
        // socket keeps the port whatever this says, and it is the one adopted.
        allow_rebind(&fd);
        if adopted.is_none() {
            match adopt_listener(fd, addr, port) {
                Ok(listener) => adopted = Some(listener),
                Err(e) => eprintln!(
                    "[fc-agent] WARNING: a stored {name} is not the egress listener ({e})"
                ),
            }
        }
        // A descriptor not adopted is closed here, before the removal below.
    }
    let unused = passed_count - usize::from(adopted.is_some());
    if unused > 0 {
        eprintln!("[fc-agent] removing {name} from systemd's store: {unused} not used");
        if let Err(e) = store.forget(name, adopted.as_ref()).await {
            eprintln!("[fc-agent] WARNING: removing {name} from systemd's store failed: {e:#}");
            // The removal may have been sent without the listener after it: store the
            // listener on its own. systemd ignores a descriptor it already holds.
            if let Some(listener) = &adopted {
                if let Err(e) = store.keep(name, listener) {
                    eprintln!(
                        "[fc-agent] WARNING: {name} may not be kept for the next agent: {e:#}"
                    );
                }
            }
        }
    }
    if let Some(listener) = adopted {
        eprintln!("[fc-agent] egress proxy took {name} over from the agent before it");
        return Ok(listener);
    }
    let listener = bind_with_backlog(addr, port, ipv6).await?;
    if let Err(e) = store.keep(name, &listener) {
        eprintln!(
            "[fc-agent] WARNING: {name} is not kept for the next agent: {e:#}; connections \
             made while no agent runs are refused"
        );
    }
    Ok(listener)
}

/// Set SO_REUSEADDR on `fd`, so a bind of its address by a socket that sets it too
/// succeeds while `fd` is open and not listening. Not a socket, or refused: left as it is.
fn allow_rebind(fd: &std::os::fd::OwnedFd) {
    let on: libc::c_int = 1;
    // SAFETY: `fd` is open; `on` outlives the call and its size is passed.
    unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR,
            (&on as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

/// `fd` as the listener on `addr`:`port`, if it is one.
fn adopt_listener(fd: std::os::fd::OwnedFd, addr: &str, port: u16) -> std::io::Result<TcpListener> {
    let listener = std::net::TcpListener::from(fd);
    let local = listener.local_addr()?;
    let expected: IpAddr = addr
        .parse()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("{e}")))?;
    let mut accepting: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `listener` is open; `accepting` and `len` outlive the call.
    let rc = unsafe {
        libc::getsockopt(
            listener.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_ACCEPTCONN,
            (&mut accepting as *mut libc::c_int).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if local.ip() != expected || local.port() != port || accepting != 1 {
        return Err(std::io::Error::other(format!(
            "it is bound to {local}, listening={accepting}"
        )));
    }
    listener.set_nonblocking(true)?;
    TcpListener::from_std(listener)
}

/// Bind a TCP listener with a large backlog.
/// Uses TcpSocket to control the listen() backlog parameter, which
/// TcpListener::bind() hardcodes to 128.
async fn bind_with_backlog(
    addr: &str,
    port: u16,
    ipv6: bool,
) -> Result<TcpListener, std::io::Error> {
    let socket = if ipv6 {
        tokio::net::TcpSocket::new_v6()?
    } else {
        tokio::net::TcpSocket::new_v4()?
    };
    socket.set_reuseaddr(true)?;
    let bind_addr: std::net::SocketAddr = if ipv6 {
        format!("[{}]:{}", addr, port)
    } else {
        format!("{}:{}", addr, port)
    }
    .parse()
    .map_err(|e| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("bad addr: {}", e))
    })?;
    socket.bind(bind_addr)?;
    socket.listen(LISTEN_BACKLOG)
}

/// Keep a connection to an address the guest itself holds out of the proxy, in either
/// family. Besides loopback, the guest holds the host's identity address (fc-agent adds
/// HOST_IPV6 to lo and eth0), and a service in the guest that dials its own host name
/// (testpilot's sanity check names the sandbox's host name) reaches that address. Sent
/// through the proxy, the connection left the guest and reached the host instead of the
/// guest's own listener. `addrtype` is matched per packet, so an address added later, or
/// swapped in by a restore, is covered too.
const LOCAL_DESTINATION_RETURN: &str = "-A OUTPUT -p tcp -m addrtype --dst-type LOCAL -j RETURN";

/// The nat chain that decides whether guest TCP to the gateway is redirected. Under pasta
/// it accepts the whole guest subnet, so the connection leaves through the TAP and pasta
/// carries it to the host's loopback, as before the egress proxy existed: a connection
/// pasta carries survives `snapshot create` (whose vsock reset ends every proxied
/// stream), and a closed host port refuses it. fcvm's TUN stack has no pasta, and the
/// chain is empty, so the gateway reaches the REDIRECT and the host side of the proxy dials
/// the host's loopback. ACCEPT in a nat chain ends the packet's NAT lookup, so an accepted
/// connection is not redirected.
const GATEWAY_CHAIN: &str = "FCVM-GATEWAY";

const GATEWAY_JUMP: &str = "-A OUTPUT -p tcp -j FCVM-GATEWAY";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    V4,
    V6,
}

impl Family {
    fn iptables(self) -> &'static str {
        match self {
            Family::V4 => "iptables",
            Family::V6 => "ip6tables",
        }
    }

    fn iptables_restore(self) -> &'static str {
        match self {
            Family::V4 => "iptables-restore",
            Family::V6 => "ip6tables-restore",
        }
    }
}

/// Which of the guest's TCP leaves it as packets, past the REDIRECT to the egress proxy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GatewayRoute {
    /// The gateway's subnet, which pasta carries.
    Pasta,
    /// None: the TUN stack on a host that cannot take guest TCP from the namespace.
    EgressProxy,
    /// All of it: fcvm takes it from the namespace.
    Direct,
}

impl GatewayRoute {
    /// From the two fields of a boot plan or restore document.
    pub fn of(gateway_through_proxy: bool, tcp_direct: bool) -> Self {
        match (tcp_direct, gateway_through_proxy) {
            (true, _) => Self::Direct,
            (false, true) => Self::EgressProxy,
            (false, false) => Self::Pasta,
        }
    }

    fn describe(self) -> &'static str {
        match self {
            Self::Pasta => "guest TCP to the gateway goes through pasta",
            Self::EgressProxy => "guest TCP to the gateway goes through the egress proxy",
            Self::Direct => "guest TCP leaves as packets, not through the egress proxy",
        }
    }
}

/// The `iptables-restore` lines that make [`GATEWAY_CHAIN`] hold `to`: they declare the
/// chain (made if missing), empty it, and add the rule that accepts what bypasses the proxy.
fn gateway_rules(family: Family, to: GatewayRoute) -> String {
    let subnet = match family {
        Family::V4 => "10.0.2.0/24",
        Family::V6 => "fd00::/64",
    };
    let mut rules = format!(":{GATEWAY_CHAIN} - [0:0]\n-F {GATEWAY_CHAIN}\n");
    match to {
        GatewayRoute::Pasta => rules.push_str(&format!(
            "-A {GATEWAY_CHAIN} -p tcp -d {subnet} -j ACCEPT\n"
        )),
        GatewayRoute::EgressProxy => {}
        GatewayRoute::Direct => rules.push_str(&format!("-A {GATEWAY_CHAIN} -p tcp -j ACCEPT\n")),
    }
    rules
}

/// The nat OUTPUT rules that send the guest's TCP to the proxy, in order: what stays out of
/// it, then the REDIRECT.
fn redirect_rules(family: Family) -> String {
    // The proxy's own listener, the namespace's own address on the bridge, which is in the
    // namespace and nowhere on the host, and link-local addresses, which hold the MMDS.
    let (loopback, bridge, link_local) = match family {
        Family::V4 => ("127.0.0.0/8", "10.0.2.1/32", "169.254.0.0/16"),
        Family::V6 => ("::1/128", "fd00::1/128", "fe80::/10"),
    };
    format!(
        "-A OUTPUT -p tcp -d {loopback} -j RETURN\n\
         -A OUTPUT -p tcp -d {bridge} -j RETURN\n\
         {GATEWAY_JUMP}\n\
         -A OUTPUT -p tcp -d {link_local} -j RETURN\n\
         {LOCAL_DESTINATION_RETURN}\n\
         -A OUTPUT -p tcp -j REDIRECT --to-port {PROXY_LISTEN_PORT}\n"
    )
}

/// `rules` as one transaction on the nat table: no connection is ever routed by part of them,
/// and a rule that is refused leaves none of them.
fn nat_transaction(rules: &str) -> String {
    format!("*nat\n{rules}COMMIT\n")
}

/// Runs a program with arguments and input, and gives its output.
type RunProgram<'a> =
    &'a dyn Fn(&str, &[&str], Option<&str>) -> anyhow::Result<std::process::Output>;

/// `program`'s standard output, or an error that says what it printed when it failed.
fn output_of(
    run: RunProgram,
    program: &str,
    args: &[&str],
    input: Option<&str>,
) -> anyhow::Result<String> {
    let output = run(program, args, input)?;
    anyhow::ensure!(
        output.status.success(),
        "{program} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The route this agent last wrote into [`GATEWAY_CHAIN`], per family (`[IPv4, IPv6]`):
/// `Some(route)` after a write that succeeded, `None` while unknown (nothing written
/// yet, a write that failed, or a takeover that kept the chain the kernel holds). The agent is
/// a process the snapshot captures, so a restored clone's agent holds what its source wrote,
/// and a restore that wants the same route writes nothing.
///
/// A write costs a restore about 45 ms per family at 4 vCPUs: `-F` deletes the chain's rule,
/// and `iptables-restore` then waits one RCU grace period when it closes its nfnetlink socket
/// (see `NetfilterOpener` in `snapshot_network.rs`). Measured as +87 ms between the neighbour
/// pin and the host identity in every pasta clone after #2469.
static GATEWAY_WRITTEN: std::sync::Mutex<[Option<GatewayRoute>; 2]> =
    std::sync::Mutex::new([None, None]);

fn family_index(family: Family) -> usize {
    match family {
        Family::V4 => 0,
        Family::V6 => 1,
    }
}

/// Write [`GATEWAY_CHAIN`] for one family and record the outcome in `written`.
fn write_gateway_family(
    written: &mut [Option<GatewayRoute>; 2],
    family: Family,
    to: GatewayRoute,
    route: impl Fn(Family, GatewayRoute) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let outcome = route(family, to);
    written[family_index(family)] = outcome.is_ok().then_some(to);
    outcome
}

fn route_gateway_family(family: Family, to: GatewayRoute) -> anyhow::Result<()> {
    use anyhow::Context;
    output_of(
        &crate::retired_address::run,
        family.iptables_restore(),
        &["--noflush"],
        Some(&nat_transaction(&gateway_rules(family, to))),
    )
    .context("routing the gateway")?;
    Ok(())
}

/// How the egress proxy's start treats [`GATEWAY_CHAIN`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GatewayAtStart {
    /// A boot: fill the chain as the boot plan says.
    Route { to: GatewayRoute },
    /// An agent taking over in the same boot (#2158): keep the chain the kernel holds. A
    /// restore may have rewritten it since the boot plan was written, for a namespace of
    /// the other rootless stack, and the plan the takeover reads is the boot's. Only a
    /// chain that is missing is filled, from the plan.
    Keep { plan: GatewayRoute },
}

/// What the start writes into [`GATEWAY_CHAIN`]: `None` keeps the chain as it is.
fn gateway_at_start(gateway: GatewayAtStart, chain_exists: bool) -> Option<GatewayRoute> {
    match gateway {
        GatewayAtStart::Route { to } => Some(to),
        GatewayAtStart::Keep { .. } if chain_exists => None,
        GatewayAtStart::Keep { plan } => Some(plan),
    }
}

/// Install one family's rules: [`GATEWAY_CHAIN`] as `gateway` says, and [`redirect_rules`]
/// unless the kernel holds them. An agent restarted in the same boot (#2158) starts the proxy
/// again with the rules of the agent before it still in place. The jump to the chain says
/// whether they are: they are written in one transaction, so all of them are there or none.
///
/// Two programs run per family, one that reads and one that writes. The container waits for
/// them ([`FIRST_CONNECT_LIMIT`]), and starting a program is slow in a guest that shares its
/// CPUs with many others.
fn start_family(family: Family, gateway: GatewayAtStart, run: RunProgram) -> anyhow::Result<()> {
    let binary = family.iptables();
    let held = output_of(run, binary, &["-w", "-t", "nat", "-S"], None)?;
    let chain_exists = held
        .lines()
        .any(|line| line == format!("-N {GATEWAY_CHAIN}"));
    let redirected = held.lines().any(|line| {
        line.starts_with("-A OUTPUT ") && line.ends_with(&format!("-j {GATEWAY_CHAIN}"))
    });
    let route = gateway_at_start(gateway, chain_exists);
    let mut rules = String::new();
    match route {
        Some(to) => rules.push_str(&gateway_rules(family, to)),
        None => eprintln!("[fc-agent] {binary}: keeping the gateway route the kernel holds"),
    }
    if !redirected {
        rules.push_str(&redirect_rules(family));
    }
    if !rules.is_empty() {
        let write = |_, _| {
            output_of(
                run,
                family.iptables_restore(),
                &["--noflush"],
                Some(&nat_transaction(&rules)),
            )
            .map(|_| ())
        };
        match route {
            Some(to) => {
                write_gateway_family(&mut GATEWAY_WRITTEN.lock().unwrap(), family, to, write)?
            }
            // `write` takes the route for the record's sake and does not read it.
            None => write(family, GatewayRoute::Pasta)?,
        }
    }
    eprintln!("[fc-agent] {binary} REDIRECT rules configured for egress proxy");
    Ok(())
}

/// Set which guest TCP bypasses the egress proxy ([`GatewayRoute`]), in both
/// families ([`GATEWAY_CHAIN`]). Run on every restore before egress opens, with the
/// restoring namespace's stack's answer, so a snapshot made under one rootless stack
/// restores under the other (the boot fills the chain in [`start_family`]).
///
/// IPv6 is best-effort only where the IPv6 REDIRECT is absent: a guest with no ip6tables
/// proxies no IPv6, so it has no IPv6 gateway route to set. Where the boot installed the
/// IPv6 jump to the chain, a failed IPv6 rewrite fails the call, since the chain would
/// keep routing IPv6 gateway TCP as the other stack needs.
///
/// A family whose chain this agent last wrote with the same route ([`GATEWAY_WRITTEN`]) is
/// left alone: nothing is spawned for it. Returns whether anything was written.
pub fn route_gateway(to: GatewayRoute) -> anyhow::Result<bool> {
    route_gateway_with(
        to,
        &mut GATEWAY_WRITTEN.lock().unwrap(),
        v6_jumps_to_gateway,
        route_gateway_family,
    )
}

/// Whether IPv6 guest TCP may pass through [`GATEWAY_CHAIN`]: the boot may have installed
/// the IPv6 jump ([`GATEWAY_JUMP`]).
fn v6_jumps_to_gateway() -> bool {
    let check = GATEWAY_JUMP.replacen("-A", "-C", 1);
    jump_may_be_installed(
        std::process::Command::new("ip6tables")
            .args(["-w", "-t", "nat"])
            .args(check.split(' '))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status(),
    )
}

/// What an `ip6tables -C` of the jump says about it. With the nf_tables backend (1.8.11) it
/// exits 1 when the chain has no such rule, 2 when the target chain does not exist and 3
/// when the nat table does not exist, and in each case no jump is installed; nor is one
/// where there is no ip6tables. Any other answer, such as 4 for a lock it could not take or
/// death by a signal, leaves the jump possibly installed.
fn jump_may_be_installed(probe: std::io::Result<std::process::ExitStatus>) -> bool {
    match probe {
        Ok(status) => !matches!(status.code(), Some(1..=3)),
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

fn route_gateway_with(
    to: GatewayRoute,
    written: &mut [Option<GatewayRoute>; 2],
    v6_in_use: impl FnOnce() -> bool,
    route: impl Fn(Family, GatewayRoute) -> anyhow::Result<()>,
) -> anyhow::Result<bool> {
    let v4_current = written[family_index(Family::V4)] == Some(to);
    let v6_current = written[family_index(Family::V6)] == Some(to);
    if v4_current && v6_current {
        eprintln!("[fc-agent] {} already; nothing written", to.describe());
        return Ok(false);
    }
    if !v4_current {
        write_gateway_family(written, Family::V4, to, &route)?;
    }
    if !v6_current {
        let v6_in_use = v6_in_use();
        if let Err(error) = write_gateway_family(written, Family::V6, to, &route) {
            anyhow::ensure!(
                !v6_in_use,
                "{error:#}, and IPv6 guest TCP passes through {GATEWAY_CHAIN}"
            );
            eprintln!("[fc-agent] WARNING: {error:#}");
        }
    }
    eprintln!("[fc-agent] {}", to.describe());
    Ok(true)
}

/// Get the original IPv4 destination address from a REDIRECT'd socket via SO_ORIGINAL_DST.
fn get_original_dst_v4(fd: std::os::fd::RawFd) -> anyhow::Result<(Ipv4Addr, u16)> {
    let mut addr: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    let mut len: libc::socklen_t = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;

    let ret = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_IP,
            SO_ORIGINAL_DST,
            &mut addr as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };

    if ret < 0 {
        return Err(std::io::Error::last_os_error().into());
    }

    let ip = Ipv4Addr::from(u32::from_be(addr.sin_addr.s_addr));
    let port = u16::from_be(addr.sin_port);

    Ok((ip, port))
}

/// Get the original IPv6 destination address from a REDIRECT'd socket via IP6T_SO_ORIGINAL_DST.
fn get_original_dst_v6(fd: std::os::fd::RawFd) -> anyhow::Result<(Ipv6Addr, u16)> {
    let mut addr: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
    let mut len: libc::socklen_t = std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t;

    let ret = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_IPV6,
            IP6T_SO_ORIGINAL_DST,
            &mut addr as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };

    if ret < 0 {
        return Err(std::io::Error::last_os_error().into());
    }

    let ip = Ipv6Addr::from(addr.sin6_addr.s6_addr);
    let port = u16::from_be(addr.sin6_port);

    Ok((ip, port))
}

#[cfg(test)]
mod tests {

    /// The frames fcvm's egress proxy reads and writes; its test reads the same fixture
    /// (`EGRESS_PROXY_VERSION`).
    #[test]
    fn the_frames_of_this_version_keep_their_bytes() {
        use super::*;
        let open = |stream_id, address: &str, port| {
            let payload = open_payload(address.parse().unwrap(), port);
            encode_frame(stream_id, FRAME_OPEN, &payload)
        };
        let ours = [
            open(7, "192.0.2.1", 443),
            open(8, "2001:db8::1", 8080),
            encode_frame(7, FRAME_DATA, b"data"),
            encode_frame(7, FRAME_CLOSE, &[]),
            encode_frame(7, FRAME_RST, &[]),
            encode_frame(7, FRAME_OPEN_OK, &[]),
            encode_frame(8, FRAME_OPEN_FAIL, &[]),
        ]
        .map(|frame| {
            frame
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        })
        .join("\n");
        let fixture = include_str!("../fixtures/egress-proxy.v1.hex");
        assert_eq!(ours, fixture.trim_end());
    }

    /// A boot fills the gateway chain from its plan. A takeover keeps the chain the kernel
    /// holds, which a restore under the other stack rewrote, and fills it from the plan
    /// only when it is missing.
    #[test]
    fn a_takeover_keeps_the_gateway_route_the_kernel_holds() {
        use GatewayRoute::{Direct, EgressProxy, Pasta};
        for to in [EgressProxy, Pasta, Direct] {
            for exists in [true, false] {
                assert_eq!(
                    gateway_at_start(GatewayAtStart::Route { to }, exists),
                    Some(to)
                );
            }
            let keep = GatewayAtStart::Keep { plan: to };
            assert_eq!(gateway_at_start(keep, true), None);
            assert_eq!(gateway_at_start(keep, false), Some(to));
        }
    }

    /// Under pasta the gateway chain accepts the guest subnet, so gateway TCP is not
    /// redirected; under the TUN stack it is empty, or accepts every destination where fcvm
    /// takes guest TCP from the namespace. Every way one transaction declares
    /// and empties the chain first, so a restore that switches stacks replaces the rule.
    #[test]
    fn the_gateway_chain_accepts_the_guest_subnet_only_under_pasta() {
        assert_eq!(
            nat_transaction(&gateway_rules(Family::V4, GatewayRoute::Pasta)),
            "*nat\n:FCVM-GATEWAY - [0:0]\n-F FCVM-GATEWAY\n\
             -A FCVM-GATEWAY -p tcp -d 10.0.2.0/24 -j ACCEPT\nCOMMIT\n"
        );
        assert_eq!(
            nat_transaction(&gateway_rules(Family::V6, GatewayRoute::Pasta)),
            "*nat\n:FCVM-GATEWAY - [0:0]\n-F FCVM-GATEWAY\n\
             -A FCVM-GATEWAY -p tcp -d fd00::/64 -j ACCEPT\nCOMMIT\n"
        );
        for family in [Family::V4, Family::V6] {
            assert_eq!(
                nat_transaction(&gateway_rules(family, GatewayRoute::EgressProxy)),
                "*nat\n:FCVM-GATEWAY - [0:0]\n-F FCVM-GATEWAY\nCOMMIT\n"
            );
            assert_eq!(
                nat_transaction(&gateway_rules(family, GatewayRoute::Direct)),
                "*nat\n:FCVM-GATEWAY - [0:0]\n-F FCVM-GATEWAY\n\
                 -A FCVM-GATEWAY -p tcp -j ACCEPT\nCOMMIT\n"
            );
        }
    }
    /// A failed IPv6 rewrite fails the route when IPv6 guest TCP passes through the chain,
    /// and is only a warning when the guest has no IPv6 jump to it.
    #[test]
    fn an_ipv6_rewrite_failure_fails_the_route_only_where_ipv6_uses_the_chain() {
        let v6_fails = |family: Family, _: GatewayRoute| match family {
            Family::V4 => Ok(()),
            Family::V6 => Err(anyhow::anyhow!("ip6tables-restore failed")),
        };
        let error = route_gateway_with(
            GatewayRoute::EgressProxy,
            &mut [None, None],
            || true,
            v6_fails,
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("ip6tables-restore failed"),
            "{error:#}"
        );
        route_gateway_with(
            GatewayRoute::EgressProxy,
            &mut [None, None],
            || false,
            v6_fails,
        )
        .unwrap();
        route_gateway_with(
            GatewayRoute::EgressProxy,
            &mut [None, None],
            || true,
            |_, _| Ok(()),
        )
        .unwrap();
    }

    /// Every write and every IPv6 probe [`route_gateway_with`] makes, in order.
    fn counting_route(
        calls: &std::cell::RefCell<Vec<String>>,
    ) -> impl Fn(Family, GatewayRoute) -> anyhow::Result<()> + '_ {
        move |family, to| {
            calls.borrow_mut().push(format!("write {family:?} {to:?}"));
            Ok(())
        }
    }

    /// A restore that wants the route this agent last wrote in both families spawns nothing:
    /// no write and no IPv6 probe. Each write is a process that waits an RCU grace period at
    /// exit, about 45 ms per family at 4 vCPUs.
    #[test]
    fn a_restore_that_wants_the_route_last_written_spawns_nothing() {
        use GatewayRoute::{Direct, EgressProxy, Pasta};
        for to in [Pasta, EgressProxy, Direct] {
            let calls = std::cell::RefCell::new(Vec::new());
            let mut written = [Some(to), Some(to)];
            let wrote = route_gateway_with(
                to,
                &mut written,
                || {
                    calls.borrow_mut().push("probe V6".into());
                    true
                },
                counting_route(&calls),
            )
            .unwrap();
            assert!(!wrote);
            assert_eq!(calls.into_inner(), Vec::<String>::new());
            assert_eq!(written, [Some(to), Some(to)]);
        }
    }

    /// A restore under the other rootless stack (a pasta-made snapshot restored under the TUN
    /// stack, or the reverse) writes both families, and a family whose route is unknown or
    /// differs is written even when the other one is current.
    #[test]
    fn a_restore_that_changes_the_route_writes_it() {
        use GatewayRoute::{Direct, EgressProxy, Pasta};
        for (before, to, expected) in [
            (
                [Some(Pasta), Some(Pasta)],
                EgressProxy,
                vec!["write V4 EgressProxy", "probe V6", "write V6 EgressProxy"],
            ),
            (
                [Some(EgressProxy), Some(EgressProxy)],
                Pasta,
                vec!["write V4 Pasta", "probe V6", "write V6 Pasta"],
            ),
            (
                [None, None],
                Pasta,
                vec!["write V4 Pasta", "probe V6", "write V6 Pasta"],
            ),
            (
                [Some(Pasta), None],
                Pasta,
                vec!["probe V6", "write V6 Pasta"],
            ),
            (
                [None, Some(EgressProxy)],
                EgressProxy,
                vec!["write V4 EgressProxy"],
            ),
            (
                [Some(EgressProxy), Some(EgressProxy)],
                Direct,
                vec!["write V4 Direct", "probe V6", "write V6 Direct"],
            ),
        ] {
            let calls = std::cell::RefCell::new(Vec::new());
            let mut written = before;
            let wrote = route_gateway_with(
                to,
                &mut written,
                || {
                    calls.borrow_mut().push("probe V6".into());
                    true
                },
                counting_route(&calls),
            )
            .unwrap();
            assert!(wrote, "{before:?} -> {to:?}");
            assert_eq!(calls.into_inner(), expected, "{before:?} -> {to:?}");
            assert_eq!(written, [Some(to), Some(to)]);
        }
    }

    /// A write that fails leaves its family unknown, so the next restore writes it again
    /// rather than trusting a chain it could not write.
    #[test]
    fn a_failed_write_is_written_again_by_the_next_restore() {
        let mut written = [Some(GatewayRoute::Pasta); 2];
        let v6_fails = |family: Family, _: GatewayRoute| match family {
            Family::V4 => Ok(()),
            Family::V6 => Err(anyhow::anyhow!("ip6tables-restore failed")),
        };
        route_gateway_with(GatewayRoute::EgressProxy, &mut written, || false, v6_fails).unwrap();
        assert_eq!(written, [Some(GatewayRoute::EgressProxy), None]);
        let calls = std::cell::RefCell::new(Vec::new());
        assert!(route_gateway_with(
            GatewayRoute::EgressProxy,
            &mut written,
            || false,
            counting_route(&calls)
        )
        .unwrap());
        assert_eq!(calls.into_inner(), vec!["write V6 EgressProxy"]);
        assert_eq!(written, [Some(GatewayRoute::EgressProxy); 2]);
    }

    /// Only an answer that the jump is absent skips the IPv6 check: a probe that failed for
    /// another reason keeps it.
    #[test]
    fn only_a_confirmed_absent_ipv6_jump_skips_the_check() {
        use std::os::unix::process::ExitStatusExt;
        let exit = |code: i32| Ok(std::process::ExitStatus::from_raw(code << 8));
        assert!(jump_may_be_installed(exit(0)), "the jump is present");
        for absent in [1, 2, 3] {
            assert!(!jump_may_be_installed(exit(absent)), "exit {absent}");
        }
        assert!(jump_may_be_installed(exit(4)), "exit 4, a resource problem");
        assert!(
            jump_may_be_installed(Ok(std::process::ExitStatus::from_raw(libc::SIGKILL))),
            "killed by a signal"
        );
        let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert!(!jump_may_be_installed(Err(missing)), "no ip6tables");
        let other = std::io::Error::from(std::io::ErrorKind::WouldBlock);
        assert!(jump_may_be_installed(Err(other)), "a spawn that failed");
    }

    /// A stand-in for systemd's store. It passes `passed` to the agent and holds its own copy
    /// of each, as systemd does, which only its `forget` closes.
    struct RecordingStore {
        passed: std::sync::Mutex<Vec<std::os::fd::OwnedFd>>,
        systemd_copies: std::sync::Mutex<Vec<std::os::fd::OwnedFd>>,
        calls: std::sync::Mutex<Vec<String>>,
        /// The removal reaches systemd and the request then fails before the replacement.
        removal_then_failure: bool,
    }

    impl RecordingStore {
        fn passing(passed: Vec<std::os::fd::OwnedFd>) -> Self {
            let copies = passed.iter().map(|fd| fd.try_clone().unwrap()).collect();
            Self {
                passed: std::sync::Mutex::new(passed),
                systemd_copies: std::sync::Mutex::new(copies),
                calls: std::sync::Mutex::new(Vec::new()),
                removal_then_failure: false,
            }
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl super::ListenerStore for RecordingStore {
        fn take(&self, name: &str) -> Vec<std::os::fd::OwnedFd> {
            self.calls.lock().unwrap().push(format!("take {name}"));
            std::mem::take(&mut *self.passed.lock().unwrap())
        }
        async fn forget(
            &self,
            name: &str,
            replacement: Option<&tokio::net::TcpListener>,
        ) -> anyhow::Result<()> {
            let mut copies = self.systemd_copies.lock().unwrap();
            copies.clear();
            if self.removal_then_failure {
                self.calls
                    .lock()
                    .unwrap()
                    .push(format!("forget {name}, failed"));
                anyhow::bail!("the replacement was not sent");
            }
            match replacement {
                Some(listener) => {
                    use std::os::fd::AsFd;
                    copies.push(listener.as_fd().try_clone_to_owned().unwrap());
                    self.calls
                        .lock()
                        .unwrap()
                        .push(format!("forget {name}, storing the listener"));
                }
                None => self.calls.lock().unwrap().push(format!("forget {name}")),
            }
            Ok(())
        }
        fn keep(&self, name: &str, _: &tokio::net::TcpListener) -> anyhow::Result<()> {
            self.calls.lock().unwrap().push(format!("keep {name}"));
            Ok(())
        }
    }

    /// A TCP socket bound to a port of 127.0.0.1 and not listening, without SO_REUSEADDR:
    /// it holds the port against any other bind, and is not a listener the agent can adopt.
    fn bound_not_listening() -> (std::os::fd::OwnedFd, u16) {
        use std::os::fd::{AsRawFd, FromRawFd};
        // SAFETY: plain socket calls on a descriptor this function owns.
        unsafe {
            let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
            assert!(fd >= 0);
            let fd = std::os::fd::OwnedFd::from_raw_fd(fd);
            let mut addr: libc::sockaddr_in = std::mem::zeroed();
            addr.sin_family = libc::AF_INET as libc::sa_family_t;
            addr.sin_addr.s_addr = u32::from(std::net::Ipv4Addr::LOCALHOST).to_be();
            let len = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
            let sa = (&addr as *const libc::sockaddr_in).cast();
            assert_eq!(libc::bind(fd.as_raw_fd(), sa, len), 0);
            let mut len = len;
            let sa = (&mut addr as *mut libc::sockaddr_in).cast();
            assert_eq!(libc::getsockname(fd.as_raw_fd(), sa, &mut len), 0);
            (fd, u16::from_be(addr.sin_port))
        }
    }

    /// A kept descriptor that is not the listener holds the proxy's port while systemd holds
    /// its copy. The agent removes the name from the store, binds the port, and keeps the
    /// new listener.
    #[tokio::test(flavor = "current_thread")]
    async fn a_kept_descriptor_that_is_not_the_listener_is_removed_before_the_bind() {
        let (stale, port) = bound_not_listening();
        let store = RecordingStore::passing(vec![stale]);
        let listener = super::kept_listener(&store, "egress-proxy-v4", "127.0.0.1", port, false)
            .await
            .expect("the bind met systemd's copy of the stale descriptor");
        assert_eq!(listener.local_addr().unwrap().port(), port);
        assert_eq!(
            store.calls(),
            [
                "take egress-proxy-v4",
                "forget egress-proxy-v4",
                "keep egress-proxy-v4"
            ]
        );
    }

    /// The bind succeeds while another copy of the stale descriptor is open, as it is in a
    /// child the agent spawned from its fork until its exec.
    /// RED WITHOUT allow_rebind: the bind failed with AddrInUse.
    #[tokio::test(flavor = "current_thread")]
    async fn a_stale_descriptor_copied_into_a_spawning_child_does_not_hold_the_port() {
        let (stale, port) = bound_not_listening();
        let child_copy = stale.try_clone().unwrap();
        let store = RecordingStore::passing(vec![stale]);
        let listener = super::kept_listener(&store, "egress-proxy-v4", "127.0.0.1", port, false)
            .await
            .expect("a copy of the stale descriptor kept the port from the bind");
        assert_eq!(listener.local_addr().unwrap().port(), port);
        drop(child_copy);
    }

    /// With a stale descriptor passed beside the listener under the same name, in either
    /// order, the agent adopts the listener itself, so a connection queued while no agent ran
    /// is accepted, and the name is stored again with the listener alone.
    #[tokio::test(flavor = "current_thread")]
    async fn the_listener_passed_beside_a_stale_descriptor_is_adopted() {
        for listener_first in [true, false] {
            let good = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = good.local_addr().unwrap().port();
            let queued = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            let stale: std::os::fd::OwnedFd =
                std::net::TcpListener::bind("127.0.0.1:0").unwrap().into();
            let passed = if listener_first {
                vec![good.into(), stale]
            } else {
                vec![stale, good.into()]
            };
            let store = RecordingStore::passing(passed);
            let listener =
                super::kept_listener(&store, "egress-proxy-v4", "127.0.0.1", port, false)
                    .await
                    .unwrap();
            // A listener bound anew never receives the queued connection, which reached
            // the socket that was passed.
            let (accepted, _) =
                tokio::time::timeout(std::time::Duration::from_secs(60), listener.accept())
                    .await
                    .expect("the queued connection was not on the adopted listener")
                    .unwrap();
            assert_eq!(
                accepted.peer_addr().unwrap(),
                queued.local_addr().unwrap(),
                "listener_first={listener_first}"
            );
            assert_eq!(
                store.calls(),
                [
                    "take egress-proxy-v4",
                    "forget egress-proxy-v4, storing the listener"
                ],
                "listener_first={listener_first}"
            );
        }
    }

    /// Both families return a connection to a guest-local address before the catch-all
    /// REDIRECT, so the guest's own listeners stay reachable at every address it holds.
    #[test]
    fn local_destinations_return_before_the_redirect_in_both_families() {
        for family in [Family::V4, Family::V6] {
            let rules = redirect_rules(family);
            let rules: Vec<&str> = rules.lines().collect();
            let local = rules
                .iter()
                .position(|rule| rule.contains("--dst-type LOCAL") && rule.ends_with("-j RETURN"))
                .expect("a local-destination rule");
            let redirect = rules
                .iter()
                .position(|rule| rule.contains("-j REDIRECT"))
                .expect("a REDIRECT rule");
            assert!(local < redirect, "{rules:#?}");
            assert_eq!(
                redirect,
                rules.len() - 1,
                "a rule after the REDIRECT: {rules:#?}"
            );
        }
    }

    /// The programs `start_family` runs in a guest whose nat table holds `held`, each with its
    /// input.
    fn programs_run(family: Family, gateway: GatewayAtStart, held: &str) -> Vec<(String, String)> {
        use std::os::unix::process::ExitStatusExt;
        let ran = std::cell::RefCell::new(Vec::new());
        let run = |program: &str, args: &[&str], input: Option<&str>| {
            ran.borrow_mut().push((
                format!("{program} {}", args.join(" ")),
                input.unwrap_or_default().to_string(),
            ));
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(0),
                stdout: held.as_bytes().to_vec(),
                stderr: Vec::new(),
            })
        };
        start_family(family, gateway, &run).unwrap();
        ran.into_inner()
    }

    /// The container waits while these programs run one after another, so a boot runs two per
    /// family whatever the number of rules: one reads the table, one writes everything in one
    /// transaction. A program per rule took more than the 10 s the proxy is given in guests
    /// that shared their CPUs with many others.
    #[test]
    fn a_boot_runs_two_programs_per_family_for_the_redirect() {
        let empty =
            "-P PREROUTING ACCEPT\n-P INPUT ACCEPT\n-P OUTPUT ACCEPT\n-P POSTROUTING ACCEPT\n";
        let boot = GatewayAtStart::Route {
            to: GatewayRoute::Pasta,
        };
        for (family, read, write) in [
            (
                Family::V4,
                "iptables -w -t nat -S",
                "iptables-restore --noflush",
            ),
            (
                Family::V6,
                "ip6tables -w -t nat -S",
                "ip6tables-restore --noflush",
            ),
        ] {
            let ran = programs_run(family, boot, empty);
            let programs: Vec<&str> = ran.iter().map(|(program, _)| program.as_str()).collect();
            assert_eq!(programs, [read, write]);
            let expected = nat_transaction(&format!(
                "{}{}",
                gateway_rules(family, GatewayRoute::Pasta),
                redirect_rules(family)
            ));
            assert_eq!(ran[1].1, expected);
        }
    }

    /// An agent that takes over in the same boot finds the rules of the agent before it, as
    /// `iptables -S` prints them, and writes nothing. Where the gateway chain is there and the
    /// rules are not, it adds the rules and leaves the chain as it is.
    #[test]
    fn a_takeover_adds_only_the_rules_the_kernel_does_not_hold() {
        let keep = GatewayAtStart::Keep {
            plan: GatewayRoute::Pasta,
        };
        let chain = "-P OUTPUT ACCEPT\n-N FCVM-GATEWAY\n";
        let rules = "-A OUTPUT -d 127.0.0.0/8 -p tcp -j RETURN\n\
                     -A OUTPUT -p tcp -j FCVM-GATEWAY\n\
                     -A OUTPUT -p tcp -j REDIRECT --to-ports 12345\n\
                     -A FCVM-GATEWAY -d 10.0.2.0/24 -p tcp -j ACCEPT\n";
        assert_eq!(
            programs_run(Family::V4, keep, &format!("{chain}{rules}")).len(),
            1,
            "the takeover wrote to a table that holds every rule"
        );
        let ran = programs_run(Family::V4, keep, chain);
        assert_eq!(ran.len(), 2);
        assert_eq!(ran[1].1, nat_transaction(&redirect_rules(Family::V4)));
    }

    use super::*;

    /// The report a silent pull prints shows a stream's request leaving the guest with no
    /// reply, then the reply arriving, then the stream gone once it closes. Each count is
    /// recorded before the step the test waits on, so no step races its record.
    /// A request sent in the millisecond the previous reply arrived has the same stamp as
    /// that reply, and is still the one awaiting an answer.
    #[test]
    fn a_request_in_the_reply_s_millisecond_reads_as_awaiting_a_reply() {
        let open = OpenStream::register(11, "127.0.0.1:443".parse().unwrap());
        let stream = &open.activity;
        stream.open_ok.store(true, Ordering::Relaxed);
        stream.record(SENT, 10);
        stream.record(RECEIVED, 20);
        stream.record(SENT, 30);
        let stamp = stream.last_to_host_ms.load(Ordering::Relaxed);
        stream.last_from_host_ms.store(stamp, Ordering::Relaxed);
        let line = stream.describe(stamp - 1);
        assert!(line.contains("awaiting a reply"), "{line}");
        stream.record(RECEIVED, 5);
        assert!(stream.describe(stamp - 1).contains("relaying"));
    }

    /// A reply the destination sends in two parts reaches the application without
    /// waiting for the application to acknowledge the first part: each DATA frame is
    /// written to the application's socket as it arrives.
    #[tokio::test(flavor = "current_thread")]
    async fn a_reply_in_two_frames_reaches_the_application_without_waiting_for_an_ack() {
        use crate::relay_socket::two_part::*;
        let (writer_tx, mut writer_rx) = mpsc::channel(16);
        let state = Arc::new(ProxyState {
            streams: DashMap::new(),
            writer_tx,
            next_stream_id: AtomicU32::new(1),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut app = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        app.set_nodelay(true).unwrap();
        let (accepted, _) = listener.accept().await.unwrap();
        let relay = tokio::spawn(relay_connection(
            accepted,
            IpAddr::V4(Ipv4Addr::new(192, 0, 2, 78)),
            4432,
            state.clone(),
        ));
        let open = writer_rx.recv().await.unwrap();
        assert_eq!(open[4], FRAME_OPEN);
        let stream_id = u32::from_le_bytes(open[0..4].try_into().unwrap());
        let send = |frame_type: u8, payload: &[u8]| {
            state
                .streams
                .get(&stream_id)
                .unwrap()
                .send((frame_type, payload.to_vec()))
                .unwrap();
        };
        send(FRAME_OPEN_OK, &[]);
        let mut took = Vec::with_capacity(ROUNDS);
        let mut buf = vec![0u8; SECOND];
        for _ in 0..ROUNDS {
            quickack_off(&app);
            let started = std::time::Instant::now();
            send(FRAME_DATA, &[1u8; FIRST]);
            app.read_exact(&mut buf[..FIRST]).await.unwrap();
            send(FRAME_DATA, &[2u8; SECOND]);
            app.read_exact(&mut buf[..SECOND]).await.unwrap();
            took.push(started.elapsed());
            tokio::time::sleep(BETWEEN_ROUNDS).await;
        }
        send(FRAME_CLOSE, &[]);
        drop(app);
        relay.await.unwrap().unwrap();
        let median = median(took);
        assert!(
            median < LIMIT,
            "median {median:?} for a reply in two frames"
        );
    }

    /// An application that has sent `hello` to a destination the host is still dialing,
    /// the relay of its connection, and the frames the relay sends the host.
    async fn a_dial_in_progress() -> (
        tokio::net::TcpStream,
        Arc<ProxyState>,
        tokio::task::JoinHandle<anyhow::Result<()>>,
        mpsc::Receiver<Vec<u8>>,
    ) {
        let (writer_tx, mut writer_rx) = mpsc::channel(16);
        let state = Arc::new(ProxyState {
            streams: DashMap::new(),
            writer_tx,
            next_stream_id: AtomicU32::new(1),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut app = tokio::net::TcpStream::connect(addr).await.unwrap();
        app.write_all(b"hello").await.unwrap();
        let (accepted, _) = listener.accept().await.unwrap();
        let relay = tokio::spawn(relay_connection(
            accepted,
            addr.ip(),
            addr.port(),
            state.clone(),
        ));
        assert_eq!(writer_rx.recv().await.unwrap()[4], FRAME_OPEN);
        (app, state, relay, writer_rx)
    }

    /// An application that closes its socket before the host has connected is reported to
    /// the host, so the host stops dialing for it.
    #[tokio::test]
    async fn an_application_that_closes_during_the_dial_resets_the_stream() {
        let (app, state, relay, mut writer_rx) = a_dial_in_progress().await;
        drop(app);
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), writer_rx.recv())
            .await
            .expect("no frame 5 s after the application closed its socket")
            .unwrap();
        assert_eq!(frame[4], FRAME_RST);
        relay.await.unwrap().unwrap();
        assert!(state.streams.is_empty());
    }

    /// An application whose dial ran out of time has its connection closed at once, also
    /// while the frames for the host wait for room.
    #[tokio::test(start_paused = true)]
    async fn a_dial_out_of_time_closes_the_application_while_the_writer_is_full() {
        let (mut app, state, relay, mut writer_rx) = a_dial_in_progress().await;
        while state.writer_tx.try_send(Vec::new()).is_ok() {}
        let mut byte = [0u8; 1];
        let read = tokio::time::timeout(std::time::Duration::from_secs(60), app.read(&mut byte))
            .await
            .expect("the application's connection is still open 30 s after its dial ran out");
        assert!(!matches!(read, Ok(1..)), "{read:?}");
        while writer_rx.recv().await.unwrap().get(4) != Some(&FRAME_RST) {}
        relay.await.unwrap().unwrap_err();
    }

    /// An application that only ends its sending side still waits for the reply: its dial
    /// goes on, and what it sent reaches the host.
    #[tokio::test]
    async fn an_application_that_half_closes_during_the_dial_keeps_its_stream() {
        let (mut app, state, relay, mut writer_rx) = a_dial_in_progress().await;
        app.shutdown().await.unwrap();
        let early = tokio::time::timeout(std::time::Duration::from_secs(1), writer_rx.recv()).await;
        assert!(early.is_err(), "a half-closed application lost its stream");
        let send = |frame_type: u8| {
            let stream = state.streams.get(&1).unwrap();
            stream.send((frame_type, Vec::new())).unwrap();
        };
        send(FRAME_OPEN_OK);
        let data = writer_rx.recv().await.unwrap();
        assert_eq!(
            (data[4], &data[FRAME_HEADER_SIZE..]),
            (FRAME_DATA, &b"hello"[..])
        );
        assert_eq!(writer_rx.recv().await.unwrap()[4], FRAME_CLOSE);
        send(FRAME_CLOSE);
        relay.await.unwrap().unwrap();
    }

    /// DATA frames and a CLOSE queued together reach the application as every byte and
    /// then end of stream: the CLOSE the writer gathers behind the DATA is acted on.
    #[tokio::test(flavor = "current_thread")]
    async fn data_and_close_queued_together_deliver_every_byte_then_end_of_stream() {
        let (writer_tx, mut writer_rx) = mpsc::channel(16);
        let state = Arc::new(ProxyState {
            streams: DashMap::new(),
            writer_tx,
            next_stream_id: AtomicU32::new(1),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut app = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (accepted, _) = listener.accept().await.unwrap();
        let relay = tokio::spawn(relay_connection(
            accepted,
            IpAddr::V4(Ipv4Addr::new(192, 0, 2, 79)),
            4433,
            state.clone(),
        ));
        let open = writer_rx.recv().await.unwrap();
        let stream_id = u32::from_le_bytes(open[0..4].try_into().unwrap());
        let tx = state.streams.get(&stream_id).unwrap().clone();
        tx.send((FRAME_OPEN_OK, Vec::new())).unwrap();
        // All queued before the relay's writer runs, on this one-thread runtime.
        tx.send((FRAME_DATA, b"one ".to_vec())).unwrap();
        tx.send((FRAME_DATA, b"two".to_vec())).unwrap();
        tx.send((FRAME_CLOSE, Vec::new())).unwrap();
        let mut got = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(5), app.read_to_end(&mut got))
            .await
            .expect("the application saw no end of stream after the CLOSE")
            .unwrap();
        assert_eq!(got, b"one two");
        drop(app);
        relay.await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn open_streams_report_shows_what_each_stream_carried() {
        let (writer_tx, mut writer_rx) = mpsc::channel(16);
        let state = Arc::new(ProxyState {
            streams: DashMap::new(),
            writer_tx,
            next_stream_id: AtomicU32::new(1),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut app = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (accepted, _) = listener.accept().await.unwrap();
        // A documentation address no other test uses, to find this stream in the report.
        let dest = "192.0.2.77:4431";
        let relay = tokio::spawn(relay_connection(
            accepted,
            IpAddr::V4(Ipv4Addr::new(192, 0, 2, 77)),
            4431,
            state.clone(),
        ));
        let ours = |now_ms: u64| {
            open_streams_report(now_ms)
                .split("; ")
                .find(|stream| stream.contains(dest))
                .map(str::to_string)
        };

        let open = writer_rx.recv().await.unwrap();
        assert_eq!(open[4], FRAME_OPEN);
        let stream_id = u32::from_le_bytes(open[0..4].try_into().unwrap());
        let report = ours(activity_now_ms()).expect("the stream is open");
        assert!(report.contains("awaiting OPEN_OK"), "{report}");

        let send = |frame_type: u8, payload: &[u8]| {
            state
                .streams
                .get(&stream_id)
                .unwrap()
                .send((frame_type, payload.to_vec()))
                .unwrap();
        };
        send(FRAME_OPEN_OK, &[]);
        let request = b"GET /v2/ HTTP/1.1\r\n\r\n";
        app.write_all(request).await.unwrap();
        let mut forwarded = 0;
        while forwarded < request.len() {
            let frame = writer_rx.recv().await.unwrap();
            assert_eq!(frame[4], FRAME_DATA);
            forwarded += frame.len() - FRAME_HEADER_SIZE;
        }
        let report = ours(activity_now_ms() + 12_000).expect("the stream is open");
        assert!(report.contains("awaiting a reply"), "{report}");
        assert!(
            report.contains(&format!("sent {} B", request.len())),
            "{report}"
        );
        assert!(report.contains("received 0 B (last never)"), "{report}");

        let reply = b"HTTP/1.1 401 Unauthorized\r\n";
        send(FRAME_DATA, reply);
        let mut delivered = vec![0u8; reply.len()];
        app.read_exact(&mut delivered).await.unwrap();
        let report = ours(activity_now_ms()).expect("the stream is open");
        assert!(report.contains(" relaying "), "{report}");
        assert!(
            report.contains(&format!("received {} B", reply.len())),
            "{report}"
        );

        send(FRAME_CLOSE, &[]);
        drop(app);
        relay.await.unwrap().unwrap();
        assert_eq!(
            ours(activity_now_ms()),
            None,
            "a closed stream is still listed"
        );
    }

    type StreamReceiver = mpsc::UnboundedReceiver<(u8, Vec<u8>)>;

    fn state_with_streams(
        ids: std::ops::RangeInclusive<u32>,
    ) -> (Arc<ProxyState>, Vec<StreamReceiver>) {
        let (writer_tx, _writer_rx) = mpsc::channel::<Vec<u8>>(1);
        let state = Arc::new(ProxyState {
            streams: DashMap::new(),
            writer_tx,
            next_stream_id: AtomicU32::new(ids.end() + 1),
        });
        let mut receivers = Vec::new();
        for stream_id in ids {
            let (tx, rx) = mpsc::unbounded_channel();
            state.streams.insert(stream_id, tx);
            receivers.push(rx);
        }
        (state, receivers)
    }

    /// A request that removed the name and failed before storing the adopted listener is
    /// followed by a keep of the listener alone, so the store does not end up empty.
    #[tokio::test(flavor = "current_thread")]
    async fn an_adopted_listener_is_kept_when_its_replacement_request_fails() {
        let good = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = good.local_addr().unwrap().port();
        let stale: std::os::fd::OwnedFd =
            std::net::TcpListener::bind("127.0.0.1:0").unwrap().into();
        let mut store = RecordingStore::passing(vec![good.into(), stale]);
        store.removal_then_failure = true;
        let listener = super::kept_listener(&store, "egress-proxy-v4", "127.0.0.1", port, false)
            .await
            .unwrap();
        assert_eq!(listener.local_addr().unwrap().port(), port);
        assert_eq!(
            store.calls(),
            [
                "take egress-proxy-v4",
                "forget egress-proxy-v4, failed",
                "keep egress-proxy-v4"
            ]
        );
    }

    /// systemd's removal waits up to `fdstore`'s bound for systemd to read it, so it runs on
    /// a blocking thread and never holds a runtime worker (a guest of one vCPU has one).
    #[test]
    fn the_store_removal_waits_off_the_runtime() {
        let source = include_str!("proxy.rs");
        let code = source.split("#[cfg(test)]").next().unwrap();
        let store = &code[code
            .find("impl ListenerStore for SystemdStore {")
            .expect("no ListenerStore for SystemdStore")..];
        let forget = &store[store.find("async fn forget(").expect("no forget")..];
        let forget = &forget[..forget.find("\n    }\n").unwrap()];
        assert!(
            forget.contains("tokio::task::spawn_blocking(move || {")
                && forget.contains("crate::fdstore::forget(&name,"),
            "SystemdStore::forget waits for systemd on the runtime:\n{forget}"
        );
    }

    /// A restore waits for the reconnect, so nothing between the end of a session and the
    /// next connect may wait for the ended session's streams: the session itself touches
    /// none of them, and the proxy only starts their reset.
    #[test]
    fn the_reconnect_does_not_wait_for_the_ended_sessions_streams() {
        let source = include_str!("proxy.rs");
        let code = source.split("#[cfg(test)]").next().unwrap();
        let body_of = |start: &str| {
            let body = &code[code.find(start).unwrap_or_else(|| panic!("no {start}"))..];
            &body[..body.find("\n}\n").unwrap()]
        };
        let session = body_of("async fn run_mux_session(");
        for walk in ["streams.", "reset_streams(", "take_streams("] {
            assert!(
                !session.contains(walk),
                "run_mux_session touches the streams ({walk}) before it returns"
            );
        }
        let proxy = body_of("pub async fn run_egress_proxy(");
        let ended = proxy
            .find("run_mux_session(")
            .expect("the proxy runs a session");
        let after = &proxy[ended..];
        let after = &after[after.find('\n').unwrap()..];
        assert!(
            after.contains("reset_in_background(ended);"),
            "the proxy starts the reset of the ended session's streams"
        );
        for wait in [".await", "reset_streams(", "take_streams(", "streams."] {
            assert!(
                !after.contains(wait),
                "between the end of a session and the next connect the proxy waits ({wait})"
            );
        }
    }

    /// `reset_in_background` returns while the reset cannot make progress, and the reset
    /// then runs without the caller.
    #[test]
    fn the_reset_of_an_ended_session_runs_after_the_call_returns() {
        let (state, mut receivers) = state_with_streams(1..=1);
        // The reset needs this stream's entry, and the test holds it.
        let held = state.streams.get_mut(&1).unwrap();
        let (returned_tx, returned_rx) = std::sync::mpsc::channel();
        let ended = state.clone();
        let caller = std::thread::spawn(move || {
            assert!(reset_in_background(ended));
            let _ = returned_tx.send(());
        });
        let returned = returned_rx.recv_timeout(std::time::Duration::from_secs(5));
        drop(held);
        caller.join().unwrap();
        assert!(
            returned.is_ok(),
            "reset_in_background waited for the streams of the ended session"
        );
        let mut rx = receivers.pop().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let frame = loop {
            match rx.try_recv() {
                Ok(frame) => break frame,
                Err(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(1))
                }
                Err(e) => panic!("the stream was not reset after the call returned: {e}"),
            }
        };
        assert_eq!(frame, (FRAME_RST, Vec::new()));
    }

    /// A session that opened no stream starts no reset thread.
    #[test]
    fn a_session_without_streams_starts_no_reset() {
        let (state, _receivers) = state_with_streams(1..=1);
        state.next_stream_id.store(1, Ordering::Relaxed);
        assert!(
            !reset_in_background(state.clone()),
            "a reset was started for a session whose stream counter never moved"
        );
        assert_eq!(state.streams.len(), 1);
    }

    /// A handler that ends on its own takes its entry's shard to remove it. The reset holds
    /// no shard while it resets a stream, so that handler never waits for the walk.
    #[test]
    fn a_reset_holds_no_lock_of_the_map_while_it_resets_a_stream() {
        let (state, _receivers) = state_with_streams(1..=256);
        let mut locked = std::collections::BTreeSet::new();
        let taken = take_streams(&state, |_stream| {
            for id in 1..=256u32 {
                if state.streams.try_get_mut(&id).is_locked() {
                    locked.insert(id);
                }
            }
        });
        assert_eq!(taken, 256);
        assert!(
            locked.is_empty(),
            "the reset held the map's lock over {} of 256 entries while it reset a stream",
            locked.len()
        );
    }

    #[test]
    fn a_reset_sends_rst_to_every_stream_and_forgets_them() {
        let (state, receivers) = state_with_streams(1..=3);
        assert_eq!(reset_streams(&state), 3);
        assert!(state.streams.is_empty());
        for mut rx in receivers {
            assert_eq!(rx.try_recv().ok(), Some((FRAME_RST, Vec::new())));
            // The sender is gone with the map entry.
            assert_eq!(rx.try_recv(), Err(mpsc::error::TryRecvError::Disconnected));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn egress_generation_timeout_is_a_readiness_error() {
        let (_publisher, receiver) = watch::channel(7u64);
        let error = wait_for_egress_gen(
            &receiver,
            7,
            std::time::Duration::ZERO,
            "injected restore wait",
        )
        .await
        .expect_err("an unchanged egress generation must fail restore readiness");

        let diagnostic = format!("{error:#}");
        assert!(
            diagnostic.contains("timed out"),
            "unexpected error: {diagnostic}"
        );
        assert!(
            diagnostic.contains("current=7"),
            "timeout must identify the generation that failed to advance: {diagnostic}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn dropped_egress_publisher_rejects_even_a_retained_matching_generation() {
        let (publisher, receiver) = watch::channel(8u64);
        drop(publisher);

        let error = wait_for_egress_gen(
            &receiver,
            7,
            std::time::Duration::from_secs(1),
            "injected restore wait",
        )
        .await
        .expect_err("a retained generation from a dead proxy is not readiness");

        assert!(
            format!("{error:#}").contains("publisher stopped"),
            "unexpected error: {error:#}"
        );
    }
}
