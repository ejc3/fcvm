//! Pages mode's frame socket (`fcvm fleet renders-frames`; fleet/PROTOCOL.md, "The frame
//! socket"): the process that serves viewers each render as it completes and the screenshots.
//!
//! It is a process of its own, as the aggregator is, so no parser of what viewers send runs in
//! the agent. The module starts it in `renders-harness/frames` and feeds it on its standard
//! input, one JSON line at a time ([`Feed`]): the roster first, then the coordinator's admission
//! keys as they change, each tile's latest render with the number of renders the tile has
//! completed, when its oldest render still out started, and the latest report. No error or log quotes a line, which may hold the keys. End of input (the
//! module is gone, however it went) ends it, and the module's reaper kills its cgroup in any
//! case. It reads the image store the module writes (`super::shots`) and writes nothing.
//!
//! The [`Board`] holds the latest render of each tile and the latest stats, nothing more. A
//! connection keeps, per tile, the count of the last render it was sent and when: it sends a
//! tile's latest render when the tile has a newer one and its `per_tile_ms` has passed, with
//! `skipped` the renders the tile completed in between. A connection that stops reading waits
//! in its own send; the board does not wait for it and holds nothing more for it, so what a
//! connection costs is bounded by the roster. A send that does not finish in [`SEND_DEADLINE`]
//! ends the connection. Connections are admitted and given deadlines by [`super::wire`].
//!
//! Every listener asks for the coordinator's admission as a socket's first message, and gives an
//! image only for the grant its socket was sent with the render (`fleet::socket_content`).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Router};
use fleet_core::renders::RendersPage;
use fleet_core::renders_wall::SIDES;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite};
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::handshake::server::create_response_with_body;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Message, Role, WebSocketConfig};
use tokio_tungstenite::WebSocketStream;
use tokio_util::sync::CancellationToken;

use super::wire::{self, Admission, Inbound, Peer, Places};
use crate::cli::FleetRendersFramesArgs;
use crate::fleet::aggregate::{ADMIT_WAIT, REPLACED_CLOSE_WAIT};
use crate::fleet::socket_content::{preflight, Admitted, Gate, Grants, Session};
use crate::network::source_limit::{Counts, Held, Source};

/// The protocol's version, in the hello.
pub const VERSION: u32 = 1;
/// WebSockets at once, and from one source (an IPv4 address or an IPv6 /64).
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
/// A viewer is told a tile is rendering once the tile's oldest render still out has been out this
/// long. In the held runs of campaign renders-20261231, the median render time was above 2000 ms for
/// none of fcvm's 14 pages and 2 of Kitesurf's 14, so most renders cost no message.
pub const RENDERING_TOLD_MS: u64 = 2000;
/// The largest message, and frame, a viewer may send (`want` is a few dozen bytes). A frame
/// whose header declares more is refused before its payload is read.
pub const MAX_VIEWER_MESSAGE: usize = 4096;
/// The WebSocket's own write buffer, and the most it may hold: a `stats` message is the
/// largest the host sends (tens of KiB for 14 pages).
pub const WS_WRITE_BUFFER: usize = 0;
pub const WS_MAX_WRITE_BUFFER: usize = 256 * 1024;
/// An image is read from the store and written in pieces of this size, so a viewer that does
/// not read its response holds one piece, not the image.
pub const IMAGE_CHUNK: usize = 16 * 1024;
/// Where every image is fetched, as the hello names it: the grant says which.
pub const SHOT_PATH: &str = "/shot";
/// A socket keeps this many unused image grants times its tiles, in one queue whose oldest goes
/// first: 8 s of renders at the page's rate (one every 500 ms a tile), the page's own deadline for
/// a fetch.
pub const GRANTS_PER_TILE: usize = 16;
/// Descriptors the process needs beyond one a connection (the feed, the listeners, the store's
/// files while they are read).
pub const SPARE_DESCRIPTORS: u64 = 256;

/// The refusals before the upgrade, in the `503` body's `error`.
pub const FULL: &str = "the frame socket is full";
pub const FULL_FROM_SOURCE: &str = "too many connections from this address";
pub const NO_KEYS: &str = "no admission keys yet";

/// The coordinator's admission keys (hex) on their way to the frame process. Its `Debug` says how
/// many there are and nothing of them.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FrameKeys(pub Vec<String>);

impl std::fmt::Debug for FrameKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} admission keys", self.0.len())
    }
}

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
    /// Of `ms`, the time from its start until the clone's browser first answered: the restore.
    /// Absent for a render with no restore, and from a worker that does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_ms: Option<f64>,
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
    /// The admission keys, which replace those before; a list with no usable one changes nothing.
    Admit { keys: FrameKeys },
    /// The latest render of its tile; `n` counts the tile's completed renders.
    Render { n: u64, render: Render },
    /// When the oldest render still out of tile `tile` (its place on the board) started, Unix ms;
    /// none with no render out.
    Rendering { tile: usize, since: Option<u64> },
    /// The module's report (`state.renders.report`'s shape).
    Stats { at: u64, report: serde_json::Value },
}

/// The limits: WebSockets in all and per source, and connections of any kind.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub total: usize,
    pub per_source: usize,
    pub open: usize,
    pub open_per_source: usize,
    pub deadlines: wire::Deadlines,
}

pub const LIMITS: Limits = Limits {
    total: MAX_CONNECTIONS,
    per_source: MAX_PER_SOURCE,
    open: wire::MAX_OPEN,
    open_per_source: wire::MAX_OPEN_PER_SOURCE,
    deadlines: wire::DEADLINES,
};

/// What every connection reads: each tile's latest render with its count, since when it has a
/// render out, and the latest stats message with its version.
#[derive(Default)]
struct Board {
    tiles: Vec<Option<(u64, Arc<Render>)>>,
    /// Per tile: when its oldest render still out started (Unix ms).
    rendering: Vec<Option<u64>>,
    stats: Option<(u64, Arc<str>)>,
}

/// An image a grant opens: the tile's (its place on the board), by its hash.
struct Shot {
    tile: usize,
    sha256: String,
}

/// The viewers with a socket open, each with its socket's number and how to end it.
type Viewers = Mutex<HashMap<Admitted, (u64, CancellationToken)>>;

/// A viewer's one socket, until it is dropped.
struct ViewerPlace<'a> {
    viewers: &'a Viewers,
    viewer: Admitted,
    socket: u64,
    /// Cancelled when a newer socket of the viewer takes its place.
    replaced: CancellationToken,
}

impl Drop for ViewerPlace<'_> {
    fn drop(&mut self) {
        let mut viewers = self.viewers.lock().unwrap_or_else(|e| e.into_inner());
        if viewers
            .get(&self.viewer)
            .is_some_and(|(s, _)| *s == self.socket)
        {
            viewers.remove(&self.viewer);
        }
    }
}

pub struct Frames {
    pages: Vec<RendersPage>,
    /// The coordinator's admission keys.
    gate: Gate,
    shots: Arc<Grants<Shot>>,
    viewers: Viewers,
    sockets: std::sync::atomic::AtomicU64,
    /// The hello without its `at`, which each connection's carries (when it was sent).
    hello: serde_json::Value,
    store: PathBuf,
    limits: Limits,
    board: Mutex<Board>,
    /// Bumped on every change of the board; each connection waits on it.
    changed: watch::Sender<u64>,
    /// WebSockets, in all and by source.
    total: Arc<Counts<()>>,
    per_source: Arc<Counts<Source>>,
    /// Connections of any kind, admitted at accept.
    admission: Arc<Admission>,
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
        ],
        json!({ "error": why }).to_string(),
    )
        .into_response()
}

