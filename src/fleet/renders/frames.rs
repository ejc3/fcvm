//! Pages mode's frame socket (`fcvm fleet renders-frames`; fleet/PROTOCOL.md, "The frame
//! socket"): the process that serves viewers each render as it completes and the screenshots.
//!
//! It is a process of its own, as the aggregator is, so no parser of what viewers send runs in
//! the agent. The module starts it in `renders-harness/frames` and feeds it on its standard
//! input, one JSON line at a time ([`Feed`]): the roster first, then each tile's latest render
//! with the number of renders the tile has completed, and the latest report. End of input (the
//! module is gone, however it went) ends it, and the module's reaper kills its cgroup in any
//! case. It reads the image store the module writes (`super::shots`) and writes nothing.
//!
//! The [`Board`] holds the latest render of each tile and the latest stats, nothing more. A
//! connection keeps, per tile, the count of the last render it was sent and when: it sends a
//! tile's latest render when the tile has a newer one and its `per_tile_ms` has passed, with
//! `skipped` the renders the tile completed in between. A connection that stops reading waits
//! in its own send; the board does not wait for it and holds nothing more for it, so what a
//! connection costs is bounded by the roster. A send that does not finish in [`SEND_DEADLINE`]
//! ends the connection.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use axum::extract::connect_info::Connected;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::{header, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::serve::IncomingStream;
use axum::Router;
use fleet_core::renders::RendersPage;
use fleet_core::renders_wall::SIDES;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::AsyncBufReadExt;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::cli::FleetRendersFramesArgs;
use crate::network::source_limit::{is_relay_address, Counts, Held, Source};

/// The protocol's version, in the hello.
pub const VERSION: u32 = 1;
/// Connections at once, and from one source.
pub const MAX_CONNECTIONS: usize = 256;
pub const MAX_PER_SOURCE: usize = 8;
/// The least time between two `render` messages of one tile on one connection: the default,
/// and what a smaller `want` is raised to.
pub const DEFAULT_PER_TILE_MS: u64 = 500;
pub const MIN_PER_TILE_MS: u64 = 100;
/// A `want` above this is lowered to it (an hour), so no deadline overflows.
pub const MAX_PER_TILE_MS: u64 = 3_600_000;
/// A message to a viewer that is not sent within this ends the connection.
pub const SEND_DEADLINE: Duration = Duration::from_secs(20);
/// The largest message a viewer may send (`want` is a few dozen bytes).
pub const MAX_VIEWER_MESSAGE: usize = 4096;
/// An image's path, as the hello names it.
pub const SHOT_TEMPLATE: &str = "/shot/{side}/{page}/{sha256}.jpg";

/// The refusals before the upgrade, in the `503` body's `error`.
pub const FULL: &str = "the frame socket is full";
pub const FULL_FROM_SOURCE: &str = "too many connections from this address";

/// One completed render, as the module publishes it and a viewer gets it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Render {
    pub side: String,
    pub page: String,
    /// The side's render number.
    pub seq: u64,
    /// When the answer arrived (Unix ms, the host's clock).
    pub at: u64,
    pub ms: f64,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// The side's renders in flight when it started.
    pub level: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One line of the module's feed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Feed {
    /// First, once: the pages in the wall's order.
    Roster { pages: Vec<RendersPage> },
    /// The latest render of its tile; `n` counts the tile's completed renders.
    Render { n: u64, render: Render },
    /// The module's report (`state.renders.report`'s shape).
    Stats { at: u64, report: serde_json::Value },
}

/// The connection limits.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub total: usize,
    pub per_source: usize,
}

pub const LIMITS: Limits = Limits {
    total: MAX_CONNECTIONS,
    per_source: MAX_PER_SOURCE,
};

/// What every connection reads: each tile's latest render with its count, and the latest
/// stats message with its version.
#[derive(Default)]
struct Board {
    tiles: Vec<Option<(u64, Arc<Render>)>>,
    stats: Option<(u64, Arc<str>)>,
}

