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
//! ends the connection. Connections are admitted and given deadlines by [`super::wire`].

use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::{header, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Router};
use fleet_core::renders::RendersPage;
use fleet_core::renders_wall::SIDES;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncBufRead, AsyncBufReadExt};
use tokio::sync::watch;
use tokio::time::Instant;

use super::wire::{self, Admission, Peer, Places, Reads};
use crate::cli::FleetRendersFramesArgs;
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
/// An image's path, as the hello names it.
pub const SHOT_TEMPLATE: &str = "/shot/{side}/{page}/{sha256}.jpg";
/// Descriptors the process needs beyond one a connection (the feed, the listeners, the store's
/// files while they are read).
pub const SPARE_DESCRIPTORS: u64 = 256;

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

/// What every connection reads: each tile's latest render with its count, and the latest
/// stats message with its version.
#[derive(Default)]
struct Board {
    tiles: Vec<Option<(u64, Arc<Render>)>>,
    stats: Option<(u64, Arc<str>)>,
}

pub struct Frames {
    pages: Vec<RendersPage>,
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
            "type": "hello", "v": VERSION, "pages": pages, "sides": SIDES, "shot": SHOT_TEMPLATE,
        });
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

async fn frames_route(
    ws: WebSocketUpgrade,
    ConnectInfo(Peer(peer)): ConnectInfo<Peer>,
    Extension(reads): Extension<Reads>,
    Extension(connection): Extension<Arc<Places>>,
    State(frames): State<Arc<Frames>>,
) -> Response {
    let places = match frames.admit(peer) {
        Ok(p) => p,
        Err(why) => {
            tracing::debug!(target: "renders", %peer, why, "frame socket refused");
            return refused(why);
        }
    };
    ws.max_message_size(MAX_VIEWER_MESSAGE)
        .max_frame_size(MAX_VIEWER_MESSAGE)
        .read_buffer_size(MAX_VIEWER_MESSAGE)
        .write_buffer_size(WS_WRITE_BUFFER)
        .max_write_buffer_size(WS_MAX_WRITE_BUFFER)
        .on_upgrade(move |socket| async move {
            // Held for the socket's life, the connection's places with them; an upgrade that
            // never happens drops them.
            let _held = (places, connection);
            viewer(Axum(socket), frames, Some(reads)).await;
        })
}