fn status(code: StatusCode) -> Response {
    (code, [(header::CACHE_CONTROL, "no-store")]).into_response()
}

/// Every response the router makes, the 101 and axum's own rejections included, may be read by
/// a page of any origin.
async fn any_origin(mut r: Response) -> Response {
    r.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    r
}

impl Frames {
    pub fn new(pages: Vec<RendersPage>, store: PathBuf, limits: Limits) -> Arc<Frames> {
        let hello = json!({
            "type": "hello", "v": VERSION, "pages": pages, "sides": SIDES, "shot": SHOT_PATH,
        });
        let tiles = SIDES.len() * pages.len();
        Arc::new(Frames {
            pages,
            gate: Gate::default(),
            shots: Grants::new("image", GRANTS_PER_TILE * tiles),
            viewers: Mutex::default(),
            sockets: Default::default(),
            hello,
            store,
            limits,
            board: Mutex::new(Board {
                tiles: vec![None; tiles],
                rendering: vec![None; tiles],
                stats: None,
            }),
            changed: watch::Sender::new(0),
            total: Counts::new(),
            per_source: Counts::new(),
            admission: Admission::new(limits.open, limits.open_per_source),
        })
    }

    fn tile(&self, side: &str, page: &str) -> Option<usize> {
        let s = SIDES.iter().position(|x| *x == side)?;
        let p = self.pages.iter().position(|x| x.id == page)?;
        Some(s * self.pages.len() + p)
    }

    /// The hello a connection is sent: the roster and `at`, the host's clock now (Unix ms), so
    /// a viewer can tell the report and renders the host kept from news.
    fn hello_now(&self) -> String {
        let mut hello = self.hello.clone();
        hello["at"] = json!(crate::fleet::now_ms());
        hello.to_string()
    }