pub struct Frames {
    pages: Vec<RendersPage>,
    hello: String,
    store: PathBuf,
    limits: Limits,
    board: Mutex<Board>,
    /// Bumped on every change of the board; each connection waits on it.
    changed: watch::Sender<u64>,
    total: Arc<Counts<()>>,
    per_source: Arc<Counts<Source>>,
}

/// Whether connections from `ip` are counted by their source. Relay addresses (private and
/// link-local) are the host's own: the IPv4 front connects from the host's private address for
/// every IPv4 viewer and counts them by source itself. Loopback is counted: nothing relays
/// viewers to this socket over it.
pub fn counted_by_source(ip: IpAddr) -> bool {
    let ip = match ip {
        IpAddr::V6(a) => a.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    };
    ip.is_loopback() || !is_relay_address(ip)
}

/// `per_tile_ms` of a viewer's `want`, raised to [`MIN_PER_TILE_MS`] and lowered to
/// [`MAX_PER_TILE_MS`]; `None` for any other message.
pub fn want(text: &str) -> Option<Duration> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    if v["type"] != "want" {
        return None;
    }
    let ms = v["per_tile_ms"].as_f64().filter(|m| m.is_finite())?;
    let ms = ms.clamp(MIN_PER_TILE_MS as f64, MAX_PER_TILE_MS as f64);
    Some(Duration::from_millis(ms.round() as u64))
}

/// A refusal before the upgrade.
fn refused(why: &str) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
        ],
        json!({ "error": why }).to_string(),
    )
        .into_response()
}

fn status(code: StatusCode) -> Response {
    (
        code,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
        ],
    )
        .into_response()
}

/// A connection's peer address, for every listener this process serves on.
#[derive(Debug, Clone, Copy)]
pub struct Peer(pub SocketAddr);

impl Connected<IncomingStream<'_, tokio::net::TcpListener>> for Peer {
    fn connect_info(stream: IncomingStream<'_, tokio::net::TcpListener>) -> Self {
        Peer(*stream.remote_addr())
    }
}

impl Connected<IncomingStream<'_, crate::fleet::aggregate::tls::TlsListener>> for Peer {
    fn connect_info(stream: IncomingStream<'_, crate::fleet::aggregate::tls::TlsListener>) -> Self {
        Peer(*stream.remote_addr())
    }
}

impl Frames {
    pub fn new(pages: Vec<RendersPage>, store: PathBuf, limits: Limits) -> Arc<Frames> {
        let hello = json!({
            "type": "hello", "v": VERSION, "pages": pages, "sides": SIDES, "shot": SHOT_TEMPLATE,
        })
        .to_string();
        let tiles = SIDES.len() * pages.len();
        Arc::new(Frames {
            pages,
            hello,
            store,
            limits,
            board: Mutex::new(Board {
                tiles: vec![None; tiles],
                stats: None,
            }),
            changed: watch::Sender::new(0),
            total: Counts::new(),
            per_source: Counts::new(),
        })
    }

    fn tile(&self, side: &str, page: &str) -> Option<usize> {
        let s = SIDES.iter().position(|x| *x == side)?;
        let p = self.pages.iter().position(|x| x.id == page)?;
        Some(s * self.pages.len() + p)
    }

    /// Take one line of the feed. Never waits: the board is replaced under its lock and every
    /// connection is woken.
    pub fn apply(&self, feed: Feed) {
        let mut board = self.board.lock().unwrap_or_else(|e| e.into_inner());
        match feed {
            Feed::Roster { .. } => return,
            Feed::Render { n, render } => {
                let Some(tile) = self.tile(&render.side, &render.page) else {
                    tracing::warn!(target: "renders", side = %render.side, page = %render.page, "a render of no tile");
                    return;
                };
                board.tiles[tile] = Some((n, Arc::new(render)));
            }
            Feed::Stats { at, report } => {
                let version = board.stats.as_ref().map_or(1, |(v, _)| v + 1);
                let text = json!({"type": "stats", "at": at, "report": report}).to_string();
                board.stats = Some((version, text.into()));
            }
        }
        drop(board);
        self.changed.send_modify(|v| *v += 1);
    }