async fn shot_route(uri: Uri, State(frames): State<Arc<Frames>>) -> Response {
    let path = match frames.shot_file(uri.path()) {
        Ok(p) => p,
        Err(code) => return status(code),
    };
    let file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        // Never stored, or its tile has moved on four images since.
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
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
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

/// What a viewer's loop needs of its socket: the server's side of a WebSocket.
pub trait ViewerSocket: Send {
    /// Send one text message; false when it could not be sent.
    fn send_text(&mut self, text: &str) -> impl Future<Output = bool> + Send;
    /// The next message: its text, `Some(None)` for one that is not text, `None` at the end.
    fn recv_text(&mut self) -> impl Future<Output = Option<Option<String>>> + Send;
}

/// The socket axum upgraded.
pub struct Axum(pub WebSocket);

impl ViewerSocket for Axum {
    async fn send_text(&mut self, text: &str) -> bool {
        self.0.send(Message::Text(text.into())).await.is_ok()
    }

    async fn recv_text(&mut self) -> Option<Option<String>> {
        match self.0.recv().await {
            Some(Ok(Message::Text(t))) => Some(Some(t.to_string())),
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => None,
            Some(Ok(_)) => Some(None),
        }
    }
}

/// A viewer's `render` message: the render, and how many of its tile's renders completed
/// since the last one this connection was sent.
pub fn render_message(render: &Render, skipped: u64) -> String {
    let mut v = serde_json::to_value(render).unwrap_or_default();
    v["type"] = json!("render");
    v["skipped"] = json!(skipped);
    v.to_string()
}

/// Send `text` on `socket`; false when it was not sent within [`SEND_DEADLINE`].
async fn send<S: ViewerSocket>(socket: &mut S, text: &str) -> bool {
    matches!(
        tokio::time::timeout(SEND_DEADLINE, socket.send_text(text)).await,
        Ok(true)
    )
}

/// One connection: the hello, then each tile's latest render (the first with `skipped` 0) and
/// the stats as they change. With the connection's `reads`, an inbound message that has begun
/// and is not whole within [`wire::MESSAGE_DEADLINE`] ends it.
pub async fn viewer<S: ViewerSocket>(mut socket: S, frames: Arc<Frames>, reads: Option<Reads>) {
    let mut changed = frames.changed.subscribe();
    if !send(&mut socket, &frames.hello_now()).await {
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
    // The bytes read when the last whole message was, and since when more have been read.
    let read_mark = |r: &Option<Reads>| r.as_ref().map_or(0, Reads::get);
    let mut mark = read_mark(&reads);
    let mut partial_since: Option<Instant> = None;
    loop {
        changed.borrow_and_update();
        let now = Instant::now();
        if read_mark(&reads) > mark {
            let since = *partial_since.get_or_insert(now);
            if now.duration_since(since) >= frames.limits.deadlines.message {
                // The rest may have arrived while this loop was busy (a send that waited): read
                // once more before judging.
                match futures_util::FutureExt::now_or_never(socket.recv_text()) {
                    Some(Some(text)) => {
                        mark = read_mark(&reads);
                        partial_since = None;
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
        }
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
                    mark = read_mark(&reads);
                    partial_since = None;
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
    let input = tokio::io::BufReader::new(tokio::io::stdin());
    run(&args, input, |addrs| {
        // on standard output, which the module reads to know the socket serves
        for a in addrs {
            println!("{} {a}", super::feed::SERVING);
        }
    })
    .await
}

/// Read the roster from `input`, listen on `args`' addresses (`ready` is told where), then
/// apply the feed until it ends (the module is gone: `Ok`) or a listener stops.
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
        serde_json::from_str(&first).with_context(|| format!("the feed's first line {first:?}"))?
    else {
        bail!("the feed's first line is not the roster: {first}");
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
    ready(&addrs);
    apply_feed(lines, &frames, &mut serving).await
}

/// Apply the feed's lines to `frames` until the feed ends (the module is gone: `Ok`) or one of
/// `serving`'s listeners stops, by returning or by a panic (an error: the frame process then
/// exits and the module starts it again).
async fn apply_feed<R: AsyncBufRead + Unpin>(
    mut lines: tokio::io::Lines<R>,
    frames: &Frames,
    serving: &mut tokio::task::JoinSet<()>,
) -> Result<()> {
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
            Some(done) = serving.join_next() => bail!("a listener stopped: {done:?}"),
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

    /// The server's side of a WebSocket over any stream, for a viewer's loop in tests.
    pub struct Tung<S>(pub tokio_tungstenite::WebSocketStream<S>);

    impl<S> ViewerSocket for Tung<S>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
    {
        async fn send_text(&mut self, text: &str) -> bool {
            self.0
                .send(tungstenite::Message::Text(text.into()))
                .await
                .is_ok()
        }

        async fn recv_text(&mut self) -> Option<Option<String>> {
            match self.0.next().await {
                Some(Ok(tungstenite::Message::Text(t))) => Some(Some(t.to_string())),
                Some(Ok(tungstenite::Message::Close(_))) | Some(Err(_)) | None => None,
                Some(Ok(_)) => Some(None),
            }
        }
    }

    /// A viewer's loop on the server's half of an in-memory pipe of `size` bytes; the client's
    /// half is returned unread.
    pub async fn piped_viewer(
        frames: &Arc<Frames>,
        size: usize,
    ) -> (tokio::task::JoinHandle<()>, tokio::io::DuplexStream) {
        let (server, client) = tokio::io::duplex(size);
        let ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
            server,
            tungstenite::protocol::Role::Server,
            None,
        )
        .await;
        (tokio::spawn(viewer(Tung(ws), frames.clone(), None)), client)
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
        let frames = frames.clone();
        tokio::spawn(async move { frames.serve(listener, None, None).await });
        addr
    }

    /// The same on a listener the IPv4 front relays to (no TLS, for the tests).
    pub async fn serve_proxied(frames: &Arc<Frames>) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let frames = frames.clone();
        tokio::spawn(async move { frames.serve(listener, None, Some(wire::TEST_TOKEN)).await });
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
        apply_feed(feed.as_bytes().lines(), &frames, &mut serving)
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
        crate::paths::ensure_dir(path.parent().unwrap()).unwrap();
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
        crate::paths::ensure_dir(path.parent().unwrap()).unwrap();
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
        to.write_all(feed(Feed::Roster { pages: p.clone() }).as_bytes())
            .await
            .unwrap();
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
        to.write_all(format!("{}\n", serde_json::to_string(&roster).unwrap()).as_bytes())
            .await
            .unwrap();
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
    #[tokio::test(start_paused = true)]
    async fn a_message_whose_rest_arrived_while_the_loop_was_busy_is_read_first() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (frames, _store, _) = frames(14, LIMITS);
        let (server, client) = tokio::io::duplex(4096);
        let wire = wire::Wire::new(server, Duration::from_secs(3600));
        let reads = wire.reads();
        let ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
            wire,
            tungstenite::protocol::Role::Server,
            None,
        )
        .await;
        let task = tokio::spawn(viewer(Tung(ws), frames.clone(), Some(reads.clone())));
        let (mut rd, mut wr) = tokio::io::split(client);
        let frame = masked_text(r#"{"type":"want","per_tile_ms":100}"#);
        // the hello, then the first part of the want, read by the viewer
        let mut hello = vec![0u8; 512];
        let _ = rd.read(&mut hello).await.unwrap();
        wr.write_all(&frame[..10]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(reads.get() >= 10);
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
        assert!(!task.is_finished(), "a whole message was judged incomplete");
        drop(wr);
    }
}