    /// Take one line of the feed. Never waits: the board is replaced under its lock and every
    /// connection is woken, except for a `rendering` line.
    pub fn apply(&self, feed: Feed) {
        let mut board = self.board.lock().unwrap_or_else(|e| e.into_inner());
        match feed {
            Feed::Roster { .. } => return,
            Feed::Admit { keys } => {
                // Before the first scene the module has none to give.
                if !self.gate.set(&keys.0) && !keys.0.is_empty() {
                    tracing::warn!(target: "renders", "no usable key in {keys:?}; those held are unchanged");
                }
                return;
            }
            Feed::Render { n, render } => {
                let Some(tile) = self.tile(&render.side, &render.page) else {
                    tracing::warn!(target: "renders", side = %render.side, page = %render.page, "a render of no tile");
                    return;
                };
                board.tiles[tile] = Some((n, Arc::new(render)));
            }
            Feed::Rendering { tile, since } => {
                let Some(held) = board.rendering.get_mut(tile) else {
                    tracing::warn!(target: "renders", tile, "a render under way of no tile");
                    return;
                };
                *held = since;
                // Every render makes two of these, so no viewer's loop is woken for one: the end
                // comes with the render, which wakes it, and it looks once a second anyway.
                return;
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

    /// The viewer's place for its socket: an older one of the same viewer is told to end.
    fn place(&self, viewer: Admitted) -> ViewerPlace<'_> {
        let socket = self
            .sockets
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let replaced = CancellationToken::new();
        let older = self
            .viewers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(viewer.clone(), (socket, replaced.clone()));
        if let Some((_, older)) = older {
            older.cancel();
        }
        ViewerPlace {
            viewers: &self.viewers,
            viewer,
            socket,
            replaced,
        }
    }

    /// The image's file in the store.
    fn shot_file(&self, shot: &Shot) -> Option<PathBuf> {
        let (side, page) = (shot.tile / self.pages.len(), shot.tile % self.pages.len());
        Some(super::shots::image_path(
            &self.store,
            SIDES.get(side)?,
            &self.pages.get(page)?.id,
            &shot.sha256,
        ))
    }

    /// What every listener serves: `/frames` (the WebSocket) and `/shot`; anything else is `404`.
    /// No `Origin` is refused, as at the fleet's other host sockets (the renderers and the
    /// aggregator): an admission is what opens them.
    pub fn router(self: &Arc<Self>) -> Router {
        Router::new()
            .route("/frames", get(frames_route))
            .route("/shot", get(shot_route).options(preflight))
            .fallback(|| async { status(StatusCode::NOT_FOUND) })
            .layer(axum::middleware::map_response(any_origin))
            .with_state(self.clone())
    }

    /// Serve on `listener` (with TLS when `tls` is given) until the task is dropped; a
    /// `proxied` listener is the IPv4 front's, given its token ([`wire::serve`]).
    pub async fn serve(
        self: &Arc<Self>,
        listener: tokio::net::TcpListener,
        tls: Option<Arc<crate::fleet::aggregate::tls::CertFile>>,
        proxied: Option<wire::FrontToken>,
    ) {
        wire::serve(
            listener,
            tls,
            proxied,
            self.admission.clone(),
            self.router(),
            self.limits.deadlines,
        )
        .await
    }

    /// Take a WebSocket's places, or say why it is refused.
    fn admit(&self, peer: SocketAddr) -> Result<(Held<()>, Option<Held<Source>>), &'static str> {
        let ip = peer.ip();
        let source = if wire::counted_by_source(ip) {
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

/// The upgrade is taken here, not by axum's extractor, whose socket hides the stream it reads:
/// the message deadline needs [`Inbound`] between the two.
async fn frames_route(
    ConnectInfo(Peer(peer)): ConnectInfo<Peer>,
    Extension(connection): Extension<Arc<Places>>,
    State(frames): State<Arc<Frames>>,
    mut request: Request,
) -> Response {
    let response = match create_response_with_body(&request, axum::body::Body::empty) {
        Ok(r) => r,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    if !frames.gate.ready() {
        return refused(NO_KEYS);
    }
    let places = match frames.admit(peer) {
        Ok(p) => p,
        Err(why) => {
            tracing::debug!(target: "renders", %peer, why, "frame socket refused");
            return refused(why);
        }
    };
    let upgrade = hyper::upgrade::on(&mut request);
    tokio::spawn(async move {
        // Held for the socket's life, the connection's places with them; an upgrade that never
        // happens drops them.
        let _held = (places, connection);
        match upgrade.await {
            Ok(io) => admitted(Socket::on(hyper_util::rt::TokioIo::new(io)).await, &frames).await,
            Err(e) => {
                tracing::debug!(target: "renders", %peer, error = %e, "frame socket not upgraded")
            }
        }
    });
    response
}

/// Serve the socket whose first message carries a valid admission, until it ends or a newer one of
/// the same viewer takes its place; close any other with 1008.
async fn admitted<T: Stream>(mut socket: Socket<T>, frames: &Arc<Frames>) {
    let first = tokio::time::timeout(ADMIT_WAIT, socket.recv_text()).await;
    let named = match first {
        Ok(Some(Some(text))) => frames.gate.admit(&text),
        _ => None,
    };
    let Some(named) = named else {
        socket.close("a direct token is required").await;
        return;
    };
    let place = frames.place(named);
    let replaced = tokio::select! {
        _ = viewer(&mut socket, frames.clone()) => false,
        _ = place.replaced.cancelled() => true,
    };
    if replaced {
        socket
            .close("a newer stream holds this viewer's token")
            .await;
    }
}

async fn shot_route(headers: HeaderMap, State(frames): State<Arc<Frames>>) -> Response {
    let shot = match frames.shots.redeem(&headers) {
        Ok(shot) => shot,
        Err(refused) => return refused,
    };
    let Some(path) = frames.shot_file(&shot) else {
        return status(StatusCode::NOT_FOUND);
    };
    let file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        // Its tile has moved on four images since.
        Err(_) => return status(StatusCode::NOT_FOUND),
    };
    let length = file.metadata().await.map(|m| m.len()).ok();
    let chunks = futures_util::stream::unfold(file, |mut file| async move {
        use tokio::io::AsyncReadExt;
        let mut chunk = vec![0u8; IMAGE_CHUNK];
        match file.read(&mut chunk).await {
            Ok(0) => None,
            Ok(n) => {
                chunk.truncate(n);
                Some((
                    Ok::<_, std::io::Error>(axum::body::Bytes::from(chunk)),
                    file,
                ))
            }
            Err(e) => Some((Err(e), file)),
        }
    });
    let mut response = (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/jpeg"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        axum::body::Body::from_stream(chunks),
    )
        .into_response();
    if let Some(n) = length {
        response
            .headers_mut()
            .insert(header::CONTENT_LENGTH, HeaderValue::from(n));
    }
    response
}

/// What a [`Socket`] runs over.
pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// The server's side of a viewer's WebSocket.
pub struct Socket<T>(WebSocketStream<Inbound<T>>);

impl<T: Stream> Socket<T> {
    /// The socket on an upgraded connection.
    pub async fn on(io: T) -> Self {
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_VIEWER_MESSAGE))
            .max_frame_size(Some(MAX_VIEWER_MESSAGE))
            .read_buffer_size(MAX_VIEWER_MESSAGE)
            .write_buffer_size(WS_WRITE_BUFFER)
            .max_write_buffer_size(WS_MAX_WRITE_BUFFER);
        Socket(WebSocketStream::from_raw_socket(Inbound::new(io), Role::Server, Some(config)).await)
    }

    /// When the first byte of an inbound message that is not whole yet was read.
    fn arriving_since(&self) -> Option<Instant> {
        self.0.get_ref().arriving_since()
    }

    /// Close it with 1008, or drop it unclosed when its viewer does not read.
    async fn close(&mut self, reason: &'static str) {
        let close = Message::Close(Some(CloseFrame {
            code: 1008.into(),
            reason: reason.into(),
        }));
        let _ = tokio::time::timeout(REPLACED_CLOSE_WAIT, self.0.send(close)).await;
    }

    /// Send one text message; false when it could not be sent.
    async fn send_text(&mut self, text: &str) -> bool {
        self.0.send(Message::Text(text.into())).await.is_ok()
    }

    /// The next message: its text, `Some(None)` for one that is not text, `None` at the end.
    async fn recv_text(&mut self) -> Option<Option<String>> {
        match self.0.next().await {
            Some(Ok(Message::Text(t))) => Some(Some(t.to_string())),
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => None,
            Some(Ok(_)) => Some(None),
        }
    }
}

/// A viewer's `render` message: the render, how many of its tile's renders completed since the
/// last one this connection was sent, and the grant of its image, if it has one.
pub fn render_message(render: &Render, skipped: u64, grant: Option<String>) -> String {
    let mut v = serde_json::to_value(render).unwrap_or_default();
    v["type"] = json!("render");
    v["skipped"] = json!(skipped);
    if let Some(grant) = grant {
        v["grant"] = json!(grant);
    }
    v.to_string()
}

/// A viewer's `rendering` message: since when the tile has had a render out, or null once it has
/// none that a viewer is told of.
fn rendering_message(side: &str, page: &str, since: Option<u64>) -> String {
    json!({"type": "rendering", "side": side, "page": page, "since": since}).to_string()
}

/// Send `text` on `socket`; false when it was not sent within [`SEND_DEADLINE`].
async fn send<T: Stream>(socket: &mut Socket<T>, text: &str) -> bool {
    matches!(
        tokio::time::timeout(SEND_DEADLINE, socket.send_text(text)).await,
        Ok(true)
    )
}

/// One connection: the hello, then each tile's latest render (the first with `skipped` 0) and
/// the stats as they change. An inbound message that has begun and is not whole within
/// [`wire::MESSAGE_DEADLINE`] ends it.
pub async fn viewer<T: Stream>(socket: &mut Socket<T>, frames: Arc<Frames>) {
    // The images it is sent grants for are its own to fetch until it ends.
    let shots: Session<Shot> = frames.shots.open();
    let mut changed = frames.changed.subscribe();
    if !send(socket, &frames.hello_now()).await {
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
    // Since when each tile renders, as this connection was last told.
    let mut told: Vec<Option<u64>> = vec![None; sent.len()];
    let mut stats_sent = 0u64;
    let mut per_tile = Duration::from_millis(DEFAULT_PER_TILE_MS);
    loop {
        changed.borrow_and_update();
        let now = Instant::now();
        let late = |since| now.duration_since(since) >= frames.limits.deadlines.message;
        if socket.arriving_since().is_some_and(late) {
            // The rest may have arrived while this loop was busy (a send that waited): read once
            // more before judging.
            match futures_util::FutureExt::now_or_never(socket.recv_text()) {
                Some(Some(text)) => {
                    if let Some(ms) = text.as_deref().and_then(want) {
                        per_tile = ms;
                    }
                    continue;
                }
                Some(None) => return,
                None => {
                    tracing::debug!(target: "renders", "a viewer's message was not whole within its deadline");
                    return;
                }
            }
        }
        let mut due = Vec::new();
        let mut tell = Vec::new();
        let mut next: Option<Instant> = None;
        let now_ms = crate::fleet::now_ms();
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
            for (i, since) in board.rendering.iter().enumerate() {
                let wait = since.map(|s| (s + RENDERING_TOLD_MS).saturating_sub(now_ms));
                if let Some(wait) = wait.filter(|w| *w > 0) {
                    let when = now + Duration::from_millis(wait);
                    next = Some(next.map_or(when, |t| t.min(when)));
                }
                let since = since.filter(|_| wait == Some(0));
                if since != told[i] {
                    tell.push((i, since));
                }
            }
            board
                .stats
                .as_ref()
                .filter(|(v, _)| *v > stats_sent)
                .cloned()
        };
        if let Some((version, text)) = stats {
            if !send(socket, &text).await {
                return;
            }
            stats_sent = version;
        }
        for (i, n, render) in due {
            let skipped = n - sent[i] - 1;
            let grant = render
                .sha256
                .clone()
                .filter(|_| render.ok)
                .map(|sha256| shots.grant(Shot { tile: i, sha256 }));
            if !send(socket, &render_message(&render, skipped, grant)).await {
                return;
            }
            sent[i] = n;
            sent_at[i] = Some(now);
        }
        for (i, since) in tell {
            let (side, page) = (i / frames.pages.len(), i % frames.pages.len());
            let text = rendering_message(SIDES[side], &frames.pages[page].id, since);
            if !send(socket, &text).await {
                return;
            }
            told[i] = since;
        }
        // Wake at least once a second to look at the inbound message deadline.
        let wake = next.map_or(now + Duration::from_secs(1), |t| {
            t.min(now + Duration::from_secs(1))
        });
        tokio::select! {
            r = changed.changed() => if r.is_err() {
                return;
            },
            _ = tokio::time::sleep_until(wake) => {}
            msg = socket.recv_text() => match msg {
                Some(text) => {
                    if let Some(ms) = text.as_deref().and_then(want) {
                        per_tile = ms;
                    }
                }
                None => return,
            },
        }
    }
}

/// The descriptors this process may open, raised to its hard limit; an error when that leaves
/// fewer than one a connection and [`SPARE_DESCRIPTORS`].
fn enough_descriptors(open: usize) -> Result<u64> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: a struct of the size getrlimit writes.
    anyhow::ensure!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } == 0,
        "reading RLIMIT_NOFILE: {}",
        std::io::Error::last_os_error()
    );
    if limit.rlim_cur < limit.rlim_max {
        limit.rlim_cur = limit.rlim_max;
        // SAFETY: the values getrlimit returned, the soft one raised to the hard one.
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) };
    }
    let need = open as u64 + SPARE_DESCRIPTORS;
    anyhow::ensure!(
        limit.rlim_cur >= need,
        "the frame socket may hold {open} connections and needs {need} descriptors; RLIMIT_NOFILE is {}",
        limit.rlim_cur
    );
    Ok(limit.rlim_cur)
}