    /// The file `GET <path>` answers with: `400` for a path with `..` or an empty part or a
    /// `sha256` that is not 64 hex digits, `404` for any other path that names no image of a
    /// tile.
    pub fn shot_file(&self, path: &str) -> Result<PathBuf, StatusCode> {
        let rest = path.strip_prefix("/shot/").ok_or(StatusCode::NOT_FOUND)?;
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.iter().any(|p| p.is_empty() || *p == "..") {
            return Err(StatusCode::BAD_REQUEST);
        }
        let [side, page, file] = parts[..] else {
            return Err(StatusCode::NOT_FOUND);
        };
        let sha = file.strip_suffix(".jpg").ok_or(StatusCode::NOT_FOUND)?;
        if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(StatusCode::BAD_REQUEST);
        }
        self.tile(side, page).ok_or(StatusCode::NOT_FOUND)?;
        Ok(super::shots::image_path(&self.store, side, page, sha))
    }

    /// What every listener serves: `/frames` (the WebSocket) and `/shot/...`; anything else is
    /// `404`. No `Origin` is refused, as at the fleet's other host sockets (the renderers and
    /// the aggregator): the socket and the images are what every viewer of the wall gets.
    pub fn router(self: &Arc<Self>) -> Router {
        Router::new()
            .route("/frames", get(frames_route))
            .route("/shot/{*rest}", get(shot_route))
            .fallback(|| async { status(StatusCode::NOT_FOUND) })
            .with_state(self.clone())
    }

    /// Take a connection's places, or say why it is refused.
    fn admit(&self, ip: IpAddr) -> Result<(Held<()>, Option<Held<Source>>), &'static str> {
        let source = if counted_by_source(ip) {
            Some(
                self.per_source
                    .take(Source::of(ip), self.limits.per_source)
                    .ok_or(FULL_FROM_SOURCE)?,
            )
        } else {
            None
        };
        let total = self.total.take((), self.limits.total).ok_or(FULL)?;
        Ok((total, source))
    }
}

async fn frames_route(
    ws: WebSocketUpgrade,
    ConnectInfo(Peer(peer)): ConnectInfo<Peer>,
    State(frames): State<Arc<Frames>>,
) -> Response {
    let places = match frames.admit(peer.ip()) {
        Ok(p) => p,
        Err(why) => {
            tracing::debug!(target: "renders", %peer, why, "frame socket refused");
            return refused(why);
        }
    };
    ws.max_message_size(MAX_VIEWER_MESSAGE)
        .on_upgrade(move |socket| async move {
            // Held for the connection's life; an upgrade that never happens drops them.
            let _places = places;
            viewer(socket, frames).await;
        })
}

async fn shot_route(uri: Uri, State(frames): State<Arc<Frames>>) -> Response {
    let path = match frames.shot_file(uri.path()) {
        Ok(p) => p,
        Err(code) => return status(code),
    };
    match tokio::fs::read(&path).await {
        Ok(bytes) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "image/jpeg"),
                (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
                (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
            ],
            bytes,
        )
            .into_response(),
        // Never stored, or its tile has moved on four images since.
        Err(_) => status(StatusCode::NOT_FOUND),
    }
}

async fn send(socket: &mut WebSocket, text: &str) -> bool {
    matches!(
        tokio::time::timeout(SEND_DEADLINE, socket.send(Message::Text(text.into()))).await,
        Ok(Ok(()))
    )
}

/// A viewer's `render` message: the render, and how many of its tile's renders completed
/// since the last one this connection was sent.
pub fn render_message(render: &Render, skipped: u64) -> String {
    let mut v = serde_json::to_value(render).unwrap_or_default();
    v["type"] = json!("render");
    v["skipped"] = json!(skipped);
    v.to_string()
}