/// The certificate file, or an error that names it, the user that cannot read it and what
/// must hold for it.
pub fn load_certificate(
    file: &std::path::Path,
) -> Result<Arc<crate::fleet::aggregate::tls::CertFile>> {
    crate::fleet::aggregate::tls::CertFile::load(file).map_err(|e| {
        anyhow::anyhow!(
            "the frame socket's certificate {} cannot be used by uid {} ({e:#}): the agent's user must read it (the agent's --tls-dir, which it writes 0600 as that user)",
            file.display(),
            nix::unistd::geteuid()
        )
    })
}

/// `fcvm fleet renders-frames`: the feed on standard input.
pub async fn cmd(args: FleetRendersFramesArgs) -> Result<()> {
    super::refuse_root()?;
    let input = tokio::io::BufReader::new(tokio::io::stdin());
    run(&args, input, |addrs| {
        // on standard output, which the module reads to know the socket serves
        for a in addrs {
            println!("{} {a}", super::feed::SERVING);
        }
    })
    .await
}

/// Read the roster from `input`, listen on `args`' addresses, then apply the feed until it ends
/// (the module is gone: `Ok`) or a listener stops. `ready` is told where it listens once there are
/// admission keys: until then it serves nobody.
pub async fn run<R: AsyncBufRead + Unpin>(
    args: &FleetRendersFramesArgs,
    input: R,
    ready: impl FnOnce(&[SocketAddr]),
) -> Result<()> {
    enough_descriptors(LIMITS.open)?;
    let mut lines = input.lines();
    let first = lines
        .next_line()
        .await?
        .context("the feed ended before its roster")?;
    let Feed::Roster { pages } =
        serde_json::from_str(&first).map_err(|e| unread("the feed's first line", &e))?
    else {
        bail!("the feed's first line is not the roster");
    };
    let frames = Frames::new(pages, args.store.clone(), LIMITS);
    let tls_listeners = !args.tls_listen.is_empty() || !args.proxied_listen.is_empty();
    let certs = match (&args.tls_file, tls_listeners) {
        (Some(file), true) => {
            let certs = load_certificate(file)?;
            tokio::spawn(
                certs
                    .clone()
                    .watch(crate::fleet::aggregate::tls::RELOAD, "frame socket"),
            );
            Some(certs)
        }
        (None, true) => bail!("--tls-listen and --proxied-listen need --tls-file"),
        _ => None,
    };
    // The IPv4 front's token, which every header on its listener must carry.
    let token = if args.proxied_listen.is_empty() {
        None
    } else {
        Some(wire::FrontToken::from_env()?)
    };
    let mut listeners = Vec::new();
    for (addr, tls, proxied) in args
        .listen
        .iter()
        .map(|a| (a, None, None))
        .chain(args.tls_listen.iter().map(|a| (a, certs.clone(), None)))
        .chain(
            args.proxied_listen
                .iter()
                .map(|a| (a, certs.clone(), token)),
        )
    {
        let l = tokio::net::TcpListener::bind(addr)
            .await
            .with_context(|| format!("listening on {addr}"))?;
        listeners.push((l, tls, proxied));
    }
    let addrs: Vec<SocketAddr> = listeners
        .iter()
        .map(|(l, _, _)| l.local_addr())
        .collect::<std::io::Result<_>>()?;
    let mut serving = tokio::task::JoinSet::new();
    for (l, tls, proxied) in listeners {
        let frames = frames.clone();
        serving.spawn(async move { frames.serve(l, tls, proxied).await });
    }
    let mut ready = Some(ready);
    apply_feed(lines, &frames, &mut serving, || {
        if let Some(ready) = ready.take() {
            ready(&addrs);
        }
    })
    .await
}

/// Why a line of the feed could not be read, and nothing of the line: serde's own words can quote
/// it, and it may hold the admission keys.
fn unread(what: &str, e: &serde_json::Error) -> anyhow::Error {
    anyhow::anyhow!(
        "{what} does not parse ({:?} error at column {})",
        e.classify(),
        e.column()
    )
}

/// Apply the feed's lines to `frames` until the feed ends (the module is gone: `Ok`) or one of
/// `serving`'s listeners stops, by returning or by a panic (an error: the frame process then
/// exits and the module starts it again). `ready` runs after each line while there are admission
/// keys.
async fn apply_feed<R: AsyncBufRead + Unpin>(
    mut lines: tokio::io::Lines<R>,
    frames: &Frames,
    serving: &mut tokio::task::JoinSet<()>,
    mut ready: impl FnMut(),
) -> Result<()> {
    loop {
        tokio::select! {
            line = lines.next_line() => match line? {
                Some(line) => match serde_json::from_str::<Feed>(&line) {
                    Ok(feed) => {
                        frames.apply(feed);
                        if frames.gate.ready() {
                            ready();
                        }
                    }
                    Err(e) => tracing::warn!(target: "renders", "{}", unread("a feed line", &e)),
                },
                // The module is gone.
                None => return Ok(()),
            },
            Some(done) = serving.join_next() => bail!("a listener stopped: {done:?}"),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite;

    pub type Ws = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

    /// A viewer's loop on the server's half of an in-memory pipe of `size` bytes; the client's
    /// half is returned unread.
    pub async fn piped_viewer(
        frames: &Arc<Frames>,
        size: usize,
    ) -> (tokio::task::JoinHandle<()>, tokio::io::DuplexStream) {
        let (server, client) = tokio::io::duplex(size);
        let mut socket = Socket::on(server).await;
        let frames = frames.clone();
        let task = tokio::spawn(async move { viewer(&mut socket, frames).await });
        (task, client)
    }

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
            restore_ms: (side == 0).then_some(96.4),
            ok,
            sha256: ok.then(|| format!("{seq:064x}")),
            bytes: ok.then_some(17_377),
            level: 15,
            error: (!ok).then(|| "navigate: timed out".into()),
        }
    }

    /// The coordinator's key in these tests.
    pub const KEY: AdmitKey = AdmitKey([7; 32]);

    /// The first message of a viewer of its own.
    pub fn admission() -> String {
        static VIEWERS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = VIEWERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        crate::fleet::aggregate::admit_first_message(&token(&KEY, &format!("viewer-{n}"), 600))
    }

    /// A frame socket on a plain listener on loopback.
    pub async fn serve(frames: &Arc<Frames>) -> SocketAddr {
        frames.gate.set(&[KEY.hex()]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let frames = frames.clone();
        tokio::spawn(async move { frames.serve(listener, None, None).await });
        addr
    }

    /// The same on a listener the IPv4 front relays to (no TLS, for the tests).
    pub async fn serve_proxied(frames: &Arc<Frames>) -> SocketAddr {
        frames.gate.set(&[KEY.hex()]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let frames = frames.clone();
        tokio::spawn(async move { frames.serve(listener, None, Some(wire::TEST_TOKEN)).await });
        addr
    }

    /// An admitted viewer's WebSocket, as [`open`] connects it.
    pub async fn connect(
        addr: SocketAddr,
        from: Option<&str>,
        origin: Option<&str>,
    ) -> Result<Ws, (u16, String)> {
        let mut ws = open(addr, from, origin).await?;
        ws.send(tungstenite::Message::Text(admission().into()))
            .await
            .unwrap();
        Ok(ws)
    }

    /// A WebSocket to `/frames` from `from` (127.0.0.1 if none), with an `Origin` when given;
    /// a refusal is its status and body.
    async fn open(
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

    /// An image in the store, and a grant of it that lasts as long as the first value is held.
    pub fn granted(frames: &Frames, body: &[u8]) -> (impl Sized, String) {
        let shot = Shot {
            tile: 0,
            sha256: "ab".repeat(32),
        };
        let path = frames.shot_file(&shot).unwrap();
        crate::paths::ensure_dir(path.parent().unwrap()).unwrap();
        std::fs::write(&path, body).unwrap();
        let session = frames.shots.open();
        let grant = session.grant(shot);
        (session, grant)
    }

    /// One HTTP request on a fresh connection, the path sent as it is: status, head and body.
    async fn request(
        addr: SocketAddr,
        method: &str,
        path: &str,
        headers: &str,
    ) -> (u16, String, Vec<u8>) {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        s.write_all(
            format!("{method} {path} HTTP/1.1\r\nHost: x\r\n{headers}Connection: close\r\n\r\n")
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

    /// The feed is applied until it ends (`Ok`), and a listener that stops, by returning or by
    /// a panic, ends the frame process with an error while the feed is still open.
    #[tokio::test]
    async fn the_frame_process_ends_when_its_feed_ends_or_a_listener_stops() {
        let (frames, _store, p) = frames(1, LIMITS);
        let line = serde_json::to_string(&Feed::Render {
            n: 1,
            render: render(0, &p[0], 7, true),
        })
        .unwrap();
        // the feed ends: Ok, its lines applied, with the listeners still serving
        let mut serving = tokio::task::JoinSet::new();
        serving.spawn(std::future::pending::<()>());
        let feed = format!("{line}\n");
        apply_feed(feed.as_bytes().lines(), &frames, &mut serving, || {})
            .await
            .unwrap();
        let tile = frames.board.lock().unwrap().tiles[0].clone();
        assert_eq!(tile.map(|(n, r)| (n, r.seq)), Some((1, 7)));
        // a listener stops while the feed stays open: an error that says so
        for stop in [false, true] {
            let mut serving = tokio::task::JoinSet::new();
            serving.spawn(std::future::pending::<()>());
            serving.spawn(async move {
                if stop {
                    panic!("the listener's task panicked");
                }
            });
            let (_keep, feed) = tokio::io::duplex(64);
            let e = tokio::time::timeout(
                Duration::from_secs(60),
                apply_feed(
                    tokio::io::BufReader::new(feed).lines(),
                    &frames,
                    &mut serving,
                    || {},
                ),
            )
            .await
            .expect("a stopped listener ends the frame process")
            .unwrap_err();
            assert!(e.to_string().starts_with("a listener stopped"), "{e}");
        }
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
        let before = crate::fleet::now_ms();
        let mut ws = connect(addr, None, None).await.unwrap();
        let hello = next(&mut ws).await;
        assert_eq!(hello["type"], "hello");
        assert_eq!(hello["v"], 1);
        // when this connection's hello was sent, so a viewer can tell what the host kept from
        // news (#2160)
        let at = hello["at"]
            .as_u64()
            .expect("the hello says when it was sent");
        assert!((before..=crate::fleet::now_ms()).contains(&at), "{at}");
        assert_eq!(hello["pages"], serde_json::to_value(&p).unwrap());
        assert_eq!(hello["sides"], json!(["fcvm", "kitesurf"]));
        assert_eq!(hello["shot"], "/shot");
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

    /// A tile whose oldest render has been out for [`RENDERING_TOLD_MS`] is said to be rendering
    /// since it started, to a viewer that connects meanwhile too, and once more, with no time,
    /// when it is over. A render that answers sooner is not said.
    #[tokio::test]
    async fn a_render_out_for_two_seconds_is_told_and_its_end_too() {
        let (frames, _store, p) = frames(2, LIMITS);
        let addr = serve(&frames).await;
        let mut ws = connect(addr, None, None).await.unwrap();
        assert_eq!(next(&mut ws).await["type"], "hello");
        let woken = frames.changed.subscribe();
        let started = crate::fleet::now_ms();
        // tile 0's is over before that; tile 3 is Kitesurf's second page
        for (tile, since) in [(0, Some(started)), (3, Some(started)), (0, None), (9, None)] {
            frames.apply(Feed::Rendering { tile, since });
        }
        assert!(!woken.has_changed().unwrap(), "it woke every viewer");
        let said =
            json!({"type": "rendering", "side": "kitesurf", "page": p[1].id, "since": started});
        assert_eq!(next(&mut ws).await, said);
        assert!(crate::fleet::now_ms() >= started + RENDERING_TOLD_MS);
        let mut late = connect(addr, None, None).await.unwrap();
        assert_eq!(next(&mut late).await["type"], "hello");
        assert_eq!(next(&mut late).await, said);
        // the next one of the tile has just started: no time until it has been out as long
        frames.apply(Feed::Rendering {
            tile: 3,
            since: Some(crate::fleet::now_ms() + 600_000),
        });
        assert_eq!(
            next(&mut ws).await,
            json!({"type": "rendering", "side": "kitesurf", "page": p[1].id, "since": null})
        );
    }

    /// The restore's time goes to the viewer with its render; a render without one, which is
    /// also what a worker that does not say gives, has no such field, and is read.
    #[test]
    fn a_render_carries_its_restore_time_when_it_has_one() {
        let p = pages(1);
        let message = |r: &Render| {
            serde_json::from_str::<serde_json::Value>(&render_message(r, 0, None)).unwrap()
        };
        assert_eq!(message(&render(0, &p[0], 1, true))["restore_ms"], 96.4);
        let without = render(1, &p[0], 1, true);
        assert!(message(&without).get("restore_ms").is_none());
        let line = serde_json::to_string(&without).unwrap();
        assert_eq!(serde_json::from_str::<Render>(&line).unwrap(), without);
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
                ..LIMITS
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
            assert_eq!(
                wire::counted_by_source(ip.parse().unwrap()),
                counted,
                "{ip}"
            );
        }
    }

    /// A page on another origin is served, as at the fleet's other host sockets: its preflight of
    /// a fetch that carries a grant, and the fetch, whose answer nothing keeps.
    #[tokio::test]
    async fn any_origin_is_served() {
        let (frames, _store, _) = frames(1, LIMITS);
        let addr = serve(&frames).await;
        let mut ws = connect(addr, None, Some("https://elsewhere.example.test"))
            .await
            .unwrap();
        assert_eq!(next(&mut ws).await["type"], "hello");
        let origin = "Origin: https://elsewhere.example.test\r\n";
        let (code, head, _) = request(addr, "OPTIONS", "/shot", origin).await;
        assert_eq!(code, 204);
        for want in [
            "access-control-allow-origin: *",
            "access-control-allow-headers: authorization",
            "access-control-max-age: 86400",
        ] {
            assert!(head.contains(want), "{head}");
        }
        let (_session, grant) = granted(&frames, b"\xff\xd8\xff jpeg");
        let headers = format!("{origin}Authorization: Bearer {grant}\r\n");
        let (code, head, body) = request(addr, "GET", "/shot", &headers).await;
        assert_eq!((code, &*body), (200, &b"\xff\xd8\xff jpeg"[..]));
        for want in [
            "access-control-allow-origin: *",
            "content-type: image/jpeg",
            "cache-control: no-store",
        ] {
            assert!(head.contains(want), "{head}");
        }
    }

    /// Nothing but `/frames` and `/shot` is served, a grant or not: no path names an image.
    #[tokio::test]
    async fn no_path_names_an_image() {
        let (frames, _store, p) = frames(1, LIMITS);
        let addr = serve(&frames).await;
        let (_session, grant) = granted(&frames, b"an image");
        let headers = format!("Authorization: Bearer {grant}\r\n");
        let id = &p[0].id;
        let sha = "ab".repeat(32);
        for path in [
            format!("/shot/fcvm/{id}/{sha}.jpg"),
            format!("/shot/../fcvm/{id}/{sha}.jpg"),
            "/shot/".to_string(),
            "/".to_string(),
            "/stats".to_string(),
        ] {
            assert_eq!(request(addr, "GET", &path, &headers).await.0, 404, "{path}");
        }
        assert_eq!(request(addr, "GET", "/shot", &headers).await.0, 200);
    }

    /// A send that makes no progress ends the viewer's connection at the send deadline, and the
    /// publisher does not wait for it meanwhile.
    #[tokio::test(start_paused = true)]
    async fn a_send_that_makes_no_progress_ends_the_connection() {
        let (frames, _store, p) = frames(14, LIMITS);
        // the hello alone (the roster) is more than the pipe holds
        let (task, client) = piped_viewer(&frames, 256).await;
        tokio::task::yield_now().await;
        let started = std::time::Instant::now();
        for k in 0..20_000u64 {
            let tile = (k as usize) % 28;
            frames.apply(Feed::Render {
                n: k / 28 + 1,
                render: render(tile / 14, &p[tile % 14], k + 1, true),
            });
        }
        assert!(started.elapsed() < Duration::from_secs(2));
        tokio::time::sleep(SEND_DEADLINE - Duration::from_secs(1)).await;
        assert!(!task.is_finished(), "ended before its deadline");
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(task.is_finished(), "a blocked send outlived its deadline");
        drop(client);
    }

    /// `run`, the process's loop: the roster from its input, its listener served, the feed
    /// applied, and the end of its input ends it. A first line that is not the roster is an
    /// error.
    #[tokio::test]
    async fn the_feed_loop_serves_its_roster_and_ends_with_its_input() {
        use tokio::io::AsyncWriteExt;
        let store = tempfile::tempdir().unwrap();
        let p = pages(2);
        let args = FleetRendersFramesArgs {
            store: store.path().to_path_buf(),
            listen: vec!["127.0.0.1:0".into()],
            tls_listen: vec![],
            proxied_listen: vec![],
            tls_file: None,
        };
        let (mut to, from) = tokio::io::duplex(1 << 16);
        let (ready, addrs) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            run(&args, tokio::io::BufReader::new(from), move |a| {
                let _ = ready.send(a.to_vec());
            })
            .await
        });
        let feed = |f: Feed| format!("{}\n", serde_json::to_string(&f).unwrap());
        let keys = FrameKeys(vec![KEY.hex()]);
        for line in [Feed::Roster { pages: p.clone() }, Feed::Admit { keys }] {
            to.write_all(feed(line).as_bytes()).await.unwrap();
        }
        let addr = addrs.await.unwrap()[0];
        to.write_all(
            feed(Feed::Render {
                n: 1,
                render: render(1, &p[1], 5, true),
            })
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut ws = connect(addr, None, None).await.unwrap();
        assert_eq!(
            next(&mut ws).await["pages"],
            serde_json::to_value(&p).unwrap()
        );
        let r = next(&mut ws).await;
        assert_eq!(
            (r["page"].as_str(), r["seq"].as_u64()),
            (Some(p[1].id.as_str()), Some(5))
        );
        drop(to);
        let ended = tokio::time::timeout(Duration::from_secs(5), task).await;
        assert!(ended.expect("the end of input ends it").unwrap().is_ok());

        let args = FleetRendersFramesArgs {
            store: store.path().to_path_buf(),
            listen: vec![],
            tls_listen: vec![],
            proxied_listen: vec![],
            tls_file: None,
        };
        let input =
            tokio::io::BufReader::new(&b"{\"type\":\"stats\",\"at\":1,\"report\":{}}\n"[..]);
        let refused = run(&args, input, |_| {}).await.unwrap_err();
        assert!(
            refused.to_string().contains("not the roster"),
            "{refused:#}"
        );
    }

    /// A viewer over TLS with the certificate file the agent writes.
    #[tokio::test]
    async fn a_tls_round_trip_with_the_certificate_file() {
        use tokio::io::AsyncWriteExt;
        let dir = tempfile::tempdir().unwrap();
        let ck = rcgen::generate_simple_self_signed(vec!["frames.example.test".into()]).unwrap();
        let file = dir.path().join("tls.json");
        std::fs::write(
            &file,
            json!({"cert": ck.cert.pem(), "key": ck.signing_key.serialize_pem()}).to_string(),
        )
        .unwrap();
        let args = FleetRendersFramesArgs {
            store: dir.path().join("shots"),
            listen: vec![],
            tls_listen: vec!["127.0.0.1:0".into()],
            proxied_listen: vec![],
            tls_file: Some(file),
        };
        let (mut to, from) = tokio::io::duplex(1 << 16);
        let (ready, addrs) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            run(&args, tokio::io::BufReader::new(from), move |a| {
                let _ = ready.send(a.to_vec());
            })
            .await
        });
        let roster = Feed::Roster { pages: pages(1) };
        let keys = FrameKeys(vec![KEY.hex()]);
        for line in [roster, Feed::Admit { keys }] {
            to.write_all(format!("{}\n", serde_json::to_string(&line).unwrap()).as_bytes())
                .await
                .unwrap();
        }
        let addr = addrs.await.unwrap()[0];
        let mut roots = rustls::RootCertStore::empty();
        roots.add(ck.cert.der().clone()).unwrap();
        let config =
            rustls::ClientConfig::builder_with_provider(Arc::new(crate::tls_provider::provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let tls = tokio_rustls::TlsConnector::from(Arc::new(config))
            .connect("frames.example.test".try_into().unwrap(), tcp)
            .await
            .unwrap();
        let (mut ws, _) = tokio_tungstenite::client_async("wss://frames.example.test/frames", tls)
            .await
            .unwrap();
        ws.send(tungstenite::Message::Text(admission().into()))
            .await
            .unwrap();
        let hello = loop {
            if let tungstenite::Message::Text(t) = ws.next().await.unwrap().unwrap() {
                break serde_json::from_str::<serde_json::Value>(&t).unwrap();
            }
        };
        assert_eq!(hello["type"], "hello");
        drop(to);
    }

    /// A certificate the process cannot read is an error that names the file and the user.
    #[test]
    fn an_unreadable_certificate_names_its_file_and_user() {
        let dir = tempfile::tempdir().unwrap();
        // a directory where the file should be: no user can read it as a file
        let path = dir.path().join("tls.json");
        std::fs::create_dir(&path).unwrap();
        let e = format!("{:#}", load_certificate(&path).err().unwrap());
        assert!(e.contains(&path.display().to_string()), "{e}");
        assert!(
            e.contains(&format!("uid {}", nix::unistd::geteuid())),
            "{e}"
        );
        assert!(e.contains("--tls-dir"), "{e}");
    }

    /// A masked text frame, as a browser sends it.
    pub fn masked_text(text: &str) -> Vec<u8> {
        let mask = [7u8, 1, 2, 3];
        let mut f = vec![0x81, 0x80 | text.len() as u8];
        f.extend_from_slice(&mask);
        f.extend(text.bytes().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        f
    }

    /// A `want` whose first part was read, and whose rest arrived while the loop waited in a
    /// send past the message deadline, is read before the deadline is judged: the viewer stays.
    /// After the send the loop's `select!` takes its timer or the message at random, and only
    /// the timer leads to the judgement, so it runs 32 times.
    #[tokio::test(start_paused = true)]
    async fn a_message_whose_rest_arrived_while_the_loop_was_busy_is_read_first() {
        for run in 0..32 {
            let (frames, _store, _) = frames(14, LIMITS);
            let (server, client) = tokio::io::duplex(4096);
            let (mut rd, mut wr) = tokio::io::split(client);
            let mut socket = Socket::on(server).await;
            // the first part of the want, read
            let frame = masked_text(r#"{"type":"want","per_tile_ms":100}"#);
            wr.write_all(&frame[..10]).await.unwrap();
            assert!(futures_util::FutureExt::now_or_never(socket.recv_text()).is_none());
            assert!(socket.arriving_since().is_some(), "the first part unread");
            let task = {
                let frames = frames.clone();
                tokio::spawn(async move { viewer(&mut socket, frames).await })
            };
            let mut hello = vec![0u8; 512];
            let _ = rd.read(&mut hello).await.unwrap();
            // a stats message the client does not read: the viewer waits in its send
            frames.apply(Feed::Stats {
                at: 1,
                report: json!({"pad": "x".repeat(8000)}),
            });
            tokio::time::sleep(Duration::from_secs(15)).await;
            assert!(!task.is_finished());
            wr.write_all(&frame[10..]).await.unwrap();
            tokio::spawn(async move {
                let mut sink = vec![0u8; 65536];
                while rd.read(&mut sink).await.is_ok_and(|n| n > 0) {}
            });
            tokio::time::sleep(Duration::from_secs(2)).await;
            assert!(
                !task.is_finished(),
                "run {run}: a whole message was judged incomplete"
            );
            drop(wr);
        }
    }

    /// The frame process's loop as the module runs it: lines on its input, a plain listener and
    /// one behind the IPv4 front, on ports of its own.
    struct Process {
        to: tokio::io::DuplexStream,
        addr: SocketAddr,
        serving: tokio::sync::oneshot::Receiver<()>,
        page: RendersPage,
        store: tempfile::TempDir,
        _held: Box<dyn std::any::Any + Send>,
    }

    impl Process {
        async fn start() -> Process {
            let store = tempfile::tempdir().unwrap();
            let (held, addr) = crate::test_ports::reserved_port();
            let args = FleetRendersFramesArgs {
                store: store.path().to_path_buf(),
                listen: vec![addr.to_string()],
                tls_listen: vec![],
                proxied_listen: vec![],
                tls_file: None,
            };
            let (to, from) = tokio::io::duplex(1 << 16);
            let (ready, serving) = tokio::sync::oneshot::channel();
            tokio::spawn(async move {
                run(&args, tokio::io::BufReader::new(from), move |_| {
                    let _ = ready.send(());
                })
                .await
                .unwrap()
            });
            let page = pages(1).remove(0);
            let mut p = Process {
                to,
                addr: addr.into(),
                serving,
                page,
                store,
                _held: Box::new(held),
            };
            let roster = json!({"type": "roster", "pages": [p.page]});
            p.line(roster).await;
            let until = std::time::Instant::now() + Duration::from_secs(60);
            while tokio::net::TcpStream::connect(p.addr).await.is_err() {
                assert!(std::time::Instant::now() < until, "never listened");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            p
        }

        async fn line(&mut self, line: serde_json::Value) {
            self.to
                .write_all(format!("{line}\n").as_bytes())
                .await
                .unwrap();
        }

        async fn keys(&mut self, keys: &[&AdmitKey]) {
            let keys: Vec<String> = keys.iter().map(|k| k.hex()).collect();
            self.line(json!({"type": "admit", "keys": keys})).await;
        }

        /// The tile's `n`th render, its image `body` in the store.
        async fn render(&mut self, n: u64, body: &[u8]) {
            let r = render(0, &self.page, n, true);
            let path = super::super::shots::image_path(
                self.store.path(),
                "fcvm",
                &self.page.id,
                r.sha256.as_deref().unwrap(),
            );
            crate::paths::ensure_dir(path.parent().unwrap()).unwrap();
            std::fs::write(&path, body).unwrap();
            self.line(json!({"type": "render", "n": n, "render": r}))
                .await;
        }

        /// A socket whose first message is `first`: it, or the status or close code of the
        /// refusal. The hello is left to read.
        async fn socket(&self, first: serde_json::Value) -> Result<Ws, u16> {
            let mut ws = open(self.addr, None, None)
                .await
                .map_err(|(code, _)| code)?;
            ws.send(tungstenite::Message::Text(first.to_string().into()))
                .await
                .unwrap();
            Ok(ws)
        }

        async fn admitted(&self, key: &AdmitKey, viewer: &str) -> Ws {
            let mut ws = self
                .socket(json!({"admit": token(key, viewer, 600)}))
                .await
                .unwrap();
            assert_eq!(next(&mut ws).await["type"], "hello");
            ws
        }

        /// `GET /shot` with `bearer`: the status and the body.
        async fn shot(&self, bearer: Option<&str>) -> (u16, Vec<u8>) {
            let mut s = tokio::net::TcpStream::connect(self.addr).await.unwrap();
            let auth = bearer.map_or(String::new(), |b| format!("Authorization: Bearer {b}\r\n"));
            s.write_all(
                format!("GET /shot HTTP/1.1\r\nHost: x\r\n{auth}Connection: close\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
            let mut bytes = Vec::new();
            s.read_to_end(&mut bytes).await.unwrap();
            let split = bytes.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
            let head = String::from_utf8_lossy(&bytes[..split]).to_lowercase();
            assert!(head.contains("cache-control: no-store"), "{head}");
            (head[9..12].parse().unwrap(), bytes[split + 4..].to_vec())
        }
    }

    use crate::fleet::coord::admission::AdmitKey;

    fn token(key: &AdmitKey, viewer: &str, secs: i64) -> String {
        key.direct_token(viewer, (crate::fleet::now_ms() as i64 / 1000 + secs) as u64)
    }

    /// How the host closed the socket: the code, after no message at all.
    async fn closed(ws: &mut Ws) -> u16 {
        match tokio::time::timeout(Duration::from_secs(60), ws.next())
            .await
            .expect("the host closes it")
        {
            Some(Ok(tungstenite::Message::Close(Some(c)))) => c.code.into(),
            other => panic!("not refused: {other:?}"),
        }
    }

    /// The next render's message: its grant.
    async fn grant_of(ws: &mut Ws, seq: u64) -> String {
        loop {
            let m = next(ws).await;
            if m["type"] == "render" && m["seq"] == seq {
                return m["grant"]
                    .as_str()
                    .unwrap_or_else(|| panic!("a render with no grant: {m}"))
                    .to_string();
            }
        }
    }

    /// Before the coordinator's keys arrive, and with an empty list of them, neither path gives
    /// anything and the process does not say it serves.
    #[tokio::test]
    async fn nothing_is_served_before_there_are_keys() {
        let mut p = Process::start().await;
        p.render(1, b"an image").await;
        let key = AdmitKey([7; 32]);
        let admit = json!({"admit": token(&key, "v-1", 600)});
        for _ in 0..2 {
            assert_eq!(p.socket(admit.clone()).await.err(), Some(503));
            assert_eq!(p.shot(None).await, (401, vec![]));
            assert!(p.serving.try_recv().is_err(), "said it serves");
            p.keys(&[]).await;
        }
        p.keys(&[&key]).await;
        (&mut p.serving).await.expect("it says it serves");
        p.admitted(&key, "v-1").await;
    }

    /// A socket is served only once its first message carries an admission made with the
    /// coordinator's key that has not expired: anything else is closed with 1008, nothing sent.
    #[tokio::test]
    async fn a_socket_without_a_valid_admission_is_sent_nothing() {
        let mut p = Process::start().await;
        let key = AdmitKey([7; 32]);
        p.keys(&[&key]).await;
        (&mut p.serving).await.unwrap();
        p.render(1, b"an image").await;
        let mut ws = p.admitted(&key, "v-1").await;
        let grant = grant_of(&mut ws, 1).await;
        for first in [
            json!({"type": "want", "per_tile_ms": 500}),
            json!({"admit": null}),
            json!({"admit": token(&AdmitKey([8; 32]), "v-2", 600)}),
            json!({"admit": token(&key, "v-2", -5)}),
            json!({"admit": grant}),
        ] {
            let mut ws = p.socket(first.clone()).await.unwrap();
            assert_eq!(closed(&mut ws).await, 1008, "{first}");
        }
        // One that says nothing is closed too, once its time is up.
        let mut silent = open(p.addr, None, None).await.unwrap();
        assert_eq!(closed(&mut silent).await, 1008);
    }

    /// An image is given once for the grant a render's message carries, while that socket is
    /// open: nothing, an admission, a forged grant, a used one, and one of another or a closed
    /// socket are refused alike.
    #[tokio::test]
    async fn an_image_needs_an_unused_grant_of_an_open_socket() {
        let mut p = Process::start().await;
        let key = AdmitKey([7; 32]);
        p.keys(&[&key]).await;
        let (mut a, mut b) = (p.admitted(&key, "v-1").await, p.admitted(&key, "v-2").await);
        p.render(1, b"the first image").await;
        let (of_a, of_b) = (grant_of(&mut a, 1).await, grant_of(&mut b, 1).await);
        let spliced = format!(
            "{}.{}",
            of_a.rsplit_once('.').unwrap().0,
            of_b.rsplit_once('.').unwrap().1
        );
        let refused = (401, vec![]);
        for bearer in [
            None,
            Some(token(&key, "v-1", 600)),
            Some(token(&AdmitKey([8; 32]), "image.1.1", 60)),
            Some(spliced),
        ] {
            assert_eq!(p.shot(bearer.as_deref()).await, refused, "{bearer:?}");
        }
        assert_eq!(
            p.shot(Some(&of_a)).await,
            (200, b"the first image".to_vec())
        );
        assert_eq!(p.shot(Some(&of_a)).await, refused, "used");
        // The unused one of a socket that ends goes with it.
        b.close(None).await.unwrap();
        while let Some(Ok(_)) = b.next().await {}
        assert_eq!(p.shot(Some(&of_b)).await, refused, "its socket is closed");
        // A grant whose image the store no longer holds.
        p.render(2, b"the second image").await;
        let gone = grant_of(&mut a, 2).await;
        std::fs::remove_dir_all(p.store.path().join("fcvm")).unwrap();
        assert_eq!(p.shot(Some(&gone)).await.0, 404);
    }

    /// New keys replace the old: a socket already open goes on, as at the fleet's other hosts,
    /// and a new one needs a new key's admission.
    #[tokio::test]
    async fn a_new_key_leaves_open_sockets_and_refuses_the_old_keys_admissions() {
        let mut p = Process::start().await;
        let (old, new) = (AdmitKey([1; 32]), AdmitKey([2; 32]));
        p.keys(&[&old]).await;
        let mut ws = p.admitted(&old, "v-1").await;
        p.keys(&[&new]).await;
        p.render(1, b"an image").await;
        let grant = grant_of(&mut ws, 1).await;
        let mut late = p
            .socket(json!({"admit": token(&old, "v-2", 600)}))
            .await
            .unwrap();
        assert_eq!(closed(&mut late).await, 1008);
        p.admitted(&new, "v-2").await;
        assert_eq!(p.shot(Some(&grant)).await.0, 200);
    }

    /// One socket a viewer, as at the renderers: a newer one closes the older, whose grants end.
    #[tokio::test]
    async fn a_viewers_newer_socket_closes_the_older_one() {
        let mut p = Process::start().await;
        let key = AdmitKey([7; 32]);
        p.keys(&[&key]).await;
        p.render(1, b"an image").await;
        let mut old = p.admitted(&key, "v-1").await;
        let mut other = p.admitted(&key, "v-2").await;
        let grant = grant_of(&mut old, 1).await;
        let mut new = p.admitted(&key, "v-1").await;
        let code = loop {
            match old.next().await {
                Some(Ok(tungstenite::Message::Close(c))) => break c.map(|c| u16::from(c.code)),
                Some(Ok(_)) => {}
                other => panic!("the older socket ended with no close: {other:?}"),
            }
        };
        assert_eq!(code, Some(1008));
        while let Some(Ok(_)) = old.next().await {}
        assert_eq!(p.shot(Some(&grant)).await.0, 401);
        p.render(2, b"another image").await;
        for ws in [&mut new, &mut other] {
            let grant = grant_of(ws, 2).await;
            assert_eq!(p.shot(Some(&grant)).await.0, 200);
        }
    }

    /// A coordinator that starts again counts its viewers from the first: its `v-1` is not the
    /// one a coordinator before it admitted, whose socket stays.
    #[tokio::test]
    async fn the_same_name_under_another_key_is_another_viewer() {
        let mut p = Process::start().await;
        let (old, new) = (AdmitKey([1; 32]), AdmitKey([2; 32]));
        p.keys(&[&old]).await;
        let mut before = p.admitted(&old, "v-1").await;
        p.keys(&[&new]).await;
        let mut after = p.admitted(&new, "v-1").await;
        p.render(1, b"an image").await;
        for ws in [&mut before, &mut after] {
            let grant = grant_of(ws, 1).await;
            assert_eq!(p.shot(Some(&grant)).await.0, 200);
        }
    }

    /// A line the process cannot read, or a first line that is not the roster, is never quoted:
    /// it may hold the keys.
    #[tokio::test]
    async fn no_error_quotes_the_feed() {
        let key = AdmitKey([0x5a; 32]).hex();
        for line in [
            json!({"type": "admit", "keys": [key]}).to_string(),
            format!("{{\"type\":\"admit\",\"keys\":\"{key}\"}}"),
            format!("{{\"type\":\"{key}\"}}"),
        ] {
            let args = FleetRendersFramesArgs {
                store: "/nonexistent".into(),
                listen: vec![],
                tls_listen: vec![],
                proxied_listen: vec![],
                tls_file: None,
            };
            let input = std::io::Cursor::new(format!("{line}\n").into_bytes());
            let e = run(&args, tokio::io::BufReader::new(input), |_| {})
                .await
                .unwrap_err();
            assert!(!format!("{e:#} {e:?}").contains(&key), "{e:#}");
        }
        let source = include_str!("frames.rs");
        let code = &source[..source.find("#[cfg(test)]").unwrap()];
        for quoted in ["{line", "{first", "%line", "%first", "?line", "?first"] {
            assert!(!code.contains(quoted), "{quoted}");
        }
    }
}