/// One connection: the hello, then each tile's latest render (the first with `skipped` 0) and
/// the stats as they change.
async fn viewer(mut socket: WebSocket, frames: Arc<Frames>) {
    let mut changed = frames.changed.subscribe();
    if !send(&mut socket, &frames.hello).await {
        return;
    }
    // The tile's count of the last render sent; a tile's latest at connect is sent with
    // `skipped` 0.
    let mut sent: Vec<u64> = {
        let board = frames.board.lock().unwrap_or_else(|e| e.into_inner());
        board
            .tiles
            .iter()
            .map(|t| t.as_ref().map_or(0, |(n, _)| n.saturating_sub(1)))
            .collect()
    };
    let mut sent_at: Vec<Option<Instant>> = vec![None; sent.len()];
    let mut stats_sent = 0u64;
    let mut per_tile = Duration::from_millis(DEFAULT_PER_TILE_MS);
    loop {
        changed.borrow_and_update();
        let now = Instant::now();
        let mut due = Vec::new();
        let mut next: Option<Instant> = None;
        let stats = {
            let board = frames.board.lock().unwrap_or_else(|e| e.into_inner());
            for (i, tile) in board.tiles.iter().enumerate() {
                let Some((n, render)) = tile else {
                    continue;
                };
                if *n <= sent[i] {
                    continue;
                }
                match sent_at[i] {
                    Some(at) if now < at + per_tile => {
                        let when = at + per_tile;
                        next = Some(next.map_or(when, |t| t.min(when)));
                    }
                    _ => due.push((i, *n, render.clone())),
                }
            }
            board
                .stats
                .as_ref()
                .filter(|(v, _)| *v > stats_sent)
                .cloned()
        };
        if let Some((version, text)) = stats {
            if !send(&mut socket, &text).await {
                return;
            }
            stats_sent = version;
        }
        for (i, n, render) in due {
            let skipped = n - sent[i] - 1;
            if !send(&mut socket, &render_message(&render, skipped)).await {
                return;
            }
            sent[i] = n;
            sent_at[i] = Some(now);
        }
        tokio::select! {
            r = changed.changed() => if r.is_err() {
                return;
            },
            _ = tokio::time::sleep_until(next.unwrap_or(now)), if next.is_some() => {}
            msg = socket.recv() => match msg {
                Some(Ok(Message::Text(text))) => {
                    if let Some(ms) = want(&text) {
                        per_tile = ms;
                    }
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                Some(Ok(_)) => {}
            },
        }
    }
}

/// `fcvm fleet renders-frames`: read the roster, listen, then apply the feed until it ends.
pub async fn cmd(args: FleetRendersFramesArgs) -> Result<()> {
    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    let first = lines
        .next_line()
        .await?
        .context("the feed ended before its roster")?;
    let Feed::Roster { pages } =
        serde_json::from_str(&first).with_context(|| format!("the feed's first line {first:?}"))?
    else {
        bail!("the feed's first line is not the roster: {first}");
    };
    let frames = Frames::new(pages, args.store.clone(), LIMITS);
    let mut serving = tokio::task::JoinSet::new();
    for addr in &args.listen {
        let l = tokio::net::TcpListener::bind(addr)
            .await
            .with_context(|| format!("listening on {addr}"))?;
        eprintln!("renders frames serving on {}", l.local_addr()?);
        let app = frames
            .router()
            .into_make_service_with_connect_info::<Peer>();
        let addr = addr.clone();
        serving.spawn(async move { (addr, axum::serve(l, app).await) });
    }
    if !args.tls_listen.is_empty() {
        use crate::fleet::aggregate::tls;
        let file = args
            .tls_file
            .as_deref()
            .context("--tls-listen needs --tls-file")?;
        let certs = tls::CertFile::load(file)?;
        tokio::spawn(certs.clone().watch(tls::RELOAD));
        for addr in &args.tls_listen {
            let l = tls::TlsListener::bind(addr, certs.clone()).await?;
            eprintln!("renders frames serving with TLS on {}", l.address());
            let app = frames
                .router()
                .into_make_service_with_connect_info::<Peer>();
            let addr = addr.clone();
            serving.spawn(async move { (addr, axum::serve(l, app).await) });
        }
    }
    loop {
        tokio::select! {
            line = lines.next_line() => match line? {
                Some(line) => match serde_json::from_str::<Feed>(&line) {
                    Ok(feed) => frames.apply(feed),
                    Err(e) => tracing::warn!(target: "renders", "a feed line that does not parse ({e}): {line:.200}"),
                },
                // The module is gone.
                None => return Ok(()),
            },
            Some(done) = serving.join_next() => match done {
                Ok((addr, Ok(()))) => bail!("the listener on {addr} stopped"),
                Ok((addr, Err(e))) => return Err(anyhow::Error::from(e).context(format!("serving on {addr}"))),
                Err(e) => return Err(e.into()),
            },
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite;

    pub type Ws = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

    pub fn pages(n: usize) -> Vec<RendersPage> {
        (0..n)
            .map(|i| {
                let url = format!("https://p{i}.example.test/front");
                RendersPage {
                    id: crate::fleet::renders::page_id(&url),
                    url,
                }
            })
            .collect()
    }

    pub fn render(side: usize, page: &RendersPage, seq: u64, ok: bool) -> Render {
        Render {
            side: SIDES[side].into(),
            page: page.id.clone(),
            seq,
            at: 1_795_623_530_000 + seq,
            ms: 288.8,
            ok,
            sha256: ok.then(|| format!("{seq:064x}")),
            bytes: ok.then_some(17_377),
            level: 15,
            error: (!ok).then(|| "navigate: timed out".into()),
        }
    }

    /// A frame socket on a plain listener on loopback.
    pub async fn serve(frames: &Arc<Frames>) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = frames
            .router()
            .into_make_service_with_connect_info::<Peer>();
        tokio::spawn(async move { axum::serve(listener, app).await });
        addr
    }

    /// A WebSocket to `/frames` from `from` (127.0.0.1 if none), with an `Origin` when given;
    /// a refusal is its status and body.
    pub async fn connect(
        addr: SocketAddr,
        from: Option<&str>,
        origin: Option<&str>,
    ) -> Result<Ws, (u16, String)> {
        use tungstenite::client::IntoClientRequest;
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        let from: std::net::Ipv4Addr = from.unwrap_or("127.0.0.1").parse().unwrap();
        socket.bind((from, 0).into()).unwrap();
        let stream = socket.connect(addr).await.unwrap();
        let mut request = format!("ws://{addr}/frames").into_client_request().unwrap();
        if let Some(o) = origin {
            request.headers_mut().insert("origin", o.parse().unwrap());
        }
        match tokio_tungstenite::client_async(request, stream).await {
            Ok((ws, _)) => Ok(ws),
            Err(tungstenite::Error::Http(r)) => Err((
                r.status().as_u16(),
                String::from_utf8_lossy(r.body().as_deref().unwrap_or_default()).into_owned(),
            )),
            Err(e) => panic!("connecting: {e}"),
        }
    }

    pub async fn next(ws: &mut Ws) -> serde_json::Value {
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(10), ws.next())
                .await
                .expect("a message within 10 s")
                .expect("the socket is open")
                .unwrap();
            if let tungstenite::Message::Text(t) = msg {
                return serde_json::from_str(&t).unwrap();
            }
        }
    }

    /// One HTTP GET on a fresh connection, the path sent as it is: status, head and body.
    pub async fn get(addr: SocketAddr, path: &str, origin: Option<&str>) -> (u16, String, Vec<u8>) {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let origin = origin.map_or(String::new(), |o| format!("Origin: {o}\r\n"));
        s.write_all(
            format!("GET {path} HTTP/1.1\r\nHost: x\r\n{origin}Connection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
        let mut bytes = Vec::new();
        s.read_to_end(&mut bytes).await.unwrap();
        let split = bytes.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&bytes[..split]).to_lowercase();
        let code = head[9..12].parse().unwrap();
        (code, head, bytes[split + 4..].to_vec())
    }

    fn frames(n: usize, limits: Limits) -> (Arc<Frames>, tempfile::TempDir, Vec<RendersPage>) {
        let store = tempfile::tempdir().unwrap();
        let p = pages(n);
        (
            Frames::new(p.clone(), store.path().to_path_buf(), limits),
            store,
            p,
        )
    }

    /// The hello names the module's pages in the wall's order, the two sides and the path
    /// of an image; then every tile that has rendered is sent its latest render, `skipped` 0.
    #[tokio::test]
    async fn the_hello_is_the_modules_roster_and_every_tile_follows_it() {
        let (frames, _store, p) = frames(3, LIMITS);
        for side in 0..2 {
            for (i, page) in p.iter().enumerate() {
                for seq in 1..=3 {
                    let n = seq;
                    frames.apply(Feed::Render {
                        n,
                        render: render(side, page, 10 * i as u64 + seq, true),
                    });
                }
            }
        }
        let addr = serve(&frames).await;
        let mut ws = connect(addr, None, None).await.unwrap();
        let hello = next(&mut ws).await;
        assert_eq!(hello["type"], "hello");
        assert_eq!(hello["v"], 1);
        assert_eq!(hello["pages"], serde_json::to_value(&p).unwrap());
        assert_eq!(hello["sides"], json!(["fcvm", "kitesurf"]));
        assert_eq!(hello["shot"], "/shot/{side}/{page}/{sha256}.jpg");
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..6 {
            let r = next(&mut ws).await;
            assert_eq!(
                (r["type"].as_str(), r["ok"].as_bool()),
                (Some("render"), Some(true))
            );
            assert_eq!(r["skipped"], 0, "{r}");
            assert_eq!(r["sha256"].as_str().unwrap().len(), 64);
            assert_eq!(r["seq"].as_u64().unwrap() % 10, 3, "the latest: {r}");
            seen.insert((r["side"].to_string(), r["page"].to_string()));
        }
        assert_eq!(seen.len(), 6);
    }

    /// Every render a tile completes is counted in what the viewer is sent: each message's
    /// `skipped` is the tile's renders between it and the one before.
    #[tokio::test]
    async fn skipped_is_counted_exactly() {
        let (frames, _store, p) = frames(1, LIMITS);
        let addr = serve(&frames).await;
        let mut ws = connect(addr, None, None).await.unwrap();
        next(&mut ws).await;
        ws.send(tungstenite::Message::Text(
            json!({"type": "want", "per_tile_ms": 100})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        let total = 400u64;
        let publisher = {
            let frames = frames.clone();
            let page = p[0].clone();
            tokio::spawn(async move {
                for n in 1..=total {
                    frames.apply(Feed::Render {
                        n,
                        render: render(0, &page, n, n % 7 != 0),
                    });
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
        };
        let (mut last, mut counted, mut messages) = (0u64, 0u64, 0u64);
        while last < total {
            let r = next(&mut ws).await;
            if r["type"] != "render" {
                continue;
            }
            let n = r["seq"].as_u64().unwrap();
            assert_eq!(r["skipped"].as_u64().unwrap(), n - last - 1, "{r}");
            counted += 1 + r["skipped"].as_u64().unwrap();
            last = n;
            messages += 1;
        }
        publisher.await.unwrap();
        assert_eq!(counted, total);
        assert!(
            messages < total / 4,
            "{messages} messages: the tile was not held to its rate"
        );
    }

    #[test]
    fn want_is_raised_to_100_ms() {
        let w =
            |ms: serde_json::Value| want(&json!({"type": "want", "per_tile_ms": ms}).to_string());
        assert_eq!(w(json!(500)), Some(Duration::from_millis(500)));
        assert_eq!(w(json!(1)), Some(Duration::from_millis(100)));
        assert_eq!(w(json!(0)), Some(Duration::from_millis(100)));
        assert_eq!(w(json!(-5)), Some(Duration::from_millis(100)));
        assert_eq!(w(json!(250.4)), Some(Duration::from_millis(250)));
        assert_eq!(w(json!(1e30)), Some(Duration::from_millis(MAX_PER_TILE_MS)));
        assert_eq!(w(json!("fast")), None);
        assert_eq!(want(r#"{"type":"other","per_tile_ms":100}"#), None);
        assert_eq!(want("not json"), None);
    }

    /// A smaller `want` gives no more than one `render` of a tile every 100 ms, and a larger
    /// one fewer.
    #[tokio::test]
    async fn a_tiles_renders_are_held_to_the_viewers_want() {
        let (frames, _store, p) = frames(1, LIMITS);
        let addr = serve(&frames).await;
        let count = |want_ms: u64| {
            let frames = frames.clone();
            let page = p[0].clone();
            async move {
                let mut ws = connect(addr, None, None).await.unwrap();
                next(&mut ws).await;
                ws.send(tungstenite::Message::Text(
                    json!({"type": "want", "per_tile_ms": want_ms})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;
                let started = std::time::Instant::now();
                let mut n = 1_000_000 * want_ms;
                let mut got = 0;
                while started.elapsed() < Duration::from_millis(1000) {
                    n += 1;
                    frames.apply(Feed::Render {
                        n,
                        render: render(0, &page, n, true),
                    });
                    while let Ok(Some(Ok(m))) =
                        tokio::time::timeout(Duration::from_millis(5), ws.next()).await
                    {
                        got += u32::from(
                            matches!(m, tungstenite::Message::Text(t) if t.contains("\"render\"")),
                        );
                    }
                }
                got
            }
        };
        let fast = count(1).await;
        let slow = count(1000).await;
        // at most one at once and one every 100 ms over a second (and a little)
        assert!((2..=12).contains(&fast), "{fast}");
        assert!(slow <= 2 && slow < fast, "{slow} against {fast}");
    }

    /// Eight connections from one source, 256 in all; one over either is refused before the
    /// upgrade with 503 and a JSON body that says which. A connection that ends gives its
    /// place back. Relay addresses count against the total alone.
    #[tokio::test]
    async fn the_per_source_and_total_limits_refuse_with_503() {
        assert_eq!((MAX_PER_SOURCE, MAX_CONNECTIONS), (8, 256));
        let (frames, _store, _) = frames(
            1,
            Limits {
                total: 3,
                per_source: 2,
            },
        );
        let addr = serve(&frames).await;
        let mut held = vec![
            connect(addr, None, None).await.unwrap(),
            connect(addr, None, None).await.unwrap(),
        ];
        let (code, body) = connect(addr, None, None).await.err().unwrap();
        assert_eq!(code, 503);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body).unwrap(),
            json!({"error": FULL_FROM_SOURCE})
        );
        held.push(connect(addr, Some("127.0.0.2"), None).await.unwrap());
        let (code, body) = connect(addr, Some("127.0.0.3"), None).await.err().unwrap();
        assert_eq!(code, 503);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body).unwrap(),
            json!({"error": FULL})
        );
        // one ends: its source and the total have a place again
        let mut gone = held.remove(0);
        gone.close(None).await.unwrap();
        let until = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match connect(addr, None, None).await {
                Ok(ws) => {
                    held.push(ws);
                    break;
                }
                Err(_) if std::time::Instant::now() < until => {
                    tokio::time::sleep(Duration::from_millis(20)).await
                }
                Err(e) => panic!("the place was not given back: {e:?}"),
            }
        }
        for (ip, counted) in [
            ("127.0.0.1", true),
            ("198.51.100.7", true),
            ("2001:db8::7", true),
            ("::1", true),
            ("10.0.1.5", false),
            ("172.31.4.4", false),
            ("::ffff:10.0.1.5", false),
            ("fd00::5", false),
            ("::ffff:127.0.0.1", true),
        ] {
            assert_eq!(counted_by_source(ip.parse().unwrap()), counted, "{ip}");
        }
    }

    /// A page on another origin is served, as at the fleet's other host sockets.
    #[tokio::test]
    async fn any_origin_is_served() {
        let (frames, store, p) = frames(1, LIMITS);
        let addr = serve(&frames).await;
        let mut ws = connect(addr, None, Some("https://elsewhere.example.test"))
            .await
            .unwrap();
        assert_eq!(next(&mut ws).await["type"], "hello");
        let sha = "ab".repeat(32);
        let path = super::super::shots::image_path(store.path(), "fcvm", &p[0].id, &sha);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"\xff\xd8\xff jpeg").unwrap();
        let (code, head, _) = get(
            addr,
            &format!("/shot/fcvm/{}/{sha}.jpg", p[0].id),
            Some("https://elsewhere.example.test"),
        )
        .await;
        assert_eq!(code, 200);
        assert!(head.contains("access-control-allow-origin: *"), "{head}");
    }

    /// `/shot/<side>/<page>/<sha256>.jpg` is the image, immutable; a path with `..` or an empty
    /// part, or a sha that is not 64 hex digits, is 400; any other path, and an image the
    /// store does not hold, is 404.
    #[tokio::test]
    async fn shot_paths_are_checked_before_the_store_is_read() {
        let (frames, store, p) = frames(1, LIMITS);
        let addr = serve(&frames).await;
        let id = &p[0].id;
        let sha = "0123456789abcdef".repeat(4);
        let path = super::super::shots::image_path(store.path(), "kitesurf", id, &sha);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"\xff\xd8\xff jpeg").unwrap();
        // a file beside the store that a traversal would reach
        std::fs::write(store.path().join(format!("{sha}.jpg")), b"secret").unwrap();
        let (code, head, body) = get(addr, &format!("/shot/kitesurf/{id}/{sha}.jpg"), None).await;
        assert_eq!(code, 200);
        assert!(head.contains("content-type: image/jpeg"), "{head}");
        assert!(
            head.contains("cache-control: public, max-age=31536000, immutable"),
            "{head}"
        );
        assert_eq!(body, b"\xff\xd8\xff jpeg");
        for (path, want) in [
            (format!("/shot/kitesurf/../../{sha}.jpg"), 400),
            (format!("/shot/kitesurf/{id}/../{sha}.jpg"), 400),
            (format!("/shot/../{sha}.jpg"), 400),
            (format!("/shot/kitesurf//{sha}.jpg"), 400),
            (format!("/shot/kitesurf/{id}/{}.jpg", &sha[1..]), 400),
            (format!("/shot/kitesurf/{id}/{}g.jpg", &sha[1..]), 400),
            (format!("/shot/kitesurf/no.such.page/{sha}.jpg"), 404),
            (format!("/shot/chrome/{id}/{sha}.jpg"), 404),
            (format!("/shot/fcvm/{id}/{sha}.jpg"), 404),
            (format!("/shot/kitesurf/{id}/{sha}.png"), 404),
            (format!("/shot/kitesurf/{id}/x/{sha}.jpg"), 404),
            ("/shot".to_string(), 404),
            ("/".to_string(), 404),
            ("/stats".to_string(), 404),
        ] {
            let (code, _, body) = get(addr, &path, None).await;
            assert_eq!(code, want, "{path}");
            assert_ne!(body, b"secret", "{path}");
        }
    }
}
