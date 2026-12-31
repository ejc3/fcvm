//! `fcvm fleet aggregate`: joins a region's tiles into one stream.
//!
//! It subscribes to each tile's renderer stream, decodes every frame, waits until every
//! connected tile has the frame for slot `k` (t = k / 30) or a deadline passes, draws each
//! tile's inner rectangle (crop margins dropped) into the region at that one `t`, and
//! encodes the region once. Viewers read it with the renderer's frame protocol (a text
//! header, then FCVF frames), so a page treats an aggregator as one big tile. A tile that
//! is not streaming (relaunching, dark) is drawn black; the page overlays phases from the
//! shared state.
//!
//! The layout (region, tiles, scene epoch) arrives as `POST /layout` from whoever runs the
//! aggregator: the agent for its host's band, the coordinator for the EC2 half. A layout of
//! a newer generation (a re-tile, taking effect at frame `from_frame`) is swapped in the way
//! the page swaps tiles: the old pipeline keeps composing up to the frame before
//! `from_frame`, while a new pipeline subscribes to the new tiles and waits until every one
//! of them has delivered a frame at or after `from_frame` (or `swap_wait` has passed); then
//! the new pipeline takes over at once, from a frame every tile has. Viewers get a new header
//! and a keyframe at the swap, and never a frame mixing generations. A layout of the same
//! generation in which only renderer URLs changed (a tile restarted) moves those tiles'
//! readers within the running pipeline: the stream goes on, the other tiles with it. Any
//! other layout of the same generation replaces the pipeline at once.

pub mod child;
pub mod codec;
pub mod compose;
pub mod frame;
pub mod push;
mod tile;
pub mod tls;

use crate::cli::{FleetAggregateArgs, FleetAggregateCodec};
use crate::fleet::coord::admission::{direct_token_valid, direct_token_viewer, AdmitKey};
use crate::fleet::now_ms;
use anyhow::{Context, Result};
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{State, WebSocketUpgrade};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use codec::{Codec, EncodeParams};
use compose::{blit, geometry, tile_height, Picture, BLACK};
use fleet_core::tiling::Rect;
use frame::{slot, Frame, Header};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicI64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TileSpec {
    pub id: String,
    pub rect: Rect,
    /// The renderer's frame WebSocket, reachable from the aggregator; `None` when the tile
    /// has nothing to stream (drawn black).
    pub url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Layout {
    pub epoch_unix_ms: u64,
    pub image_aspect: f64,
    pub region: Rect,
    pub tiles: Vec<TileSpec>,
    /// The layout generation, and the frame (k = 30 t) it takes effect at.
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub from_frame: i64,
    /// The coordinator's admission keys (hex): with any, the public listener's `/frames`
    /// needs a direct token made with one, and this aggregator's own tile subscriptions carry
    /// one it makes with the first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub admit_keys: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Options {
    /// The whole image's height in pixels; the region is encoded at its share of it.
    pub image_height: u32,
    pub fps: u32,
    /// Extra query for tile subscriptions (`q=hi`).
    pub tile_query: String,
    /// How long after its slot's wall time a frame waits for late tiles.
    pub late: Duration,
    /// A tile with no frame for the slot shows its newest older one up to this many slots
    /// back, or of any age while it came within as many slots' time: a tile whose frames all
    /// come too late (a machine that has just started, its clock still slow) is drawn behind
    /// the others, not black. Else black.
    pub hold_slots: i64,
    /// How long past a new generation's frame (or its arrival, if later) the old composite
    /// is kept for a new tile that has delivered nothing; then the new one starts without it.
    pub swap_wait: Duration,
    /// Until a new generation's composite is ready, the old one composes on past the
    /// generation's frame. For the broadcast, whose output has to go on; the page swaps at that
    /// frame itself, so a region's stream has no old composite from there.
    pub old_until_ready: bool,
    pub encode: EncodeParams,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            image_height: 1080,
            fps: 30,
            tile_query: "q=hi".into(),
            late: Duration::from_millis(150),
            hold_slots: 3,
            swap_wait: Duration::from_secs(2),
            old_until_ready: false,
            encode: EncodeParams::default(),
        }
    }
}

impl Options {
    pub fn from_args(args: &FleetAggregateArgs) -> Self {
        Options {
            image_height: args.image_height,
            tile_query: args.tile_query.clone(),
            late: Duration::from_millis(args.late_ms),
            old_until_ready: args.push_url_env.is_some(),
            encode: EncodeParams {
                preset: args.preset.clone(),
                crf: args.crf,
                maxrate_kbps: args.maxrate_kbps,
                keyint: 60,
            },
            ..Options::default()
        }
    }

    /// How far the newest tile frame may be ahead of the next slot before the compositor skips
    /// to it: the slots `late` lets a frame wait and two more, at least twice `hold_slots`
    /// (both are 6 at 150 ms). A tile on time is up to `late` ahead of the slot that waits for
    /// a late one, so a smaller number would drop the slots the wait is for.
    fn skip_ahead(&self) -> i64 {
        ((self.late.as_secs_f64() * self.fps as f64) as i64 + 2).max(2 * self.hold_slots)
    }

    /// The slot to draw after `k`. `newest` is the newest slot any tile has a frame of, and every
    /// tile has frames for `ready` slots past `k`. More than [`Self::skip_ahead`] behind, it is
    /// one of the newest. A picture takes the encoder longer than a slot while other work has
    /// the CPU: from half of that on, single slots are left out, more of them the further
    /// behind, so that it does not come to dropping 15 at once. A slot that waits for a late
    /// tile is not behind, for that tile has no frame past it. Nor is one while the encoder has
    /// room: the slots that waited for a tile are drawn at once.
    ///
    /// The last slot before a re-tile's frame, `re_tile`, is always drawn: its picture is what
    /// the old composite keeps while its tiles leave.
    fn next_slot(
        &self,
        k: i64,
        newest: Option<i64>,
        ready: i64,
        encoder_full: bool,
        re_tile: Option<i64>,
    ) -> i64 {
        let from = self.skip_ahead() / 2 + 1;
        let to = match newest {
            Some(m) if m - (k + 1) > self.skip_ahead() => m - self.hold_slots,
            _ if encoder_full && ready >= from => k + 2 + (ready - from) / self.hold_slots.max(1),
            _ => k + 1,
        };
        match re_tile {
            Some(r) if k < r - 1 => to.min(r - 1),
            _ => to,
        }
    }

    /// Slots of frames each tile of a warming pipeline keeps until it is ready: half a second,
    /// and at least the slots a tile may be late. A tile that skips slots keeps fewer frames,
    /// not older ones. The new composite starts at the first frame every tile still holds, so
    /// tiles up to this far apart in time still let it start at the generation's frame.
    fn warm_frames(&self) -> usize {
        (self.skip_ahead() as usize).max(WARM_FRAMES)
    }

    /// The slots of encoded output a pipeline holds until it may publish: what it kept while
    /// warming, what falls due while the old one sends its last slots and ends, and a few more.
    fn queue_slots(&self) -> i64 {
        let swap = (FINISH_WAIT + EXIT_WAIT).as_secs_f64() * self.fps as f64;
        self.warm_frames() as i64 + swap.ceil() as i64 + QUEUE_MARGIN
    }
}

/// One output message, already serialized.
#[derive(Debug, Clone)]
pub enum Out {
    Header(String),
    Frame { key: bool, bytes: Vec<u8> },
}

#[derive(Default)]
struct Gop {
    header: Option<String>,
    /// From the newest keyframe on.
    frames: Vec<Arc<Out>>,
    /// The turn ([`Shared::turn`]) of the pipeline that publishes.
    turn: u64,
}

/// Timings of one output frame, milliseconds.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct FrameTiming {
    pub t: f64,
    /// From the last tile frame used to the region frame leaving the encoder.
    pub after_last_tile_ms: f64,
    /// From the first tile frame of the slot to the region frame leaving the encoder.
    pub after_first_tile_ms: f64,
    /// The slowest tile's decode, its access unit in to its picture out.
    pub decode_ms: f64,
    /// The last tile picture decoded to the region composed.
    pub wait_ms: f64,
    pub encode_ms: f64,
    /// Wall clock minus the slot's scene time, for the slowest tile frame and the output.
    pub tile_lateness_ms: f64,
    pub out_lateness_ms: f64,
    pub tiles_exact: usize,
    pub tiles_held: usize,
    pub tiles_black: usize,
    pub bytes: usize,
}

#[derive(Default)]
struct Stats {
    /// The frames of the last [`STATS_WINDOW`], by when they were recorded.
    recent: VecDeque<(tokio::time::Instant, FrameTiming)>,
    frames: u64,
    tiles: Vec<serde_json::Value>,
    /// Rounds of the compositor's loop (tests: a loop that never sleeps shows here).
    rounds: u64,
}

pub struct Shared {
    out: broadcast::Sender<Arc<Out>>,
    gop: Mutex<Gop>,
    stats: Mutex<Stats>,
    layout: watch::Sender<Option<Layout>>,
    /// The bearer token `POST /layout` needs; without one only this host may post.
    layout_token: std::sync::OnceLock<String>,
    /// The public listener's open streams.
    streams: Mutex<Streams>,
}

/// The public listener's open streams (fleet/PROTOCOL.md, "Stream limits"): one per viewer a
/// direct token names (a newer stream replaces the older, so a reloaded page streams at once and
/// one token never holds two), at most `cap` in all.
struct Streams {
    cap: usize,
    next: u64,
    /// Each open stream's stop, cancelled when a newer stream of its viewer replaces it, and
    /// its gone, cancelled when it has given its place back.
    open: HashMap<u64, (CancellationToken, CancellationToken)>,
    /// The newest stream of each viewer.
    by_viewer: HashMap<String, u64>,
}

/// A stream's place among the open ones, given back when it is dropped.
struct StreamPlace {
    app: Arc<Shared>,
    id: u64,
    viewer: String,
    stop: CancellationToken,
    gone: CancellationToken,
}

impl Drop for StreamPlace {
    fn drop(&mut self) {
        let mut s = self.app.streams.lock().unwrap();
        s.open.remove(&self.id);
        if s.by_viewer.get(&self.viewer) == Some(&self.id) {
            s.by_viewer.remove(&self.viewer);
        }
        self.gone.cancel();
    }
}

/// What a new stream gets from [`Shared::open_stream`].
enum Opened {
    Place(StreamPlace),
    /// `cap` streams are open.
    Full,
    /// Its viewer's older stream was told to stop; this is cancelled once that stream has given
    /// its place back (within [`REPLACED_CLOSE_WAIT`]), and then the new one asks again.
    Replacing(CancellationToken),
}

impl Shared {
    pub fn new() -> Arc<Shared> {
        Arc::new(Shared {
            out: broadcast::channel(256).0,
            gop: Mutex::default(),
            stats: Mutex::default(),
            layout: watch::channel(None).0,
            layout_token: std::sync::OnceLock::new(),
            streams: Mutex::new(Streams {
                cap: crate::fleet::coord::admission::STREAMS_PER_TILE,
                next: 0,
                open: HashMap::new(),
                by_viewer: HashMap::new(),
            }),
        })
    }

    /// Tests: a smaller cap on the public listener's streams.
    pub fn set_stream_cap(&self, cap: usize) {
        self.streams.lock().unwrap().cap = cap;
    }

    /// How many streams the public listener has open.
    pub fn open_streams(&self) -> usize {
        self.streams.lock().unwrap().open.len()
    }

    /// A place for a stream of `viewer`. A stream already open for the same viewer is told to
    /// stop, and the new one waits for its place (`Replacing`), so the count never passes `cap`;
    /// otherwise `Full` at `cap`.
    fn open_stream(self: &Arc<Self>, viewer: &str) -> Opened {
        let mut s = self.streams.lock().unwrap();
        if let Some((stop, gone)) = s.by_viewer.get(viewer).and_then(|old| s.open.get(old)) {
            stop.cancel();
            return Opened::Replacing(gone.clone());
        }
        if s.open.len() >= s.cap {
            return Opened::Full;
        }
        s.next += 1;
        let id = s.next;
        let (stop, gone) = (CancellationToken::new(), CancellationToken::new());
        s.open.insert(id, (stop.clone(), gone.clone()));
        s.by_viewer.insert(viewer.to_string(), id);
        Opened::Place(StreamPlace {
            app: self.clone(),
            id,
            viewer: viewer.to_string(),
            stop,
            gone,
        })
    }

    /// Require `token` on every `POST /layout` (set once, before serving).
    pub fn require_layout_token(&self, token: String) {
        let _ = self.layout_token.set(token);
    }

    pub fn set_layout(&self, l: Layout) {
        self.layout.send_if_modified(|cur| {
            if cur.as_ref() == Some(&l) {
                false
            } else {
                *cur = Some(l);
                true
            }
        });
    }

    /// The next pipeline's turn to publish, from now on: what any other publishes is dropped,
    /// so two never do, though a replaced one has not ended.
    fn turn(&self) -> u64 {
        let mut gop = self.gop.lock().unwrap();
        gop.turn += 1;
        gop.turn
    }

    /// Set the stats' tiles, if it is `turn`'s turn. The turn cannot pass on in between: a
    /// replaced pipeline, which may not have ended, never writes over the next one's.
    fn set_tiles(&self, turn: u64, tiles: Vec<serde_json::Value>) {
        let gop = self.gop.lock().unwrap();
        if gop.turn == turn {
            self.stats.lock().unwrap().tiles = tiles;
        }
    }

    /// Send `m` to the viewers, if it is `turn`'s turn. Returns whether it is.
    fn publish(&self, turn: u64, m: Out) -> bool {
        let m = Arc::new(m);
        let mut gop = self.gop.lock().unwrap();
        if gop.turn != turn {
            return false;
        }
        match &*m {
            Out::Header(h) => {
                gop.header = Some(h.clone());
                gop.frames.clear();
            }
            Out::Frame { key: true, .. } => {
                gop.frames.clear();
                gop.frames.push(m.clone());
            }
            Out::Frame { .. } => {
                if !gop.frames.is_empty() {
                    gop.frames.push(m.clone());
                }
            }
        }
        // Under the lock, so a joining viewer sees each message exactly once: in the
        // snapshot it copies or from its receiver.
        let _ = self.out.send(m);
        true
    }

    /// The header and frames since the last keyframe, and a receiver for what follows.
    fn join(&self) -> (Option<String>, Vec<Arc<Out>>, broadcast::Receiver<Arc<Out>>) {
        let gop = self.gop.lock().unwrap();
        (gop.header.clone(), gop.frames.clone(), self.out.subscribe())
    }

    pub fn stats_json(&self) -> serde_json::Value {
        let mut s = self.stats.lock().unwrap();
        // Also here: with no more frames to record, the window still empties.
        s.expire();
        let mut v: Vec<FrameTiming> = s.recent.iter().map(|(_, f)| *f).collect();
        let pct = |v: &mut Vec<FrameTiming>, f: fn(&FrameTiming) -> f64| {
            let mut xs: Vec<f64> = v.iter().map(f).collect();
            xs.sort_by(f64::total_cmp);
            let at = |q: f64| {
                xs.get(((xs.len() as f64 - 1.0) * q).round() as usize)
                    .copied()
            };
            serde_json::json!({"p50": at(0.5), "p95": at(0.95), "max": xs.last()})
        };
        let span = match (s.recent.front(), s.recent.back()) {
            (Some(a), Some(b)) => b.0.duration_since(a.0).as_secs_f64(),
            _ => 0.0,
        };
        let bytes: usize = v.iter().map(|f| f.bytes).sum();
        serde_json::json!({
            "frames": s.frames,
            "window_frames": v.len(),
            "bitrate_kbps": if span > 0.0 { bytes as f64 * 8.0 / span / 1000.0 } else { 0.0 },
            "after_last_tile_ms": pct(&mut v, |f| f.after_last_tile_ms),
            "after_first_tile_ms": pct(&mut v, |f| f.after_first_tile_ms),
            "decode_ms": pct(&mut v, |f| f.decode_ms),
            "wait_ms": pct(&mut v, |f| f.wait_ms),
            "encode_ms": pct(&mut v, |f| f.encode_ms),
            "tile_lateness_ms": pct(&mut v, |f| f.tile_lateness_ms),
            "out_lateness_ms": pct(&mut v, |f| f.out_lateness_ms),
            "tiles_exact": v.iter().map(|f| f.tiles_exact).sum::<usize>(),
            "tiles_held": v.iter().map(|f| f.tiles_held).sum::<usize>(),
            "tiles_black": v.iter().map(|f| f.tiles_black).sum::<usize>(),
            "tiles": s.tiles,
        })
    }

    fn record(&self, f: FrameTiming) {
        let mut s = self.stats.lock().unwrap();
        s.frames += 1;
        s.recent.push_back((tokio::time::Instant::now(), f));
        s.expire();
    }
}

/// How far back the stats' frame timings go.
const STATS_WINDOW: Duration = Duration::from_secs(10);

impl Stats {
    fn expire(&mut self) {
        while self
            .recent
            .front()
            .is_some_and(|(at, _)| at.elapsed() > STATS_WINDOW)
        {
            self.recent.pop_front();
        }
    }
}

/// A composed slot waiting for the encoder.
struct Pending {
    first_arrival: Instant,
    last_arrival: Instant,
    /// The slowest tile's decode (its access unit in to its picture out).
    decode_ms: f64,
    /// The last picture decoded to the composed region.
    wait_ms: f64,
    composed: Instant,
    tile_late: f64,
    exact: usize,
    held: usize,
    black: usize,
    /// Not the layout's current picture ([`frame::FLAG_HOLED`]).
    stale: bool,
}

/// What a tile reader hands the compositor.
pub(crate) enum TileEvent {
    Up {
        tile: usize,
        header: Header,
    },
    Down {
        tile: usize,
    },
    Frame {
        tile: usize,
        k: i64,
        pic: Arc<Picture>,
        header: Arc<Header>,
        arrived: Instant,
        arrived_unix_ms: f64,
    },
}

struct Held {
    pic: Arc<Picture>,
    header: Arc<Header>,
    arrived: Instant,
    arrived_unix_ms: f64,
    decoded: Instant,
    /// When the compositor took it, on its own clock.
    taken_ms: f64,
}

/// What the compositor has of its tiles.
struct Tiles<'a> {
    ids: &'a [String],
    /// Frames before the generation's frame belong to the old rectangles.
    from_frame: i64,
    /// Each tile's frames, by slot.
    frames: Vec<BTreeMap<i64, Held>>,
    /// Which tiles are connected.
    live: Vec<bool>,
    /// Which have delivered a frame.
    came: Vec<bool>,
    /// Which have been logged as drawn from a frame older than `hold_slots`, once a stream.
    behind: Vec<bool>,
}

impl Tiles<'_> {
    /// `now_ms`: the compositor's clock.
    fn take(&mut self, ev: TileEvent, now_ms: f64) {
        match ev {
            TileEvent::Up { tile, header } => {
                self.live[tile] = true;
                self.behind[tile] = false;
                tracing::info!(tile = %self.ids[tile], w = header.width, h = header.height, "tile streaming");
            }
            TileEvent::Down { tile } => {
                self.live[tile] = false;
                self.frames[tile].clear();
            }
            TileEvent::Frame {
                tile,
                k,
                pic,
                header,
                arrived,
                arrived_unix_ms,
            } => {
                if k >= self.from_frame {
                    let held = Held {
                        pic,
                        header,
                        arrived,
                        arrived_unix_ms,
                        decoded: Instant::now(),
                        taken_ms: now_ms,
                    };
                    self.frames[tile].insert(k, held);
                    self.came[tile] = true;
                }
            }
        }
    }

    /// The frame `tile` is drawn from at slot `k`, at `now_ms` ([`Options::hold_slots`]).
    fn pick(&self, tile: usize, k: i64, opts: &Options, now_ms: f64) -> Option<(&i64, &Held)> {
        let hold_ms = opts.hold_slots as f64 * 1000.0 / opts.fps as f64;
        let newest = self.frames[tile].range(..=k).next_back();
        newest.filter(|(fk, h)| k - **fk <= opts.hold_slots || now_ms - h.taken_ms <= hold_ms)
    }

    /// Drop every frame before slot `oldest`, but keep each tile's newest.
    fn drop_before(&mut self, oldest: i64) {
        for f in &mut self.frames {
            if let Some(&newest) = f.keys().next_back() {
                *f = f.split_off(&oldest.min(newest));
            }
        }
    }

    /// Drop every frame more than `slots` slots behind the newest one of any tile, but none up
    /// to slot `kept`, and keep each tile's newest.
    fn keep_newest(&mut self, slots: i64, kept: i64) {
        let newest = self.frames.iter().filter_map(|f| f.keys().next_back());
        if let Some(oldest) = newest.max().map(|m| m - slots) {
            for f in &mut self.frames {
                let own = f.keys().next_back().copied();
                f.retain(|k, _| *k <= kept || *k >= oldest || Some(*k) == own);
            }
        }
    }
}

/// The fewest frames each tile of a warming pipeline keeps ([`Options::warm_frames`]).
const WARM_FRAMES: usize = 15;

/// The first wait before a publishing pipeline that stopped is started again; it doubles
/// up to [`RESTART_MAX`], and starts over once a pipeline has run [`RESTART_RESET`].
const RESTART_MIN: Duration = Duration::from_secs(1);
const RESTART_MAX: Duration = Duration::from_secs(30);
const RESTART_RESET: Duration = Duration::from_secs(60);

/// How long a new pipeline waits for the old one to send its last slots, and then, once it is
/// cancelled, to end.
const FINISH_WAIT: Duration = Duration::from_secs(1);
const EXIT_WAIT: Duration = Duration::from_millis(250);

/// The slots [`Options::queue_slots`] adds to what a swap takes.
const QUEUE_MARGIN: i64 = 5;

/// A re-tile whose old composite goes on until the new one is ready.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Outlive {
    /// The first slot whose frames can have the new rectangles. From it on, a place no tile
    /// draws any more keeps its last picture.
    from: i64,
    /// The generation's frame, before which the old composite gives the new one a moment.
    swap_at: i64,
}

/// [`Live::start`] of a pipeline that starts at its own first slot.
const OWN_FIRST: i64 = i64::MIN;

/// A running pipeline and the controls the swap uses.
struct Live {
    token: CancellationToken,
    generation: u64,
    /// The turn it publishes with ([`Shared::turn`]), 0 until it has one (a pipeline of a new
    /// generation starts warming, publishing nothing).
    publish: watch::Sender<u64>,
    /// It composes slots before this one only.
    until: watch::Sender<i64>,
    /// It goes on past a new generation's frame, until [`take_over`] sets `until`.
    outlive: watch::Sender<Option<Outlive>>,
    /// The first slot a newer layout has: from there on, what it composes is not for a poster.
    newer_from: Arc<AtomicI64>,
    /// The slot after the last one it has begun. It changes only while `until` is borrowed, so
    /// whoever sets `until` knows which slots are still to come.
    reached: Arc<AtomicI64>,
    /// Once it is ready: the first slot it can compose.
    first: Arc<AtomicI64>,
    /// The slot it starts at, or [`OWN_FIRST`]. `None`: it waits to be told.
    start: watch::Sender<Option<i64>>,
    /// Its replacement is ready: it composes the slots before `until` without waiting for late
    /// tiles, and ends.
    finish: watch::Sender<bool>,
    /// The layout it composes, to start it again with.
    layout: Layout,
    /// The layout's tiles' URLs, which its tile readers follow.
    urls: watch::Sender<Vec<Option<String>>>,
    /// It warms to try again a layout whose pipeline stopped in the swap.
    retry: bool,
    started: Instant,
    /// Resolves when the pipeline's task has ended, for any reason.
    exited: oneshot::Receiver<()>,
}

impl Live {
    /// Move the pipeline to `l` if only its tiles' URLs differ, and say whether it did. The
    /// frame it starts at does not count: a retried layout has a later one of its own.
    fn follow(&mut self, l: &Layout) -> bool {
        let mut same = l.clone();
        same.from_frame = self.layout.from_frame;
        for (tile, own) in same.tiles.iter_mut().zip(&self.layout.tiles) {
            tile.url.clone_from(&own.url);
        }
        if same != self.layout {
            return false;
        }
        self.layout.tiles.clone_from(&l.tiles);
        self.urls.send_replace(urls(l));
        true
    }

    /// `next` is to take over at its generation's frame: compose up to there, or with
    /// `until_ready` on until it is ready. Says whether `next` is to wait for its first slot.
    fn give_way(&self, next: &Layout, until_ready: bool) -> bool {
        // Before `until`, which lets the compositor go on. The slots of another epoch are not
        // this one's, so then every slot from here on is the newer layout's.
        let newer_from = match next.epoch_unix_ms == self.layout.epoch_unix_ms {
            true => next.from_frame,
            false => i64::MIN,
        };
        self.newer_from.fetch_min(newer_from, SeqCst);
        // The slots of another epoch are not this one's.
        if !until_ready || next.epoch_unix_ms != self.layout.epoch_unix_ms {
            self.outlive.send_replace(None);
            self.until.send_replace(next.from_frame);
            return false;
        }
        self.until.send_replace(i64::MAX);
        self.outlive.send_modify(|o| {
            let swap_at = next.from_frame;
            let from = o.map_or(swap_at, |o| o.from.min(swap_at));
            *o = Some(Outlive { from, swap_at });
        });
        true
    }

    /// The pipeline it was to give way to has stopped.
    fn go_on(&self) {
        // It goes on past its layout's end, so the pictures of tiles that have left stay.
        self.outlive.send_modify(|o| {
            if let Some(o) = o {
                o.swap_at = i64::MAX;
            }
        });
        self.until.send_replace(i64::MAX);
    }
}

fn urls(l: &Layout) -> Vec<Option<String>> {
    l.tiles.iter().map(|t| t.url.clone()).collect()
}

/// A pipeline's controls, for `layout`: the swap's end, the pipeline's end, what says the
/// pipeline is ready, and what its task sends as it ends.
fn controls(layout: Layout, turn: u64) -> (Live, Gate, oneshot::Receiver<()>, oneshot::Sender<()>) {
    let token = CancellationToken::new();
    let (publish_tx, publish_rx) = watch::channel(turn);
    let (until_tx, until_rx) = watch::channel(i64::MAX);
    let (finish_tx, finish_rx) = watch::channel(false);
    let (urls_tx, urls_rx) = watch::channel(urls(&layout));
    let (outlive_tx, outlive_rx) = watch::channel(None);
    let (start_tx, start_rx) = watch::channel(Some(OWN_FIRST));
    let reached = Arc::new(AtomicI64::new(i64::MIN));
    let first = Arc::new(AtomicI64::new(i64::MIN));
    let newer_from = Arc::new(AtomicI64::new(i64::MAX));
    let (ready_tx, ready_rx) = oneshot::channel();
    let gate = Gate {
        publish: publish_rx,
        until: until_rx,
        outlive: outlive_rx,
        newer_from: newer_from.clone(),
        reached: reached.clone(),
        first: first.clone(),
        start: start_rx,
        finish: finish_rx,
        urls: urls_rx,
        ready: Some(ready_tx),
    };
    let (exit_tx, exit_rx) = oneshot::channel();
    let live = Live {
        token,
        generation: layout.generation,
        publish: publish_tx,
        until: until_tx,
        outlive: outlive_tx,
        newer_from,
        reached,
        first,
        start: start_tx,
        finish: finish_tx,
        urls: urls_tx,
        layout,
        retry: false,
        started: Instant::now(),
        exited: exit_rx,
    };
    (live, gate, ready_rx, exit_tx)
}

/// Start a pipeline for `layout`. With `told` it waits for the slot [`take_over`] gives it.
fn start(
    shared: &Arc<Shared>,
    codec: &Arc<dyn Codec>,
    opts: &Options,
    layout: Layout,
    turn: u64,
    told: bool,
) -> (Live, oneshot::Receiver<()>) {
    let (live, gate, ready_rx, exit_tx) = controls(layout.clone(), turn);
    if told {
        live.start.send_replace(None);
    }
    let token = live.token.clone();
    let (s, c, o) = (shared.clone(), codec.clone(), opts.clone());
    tokio::spawn(async move {
        if let Err(e) = pipeline(s, c, o, layout, gate, token).await {
            tracing::warn!(error = %format!("{e:#}"), "aggregate pipeline stopped");
        }
        // Dropped unsent if the pipeline panicked, which the receiver sees the same way.
        let _ = exit_tx.send(());
    });
    (live, ready_rx)
}

/// How [`take_over`] ended.
enum Handover {
    /// `new` publishes.
    Done,
    /// The aggregator is stopping.
    Cancelled,
    /// `new` stopped before it could take over. The old pipeline, if there is one, was not
    /// cancelled and composes on as before.
    Stopped(Option<Box<Live>>),
}

/// Hand the stream from `old` to `new`, which is ready. The old pipeline can be `late` behind (a
/// tile gone silent), so it first sends its slots before the new one's first, which are
/// otherwise a gap, while the new one composes and queues what it encodes.
async fn take_over(
    shared: &Shared,
    old: Option<Live>,
    new: &mut Live,
    cancel: &CancellationToken,
) -> Handover {
    if new.start.borrow().is_none() {
        // It starts at its first slot, or if the old one has begun that and later ones, at the
        // slot after them.
        let mut at = new.first.load(SeqCst);
        if let Some(c) = &old {
            c.until.send_modify(|until| {
                at = at.max(c.reached.load(SeqCst));
                *until = at;
            });
        }
        new.start.send_replace(Some(at));
    }
    if let Some(mut c) = old {
        c.finish.send_replace(true);
        let ended = tokio::select! {
            // In this order: an old pipeline that has ended cannot be kept.
            biased;
            _ = cancel.cancelled() => {
                c.token.cancel();
                return Handover::Cancelled;
            }
            r = tokio::time::timeout(FINISH_WAIT, &mut c.exited) => r.is_ok(),
            _ = &mut new.exited => {
                c.finish.send_replace(false);
                c.go_on();
                return Handover::Stopped(Some(Box::new(c)));
            }
        };
        c.token.cancel();
        if !ended {
            let exited = tokio::select! {
                // A cancellation that comes with the pipeline's end wins: no turn.
                biased;
                _ = cancel.cancelled() => return Handover::Cancelled,
                r = tokio::time::timeout(EXIT_WAIT, &mut c.exited) => r.is_ok(),
            };
            if !exited {
                tracing::warn!(
                    generation = c.generation,
                    "the replaced pipeline has not ended"
                );
            }
        }
    }
    new.publish.send_replace(shared.turn());
    Handover::Done
}

/// Run the aggregator until cancelled: one publishing pipeline per layout, and while a new
/// generation warms up, its pipeline beside the old one. A publishing pipeline that stops
/// (its encoder failed) is started again after a backoff.
pub async fn run(
    shared: Arc<Shared>,
    codec: Arc<dyn Codec>,
    opts: Options,
    cancel: CancellationToken,
) {
    let mut layouts = shared.layout.subscribe();
    let mut current: Option<Live> = None;
    let mut warming: Option<(Live, oneshot::Receiver<()>)> = None;
    // The layout of a publishing pipeline that stopped, and when to start it again.
    let mut restart: Option<(Layout, tokio::time::Instant)> = None;
    let mut backoff = RESTART_MIN;
    let mut fresh = true;
    loop {
        if fresh {
            fresh = false;
            if let Some(l) = layouts.borrow_and_update().clone() {
                // Only URLs changed in the newest layout: its pipeline goes on.
                let newest = warming.as_mut().map(|(w, _)| w).or(current.as_mut());
                if newest.is_some_and(|p| p.follow(&l)) {
                    continue;
                }
                // A newer layout supersedes one still warming.
                if let Some((w, _)) = warming.take() {
                    w.token.cancel();
                }
                match &current {
                    Some(c) if l.generation > c.generation => {
                        // A newer layout supersedes one to be tried again.
                        restart = None;
                        let told = c.give_way(&l, opts.old_until_ready);
                        warming = Some(start(&shared, &codec, &opts, l, 0, told));
                    }
                    _ => {
                        if let Some(c) = current.take() {
                            c.token.cancel();
                        }
                        restart = None;
                        current = Some(start(&shared, &codec, &opts, l, shared.turn(), false).0);
                    }
                }
            }
        }
        let ready = async {
            match warming.as_mut() {
                Some((_, rx)) => rx.await.is_ok(),
                None => std::future::pending().await,
            }
        };
        let exited = async {
            match current.as_mut() {
                Some(c) => {
                    let _ = (&mut c.exited).await;
                }
                None => std::future::pending().await,
            }
        };
        let restart_due = async {
            match &restart {
                Some((_, at)) => tokio::time::sleep_until(*at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            r = layouts.changed() => {
                if r.is_err() {
                    break;
                }
                fresh = true;
            }
            ok = ready => {
                let (mut w, _) = warming.take().expect("a warming pipeline");
                let handover = if ok {
                    take_over(&shared, current.take(), &mut w, &cancel).await
                } else {
                    // It stopped before it was ready; the old one stays, and composes past
                    // the frame it was to stop at.
                    if let Some(c) = &current {
                        c.go_on();
                    }
                    if !w.retry {
                        w.token.cancel();
                        continue;
                    }
                    Handover::Stopped(current.take().map(Box::new))
                };
                match handover {
                    Handover::Done => {
                        restart = None;
                        current = Some(w);
                    }
                    Handover::Cancelled => {
                        w.token.cancel();
                        break;
                    }
                    Handover::Stopped(old) => {
                        w.token.cancel();
                        tracing::warn!(generation = w.generation, retry_in = ?backoff, "the new pipeline stopped before it took over; trying again");
                        current = old.map(|old| *old);
                        restart = Some((w.layout, tokio::time::Instant::now() + backoff));
                        backoff = (backoff * 2).min(RESTART_MAX);
                    }
                }
            }
            () = exited => {
                let c = current.take().expect("a publishing pipeline");
                // Its tile readers hold clones of the token and outlive the pipeline's task.
                c.token.cancel();
                if c.started.elapsed() >= RESTART_RESET {
                    backoff = RESTART_MIN;
                }
                tracing::warn!(generation = c.generation, retry_in = ?backoff, "the publishing pipeline stopped; starting it again");
                // A newer layout already waiting to be tried again stays.
                restart.get_or_insert((c.layout, tokio::time::Instant::now() + backoff));
                backoff = (backoff * 2).min(RESTART_MAX);
            }
            () = restart_due => {
                let (mut l, _) = restart.take().expect("a pipeline to start again");
                if let Some(c) = &current {
                    // The old composite still plays: take over from it as a new layout does,
                    // from a frame a second ahead, so that it composes up to there.
                    let ms = now_ms() as f64 - l.epoch_unix_ms as f64;
                    l.from_frame = l.from_frame.max(slot(ms / 1000.0, opts.fps) + opts.fps as i64);
                    let told = c.give_way(&l, opts.old_until_ready);
                    let (mut w, ready) = start(&shared, &codec, &opts, l, 0, told);
                    w.retry = true;
                    warming = Some((w, ready));
                    continue;
                }
                let live = start(&shared, &codec, &opts, l, shared.turn(), false).0;
                // A newer generation still warming takes over at its frame.
                if let Some((w, _)) = &warming {
                    live.give_way(&w.layout, w.start.borrow().is_none());
                }
                current = Some(live);
            }
            _ = cancel.cancelled() => break,
        }
    }
    for l in current.into_iter().chain(warming.map(|(w, _)| w)) {
        l.token.cancel();
    }
}

/// What the swap tells a pipeline, and what it tells the swap.
struct Gate {
    publish: watch::Receiver<u64>,
    until: watch::Receiver<i64>,
    outlive: watch::Receiver<Option<Outlive>>,
    newer_from: Arc<AtomicI64>,
    reached: Arc<AtomicI64>,
    first: Arc<AtomicI64>,
    start: watch::Receiver<Option<i64>>,
    finish: watch::Receiver<bool>,
    /// The tiles' URLs, which change as tiles restart: what each reader reads, and which tiles
    /// a warming pipeline waits for.
    urls: watch::Receiver<Vec<Option<String>>>,
    /// Sent once every tile has a frame at or after `from_frame` (with no tile to wait for, at
    /// that frame's time), or `swap_wait` passed.
    ready: Option<oneshot::Sender<()>>,
}

fn wall_of(epoch_unix_ms: u64, k: i64, fps: u32) -> f64 {
    epoch_unix_ms as f64 + k as f64 * 1000.0 / fps as f64
}

/// What a pipeline does with the encoder's output: the header before the first keyframe,
/// every frame to the viewers, and each slot's timings. It holds the output until the pipeline
/// may publish.
struct Emitter {
    shared: Arc<Shared>,
    /// The turn it publishes with, 0 until it has one.
    turn: watch::Receiver<u64>,
    /// The output held, each with when it left the encoder: from a keyframe on, at most
    /// `queue_slots` slots.
    queue: VecDeque<(codec::Encoded, Instant)>,
    queue_slots: i64,
    /// Slots dropped past the bound, until the keyframe the output starts again at.
    dropped: Option<usize>,
    g: compose::Geometry,
    fps: u32,
    epoch_unix_ms: u64,
    codec_name: &'static str,
    tile_ids: Vec<String>,
    header_sent: bool,
    frame_no: u32,
    /// Per output slot, what the stats need once the encoder returns it.
    pending: HashMap<i64, Pending>,
}

impl Emitter {
    fn emit(&mut self, e: codec::Encoded) {
        self.queue.push_back((e, Instant::now()));
        self.flush();
    }

    /// Send what is held, or while the pipeline may not publish, keep it within its bound.
    fn flush(&mut self) {
        let turn = *self.turn.borrow();
        if turn != 0 {
            // Before the first keyframe nothing can be sent.
            if !self.header_sent {
                self.drop_to_keyframe();
            }
            self.report_dropped();
            while let Some((e, encoded)) = self.queue.pop_front() {
                self.send(turn, e, encoded);
            }
            return;
        }
        // A viewer can start at a keyframe only, so past the bound the queue starts again at
        // its next one, or with none, at the next the encoder makes.
        self.drop_to_keyframe();
        while let (Some((a, _)), Some((b, _))) = (self.queue.front(), self.queue.back()) {
            if slot(b.t, self.fps) - slot(a.t, self.fps) < self.queue_slots {
                break;
            }
            self.dropped.get_or_insert(0);
            self.drop_first();
            self.drop_to_keyframe();
        }
        self.report_dropped();
    }

    /// Log the slots dropped past the bound, once the queue starts at a keyframe again.
    fn report_dropped(&mut self) {
        if self.queue.front().is_some_and(|(e, _)| e.key) {
            if let Some(slots) = self.dropped.take() {
                tracing::warn!(
                    slots,
                    "the composite waited too long to publish: dropped its first slots, up to a keyframe"
                );
            }
        }
    }

    fn drop_to_keyframe(&mut self) {
        while self.queue.front().is_some_and(|(e, _)| !e.key) {
            self.drop_first();
        }
    }

    fn drop_first(&mut self) {
        if let Some((e, _)) = self.queue.pop_front() {
            self.pending.remove(&slot(e.t, self.fps));
            if let Some(n) = &mut self.dropped {
                *n += 1;
            }
        }
    }

    fn send(&mut self, turn: u64, e: codec::Encoded, encoded: Instant) {
        let g = self.g;
        let k = slot(e.t, self.fps);
        let pending = self.pending.remove(&k);
        if !self.header_sent && e.key {
            let h = serde_json::json!({
                "codec": frame::codec_string(&e.au).unwrap_or_else(|| self.codec_name.to_string()),
                "width": g.width, "height": g.height,
                "full_width": g.full_width, "full_height": g.full_height,
                "x0": g.x, "y0": g.y, "fps": self.fps,
                "crop": {"left": 0, "top": 0, "right": 0, "bottom": 0},
                "aggregate": true, "tiles": self.tile_ids,
            });
            self.shared.publish(turn, Out::Header(h.to_string()));
            self.header_sent = true;
        }
        if !self.header_sent {
            return;
        }
        let mut bytes = Frame {
            key: e.key,
            width: g.width as u16,
            height: g.height as u16,
            t: e.t,
            number: self.frame_no,
            au: e.au,
        }
        .encode();
        self.frame_no = self.frame_no.wrapping_add(1);
        let size = bytes.len();
        if pending.as_ref().is_some_and(|p| p.black > 0 || p.stale) {
            bytes[5] |= frame::FLAG_HOLED;
        }
        let sent = self.shared.publish(turn, Out::Frame { key: e.key, bytes });
        if let Some(p) = pending.filter(|_| sent) {
            let ms = |a: Instant| encoded.duration_since(a).as_secs_f64() * 1000.0;
            self.shared.record(FrameTiming {
                t: e.t,
                after_last_tile_ms: ms(p.last_arrival),
                after_first_tile_ms: ms(p.first_arrival),
                decode_ms: p.decode_ms,
                wait_ms: p.wait_ms,
                encode_ms: ms(p.composed),
                tile_lateness_ms: p.tile_late,
                out_lateness_ms: now_ms() as f64 - wall_of(self.epoch_unix_ms, k, self.fps),
                tiles_exact: p.exact,
                tiles_held: p.held,
                tiles_black: p.black,
                bytes: size,
            });
        }
        self.pending.retain(|pk, _| *pk > k);
    }
}

async fn pipeline(
    shared: Arc<Shared>,
    codec: Arc<dyn Codec>,
    opts: Options,
    layout: Layout,
    gate: Gate,
    cancel: CancellationToken,
) -> Result<()> {
    let g = geometry(layout.region, layout.image_aspect, opts.image_height);
    let params = opts.encode.clone();
    let (width, height, fps) = (g.width, g.height, opts.fps);
    let encoder = {
        let codec = codec.clone();
        move || {
            codec
                .encoder(width, height, fps, &params)
                .context("starting the encoder")
        }
    };
    let (ev_tx, ev_rx) = mpsc::channel::<TileEvent>(256);
    for (i, t) in layout.tiles.iter().enumerate() {
        let mut query = format!("h={}", tile_height(t.rect, g.full_height));
        if !opts.tile_query.is_empty() {
            query.push('&');
            query.push_str(&opts.tile_query);
        }
        tokio::spawn(tile::follow(
            i,
            gate.urls.clone(),
            query,
            layout.admit_keys.clone(),
            codec.clone(),
            opts.fps,
            g.full_height,
            ev_tx.clone(),
            cancel.clone(),
        ));
    }
    drop(ev_tx);
    let now = || now_ms() as f64;
    composite(
        shared,
        (codec.name(), encoder),
        opts,
        layout,
        gate,
        cancel,
        ev_rx,
        now,
    )
    .await
}

/// The compositor: tile frames in, encoded frames of the region out, through the encoder that
/// `start_encoder` starts (its codec's name with it). `now` is the wall clock, unix ms (tests run it on tokio's paused
/// clock).
#[allow(clippy::too_many_arguments)]
async fn composite(
    shared: Arc<Shared>,
    (codec_name, start_encoder): (&'static str, impl FnOnce() -> Result<codec::EncoderIo>),
    opts: Options,
    layout: Layout,
    mut gate: Gate,
    cancel: CancellationToken,
    mut ev_rx: mpsc::Receiver<TileEvent>,
    now: impl Fn() -> f64,
) -> Result<()> {
    // Its layout came in time for the old composite to stop at `from_frame`: read before the
    // encoder starts, which takes a while.
    let from = wall_of(layout.epoch_unix_ms, layout.from_frame, opts.fps);
    let in_time = now() <= from;
    let (enc_tx, mut enc_rx) = start_encoder()?;
    let g = geometry(layout.region, layout.image_aspect, opts.image_height);
    let n = layout.tiles.len();
    let tile_ids: Vec<String> = layout.tiles.iter().map(|t| t.id.clone()).collect();
    let mut out = Emitter {
        shared: shared.clone(),
        turn: gate.publish.clone(),
        queue: VecDeque::new(),
        queue_slots: opts.queue_slots(),
        dropped: None,
        g,
        fps: opts.fps,
        epoch_unix_ms: layout.epoch_unix_ms,
        codec_name,
        tile_ids: tile_ids.clone(),
        header_sent: false,
        frame_no: 0,
        pending: HashMap::new(),
    };

    let mut tiles = Tiles {
        ids: &tile_ids,
        from_frame: layout.from_frame,
        frames: (0..n).map(|_| BTreeMap::new()).collect(),
        live: vec![false; n],
        came: vec![false; n],
        behind: vec![false; n],
    };
    let mut next: Option<i64> = None;
    // Until this slot the compositor does not skip ahead (the backlog of a takeover).
    let mut catch_up_until = i64::MIN;
    // The last picture sent, kept while a re-tile's old composite outlives its layout, and
    // which places show a tile's picture in it.
    let mut before: Option<Picture> = None;
    let mut shown = vec![false; n];
    // The generation's frame the old composite last waited at, and since when.
    let mut waited_at: Option<(i64, f64)> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(5));
    // A warming pipeline gives up waiting for a silent tile at this wall time.
    let swap_by = now().max(from) + opts.swap_wait.as_secs_f64() * 1000.0;
    // Once every reader has ended the channel is closed, and a closed one is always ready:
    // stop polling it, and let the timers pace the black region.
    let mut events_open = true;
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            ev = ev_rx.recv(), if events_open => match ev {
                Some(ev) => tiles.take(ev, now()),
                None => events_open = false,
            },
            e = enc_rx.recv() => {
                let Some(e) = e else { anyhow::bail!("the encoder stopped") };
                out.emit(e);
            }
            _ = tick.tick() => {}
        }
        out.flush();
        let turn = *gate.publish.borrow();
        let publishing = turn != 0;
        if !publishing && gate.ready.is_some() {
            // Warming: keep each tile's frames from the generation's frame on (a bounded
            // number, so a slow tile does not make the others skip ahead). Once every tile has
            // one, tell the swap and compose; the emitter holds the output until the swap.
            for f in tiles.frames.iter_mut() {
                if let Some(&newest) = f.keys().next_back() {
                    *f = f.split_off(&(newest - opts.warm_frames() as i64 + 1));
                }
            }
            // A tile that has lost its URL since the layout came is not waited for.
            let streams: Vec<bool> = gate.urls.borrow().iter().map(Option::is_some).collect();
            let all = match streams.contains(&true) {
                false => now() >= from,
                true => (0..n).all(|i| !streams[i] || !tiles.frames[i].is_empty()),
            };
            if !all && now() < swap_by {
                continue;
            }
            // The first slot every tile still holds; with no frame at all, the slot under way.
            let held = tiles.frames.iter().filter_map(|f| f.keys().next().copied());
            let first = held.max().unwrap_or_else(|| {
                let ms = now() - layout.epoch_unix_ms as f64;
                (ms * opts.fps as f64 / 1000.0).floor() as i64
            });
            gate.first.store(first.max(layout.from_frame), SeqCst);
            if let Some(r) = gate.ready.take() {
                let _ = r.send(());
            }
        }
        if next.is_none() {
            match *gate.start.borrow() {
                None => continue,
                Some(OWN_FIRST) => {}
                Some(k) => {
                    next = Some(k);
                    catch_up_until = k + WARM_FRAMES as i64;
                }
            }
        }
        if next.is_none() {
            // Taking over: from the first slot every tile still holds, composing what was
            // kept while warming without skipping ahead over it.
            next = tiles
                .frames
                .iter()
                .filter_map(|f| f.keys().next().copied())
                .max()
                .map(|k| k.max(layout.from_frame));
            if let Some(k) = next {
                catch_up_until = k + WARM_FRAMES as i64;
            }
        }
        // With no tile streaming, keep the region going in black on the slot clock, from the
        // slot under way; at a swap from the generation's frame, though this loop runs a little
        // after its time, for the old composite stops before it.
        if next.is_none() && !tiles.live.iter().any(|l| *l) {
            let now = now();
            let at_swap = !publishing && in_time && now <= from + opts.late.as_secs_f64() * 1000.0;
            let ms = now - layout.epoch_unix_ms as f64;
            next = Some(match at_swap {
                true => layout.from_frame,
                false => (ms * opts.fps as f64 / 1000.0).floor() as i64,
            });
        }
        // Compose every slot that is complete or overdue: told to finish, each whose time has
        // come is.
        let finish = *gate.finish.borrow();
        // A composite told its first slot has waited `swap_wait` for each tile's first frame.
        let told = *gate.start.borrow() != Some(OWN_FIRST);
        while let Some(k) = next {
            if k >= *gate.until.borrow() {
                break;
            }
            let mut waits = (0..n).filter(|&i| tiles.live[i] && (tiles.came[i] || !told));
            let any = waits.clone().next().is_some();
            let complete = waits.all(|i| {
                let newest = tiles.frames[i].keys().next_back();
                newest.is_some_and(|m| *m >= k)
            });
            // With no tile to wait for, the slot's own time paces it. In a composite that took
            // over in time that is all: another wait here stops the broadcast.
            let late = match finish || (told && !any) {
                true => Duration::ZERO,
                false => opts.late,
            };
            let due = wall_of(layout.epoch_unix_ms, k, opts.fps) + late.as_secs_f64() * 1000.0;
            if !(any && complete) && now() < due {
                break;
            }
            // At a new generation's frame the new composite is about to be ready, unless one of
            // its tiles is late: wait for it as many slots as a late tile is held, and not once
            // the slot is overdue, or the wait would add to the lateness and slots be skipped.
            let outlive = *gate.outlive.borrow();
            if let Some(o) = outlive.filter(|o| k >= o.swap_at && !finish) {
                let since = match waited_at {
                    Some((at, since)) if at == o.swap_at => since,
                    _ => now(),
                };
                waited_at = Some((o.swap_at, since));
                let hold = opts.hold_slots as f64 * 1000.0 / opts.fps as f64;
                if now() < due.min(since + hold) {
                    break;
                }
            }
            {
                let until = gate.until.borrow();
                if k >= *until {
                    break;
                }
                gate.reached.store(k + 1, SeqCst);
            }
            // An overdue slot is drawn from every frame that has come: after a wait for the
            // encoder, the frames that came meanwhile are in the queue.
            while let Ok(ev) = ev_rx.try_recv() {
                tiles.take(ev, now());
            }
            let kept = before
                .take()
                .filter(|_| outlive.is_some_and(|o| k >= o.from));
            let over = kept.is_some();
            let mut canvas = kept.unwrap_or_else(|| Picture::filled(g.width, g.height, BLACK));
            let (mut exact, mut held, mut black) = (0, 0, 0);
            // An old composite that goes on keeps rectangles and pictures of its own layout.
            let mut stale = k >= gate.newer_from.load(SeqCst);
            let mut first: Option<Instant> = None;
            let mut last: Option<Instant> = None;
            let mut last_decoded: Option<Instant> = None;
            let mut decode_ms: f64 = 0.0;
            let mut late = f64::MIN;
            let at = now();
            let mut picks: Vec<(usize, Option<(&i64, &Held)>)> =
                (0..n).map(|i| (i, tiles.pick(i, k, &opts, at))).collect();
            let behind: Vec<(usize, f64)> = picks
                .iter()
                .filter_map(|(i, pick)| pick.map(|(fk, h)| (*i, *fk, h.arrived_unix_ms)))
                .filter(|(i, fk, _)| k - fk > opts.hold_slots && !tiles.behind[*i])
                .map(|(i, fk, ms)| (i, ms - wall_of(layout.epoch_unix_ms, fk, opts.fps)))
                .collect();
            if over {
                // Its tiles have moved to the new rectangles, over each other's old ones: the
                // newest frame is drawn last.
                picks.sort_by_key(|(_, pick)| pick.map(|(fk, _)| *fk));
            }
            for (tile, pick) in picks {
                match pick {
                    Some((fk, h)) => {
                        shown[tile] = true;
                        blit(&mut canvas, &g, &h.header, &h.pic);
                        stale |=
                            (k - *fk) as f64 / opts.fps as f64 > frame::SAME_PICTURE_SECS + 1e-6;
                        if *fk == k {
                            exact += 1;
                            first = Some(first.map_or(h.arrived, |f| f.min(h.arrived)));
                            last = Some(last.map_or(h.arrived, |l| l.max(h.arrived)));
                            last_decoded =
                                Some(last_decoded.map_or(h.decoded, |l| l.max(h.decoded)));
                            decode_ms = decode_ms
                                .max(h.decoded.duration_since(h.arrived).as_secs_f64() * 1000.0);
                            late = late.max(
                                h.arrived_unix_ms - wall_of(layout.epoch_unix_ms, k, opts.fps),
                            );
                        } else {
                            held += 1;
                        }
                    }
                    None if over && shown[tile] => held += 1,
                    None => {
                        shown[tile] = false;
                        black += 1;
                    }
                }
            }
            // Now, before the wait for the encoder: a tile that reconnects during it is another
            // stream, whose own late frames are still to be said.
            for (i, late_ms) in behind {
                tiles.behind[i] = true;
                tracing::info!(
                    tile = %tile_ids[i],
                    late_ms = late_ms as i64,
                    "a tile's frames come after their slots are drawn: drawing its newest"
                );
            }
            if outlive.is_some_and(|o| k + 1 >= o.from) {
                before = Some(canvas.clone());
            }
            let composed = Instant::now();
            out.pending.insert(
                k,
                Pending {
                    first_arrival: first.unwrap_or(composed),
                    last_arrival: last.unwrap_or(composed),
                    decode_ms,
                    wait_ms: last_decoded
                        .map_or(0.0, |d| composed.duration_since(d).as_secs_f64() * 1000.0),
                    composed,
                    tile_late: if late == f64::MIN { 0.0 } else { late },
                    exact,
                    held,
                    black,
                    stale,
                },
            );
            let t = k as f64 / opts.fps as f64;
            // Keep taking the encoder's output while waiting for room in its input: a
            // backlog of overdue slots would otherwise fill both and wait on itself. Keep
            // taking the tiles' frames too, or their readers stop with the encoder and the
            // slots after the wait are drawn without them. A long wait keeps only the newest
            // the compositor can still draw: past `skip_ahead` it skips to those, once it has
            // drawn the slots of the catch-up, which are kept too.
            let asked = Instant::now();
            let encoder_full = enc_tx.capacity() == 0;
            let room = loop {
                tokio::select! {
                    room = enc_tx.reserve() => break room,
                    e = enc_rx.recv() => {
                        let Some(e) = e else { anyhow::bail!("the encoder stopped") };
                        out.emit(e);
                    }
                    ev = ev_rx.recv(), if events_open => match ev {
                        Some(ev) => {
                            tiles.take(ev, now());
                            let slots = opts.skip_ahead() + 1 + opts.hold_slots;
                            tiles.keep_newest(slots, catch_up_until);
                        }
                        None => events_open = false,
                    },
                    _ = cancel.cancelled() => return Ok(()),
                }
            };
            let Ok(room) = room else {
                anyhow::bail!("the encoder stopped")
            };
            let waited = asked.elapsed();
            let slots = (waited.as_secs_f64() * opts.fps as f64) as i64;
            if slots > opts.hold_slots {
                tracing::warn!(
                    slot = k,
                    waited_ms = waited.as_millis() as u64,
                    slots,
                    "the encoder took no picture for a while"
                );
            }
            room.send((t, canvas));
            tiles.drop_before(k - opts.hold_slots);
            // Skip ahead rather than fall further behind the newest tile frames.
            let newest = tiles
                .frames
                .iter()
                .filter_map(|f| f.keys().next_back().copied())
                .max();
            // The slots that wait for this compositor alone: every tile has their frames.
            let ready = (0..n)
                .filter(|&i| tiles.live[i] && (tiles.came[i] || !told))
                .map(|i| tiles.frames[i].keys().next_back().map_or(0, |m| m - k))
                .min()
                .unwrap_or(0);
            let to = match k >= catch_up_until {
                true => opts.next_slot(k, newest, ready, encoder_full, outlive.map(|o| o.from)),
                false => k + 1,
            };
            if to - (k + 1) > opts.skip_ahead() - opts.hold_slots {
                tracing::warn!(
                    slot = k,
                    slots = to - k - 1,
                    "the composite fell too far behind its tiles: dropped slots"
                );
            }
            next = Some(to);
        }
        let done = next.is_none_or(|k| k >= *gate.until.borrow());
        if finish && done && out.pending.is_empty() {
            return Ok(());
        }
        let stats: Vec<serde_json::Value> = (0..n)
            .map(|i| serde_json::json!({"id": tile_ids[i], "streaming": tiles.live[i], "newest": tiles.frames[i].keys().next_back()}))
            .collect();
        if publishing {
            shared.set_tiles(turn, stats);
        }
        shared.stats.lock().unwrap().rounds += 1;
    }
}

/// Between two of the broadcast's log lines on its tiles.
const REPORT_EVERY: Duration = Duration::from_secs(60);

/// What [`report`] logs, out of [`Shared::stats_json`].
#[derive(Debug, PartialEq)]
struct Report {
    frames: u64,
    held_pct: f64,
    black_pct: f64,
    tile_lateness_ms: serde_json::Value,
    decode_ms: serde_json::Value,
    encode_ms: serde_json::Value,
}

impl Report {
    /// `None` when the stats lack a key it reads.
    fn of(stats: &serde_json::Value) -> Option<Report> {
        let n = |k: &str| stats.get(k)?.as_u64();
        let (exact, held, black) = (n("tiles_exact")?, n("tiles_held")?, n("tiles_black")?);
        let places = (exact + held + black).max(1) as f64;
        let pct = |n: u64| (n as f64 / places * 1000.0).round() / 10.0;
        Some(Report {
            frames: n("window_frames")?,
            held_pct: pct(held),
            black_pct: pct(black),
            tile_lateness_ms: stats.get("tile_lateness_ms")?.clone(),
            decode_ms: stats.get("decode_ms")?.clone(),
            encode_ms: stats.get("encode_ms")?.clone(),
        })
    }
}

/// Log what the last 10 s of composed frames held, every [`REPORT_EVERY`]. The broadcast's
/// `/stats` answers on loopback only, inside the coordinator's task, so its log is where late
/// tiles show.
async fn report(shared: Arc<Shared>) {
    loop {
        tokio::time::sleep(REPORT_EVERY).await;
        let Some(r) = Report::of(&shared.stats_json()) else {
            continue;
        };
        tracing::info!(
            frames = r.frames,
            held_pct = r.held_pct,
            black_pct = r.black_pct,
            tile_lateness_ms = %r.tile_lateness_ms,
            decode_ms = %r.decode_ms,
            encode_ms = %r.encode_ms,
            "broadcast tiles, last 10 s"
        );
    }
}

/// The environment variable a supervised aggregator reads its layout token from.
pub const LAYOUT_TOKEN_ENV: &str = "FCVM_FLEET_AGGREGATE_TOKEN";

/// Whether a `POST /layout` may change the layout. With a token configured (a supervised
/// aggregator: the agent's or the coordinator's child) the request must carry it as a bearer
/// token; without one only a client on this host may post.
fn layout_allowed(
    token: Option<&str>,
    authorization: Option<&str>,
    peer: Option<std::net::SocketAddr>,
) -> bool {
    match token {
        Some(t) => crate::fleet::plain::bearer_is(authorization, t),
        None => peer.is_some_and(|p| p.ip().to_canonical().is_loopback()),
    }
}

async fn layout_route(
    State(app): State<Arc<Shared>>,
    req: axum::extract::Request,
) -> axum::response::Response {
    let peer = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|c| c.0);
    let authorization = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    if !layout_allowed(
        app.layout_token.get().map(String::as_str),
        authorization,
        peer,
    ) {
        tracing::warn!(?peer, "a layout was refused");
        return (
            axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": "a layout needs the aggregator's token"})),
        )
            .into_response();
    }
    let body = match axum::body::to_bytes(req.into_body(), 1 << 20).await {
        Ok(b) => b,
        Err(e) => {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": e.to_string()})),
            )
                .into_response()
        }
    };
    let l: Layout = match serde_json::from_slice(&body) {
        Ok(l) => l,
        Err(e) => {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": e.to_string()})),
            )
                .into_response()
        }
    };
    tracing::info!(tiles = l.tiles.len(), region = ?l.region, "layout");
    app.set_layout(l);
    Json(serde_json::json!({"ok": true})).into_response()
}

async fn frames_route(ws: WebSocketUpgrade, State(app): State<Arc<Shared>>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| viewer(socket, app, CancellationToken::new()))
}

/// The public listener's `/frames`: only a client whose first message carries a direct token
/// made with one of the layout's admission keys (`{"admit": "<token>"}`, within [`ADMIT_WAIT`])
/// gets the stream; anything else is closed with 1008. A token in the URL
/// would land in proxy and access logs, so the URL carries none.
async fn admitted_frames_route(
    ws: WebSocketUpgrade,
    State(app): State<Arc<Shared>>,
) -> axum::response::Response {
    // Without a layout, or a key in it, there is nobody it can admit.
    let keys: Vec<AdmitKey> = app
        .layout
        .borrow()
        .iter()
        .flat_map(|l| &l.admit_keys)
        .filter_map(|h| AdmitKey::from_hex(h))
        .collect();
    if keys.is_empty() {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "no admission keys yet",
        )
            .into_response();
    }
    // Nothing a viewer sends is larger than a height request, so an unadmitted client cannot
    // make it buffer more than this.
    ws.max_message_size(MAX_VIEWER_MESSAGE)
        .on_upgrade(move |mut socket| async move {
            let first = tokio::time::timeout(ADMIT_WAIT, socket.recv()).await;
            let token = match first {
                Ok(Some(Ok(Message::Text(t)))) => admit_message(&t),
                _ => None,
            };
            let named = token
                .as_deref()
                .filter(|t| direct_token_valid(&keys, t, now_ms() / 1000))
                .and_then(direct_token_viewer);
            let Some(named) = named else {
                let _ = socket.send(close(1008, "a direct token is required")).await;
                return;
            };
            // One stream per viewer, STREAMS_PER_TILE in all (fleet/PROTOCOL.md, "Stream limits").
            // A replaced stream ends within REPLACED_CLOSE_WAIT; past twice that, give up.
            let place = loop {
                match app.open_stream(named) {
                    Opened::Place(p) => break p,
                    Opened::Replacing(gone) => {
                        if tokio::time::timeout(2 * REPLACED_CLOSE_WAIT, gone.cancelled())
                            .await
                            .is_err()
                        {
                            let _ = socket
                                .send(close(1013, "the older stream of this viewer did not end"))
                                .await;
                            return;
                        }
                    }
                    Opened::Full => {
                        let _ = socket
                            .send(close(1013, "this aggregator serves no more streams"))
                            .await;
                        return;
                    }
                }
            };
            viewer(socket, app, place.stop.clone()).await;
            drop(place);
        })
        .into_response()
}

fn close(code: u16, reason: &'static str) -> Message {
    Message::Close(Some(axum::extract::ws::CloseFrame {
        code,
        reason: reason.into(),
    }))
}

/// How long a stream that needs a direct token waits for the client's first message.
pub const ADMIT_WAIT: Duration = Duration::from_secs(5);

/// How long a replaced stream's close may take to send before its socket is dropped unsent: a
/// client that stopped reading would otherwise hold the send, and the stream its place, for
/// as long as it likes.
pub const REPLACED_CLOSE_WAIT: Duration = Duration::from_millis(500);

/// The largest message the public listener takes from a viewer.
pub const MAX_VIEWER_MESSAGE: usize = 4096;

/// The first message that admits a client to a stream: `{"admit": "<token>"}`.
pub fn admit_first_message(token: &str) -> String {
    serde_json::json!({ "admit": token }).to_string()
}

/// The direct token in a client's first message, if it is one.
pub fn admit_message(text: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()?
        .get("admit")?
        .as_str()
        .map(str::to_string)
}

/// A direct token for one of this aggregator's tile subscriptions, made with the newest key.
/// `viewer` is the subscription's own (`aggregator-<id>`, [`subscriber_name`]): a renderer serves
/// one stream per viewer, and q=hi only to a viewer named so (fleet/PROTOCOL.md, "Stream
/// limits").
pub(crate) fn own_token(keys_hex: &[String], viewer: &str) -> Option<String> {
    use crate::fleet::coord::admission::DIRECT_TOKEN_SECS;
    let key = AdmitKey::from_hex(keys_hex.first()?)?;
    Some(key.direct_token(viewer, now_ms() / 1000 + DIRECT_TOKEN_SECS))
}

/// A tile subscription's viewer name, unique to it: two aggregators reading one tile, or one
/// aggregator's old and new layouts while a re-tile takes over, must not replace each other's
/// streams.
pub fn subscriber_name() -> String {
    format!("aggregator-{}", uuid::Uuid::new_v4().simple())
}

/// Feeds a viewer until it goes, or until `stop` (a newer stream of the same viewer waits for
/// its place), which closes it with 1008, or drops it unclosed after [`REPLACED_CLOSE_WAIT`].
async fn viewer(socket: WebSocket, app: Arc<Shared>, stop: CancellationToken) {
    let (mut sink, mut stream) = socket.split();
    // Read and ignore what the viewer sends (a height request), so pings get answered. When
    // the viewer goes the stream ends with it, frames or none: a stream that waited for a
    // frame to fail on would keep its place under the cap while nothing is published.
    let reader = async move { while let Some(Ok(_)) = stream.next().await {} };
    tokio::select! {
        _ = feed(&mut sink, &app) => {}
        _ = reader => {}
        _ = stop.cancelled() => {
            // Best effort: a client that stopped reading would hold this send (and the place
            // the newer stream waits for) for as long as it likes; past the bound the socket is
            // dropped unsent.
            let _ = tokio::time::timeout(
                REPLACED_CLOSE_WAIT,
                sink.send(close(1008, "a newer stream holds this viewer's token")),
            )
            .await;
        }
    }
}

/// Send a viewer the header and the frames since the last keyframe, then what follows. A
/// viewer that falls behind the broadcast starts again from the newest keyframe the same
/// way, with the header again if it changed meanwhile.
async fn feed<S>(mut sink: S, app: &Shared)
where
    S: futures_util::Sink<Message> + Unpin,
{
    let send = |m: &Out| match m {
        Out::Header(h) => Message::Text(h.clone().into()),
        Out::Frame { bytes, .. } => Message::Binary(bytes.clone().into()),
    };
    let (mut header, mut gop, mut rx) = app.join();
    let mut sent_header: Option<String> = None;
    loop {
        // From the snapshot: the header (unless this viewer has it), then the GOP.
        let mut want_key = true;
        if let Some(h) = header.take() {
            if sent_header.as_ref() != Some(&h) {
                if sink.send(Message::Text(h.clone().into())).await.is_err() {
                    return;
                }
                sent_header = Some(h);
            }
            for m in &gop {
                if sink.send(send(m)).await.is_err() {
                    return;
                }
                want_key = false;
            }
        }
        loop {
            match rx.recv().await {
                Ok(m) => {
                    match &*m {
                        Out::Frame { key, .. } => {
                            if want_key && !key {
                                continue;
                            }
                            want_key = false;
                        }
                        Out::Header(h) => sent_header = Some(h.clone()),
                    }
                    if sink.send(send(&m)).await.is_err() {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => break,
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
        // It fell behind: start again from the newest keyframe.
        (header, gop, rx) = app.join();
    }
}

/// What the plain listener (`--listen`, on loopback) serves. It takes a layout and returns
/// none: a layout holds the coordinator's admission keys.
pub fn router(shared: Arc<Shared>) -> Router {
    Router::new()
        .route("/layout", post(layout_route))
        .route("/frames", get(frames_route))
        .route(
            "/stats",
            get(|State(s): State<Arc<Shared>>| async move { Json(s.stats_json()) }),
        )
        .route("/healthz", get(|| async { "ok" }))
        .with_state(shared)
}

/// What a public listener (`--tls-listen`) serves: the region stream and the health check,
/// never the layout or the stats.
pub fn public_router(shared: Arc<Shared>) -> Router {
    Router::new()
        .route("/frames", get(admitted_frames_route))
        .route("/healthz", get(|| async { "ok" }))
        .with_state(shared)
}

pub async fn cmd(args: FleetAggregateArgs) -> Result<()> {
    let codec: Arc<dyn Codec> = match args.codec {
        FleetAggregateCodec::Ffmpeg => Arc::new(codec::Ffmpeg {
            bin: args.ffmpeg.clone(),
        }),
        FleetAggregateCodec::Raw => Arc::new(codec::Raw),
    };
    let opts = Options::from_args(&args);
    let shared = Shared::new();
    if let Some(t) = std::env::var(LAYOUT_TOKEN_ENV)
        .ok()
        .filter(|t| !t.is_empty())
    {
        shared.require_layout_token(t);
    }
    if let Some(path) = &args.layout {
        let l: Layout = serde_json::from_slice(&std::fs::read(path)?)
            .with_context(|| format!("reading {}", path.display()))?;
        shared.set_layout(l);
    }
    // The public listeners are bound before the private one, so a started aggregator
    // (the private `/healthz` answers) is serving every address it was given.
    let mut public = tokio::task::JoinSet::new();
    if !args.tls_listen.is_empty() {
        let file = args
            .tls_file
            .as_deref()
            .context("--tls-listen needs --tls-file")?;
        let certs = tls::CertFile::load(file)?;
        tokio::spawn(certs.clone().watch(tls::RELOAD, "aggregator"));
        for addr in &args.tls_listen {
            let l = tls::TlsListener::bind(addr, certs.clone()).await?;
            eprintln!(
                "fleet aggregator serving /frames with TLS on {}",
                l.address()
            );
            let app = public_router(shared.clone());
            let addr = addr.clone();
            public.spawn(async move { (addr, axum::serve(l, app).await) });
        }
    }
    let cancel = CancellationToken::new();
    if let Some(var) = &args.push_url_env {
        let url = std::env::var(var)
            .ok()
            .filter(|u| !u.is_empty())
            .with_context(|| format!("--push-url-env names {var}, which is not set"))?;
        tokio::spawn(push::run(
            shared.clone(),
            args.ffmpeg.clone(),
            url,
            cancel.clone(),
        ));
        tokio::spawn(report(shared.clone()));
    }
    tokio::spawn(run(shared.clone(), codec, opts, cancel.clone()));
    let listener = crate::fleet::plain::bind(&args.listen).await?;
    eprintln!("fleet aggregator listening on {}", listener.local_addr()?);
    let result = tokio::select! {
        r = axum::serve(
            listener,
            router(shared).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        ) => r.map_err(anyhow::Error::from),
        Some(r) = public.join_next() => match r {
            Ok((addr, Ok(()))) => Err(anyhow::anyhow!("the listener on {addr} stopped")),
            Ok((addr, Err(e))) => Err(anyhow::Error::from(e).context(format!("serving on {addr}"))),
            Err(e) => Err(anyhow::Error::from(e)),
        },
    };
    cancel.cancel();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The options of `fcvm fleet aggregate <argv>`, for a small image.
    fn parsed(argv: &[&str]) -> Options {
        use clap::Parser;
        let base = ["fcvm", "fleet", "aggregate", "--listen", "127.0.0.1:1"];
        let cli = crate::cli::Cli::try_parse_from(base.iter().chain(argv)).unwrap();
        let crate::cli::Commands::Fleet(f) = cli.cmd else {
            panic!("not a fleet command")
        };
        let crate::cli::FleetCommand::Aggregate(a) = f.cmd else {
            panic!("not the aggregator")
        };
        Options {
            image_height: 36,
            ..Options::from_args(&a)
        }
    }

    /// One composed frame: its slot, the slot each of the two tiles was drawn at (`None`:
    /// black), and how long after the slot's time it came out, ms.
    type Composed = (i64, [Option<i64>; 2], f64);

    const EPOCH: u64 = 1_000_000;

    /// The scene's wall clock on tokio's paused clock, from now on.
    fn paused_clock() -> impl Fn() -> f64 + Copy + Send + Sync + 'static {
        let began = tokio::time::Instant::now();
        move || EPOCH as f64 + began.elapsed().as_secs_f64() * 1000.0
    }

    /// Wait on the paused clock until `ms` after slot `k`'s time.
    async fn until_slot(now: impl Fn() -> f64, k: i64, ms: f64) {
        let wait = (wall_of(EPOCH, k, 30) + ms - now()).max(0.0);
        tokio::time::sleep(Duration::from_secs_f64(wait / 1000.0)).await;
    }

    /// Two tiles, each the half of the region; `streams` says which stream.
    fn halves(generation: u64, from_frame: i64, streams: [bool; 2]) -> Layout {
        let mut layout = black(generation, EPOCH, from_frame);
        layout.tiles = (0..2)
            .map(|i| TileSpec {
                id: format!("t{i}"),
                rect: Rect {
                    x: i as f64 / 2.0,
                    y: 0.0,
                    w: 0.5,
                    h: 1.0,
                },
                url: streams[i].then(|| "ws://unused".into()),
            })
            .collect();
        layout
    }

    /// What [`tile_events`] has sent: its pictures, and the most events that waited for the
    /// compositor at once.
    #[derive(Default)]
    struct Fed {
        pictures: Mutex<Vec<std::sync::Weak<Picture>>>,
        waiting: std::sync::atomic::AtomicUsize,
    }

    /// The events of the two tiles of [`halves`]: frame `k` of tile `i` reaches the compositor
    /// `tiles[i].0` ms after its slot's time, and the tile sends nothing from slot `tiles[i].1`
    /// on (`None`: a place that streams nothing).
    fn tile_events(
        now: impl Fn() -> f64 + Copy + Send + Sync + 'static,
        tiles: [Option<(f64, i64)>; 2],
    ) -> (mpsc::Receiver<TileEvent>, Arc<Fed>) {
        let fed = Arc::new(Fed::default());
        let (ev_tx, ev_rx) = mpsc::channel(256);
        for (tile, spec) in tiles.into_iter().enumerate() {
            let Some((lag, silent_from)) = spec else {
                continue;
            };
            let (ev, fed) = (ev_tx.clone(), fed.clone());
            let header = Header {
                codec: "raw".into(),
                width: 32,
                height: 36,
                full_width: 64,
                full_height: 36,
                x0: 32 * tile as u32,
                y0: 0,
                fps: 30,
                crop: Default::default(),
            };
            tokio::spawn(async move {
                let up = TileEvent::Up {
                    tile,
                    header: header.clone(),
                };
                ev.send(up).await.ok().unwrap();
                let header = Arc::new(header);
                for k in 0.. {
                    if k >= silent_from {
                        // Connected and silent.
                        std::future::pending::<()>().await;
                    }
                    until_slot(now, k, lag).await;
                    let pic = Arc::new(Picture::filled(32, 36, [20 + (k % 200) as u8, 60, 60]));
                    fed.pictures.lock().unwrap().push(Arc::downgrade(&pic));
                    let frame = TileEvent::Frame {
                        tile,
                        k,
                        pic,
                        header: header.clone(),
                        arrived: Instant::now(),
                        arrived_unix_ms: now(),
                    };
                    if ev.send(frame).await.is_err() {
                        return;
                    }
                    let waiting = ev.max_capacity() - ev.capacity();
                    fed.waiting.fetch_max(waiting, SeqCst);
                }
            });
        }
        (ev_rx, fed)
    }

    /// The raw encoder, which takes `delay(k)` for the picture of slot `k`, and takes pictures
    /// as `cap` have room.
    fn encoder(cap: usize, delay: impl Fn(i64) -> Duration + Send + 'static) -> codec::EncoderIo {
        let (raw_tx, raw_rx) =
            codec::Codec::encoder(&codec::Raw, 64, 36, 30, &EncodeParams::default()).unwrap();
        let (tx, mut rx) = mpsc::channel::<(f64, Picture)>(cap);
        tokio::spawn(async move {
            while let Some((t, pic)) = rx.recv().await {
                tokio::time::sleep(delay(slot(t, 30))).await;
                if raw_tx.send((t, pic)).await.is_err() {
                    return;
                }
            }
        });
        (tx, raw_rx)
    }

    /// Run the compositor on `layout`, its tiles and its encoder: its controls, and what says it
    /// is ready.
    fn compose(
        shared: &Arc<Shared>,
        opts: &Options,
        layout: Layout,
        turn: u64,
        encoder: codec::EncoderIo,
        events: mpsc::Receiver<TileEvent>,
        now: impl Fn() -> f64 + Send + Sync + 'static,
    ) -> (Live, oneshot::Receiver<()>) {
        let start = move || Ok(encoder);
        compose_starting(shared, opts, layout, turn, start, events, now)
    }

    /// [`compose`], with an encoder still to be started.
    fn compose_starting(
        shared: &Arc<Shared>,
        opts: &Options,
        layout: Layout,
        turn: u64,
        start_encoder: impl FnOnce() -> Result<codec::EncoderIo> + Send + 'static,
        events: mpsc::Receiver<TileEvent>,
        now: impl Fn() -> f64 + Send + Sync + 'static,
    ) -> (Live, oneshot::Receiver<()>) {
        let (live, gate, ready, exit) = controls(layout.clone(), turn);
        let (shared, opts, token) = (shared.clone(), opts.clone(), live.token.clone());
        tokio::spawn(async move {
            composite(
                shared,
                ("raw", start_encoder),
                opts,
                layout,
                gate,
                token,
                events,
                now,
            )
            .await
            .unwrap();
            let _ = exit.send(());
        });
        (live, ready)
    }

    /// The next message, which a pipeline that has stopped never sends.
    async fn next_out(out: &mut broadcast::Receiver<Arc<Out>>) -> Arc<Out> {
        tokio::time::timeout(Duration::from_secs(120), out.recv())
            .await
            .expect("a message of the composite")
            .unwrap()
    }

    /// A composed frame's slot, and the slot each half was drawn at.
    fn drawn(bytes: &[u8]) -> (i64, [Option<i64>; 2]) {
        let f = Frame::parse(bytes).unwrap();
        let k = slot(f.t, 30);
        let pic = Picture {
            width: 64,
            height: 36,
            data: f.au,
        };
        let at = [8, 40].map(|x| match pic.get(x, 18) {
            BLACK => None,
            [y, ..] => Some(y as i64 - 20),
        });
        (k, at)
    }

    /// Compose two tiles, each `lag` ms late, the second silent from slot `silent_from` on.
    /// Returns the frames of 120 slots from the first with both tiles, and the most pictures
    /// alive at once.
    async fn compose_two(opts: Options, lag: [f64; 2], silent_from: i64) -> (Vec<Composed>, usize) {
        const SLOTS: usize = 120;
        let now = paused_clock();
        let (events, fed) =
            tile_events(now, [Some((lag[0], i64::MAX)), Some((lag[1], silent_from))]);
        let shared = Shared::new();
        let mut out = shared.out.subscribe();
        let layout = halves(1, 0, [true; 2]);
        let enc = encoder(64, |_| Duration::ZERO);
        let (live, _ready) = compose(&shared, &opts, layout, shared.turn(), enc, events, now);
        let (mut frames, mut most) = (Vec::new(), 0);
        while frames.len() < SLOTS {
            let m = next_out(&mut out).await;
            let Out::Frame { bytes, .. } = &*m else {
                continue;
            };
            let (k, at) = drawn(bytes);
            most = most.max({
                let mut p = fed.pictures.lock().unwrap();
                p.retain(|w| w.strong_count() > 0);
                p.len()
            });
            if frames.is_empty() && at.contains(&None) && k < 30 {
                continue; // the second tile's first frame is still to come
            }
            frames.push((k, at, now() - wall_of(EPOCH, k, 30)));
        }
        live.token.cancel();
        live.exited.await.unwrap();
        (frames, most)
    }

    /// The broadcast's own arguments, on a small machine and on a large one.
    fn broadcast_options() -> [Options; 2] {
        [2, 4].map(|cpus| parsed(crate::fleet::coord::broadcast::default_args(cpus)))
    }

    /// The broadcast draws a tile that runs 300 ms behind the others at its own slot in every
    /// frame, and drops no slot, though the tile on time is by then 9 slots ahead.
    #[tokio::test(start_paused = true)]
    async fn the_broadcast_draws_a_tile_300_ms_late_at_its_own_slot() {
        for opts in broadcast_options() {
            let (frames, _) = compose_two(opts, [0.0, 300.0], i64::MAX).await;
            for (i, (k, drawn, _)) in frames.iter().enumerate() {
                assert_eq!(*k, frames[0].0 + i as i64, "a slot was dropped");
                assert_eq!(
                    *drawn,
                    [Some(*k); 2],
                    "slot {k}: a tile drawn at another slot"
                );
            }
        }
    }

    /// A tile whose frames all come after the broadcast has stopped waiting for them (a machine
    /// that has just started, its clock 900 ms slow) is drawn at its newest picture in every
    /// frame, and black within 3 slots and a frame of its last one.
    #[tokio::test(start_paused = true)]
    async fn the_broadcast_draws_a_tile_whose_frames_all_come_late_until_they_stop() {
        const BEHIND: i64 = 27;
        const SILENT_FROM: i64 = 70;
        for opts in broadcast_options() {
            // Its slots are drawn this long after their time, for the late tile is waited for.
            let wait = (opts.late.as_secs_f64() * 30.0).round() as i64;
            let last_came = SILENT_FROM - 1 + BEHIND - wait;
            let hold = opts.hold_slots;
            let (frames, most) = compose_two(opts, [0.0, 900.0], SILENT_FROM).await;
            for (i, (k, drawn, _)) in frames.iter().enumerate() {
                assert_eq!(*k, frames[0].0 + i as i64, "a slot was dropped");
                assert_eq!(drawn[0], Some(*k), "slot {k}: the tile on time");
                if (30..=last_came).contains(k) {
                    let at = drawn[1].unwrap_or_else(|| panic!("slot {k}: the late tile is black"));
                    let behind = k - at - (BEHIND - wait);
                    assert!((0..=1).contains(&behind), "slot {k}: drawn at slot {at}");
                }
                if *k > last_came + hold + 1 {
                    assert_eq!(drawn[1], None, "slot {k}: the tile has stopped");
                }
            }
            assert!(frames.last().unwrap().0 > last_came + hold + 10);
            assert!(most < 64, "{most} pictures alive at once");
        }
    }

    /// A tile that loses its URL while a new generation warms up is not waited for: the new
    /// composite is ready at its frame, on the other tile's.
    #[tokio::test(start_paused = true)]
    async fn a_warming_composite_does_not_wait_for_a_tile_that_lost_its_url() {
        const FROM: i64 = 90;
        let opts = broadcast_options()[1].clone();
        let now = paused_clock();
        let shared = Shared::new();
        let (events, _) = tile_events(now, [Some((0.0, i64::MAX)), None]);
        let enc = encoder(64, |_| Duration::ZERO);
        let layout = halves(2, FROM, [true; 2]);
        let (mut new, ready) = compose(&shared, &opts, layout, 0, enc, events, now);
        until_slot(now, FROM - 30, 0.0).await;
        assert!(new.follow(&halves(2, FROM, [true, false])));
        ready.await.unwrap();
        let late = now() - wall_of(EPOCH, FROM, 30);
        assert!(late < 100.0, "ready {late} ms after its frame");
        new.token.cancel();
    }

    /// An encoder that stops for a while, with both tiles on time: every frame sent afterwards
    /// has both tiles' own pictures, none is held or black. After a pause the wait covers no
    /// slot is dropped; after a longer one the composite skips once, to the newest frames.
    #[tokio::test(start_paused = true)]
    async fn an_encoder_that_pauses_leaves_no_tile_behind() {
        const PAUSED_AT: i64 = 60;
        for opts in broadcast_options() {
            for (pause_ms, most_skips) in [(400, 0), (1000, 1), (2000, 1)] {
                let now = paused_clock();
                let (events, fed) = tile_events(now, [Some((40.0, i64::MAX)); 2]);
                let shared = Shared::new();
                let mut out = shared.out.subscribe();
                let enc = encoder(4, move |k| {
                    Duration::from_millis(if k == PAUSED_AT { pause_ms } else { 0 })
                });
                let layout = halves(1, 0, [true; 2]);
                let (live, _ready) =
                    compose(&shared, &opts, layout, shared.turn(), enc, events, now);
                let (mut last, mut skips, mut most) = (PAUSED_AT / 2, 0, 0);
                while last < PAUSED_AT + 120 {
                    let m = next_out(&mut out).await;
                    let Out::Frame { bytes, .. } = &*m else {
                        continue;
                    };
                    let (k, at) = drawn(bytes);
                    if k <= PAUSED_AT / 2 {
                        continue;
                    }
                    assert_eq!(at, [Some(k); 2], "slot {k}, a pause of {pause_ms} ms");
                    skips += usize::from(k != last + 1);
                    last = k;
                    let mut p = fed.pictures.lock().unwrap();
                    p.retain(|w| w.strong_count() > 0);
                    most = most.max(p.len());
                }
                assert!(
                    skips <= most_skips,
                    "{skips} skips, a pause of {pause_ms} ms"
                );
                // Two tiles' frames up to `skip_ahead`, the held ones, and a few on their way.
                let bound = 2 * (opts.skip_ahead() + 1 + opts.hold_slots) as usize + 6;
                assert!(most <= bound, "{most} pictures kept, more than {bound}");
                live.token.cancel();
                live.exited.await.unwrap();
            }
        }
    }

    /// An encoder slower than the frame rate for 3 s, as when other work takes the CPU: the
    /// broadcast gives up single slots to keep up. It does not run on until it is `skip_ahead`
    /// behind and then drop 15 slots at once, which a viewer sees as a stop of 533 ms.
    #[tokio::test(start_paused = true)]
    async fn a_slow_encoder_costs_the_broadcast_single_slots_not_half_a_second() {
        const SLOW: std::ops::Range<i64> = 60..150;
        for opts in broadcast_options() {
            for encode_ms in [40, 50, 66, 100] {
                let now = paused_clock();
                let (events, _) = tile_events(now, [Some((40.0, i64::MAX)); 2]);
                let shared = Shared::new();
                let mut out = shared.out.subscribe();
                let enc = encoder(4, move |k| {
                    Duration::from_millis(if SLOW.contains(&k) { encode_ms } else { 5 })
                });
                let layout = halves(1, 0, [true; 2]);
                let (live, _ready) =
                    compose(&shared, &opts, layout, shared.turn(), enc, events, now);
                let (mut last, mut longest) = (SLOW.start / 2, 0);
                while last < 199 {
                    let m = next_out(&mut out).await;
                    let Out::Frame { bytes, .. } = &*m else {
                        continue;
                    };
                    let (k, at) = drawn(bytes);
                    if k <= SLOW.start / 2 {
                        continue;
                    }
                    assert_eq!(at, [Some(k); 2], "slot {k}, {encode_ms} ms a picture");
                    longest = longest.max(k - last);
                    last = k;
                }
                assert!(
                    longest <= 4,
                    "{longest} slots between two frames, {encode_ms} ms a picture"
                );
                live.token.cancel();
                live.exited.await.unwrap();
            }
        }
    }

    /// Whatever a composite leaves out, it draws the last slot before a re-tile's frame, and with
    /// room in the encoder it leaves out none until it is `skip_ahead` behind.
    #[test]
    fn no_slot_is_left_out_before_a_re_tile_or_while_the_encoder_has_room() {
        for opts in [Options::default(), broadcast_options()[1].clone()] {
            for behind in 0..40 {
                let next =
                    |full, re_tile| opts.next_slot(100, Some(100 + behind), behind, full, re_tile);
                if behind <= opts.skip_ahead() + 1 {
                    assert_eq!(next(false, None), 101, "{behind} slots behind");
                }
                for re_tile in 102..140 {
                    for full in [false, true] {
                        let to = next(full, Some(re_tile));
                        assert!(to < re_tile, "{behind} slots behind: {to}, past {re_tile}");
                    }
                }
                // Past the re-tile's frame it holds nothing back.
                assert_eq!(next(true, Some(101)), next(true, None));
            }
        }
    }

    /// A tile that stops delivering holds the others' slots up; once it disconnects they are all
    /// drawn, for the encoder has room. In a band's composite and in the broadcast's.
    #[tokio::test(start_paused = true)]
    async fn a_silent_tile_that_disconnects_costs_no_slot() {
        const SILENT_FROM: i64 = 60;
        for opts in [parsed(&[]), broadcast_options()[1].clone()] {
            let now = paused_clock();
            let shared = Shared::new();
            let mut out = shared.out.subscribe();
            let tiles = [Some((40.0, i64::MAX)), Some((40.0, SILENT_FROM))];
            let (mut all, _) = tile_events(now, tiles);
            let (tx, events) = mpsc::channel(256);
            let down = tx.clone();
            tokio::spawn(async move {
                while let Some(ev) = all.recv().await {
                    if tx.send(ev).await.is_err() {
                        return;
                    }
                }
            });
            // As long after as the composite has waited for it, a slot short.
            let ms = opts.late.as_secs_f64() * 1000.0 - 20.0;
            tokio::spawn(async move {
                until_slot(now, SILENT_FROM, ms).await;
                let _ = down.send(TileEvent::Down { tile: 1 }).await;
            });
            let enc = encoder(8, |_| Duration::ZERO);
            let layout = halves(1, 0, [true; 2]);
            let (live, _ready) = compose(&shared, &opts, layout, shared.turn(), enc, events, now);
            let mut last = None;
            while last < Some(SILENT_FROM + 60) {
                let m = next_out(&mut out).await;
                let Out::Frame { bytes, .. } = &*m else {
                    continue;
                };
                let (k, _) = drawn(bytes);
                assert!(last.is_none_or(|l| k == l + 1), "slot {k} after {last:?}");
                last = Some(k);
            }
            live.token.cancel();
        }
    }

    /// An encoder that stops while a composite that took over draws the slots kept from its
    /// warming, which are not skipped: the pictures kept meanwhile stay bounded, those slots are
    /// all drawn, and then the composite skips once, to the newest frames.
    #[tokio::test(start_paused = true)]
    async fn an_encoder_that_pauses_after_a_takeover_keeps_few_pictures() {
        const PAUSED_AT: i64 = 6;
        let opts = broadcast_options()[1].clone();
        let now = paused_clock();
        let (events, fed) = tile_events(now, [Some((40.0, i64::MAX)); 2]);
        let shared = Shared::new();
        let mut out = shared.out.subscribe();
        let enc = encoder(4, |k| {
            Duration::from_secs(if k == PAUSED_AT { 10 } else { 0 })
        });
        let (live, ready) = compose(&shared, &opts, halves(1, 0, [true; 2]), 0, enc, events, now);
        ready.await.unwrap();
        live.publish.send_replace(shared.turn());
        // In the pause, which ends at about slot 306.
        until_slot(now, 290, 0.0).await;
        let kept = fed
            .pictures
            .lock()
            .unwrap()
            .iter()
            .filter(|w| w.strong_count() > 0)
            .count();
        // Two tiles' kept slots, their frames up to `skip_ahead`, the held ones, and a few on
        // their way.
        let newest = (opts.skip_ahead() + 1 + opts.hold_slots) as usize;
        let bound = 2 * (newest + WARM_FRAMES + 1) + 6;
        assert!(kept <= bound, "{kept} pictures kept, more than {bound}");
        let (mut last, mut skips): (Option<i64>, _) = (None, 0);
        while last < Some(400) {
            let m = next_out(&mut out).await;
            let Out::Frame { bytes, .. } = &*m else {
                continue;
            };
            let (k, at) = drawn(bytes);
            let first = last.is_none();
            // The one slot between the last kept one and the skip may show the slot before.
            assert!(
                at == [Some(k % 200); 2] || k == WARM_FRAMES as i64 + 1,
                "slot {k}: {at:?}"
            );
            if !first && last != Some(k - 1) {
                assert!(
                    last >= Some(WARM_FRAMES as i64),
                    "skipped from {last:?} to {k}"
                );
                skips += 1;
            }
            last = Some(k);
        }
        assert_eq!(skips, 1);
        live.token.cancel();
        live.exited.await.unwrap();
    }

    /// A tile that stays connected and stops delivering holds each frame up for the wait at
    /// most (500 ms in the broadcast, 150 ms in a band), drops no slot, and is held for 3 slots
    /// and then black, as before. Meanwhile the other tile's frames pile up to the wait's
    /// slots and the 3 held ones, and no further.
    #[tokio::test(start_paused = true)]
    async fn a_silent_tile_delays_the_composite_by_the_wait_at_most() {
        let [small, large] = broadcast_options();
        for (opts, wait_ms) in [(parsed(&[]), 150.0), (small, 500.0), (large, 500.0)] {
            assert_eq!(opts.late.as_millis() as f64, wait_ms);
            let silent = 40;
            let (frames, most) = compose_two(opts, [0.0; 2], silent).await;
            let mut latest: f64 = 0.0;
            for (i, (k, drawn, late)) in frames.iter().enumerate() {
                assert_eq!(*k, frames[0].0 + i as i64, "a slot was dropped");
                let second = match k - (silent - 1) {
                    ..=0 => Some(*k),
                    1..=3 => Some(silent - 1),
                    _ => None,
                };
                assert_eq!(*drawn, [Some(*k), second], "slot {k}");
                latest = latest.max(*late);
            }
            // The compositor looks at the clock every 5 ms.
            assert!(
                (wait_ms..wait_ms + 10.0).contains(&latest),
                "a frame came out {latest} ms after its slot, with a wait of {wait_ms} ms"
            );
            // One tile's: the waiting slot, the slots of the wait after it, 3 behind it; and
            // the silent tile's last few.
            let bound = (wait_ms * 30.0 / 1000.0) as usize + 1 + 3 + 4;
            assert!(most <= bound, "{most} pictures kept, more than {bound}");
        }
    }

    /// A re-tile to a layout in which nothing streams takes over at its first frame, as the
    /// page does: the old composite plays to the slot before, no slot is sent before its time or
    /// twice, and none is skipped.
    #[tokio::test(start_paused = true)]
    async fn a_re_tile_to_black_sends_no_slot_early_or_twice() {
        // Wherever between two slots the swap falls.
        for into_slot_ms in [1.0, 10.0, 20.0, 30.0] {
            let opts = broadcast_options()[1].clone();
            let now = paused_clock();
            let shared = Shared::new();
            let mut out = shared.out.subscribe();
            let (events, _) = tile_events(now, [Some((0.0, i64::MAX)); 2]);
            let enc = encoder(64, |_| Duration::ZERO);
            let (old, _) = compose(
                &shared,
                &opts,
                halves(1, 0, [true; 2]),
                shared.turn(),
                enc,
                events,
                now,
            );
            until_slot(now, 60, into_slot_ms).await;
            old.until.send_replace(105);
            let (events, _) = tile_events(now, [None; 2]);
            let enc = encoder(64, |_| Duration::ZERO);
            let layout = halves(2, 105, [false; 2]);
            let (mut new, ready) = compose(&shared, &opts, layout, 0, enc, events, now);
            ready.await.unwrap();
            let late = now() - wall_of(EPOCH, 105, 30);
            assert!(
                (0.0..=5.0).contains(&late),
                "ready {late} ms after slot 105"
            );
            let swapped = take_over(&shared, Some(old), &mut new, &CancellationToken::new()).await;
            assert!(matches!(swapped, Handover::Done));
            let (mut last, mut headers) = (None, 0);
            while last < Some(120) {
                match &*next_out(&mut out).await {
                    Out::Frame { bytes, .. } => {
                        let (k, at) = drawn(bytes);
                        assert!(now() >= wall_of(EPOCH, k, 30), "slot {k} sent early");
                        assert!(last.is_none_or(|l| k == l + 1), "slot {k} after {last:?}");
                        let new = k >= 105;
                        assert_eq!(headers, 1 + new as i32, "the composite of slot {k}");
                        assert_eq!(at == [None; 2], new, "slot {k}");
                        last = Some(k);
                    }
                    _ => headers += 1,
                }
            }
            new.token.cancel();
        }
    }

    /// Told to finish, a composite a silent tile holds back sends the slots it has left at
    /// once, without the wait, and ends.
    #[tokio::test(start_paused = true)]
    async fn a_finishing_composite_does_not_wait_for_late_tiles() {
        let opts = broadcast_options()[1].clone();
        let now = paused_clock();
        let shared = Shared::new();
        let mut out = shared.out.subscribe();
        let (events, _) = tile_events(now, [Some((0.0, i64::MAX)), Some((0.0, 50))]);
        let enc = encoder(64, |_| Duration::ZERO);
        let (old, _) = compose(
            &shared,
            &opts,
            halves(1, 0, [true; 2]),
            shared.turn(),
            enc,
            events,
            now,
        );
        old.until.send_replace(58);
        // The old composite waits for the silent tile's frame 50 until 500 ms past its time.
        until_slot(now, 60, 0.0).await;
        let asked = now();
        old.finish.send_replace(true);
        old.exited.await.unwrap();
        assert!(
            now() - asked <= 10.0,
            "ended {} ms after it was told to",
            now() - asked
        );
        let mut last = None;
        while let Ok(m) = out.try_recv() {
            if let Out::Frame { bytes, .. } = &*m {
                let (k, _) = drawn(bytes);
                assert!(last.is_none_or(|l| k == l + 1), "slot {k} after {last:?}");
                last = Some(k);
            }
        }
        assert_eq!(last, Some(57));
    }

    /// Told to finish, a composite sends a slot as soon as it is complete, as it did before:
    /// tiles whose clock runs ahead of this host's complete one before its time here. It ends
    /// with the last slot it has, not at the first whose time has not come.
    #[tokio::test(start_paused = true)]
    async fn a_finishing_composite_sends_a_complete_slot_before_its_time() {
        let opts = broadcast_options()[1].clone();
        let now = paused_clock();
        let shared = Shared::new();
        let mut out = shared.out.subscribe();
        let (events, _) = tile_events(now, [Some((-20.0, i64::MAX)); 2]);
        let enc = encoder(64, |_| Duration::ZERO);
        let (old, _) = compose(
            &shared,
            &opts,
            halves(1, 0, [true; 2]),
            shared.turn(),
            enc,
            events,
            now,
        );
        old.until.send_replace(58);
        until_slot(now, 50, 0.0).await;
        old.finish.send_replace(true);
        let mut last = None;
        while last < Some(57) {
            if let Out::Frame { bytes, .. } = &*next_out(&mut out).await {
                let (k, _) = drawn(bytes);
                assert!(last.is_none_or(|l| k == l + 1), "slot {k} after {last:?}");
                let early = wall_of(EPOCH, k, 30) - now();
                assert!(k <= 50 || early >= 10.0, "slot {k} sent {early} ms early");
                last = Some(k);
            }
        }
        old.exited.await.unwrap();
    }

    /// A re-tile skips no slot while the old composite, held back by a silent tile, takes most
    /// of [`FINISH_WAIT`] to encode its last ones, nor when the surviving tile is as late as the
    /// broadcast allows (and a little more, past half a second). The new composite starts at the
    /// generation's frame, and reads its tiles all the while, though its encoder needs most of a
    /// slot for each picture.
    #[tokio::test(start_paused = true)]
    async fn a_slow_re_tile_skips_no_slot() {
        const FROM: i64 = 105;
        // The surviving tile's lateness, and the old encoder's time for each of its last frames.
        for (late, encode_ms) in [(300.0, 130), (510.0, 0)] {
            let opts = broadcast_options()[1].clone();
            let now = paused_clock();
            let shared = Shared::new();
            let mut out = shared.out.subscribe();
            let (events, _) = tile_events(now, [Some((late, i64::MAX)), Some((0.0, FROM - 12))]);
            let enc = encoder(64, move |k| {
                Duration::from_millis(if k >= FROM - 7 { encode_ms } else { 0 })
            });
            let (old, _) = compose(
                &shared,
                &opts,
                halves(1, 0, [true; 2]),
                shared.turn(),
                enc,
                events,
                now,
            );
            old.until.send_replace(FROM);
            let (events, fed) = tile_events(now, [Some((late, i64::MAX)), Some((0.0, i64::MAX))]);
            let enc = encoder(1, |_| Duration::from_millis(30));
            let layout = halves(2, FROM, [true; 2]);
            let (mut new, ready) = compose(&shared, &opts, layout, 0, enc, events, now);
            ready.await.unwrap();
            let asked = now();
            let swapped = take_over(&shared, Some(old), &mut new, &CancellationToken::new()).await;
            assert!(matches!(swapped, Handover::Done));
            let took = now() - asked;
            assert!(took >= 5.0 * encode_ms as f64, "the swap took {took} ms");
            let (mut last, mut headers) = (None, 0);
            while last < Some(FROM + 90) {
                match &*next_out(&mut out).await {
                    Out::Frame { bytes, .. } => {
                        let (k, _) = drawn(bytes);
                        assert!(
                            last.is_none_or(|l| k == l + 1),
                            "slot {k} after {last:?}, the surviving tile {late} ms late"
                        );
                        assert_eq!(headers, 1 + (k >= FROM) as i32, "the composite of slot {k}");
                        last = Some(k);
                    }
                    _ => headers += 1,
                }
            }
            // Each tile's newest, and one more while a picture waits for the encoder.
            let waiting = fed.waiting.load(SeqCst);
            assert!(
                waiting <= 4,
                "{waiting} tile events waited for the compositor"
            );
            new.token.cancel();
        }
    }

    /// A composite that took over with its only tile connected and silent draws each slot in
    /// black at the slot's time: no wait for a late tile, and not as fast as the encoder takes them.
    #[tokio::test(start_paused = true)]
    async fn a_composite_told_its_start_with_silent_tiles_keeps_to_the_clock() {
        let opts = broadcast_options()[1].clone();
        let now = paused_clock();
        let shared = Shared::new();
        let mut out = shared.out.subscribe();
        let (events, _) = tile_events(now, [Some((40.0, 0)), None]);
        let enc = encoder(4, |_| Duration::ZERO);
        let layout = halves(1, 0, [true, false]);
        let epoch = layout.epoch_unix_ms;
        let (mut new, ready) = compose(&shared, &opts, layout, 0, enc, events, now);
        new.start.send_replace(None);
        ready.await.unwrap();
        take_over(&shared, None, &mut new, &CancellationToken::new()).await;
        let mut seen = 0;
        while seen < 60 {
            let m = next_out(&mut out).await;
            let Out::Frame { bytes, .. } = &*m else {
                continue;
            };
            let (k, at) = drawn(bytes);
            assert_eq!(at, [None; 2], "slot {k}");
            let after = now() - wall_of(epoch, k, opts.fps);
            assert!(
                (0.0..100.0).contains(&after),
                "slot {k} drawn {after:.0} ms after its time"
            );
            seen += 1;
        }
        new.token.cancel();
    }

    /// A re-tile whose new tile's first frame is late, or never comes, does not stop the
    /// broadcast: the old composite sends every slot until the new one is ready, a tile that
    /// left keeping its last picture, and the new one goes on at the next slot.
    #[tokio::test(start_paused = true)]
    async fn a_re_tile_with_a_late_tile_does_not_stop_the_broadcast() {
        const FROM: i64 = 105;
        const LEFT: i64 = FROM + 5;
        // The slots the new composite may start at: once the late tile has a frame, and
        // without one 2 s after the generation's frame.
        for (first, starts) in [
            (FROM - 5, FROM..FROM + 1),
            (FROM + 15, FROM + 15..FROM + 20),
            (FROM + 45, FROM + 45..FROM + 50),
            (i64::MAX, FROM + 58..FROM + 63),
        ] {
            let opts = broadcast_options()[1].clone();
            let now = paused_clock();
            let shared = Shared::new();
            let mut out = shared.out.subscribe();
            // The second tile, as `edit` lets its frames through.
            let tiles = |edit: fn(i64, i64) -> Option<bool>| {
                let (mut all, _) = tile_events(now, [Some((40.0, i64::MAX)); 2]);
                let (tx, events) = mpsc::channel(256);
                tokio::spawn(async move {
                    while let Some(ev) = all.recv().await {
                        let ev = match &ev {
                            TileEvent::Frame { tile: 1, k, .. } => match edit(*k, first) {
                                Some(true) => ev,
                                Some(false) => TileEvent::Down { tile: 1 },
                                None => continue,
                            },
                            _ => ev,
                        };
                        if tx.send(ev).await.is_err() {
                            return;
                        }
                    }
                });
                events
            };
            let events = tiles(|k, _| (k <= LEFT).then_some(k < LEFT));
            let enc = encoder(4, |_| Duration::ZERO);
            let layout = halves(1, 0, [true; 2]);
            let (old, _) = compose(&shared, &opts, layout, shared.turn(), enc, events, now);
            let events = tiles(|k, first| (k >= first).then_some(true));
            let enc = encoder(4, |_| Duration::ZERO);
            let layout = halves(2, FROM, [true; 2]);
            let told = old.give_way(&layout, true);
            let (mut new, ready) = compose(&shared, &opts, layout, 0, enc, events, now);
            if told {
                new.start.send_replace(None);
            }
            let s = shared.clone();
            let swap = tokio::spawn(async move {
                ready.await.unwrap();
                take_over(&s, Some(old), &mut new, &CancellationToken::new()).await;
                new
            });
            let (mut headers, mut start) = (0, None);
            let mut last: Option<(i64, f64)> = None;
            while last.is_none_or(|(k, _)| k < FROM + 90) {
                let m = next_out(&mut out).await;
                let Out::Frame { bytes, .. } = &*m else {
                    headers += 1;
                    continue;
                };
                let (k, at) = drawn(bytes);
                if let Some((l, sent)) = last {
                    let gap = now() - sent;
                    assert!(
                        gap <= 5.0 * 1000.0 / 30.0,
                        "nothing sent for {gap:.0} ms after slot {l}, first frame {first}"
                    );
                    assert_eq!(k, l + 1, "first frame {first}");
                }
                last = Some((k, now()));
                let second = if headers == 2 {
                    start.get_or_insert(k);
                    (k >= first).then_some(k)
                } else {
                    Some(k.min(LEFT - 1))
                };
                assert_eq!(at, [Some(k), second], "slot {k}, first frame {first}");
            }
            let start = start.expect("the new composite");
            assert!(
                starts.contains(&start),
                "started at {start}, not {starts:?}"
            );
            swap.await.unwrap().token.cancel();
        }
    }

    /// A re-tile whose new composite's encoder stops after the generation's frame leaves the
    /// old one composing past its layout's end: a tile that has left keeps its last picture,
    /// and no poster is taken from what it sends.
    #[tokio::test(start_paused = true)]
    async fn a_failed_re_tile_keeps_the_picture_of_a_tile_that_left() {
        const FROM: i64 = 105;
        const LEFT: i64 = FROM + 5;
        // The swap: after the tile has left, so its picture is one the old composite kept.
        const FIRST: i64 = FROM + 15;
        let opts = broadcast_options()[1].clone();
        let now = paused_clock();
        let shared = Shared::new();
        let mut out = shared.out.subscribe();
        // The first encoder's output waits while `hold`, so the old composite cannot end
        // before the second's, which takes one picture, has stopped.
        let (hold, held) = watch::channel(false);
        let (started, _starts) = mpsc::unbounded_channel();
        let codec = DiesOnce {
            calls: Default::default(),
            held,
            started,
        };
        let encoder = || codec.encoder(64, 36, 30, &EncodeParams::default()).unwrap();
        // The second tile leaves at slot `LEFT`.
        let (mut all, _) = tile_events(now, [Some((40.0, i64::MAX)); 2]);
        let (tx, events) = mpsc::channel(256);
        tokio::spawn(async move {
            while let Some(ev) = all.recv().await {
                let ev = match ev {
                    TileEvent::Frame { tile: 1, k, .. } if k > LEFT => continue,
                    TileEvent::Frame { tile: 1, k, .. } if k == LEFT => TileEvent::Down { tile: 1 },
                    ev => ev,
                };
                if tx.send(ev).await.is_err() {
                    return;
                }
            }
        });
        let layout = halves(1, 0, [true; 2]);
        let turn = shared.turn();
        let (old, _) = compose(&shared, &opts, layout, turn, encoder(), events, now);
        let next = halves(2, FROM, [true; 2]);
        assert!(old.give_way(&next, true));
        // The new composite's tiles deliver from slot `FIRST` on, so it is ready there.
        let (mut all, _) = tile_events(now, [Some((40.0, i64::MAX)); 2]);
        let (tx, events) = mpsc::channel(256);
        tokio::spawn(async move {
            while let Some(ev) = all.recv().await {
                if matches!(ev, TileEvent::Frame { k, .. } if k < FIRST) {
                    continue;
                }
                if tx.send(ev).await.is_err() {
                    return;
                }
            }
        });
        let (mut new, ready) = compose(&shared, &opts, next, 0, encoder(), events, now);
        new.start.send_replace(None);
        let (s, holding) = (shared.clone(), hold.clone());
        let swap = tokio::spawn(async move {
            ready.await.unwrap();
            holding.send_replace(true);
            take_over(&s, Some(old), &mut new, &CancellationToken::new()).await
        });
        let swapped = tokio::time::timeout(Duration::from_secs(120), swap)
            .await
            .expect("the swap to end")
            .unwrap();
        let Handover::Stopped(Some(old)) = swapped else {
            panic!("the stopped pipeline took over")
        };
        hold.send_replace(false);
        let mut last = 0;
        while last < FROM + 60 {
            let m = next_out(&mut out).await;
            let Out::Frame { bytes, .. } = &*m else {
                continue;
            };
            let (k, at) = drawn(bytes);
            assert_eq!(at, [Some(k), Some(k.min(LEFT - 1))], "slot {k}");
            // From the new generation's frame it is another layout's composite: no poster.
            assert_eq!(bytes[5] & frame::FLAG_HOLED != 0, k >= FROM, "slot {k}");
            last = k;
        }
        old.token.cancel();
    }

    /// A region's old composite stops at a newer layout's frame, and goes on past it only when
    /// that layout's pipeline has stopped. The page has moved to the newer layout there, so
    /// what the old composite sends from that frame on is not for a poster.
    #[tokio::test(start_paused = true)]
    async fn a_failed_re_tile_marks_a_regions_old_composite_for_the_poster() {
        const FROM: i64 = 105;
        let opts = Options {
            old_until_ready: false,
            ..broadcast_options()[1].clone()
        };
        let now = paused_clock();
        let shared = Shared::new();
        let mut out = shared.out.subscribe();
        let (events, _) = tile_events(now, [Some((40.0, i64::MAX)); 2]);
        let enc = encoder(4, |_| Duration::ZERO);
        let layout = halves(1, 0, [true; 2]);
        let (old, _) = compose(&shared, &opts, layout, shared.turn(), enc, events, now);
        assert!(!old.give_way(&halves(2, FROM, [true; 2]), false));
        // The newer layout's pipeline has stopped.
        old.go_on();
        let mut last = 0;
        while last < FROM + 30 {
            let m = next_out(&mut out).await;
            let Out::Frame { bytes, .. } = &*m else {
                continue;
            };
            let (k, at) = drawn(bytes);
            if at.contains(&None) {
                continue;
            }
            assert_eq!(bytes[5] & frame::FLAG_HOLED != 0, k >= FROM, "slot {k}");
            last = k;
        }
        old.token.cancel();
    }

    /// A tile that reconnects while the compositor waits for the encoder is another stream:
    /// its own late frames are logged, though the old stream's were about to be.
    #[tokio::test(start_paused = true)]
    async fn a_reconnect_during_the_encoder_wait_keeps_the_new_streams_late_line() {
        #[derive(Clone, Default)]
        struct Log(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Log {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let log = Log::default();
        let l2 = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || l2.clone())
            .finish();
        let _logging = tracing::subscriber::set_default(subscriber);

        let opts = broadcast_options()[1].clone();
        let now = paused_clock();
        let shared = Shared::new();
        // A slot whose time has passed, so it is composed at once.
        tokio::time::sleep(Duration::from_secs(10)).await;
        let k = slot((now() - EPOCH as f64) / 1000.0, 30) - 30;
        let header = Header {
            codec: "raw".into(),
            width: 32,
            height: 36,
            full_width: 64,
            full_height: 36,
            x0: 0,
            y0: 0,
            fps: 30,
            crop: Default::default(),
        };
        let up = |tile| TileEvent::Up {
            tile,
            header: header.clone(),
        };
        let frame = |tile, k| TileEvent::Frame {
            tile,
            k,
            pic: Arc::new(Picture::filled(32, 36, [20, 60, 60])),
            header: Arc::new(header.clone()),
            arrived: Instant::now(),
            arrived_unix_ms: now(),
        };
        // An encoder that takes a picture when the test does; one already waits for it.
        let (enc_tx, mut pictures) = mpsc::channel(1);
        let (_encoded, encoded_rx) = mpsc::channel(8);
        enc_tx
            .try_send((0.0, Picture::filled(64, 36, BLACK)))
            .unwrap();
        let (ev, events) = mpsc::channel(16);
        for e in [
            up(0),
            up(1),
            frame(0, k),
            frame(0, k + 1),
            frame(1, k - 100),
        ] {
            ev.send(e).await.ok().unwrap();
        }
        let layout = halves(1, 0, [true; 2]);
        let encoder = (enc_tx, encoded_rx);
        let turn = shared.turn();
        let (live, _) = compose(&shared, &opts, layout, turn, encoder, events, now);
        // Told its first slot only once every event is in: else it could compose slot `k`
        // before the late tile's frame.
        live.start.send_replace(None);
        tokio::time::sleep(Duration::from_millis(10)).await;
        live.start.send_replace(Some(k));
        // Slot `k` is composed and waits for room.
        tokio::time::sleep(Duration::from_millis(10)).await;
        for e in [TileEvent::Down { tile: 1 }, up(1), frame(1, k - 50)] {
            ev.send(e).await.ok().unwrap();
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        // The waiting picture, slot `k`, and slot `k + 1`, drawn from the new stream.
        for _ in 0..3 {
            tokio::time::timeout(Duration::from_secs(120), pictures.recv())
                .await
                .expect("a picture")
                .unwrap();
        }
        live.token.cancel();
        let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        let lines = log.matches("drawing its newest").count();
        assert_eq!(lines, 2, "{log}");
    }

    /// A tile whose frames all come late is drawn behind the others (`hold_slots`). Such a
    /// picture is of another moment, perhaps of the flight before a stop, so it is marked for
    /// the poster; one within the poster's own allowance is not.
    #[tokio::test(start_paused = true)]
    async fn a_composite_with_a_tile_far_behind_is_marked_for_the_poster() {
        for (lag, marked) in [(40.0, false), (6000.0, true)] {
            let opts = broadcast_options()[1].clone();
            let now = paused_clock();
            let shared = Shared::new();
            let mut out = shared.out.subscribe();
            let (events, _) = tile_events(now, [Some((40.0, i64::MAX)), Some((lag, i64::MAX))]);
            let enc = encoder(4, |_| Duration::ZERO);
            let layout = halves(1, 0, [true; 2]);
            let (old, _) = compose(&shared, &opts, layout, shared.turn(), enc, events, now);
            let mut seen = 0;
            while seen < 30 {
                let m = next_out(&mut out).await;
                let Out::Frame { bytes, .. } = &*m else {
                    continue;
                };
                let (k, at) = drawn(bytes);
                // Before the late tile's first frame its half is black.
                if at[1].is_none() {
                    continue;
                }
                assert_eq!(
                    bytes[5] & frame::FLAG_HOLED != 0,
                    marked,
                    "slot {k}: {at:?}"
                );
                seen += 1;
            }
            old.token.cancel();
        }
    }

    /// Only the broadcast's old composite outlives its layout, and only for one of its own
    /// epoch, whose slots are its own.
    #[test]
    fn the_broadcasts_old_composite_outlives_its_layout() {
        assert!(parsed(&["--push-url-env", "X"]).old_until_ready);
        assert!(!parsed(&[]).old_until_ready);
        let (old, ..) = controls(halves(1, 0, [true; 2]), 1);
        let mut next = halves(2, 105, [true; 2]);
        assert!(old.give_way(&next, true));
        assert_eq!(*old.until.borrow(), i64::MAX);
        // A later re-tile while the first still warms: its tiles may have moved at 105.
        next.from_frame = 150;
        assert!(old.give_way(&next, true));
        let both = Outlive {
            from: 105,
            swap_at: 150,
        };
        assert_eq!(*old.outlive.borrow(), Some(both));
        assert!(!old.give_way(&next, false));
        assert_eq!((*old.until.borrow(), *old.outlive.borrow()), (150, None));
        next.epoch_unix_ms += 1;
        assert!(!old.give_way(&next, true));
    }

    /// A pipeline's controls with a task that does not finish: once cancelled it runs 50 ms more,
    /// and says whether `new` published before it ended.
    fn unfinished(shared: &Shared, new: &Live) -> (Live, tokio::task::JoinHandle<bool>) {
        let (old, _gate, _, exit) = controls(halves(1, 0, [true; 2]), shared.turn());
        let (token, publish) = (old.token.clone(), new.publish.subscribe());
        let task = tokio::spawn(async move {
            token.cancelled().await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            let published = *publish.borrow() != 0;
            let _ = exit.send(());
            published
        });
        (old, task)
    }

    /// The new pipeline publishes once the old one has ended, though that did not finish in
    /// time, so no old frame follows the new header.
    #[tokio::test(start_paused = true)]
    async fn the_old_pipeline_ends_before_the_new_one_publishes() {
        let shared = Shared::new();
        let (mut new, _gate, _, _exit) = controls(halves(2, 0, [true; 2]), 0);
        let (old, task) = unfinished(&shared, &new);
        let swapped = take_over(&shared, Some(old), &mut new, &CancellationToken::new()).await;
        assert!(matches!(swapped, Handover::Done));
        assert!(!task.await.unwrap(), "published beside the old pipeline");
        assert!(*new.publish.borrow() != 0);
    }

    /// An encoded frame of slot `k`, its bytes `au`.
    fn encoded(k: i64, key: bool, au: &[u8]) -> codec::Encoded {
        codec::Encoded {
            t: k as f64 / 30.0,
            key,
            au: au.to_vec(),
        }
    }

    fn emitter(shared: &Arc<Shared>, gate: &Gate) -> Emitter {
        let l = halves(1, 0, [true; 2]);
        Emitter {
            shared: shared.clone(),
            turn: gate.publish.clone(),
            queue: VecDeque::new(),
            queue_slots: broadcast_options()[1].queue_slots(),
            dropped: None,
            g: geometry(l.region, l.image_aspect, 36),
            fps: 30,
            epoch_unix_ms: EPOCH,
            codec_name: "raw",
            tile_ids: Vec::new(),
            header_sent: false,
            frame_no: 0,
            pending: HashMap::new(),
        }
    }

    /// A replaced pipeline that ends neither when told to nor when cancelled goes on encoding:
    /// none of it reaches the viewers once the new one publishes, nor counts in the stats.
    #[tokio::test(start_paused = true)]
    async fn a_replaced_pipeline_that_does_not_end_publishes_nothing() {
        let shared = Shared::new();
        let mut out = shared.out.subscribe();
        let (mut new, gate, _, _exit) = controls(halves(2, 0, [true; 2]), 0);
        let mut e = emitter(&shared, &gate);
        e.emit(encoded(0, true, b"new"));
        let (old, gate, _, _exit) = controls(halves(1, 0, [true; 2]), shared.turn());
        let mut stuck = emitter(&shared, &gate);
        tokio::spawn(async move {
            for k in 0..1000 {
                stuck.emit(encoded(k, k == 0, b"old"));
                tokio::time::sleep(Duration::from_millis(33)).await;
            }
        });
        let asked = tokio::time::Instant::now();
        let swapped = take_over(&shared, Some(old), &mut new, &CancellationToken::new()).await;
        assert!(matches!(swapped, Handover::Done));
        assert!(asked.elapsed() >= FINISH_WAIT + EXIT_WAIT);
        for k in 1..30 {
            e.emit(encoded(k, false, b"new"));
            tokio::time::sleep(Duration::from_millis(33)).await;
        }
        let mut aus = Vec::new();
        while let Ok(m) = out.try_recv() {
            if let Out::Frame { bytes, .. } = &*m {
                aus.push(Frame::parse(bytes).unwrap().au);
            }
        }
        let old = aus.iter().take_while(|a| *a == b"old").count();
        assert!(old > 30, "the old pipeline published until the swap");
        assert_eq!(aus[old..], vec![b"new".to_vec(); 30]);
    }

    /// What a pipeline encodes before it may publish waits, in order and bounded, and starts
    /// with a keyframe: past the bound the queue drops to its next one, and with none in it,
    /// waits for the next the encoder makes.
    #[test]
    fn a_warming_pipelines_output_waits_bounded_from_a_keyframe() {
        // Slots encoded before the swap, slots between keyframes, and the first sent.
        for (n, keyint, first) in [(56, 60, 0), (100, 60, 60), (100, 25, 50), (190, 180, 180)] {
            let shared = Shared::new();
            let mut out = shared.out.subscribe();
            let (live, gate, _, _exit) = controls(halves(1, 0, [true; 2]), 0);
            let mut e = emitter(&shared, &gate);
            for k in 0..n {
                e.emit(encoded(k, k % keyint == 0, b"x"));
                assert!(e.queue.len() <= 60);
                assert!(e.queue.front().is_none_or(|(e, _)| e.key), "at slot {k}");
            }
            assert!(out.try_recv().is_err(), "published while warming");
            live.publish.send_replace(shared.turn());
            e.emit(encoded(n, n % keyint == 0, b"x"));
            assert!(matches!(&*out.try_recv().unwrap(), Out::Header(_)));
            for k in first..=n {
                let m = out.try_recv().unwrap();
                let Out::Frame { key, bytes } = &*m else {
                    panic!("a second header")
                };
                assert_eq!(slot(Frame::parse(bytes).unwrap().t, 30), k);
                assert_eq!(*key, k % keyint == 0);
            }
            assert!(out.try_recv().is_err());
        }
    }

    /// The queue holds what a swap takes, whatever the wait for late tiles: the frames kept
    /// while warming, and the slots of the longest wait for the old pipeline.
    #[test]
    fn a_swap_fits_the_queue_at_any_wait() {
        for late_ms in ["150", "500", "2000"] {
            let opts = parsed(&["--late-ms", late_ms]);
            let shared = Shared::new();
            let (_live, gate, _, _exit) = controls(halves(1, 0, [true; 2]), 0);
            let mut e = emitter(&shared, &gate);
            e.queue_slots = opts.queue_slots();
            let waits = ((FINISH_WAIT + EXIT_WAIT).as_millis() * 30).div_ceil(1000) as usize;
            let swap = opts.warm_frames() + waits;
            for k in 0..swap as i64 {
                e.emit(encoded(k, k % 60 == 0, b"x"));
            }
            assert_eq!(e.queue.len(), swap, "with a wait of {late_ms} ms");
        }
    }

    fn pending() -> Pending {
        Pending {
            first_arrival: Instant::now(),
            last_arrival: Instant::now(),
            decode_ms: 0.0,
            wait_ms: 0.0,
            composed: Instant::now(),
            tile_late: 0.0,
            exact: 2,
            held: 0,
            black: 0,
            stale: false,
        }
    }

    /// A slot whose frame is dropped, from the queue or for want of a keyframe before it, keeps
    /// no entry for the stats: a finishing pipeline ends once it has none.
    #[test]
    fn a_dropped_frame_leaves_nothing_pending() {
        let shared = Shared::new();
        let (_live, gate, _, _exit) = controls(halves(1, 0, [true; 2]), 0);
        let mut e = emitter(&shared, &gate);
        for k in 0..100 {
            e.pending.insert(k, pending());
            e.emit(encoded(k, k % 25 == 0, b"x"));
            let mut slots: Vec<i64> = e.pending.keys().copied().collect();
            slots.sort();
            let held: Vec<i64> = e.queue.iter().map(|(e, _)| slot(e.t, 30)).collect();
            assert_eq!(slots, held, "at slot {k}");
        }
        let (_live, gate, _, _exit) = controls(halves(1, 0, [true; 2]), shared.turn());
        let mut e = emitter(&shared, &gate);
        e.pending.insert(7, pending());
        e.emit(encoded(7, false, b"x"));
        assert!(e.pending.is_empty(), "a frame before the first keyframe");
    }

    /// Dropping a keyframe from the queue is logged once, with how many slots went.
    #[test]
    fn a_dropped_keyframe_is_logged_with_its_slots() {
        #[derive(Clone, Default)]
        struct Log(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Log {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        // Slots between keyframes, slots encoded, and those dropped at slot 60: up to the next
        // keyframe, or with none in the queue, all of it.
        // With none, the count runs on to the keyframe that the output starts again at.
        for (keyint, emitted, slots) in [(25, 70, 25), (90, 100, 90)] {
            let log = Log::default();
            let l2 = log.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(move || l2.clone())
                .finish();
            tracing::subscriber::with_default(subscriber, || {
                let shared = Shared::new();
                let (_live, gate, _, _exit) = controls(halves(1, 0, [true; 2]), 0);
                let mut e = emitter(&shared, &gate);
                for k in 0..emitted {
                    e.emit(encoded(k, k % keyint == 0, b"x"));
                }
            });
            let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
            assert_eq!(log.matches("WARN").count(), 1, "{log}");
            assert!(log.contains(&format!("slots={slots}\n")), "{log}");
        }
    }

    /// A black composite starts at the generation's frame though its loop first runs a little
    /// after that frame's time, for the old one has stopped before it. Later than the wait, or
    /// when its layout came after that time, the old one may have sent those slots: it starts at
    /// the slot under way.
    #[tokio::test(start_paused = true)]
    async fn a_black_composite_that_runs_late_starts_at_its_first_frame() {
        const FROM: i64 = 105;
        // When it starts, after its first frame's time; how long the host stalls just before
        // that time; and the first slot.
        for (start_ms, stall_ms, first) in [
            (-500.0, 0.0, FROM),
            (-500.0, 200.0, FROM),
            (-500.0, 710.0, FROM + 21),
            (210.0, 0.0, FROM + 6),
        ] {
            let clock = paused_clock();
            let stall_at = wall_of(EPOCH, FROM, 30) - 7.0;
            let now = move || clock() + if clock() >= stall_at { stall_ms } else { 0.0 };
            until_slot(clock, FROM, start_ms).await;
            let shared = Shared::new();
            let mut out = shared.out.subscribe();
            let (events, _) = tile_events(now, [None; 2]);
            let enc = encoder(64, |_| Duration::ZERO);
            let layout = halves(2, FROM, [false; 2]);
            let opts = broadcast_options()[1].clone();
            let (mut new, ready) = compose(&shared, &opts, layout, 0, enc, events, now);
            ready.await.unwrap();
            let swapped = take_over(&shared, None, &mut new, &CancellationToken::new()).await;
            assert!(matches!(swapped, Handover::Done));
            let k = loop {
                if let Out::Frame { bytes, .. } = &*next_out(&mut out).await {
                    break drawn(bytes).0;
                }
            };
            assert_eq!(
                k, first,
                "started {start_ms} ms after, stalled {stall_ms} ms"
            );
            new.token.cancel();
        }
    }

    /// A replaced pipeline that has not ended leaves the tiles in the stats to the one that
    /// publishes.
    #[tokio::test(start_paused = true)]
    async fn a_replaced_pipeline_does_not_write_the_stats_tiles() {
        let shared = Shared::new();
        let mut out = shared.out.subscribe();
        let now = paused_clock();
        let (events, _) = tile_events(now, [Some((0.0, i64::MAX)); 2]);
        let enc = encoder(64, |_| Duration::ZERO);
        let opts = broadcast_options()[1].clone();
        let layout = halves(1, 0, [true; 2]);
        let (old, _) = compose(&shared, &opts, layout, shared.turn(), enc, events, now);
        for _ in 0..10 {
            next_out(&mut out).await;
        }
        let rounds = {
            let mut st = shared.stats.lock().unwrap();
            assert_eq!(st.tiles.len(), 2, "the publishing pipeline's tiles");
            st.tiles = vec![serde_json::json!("the new pipeline's")];
            st.rounds
        };
        shared.turn();
        tokio::time::sleep(Duration::from_secs(1)).await;
        {
            let st = shared.stats.lock().unwrap();
            assert!(st.rounds > rounds + 100, "the old pipeline runs on");
            assert_eq!(st.tiles, [serde_json::json!("the new pipeline's")]);
        }
        old.token.cancel();
    }

    /// The turn does not pass on between a pipeline's check of it and its write of the tiles:
    /// it holds the turn's lock while it waits for the stats'.
    #[test]
    fn the_turn_is_held_while_the_stats_tiles_are_written() {
        let shared = Shared::new();
        let turn = shared.turn();
        std::thread::scope(|threads| {
            let stats = shared.stats.lock().unwrap();
            threads.spawn(|| shared.set_tiles(turn, vec![serde_json::json!("the old one's")]));
            // `turn` takes this lock. The writer is held at the stats, so it keeps it.
            let guard = Instant::now() + Duration::from_secs(10);
            let mut held_since = None;
            let held = loop {
                match shared.gop.try_lock() {
                    Ok(_) => held_since = None,
                    Err(_) => {
                        let since = *held_since.get_or_insert_with(Instant::now);
                        if since.elapsed() > Duration::from_millis(200) {
                            break true;
                        }
                    }
                }
                if Instant::now() > guard {
                    break false;
                }
                std::thread::yield_now();
            };
            drop(stats);
            assert!(held, "the turn can pass on before the tiles are written");
        });
        assert_eq!(shared.stats.lock().unwrap().tiles.len(), 1);
    }

    /// A pipeline cancelled once ready, before the swap, has published nothing of what it
    /// composed.
    #[tokio::test(start_paused = true)]
    async fn a_cancelled_warming_pipeline_publishes_nothing() {
        let shared = Shared::new();
        let mut out = shared.out.subscribe();
        let now = paused_clock();
        let (events, fed) = tile_events(now, [Some((0.0, i64::MAX)); 2]);
        let opts = broadcast_options()[1].clone();
        let (encoded, mut count) = watch::channel(0);
        let enc = encoder(64, move |k| {
            encoded.send_replace(k);
            Duration::ZERO
        });
        let layout = halves(2, 10, [true; 2]);
        let (new, ready) = compose(&shared, &opts, layout, 0, enc, events, now);
        ready.await.unwrap();
        count.wait_for(|k| *k >= 30).await.unwrap();
        new.token.cancel();
        new.exited.await.unwrap();
        assert!(out.try_recv().is_err(), "a warming pipeline published");
        assert!(fed.waiting.load(SeqCst) <= 4);
    }

    /// Stopping the aggregator does not wait for a swap.
    #[tokio::test(start_paused = true)]
    async fn a_swap_stops_when_the_aggregator_does() {
        let shared = Shared::new();
        let (mut new, _gate, _, _exit) = controls(halves(2, 0, [true; 2]), 0);
        let (old, task) = unfinished(&shared, &new);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let asked = tokio::time::Instant::now();
        let swapped = take_over(&shared, Some(old), &mut new, &cancel).await;
        assert!(matches!(swapped, Handover::Cancelled));
        assert_eq!(asked.elapsed(), Duration::ZERO);
        assert!(!task.await.unwrap() && *new.publish.borrow() == 0);
    }

    /// A cancellation while the cancelled old pipeline is still ending is seen at once, and the
    /// new one gets no turn.
    #[tokio::test(start_paused = true)]
    async fn a_swap_cancelled_as_the_old_pipeline_ends_gives_no_turn() {
        let shared = Shared::new();
        let (mut new, _gate, _, _exit) = controls(halves(2, 0, [true; 2]), 0);
        let (old, task) = unfinished(&shared, &new);
        let cancel = CancellationToken::new();
        let at = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(FINISH_WAIT + Duration::from_millis(10)).await;
            at.cancel();
        });
        let asked = tokio::time::Instant::now();
        let swapped = take_over(&shared, Some(old), &mut new, &cancel).await;
        assert!(matches!(swapped, Handover::Cancelled));
        assert_eq!(asked.elapsed(), FINISH_WAIT + Duration::from_millis(10));
        assert!(!task.await.unwrap() && *new.publish.borrow() == 0);
    }

    /// A cancellation that arrives together with the cancelled old pipeline's end wins.
    #[tokio::test(start_paused = true)]
    async fn a_cancellation_that_comes_with_the_old_pipelines_end_gives_no_turn() {
        // Either could be seen first by chance.
        for _ in 0..32 {
            let shared = Shared::new();
            let (mut new, _gate, _, _exit) = controls(halves(2, 0, [true; 2]), 0);
            let (old, _gate, _, exit) = controls(halves(1, 0, [true; 2]), shared.turn());
            let (token, cancel) = (old.token.clone(), CancellationToken::new());
            let at = cancel.clone();
            tokio::spawn(async move {
                token.cancelled().await;
                tokio::time::sleep(Duration::from_millis(10)).await;
                at.cancel();
                exit.send(()).unwrap();
            });
            let swapped = take_over(&shared, Some(old), &mut new, &cancel).await;
            assert!(matches!(swapped, Handover::Cancelled));
        }
    }

    /// A new pipeline that stops while the old one sends its last slots takes nothing over: the
    /// old one is told to go on as before.
    #[tokio::test(start_paused = true)]
    async fn the_old_composite_goes_on_when_the_new_one_stops_in_the_swap() {
        let shared = Shared::new();
        let (mut new, _gate, _, exit) = controls(halves(2, 0, [true; 2]), 0);
        let (old, old_gate, _, _old_exit) = controls(halves(1, 0, [true; 2]), shared.turn());
        old.until.send_replace(105);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            exit.send(()).unwrap();
        });
        let swapped = take_over(&shared, Some(old), &mut new, &CancellationToken::new()).await;
        let Handover::Stopped(Some(old)) = swapped else {
            panic!("the stopped pipeline took over")
        };
        assert!(!old.token.is_cancelled());
        assert!(!*old_gate.finish.borrow(), "still told to finish");
        assert_eq!(*old_gate.until.borrow(), i64::MAX);
        assert_eq!(*new.publish.borrow(), 0);
    }

    /// [`codec::Raw`], whose first encoder's output waits while `held`, whose second takes one
    /// picture and stops, and whose third refuses to start. `started` gets each one's number.
    struct DiesOnce {
        calls: std::sync::atomic::AtomicUsize,
        held: watch::Receiver<bool>,
        started: mpsc::UnboundedSender<usize>,
    }

    impl Codec for DiesOnce {
        fn decoder(&self, width: u32, height: u32) -> Result<codec::DecoderIo> {
            codec::Raw.decoder(width, height)
        }

        fn encoder(&self, w: u32, h: u32, fps: u32, p: &EncodeParams) -> Result<codec::EncoderIo> {
            let n = self.calls.fetch_add(1, SeqCst);
            let (tx, mut rx) = codec::Raw.encoder(w, h, fps, p)?;
            self.started.send(n).unwrap();
            if n == 2 {
                anyhow::bail!("encoder {n} refused to start");
            }
            let (out_tx, out_rx) = mpsc::channel(64);
            let mut held = self.held.clone();
            tokio::spawn(async move {
                while let Some(e) = rx.recv().await {
                    if n == 0 && held.wait_for(|held| !held).await.is_err() {
                        return;
                    }
                    if out_tx.send(e).await.is_err() || n == 1 {
                        return;
                    }
                }
            });
            Ok((tx, out_rx))
        }

        fn name(&self) -> &'static str {
            "raw"
        }
    }

    /// A new generation's pipeline stops once it is ready, while the old one is still sending,
    /// and its first retry does not start: the old composite goes on, every slot, and the new
    /// generation is tried until it takes over.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_new_composite_that_stops_in_the_swap_is_tried_again() {
        let (hold, held) = watch::channel(false);
        let (started, mut starts) = mpsc::unbounded_channel();
        let codec = DiesOnce {
            calls: Default::default(),
            held,
            started,
        };
        let shared = Shared::new();
        let mut out = shared.out.subscribe();
        let epoch = now_ms();
        shared.set_layout(black(1, epoch, 0));
        let cancel = CancellationToken::new();
        tokio::spawn(run(
            shared.clone(),
            Arc::new(codec),
            small(),
            cancel.clone(),
        ));
        let mut last: Option<i64> = None;
        let (mut headers, mut after) = (0, 0);
        let swapped = async {
            while after < 10 {
                tokio::select! {
                    m = next_out(&mut out) => match &*m {
                        Out::Header(h) => {
                            headers += 1;
                            if headers == 2 {
                                assert!(h.contains(r#""t1""#), "{h}");
                            }
                        }
                        Out::Frame { bytes, .. } => {
                            let k = slot(Frame::parse(bytes).unwrap().t, 30);
                            assert!(last.is_none_or(|l| k == l + 1), "slot {k} after {last:?}");
                            if last.is_none() {
                                // The old composite cannot end while its output is held.
                                hold.send_replace(true);
                                let from = slot((now_ms() - epoch) as f64 / 1000.0, 30) + 15;
                                let mut next = black(2, epoch, from);
                                next.tiles[0].id = "t1".into();
                                shared.set_layout(next);
                            }
                            last = Some(k);
                            after += (headers == 2) as i32;
                        }
                    },
                    n = starts.recv() => {
                        // The first retry: the encoder that stopped has been seen to.
                        if n == Some(2) {
                            hold.send_replace(false);
                        }
                    }
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(120), swapped)
            .await
            .expect("the new generation to take over");
        cancel.cancel();
    }

    /// The stats' window empties once no more frames are composed.
    #[tokio::test(start_paused = true)]
    async fn the_stats_window_empties_when_output_stops() {
        let shared = Shared::new();
        let p = pending();
        shared.record(FrameTiming {
            t: 0.0,
            after_last_tile_ms: 0.0,
            after_first_tile_ms: 0.0,
            decode_ms: p.decode_ms,
            wait_ms: 0.0,
            encode_ms: 20.0,
            tile_lateness_ms: 0.0,
            out_lateness_ms: 0.0,
            tiles_exact: 2,
            tiles_held: 0,
            tiles_black: 0,
            bytes: 1,
        });
        assert_eq!(shared.stats_json()["window_frames"], 1);
        tokio::time::advance(Duration::from_secs(11)).await;
        let s = shared.stats_json();
        assert_eq!(s["window_frames"], 0);
        assert_eq!(s["encode_ms"]["p50"], serde_json::Value::Null);
        assert_eq!(s["frames"], 1);
    }

    /// A black layout that came before its first frame's time starts at that frame, though its
    /// encoder's start runs past it.
    #[tokio::test(start_paused = true)]
    async fn a_slow_encoder_start_does_not_move_a_black_composites_first_slot() {
        const FROM: i64 = 105;
        let clock = paused_clock();
        // The host is held up 200 ms as the encoder starts.
        static STALLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let now = move || clock() + if STALLED.load(SeqCst) { 200.0 } else { 0.0 };
        until_slot(clock, FROM, -5.0).await;
        let shared = Shared::new();
        let mut out = shared.out.subscribe();
        let (events, _) = tile_events(now, [None; 2]);
        let start = move || {
            STALLED.store(true, SeqCst);
            Ok(encoder(64, |_| Duration::ZERO))
        };
        let layout = halves(2, FROM, [false; 2]);
        let opts = broadcast_options()[1].clone();
        let (mut new, ready) = compose_starting(&shared, &opts, layout, 0, start, events, now);
        ready.await.unwrap();
        let swapped = take_over(&shared, None, &mut new, &CancellationToken::new()).await;
        assert!(matches!(swapped, Handover::Done));
        let k = loop {
            if let Out::Frame { bytes, .. } = &*next_out(&mut out).await {
                break drawn(bytes).0;
            }
        };
        assert_eq!(k, FROM);
        new.token.cancel();
    }

    /// What a warming composite keeps of a tile that skips slots spans no more slots than the
    /// frames of one that does not, so it fits the queue.
    #[tokio::test(start_paused = true)]
    async fn a_warming_composite_keeps_slots_not_frames() {
        let opts = parsed(&[]);
        let now = paused_clock();
        let shared = Shared::new();
        let mut out = shared.out.subscribe();
        // The first tile sends every third slot, the second nothing: ready after `swap_wait`.
        let (mut all, _) = tile_events(now, [Some((10.0, i64::MAX)), None]);
        let (tx, events) = mpsc::channel(256);
        let sent = Arc::new(std::sync::atomic::AtomicI64::new(0));
        let newest = sent.clone();
        tokio::spawn(async move {
            while let Some(e) = all.recv().await {
                if let TileEvent::Frame { k, .. } = &e {
                    if k % 3 != 0 {
                        continue;
                    }
                    newest.store(*k, SeqCst);
                }
                if tx.send(e).await.is_err() {
                    return;
                }
            }
        });
        let layout = halves(1, 0, [true; 2]);
        let enc = encoder(64, |_| Duration::ZERO);
        let (mut new, ready) = compose(&shared, &opts, layout, 0, enc, events, now);
        ready.await.unwrap();
        let newest = sent.load(SeqCst);
        let swapped = take_over(&shared, None, &mut new, &CancellationToken::new()).await;
        assert!(matches!(swapped, Handover::Done));
        let first = loop {
            if let Out::Frame { bytes, .. } = &*next_out(&mut out).await {
                break drawn(bytes).0;
            }
        };
        assert!(
            newest - first < opts.warm_frames() as i64,
            "started at slot {first}, the newest being {newest}"
        );
        new.token.cancel();
    }

    /// A warming composite's queue is sized from its own wait: at a 2 s wait it holds more
    /// than a 500 ms one's 60 slots.
    #[tokio::test(start_paused = true)]
    async fn a_composites_queue_is_sized_from_its_wait() {
        const FROM: i64 = 10;
        let opts = parsed(&["--late-ms", "2000"]);
        let now = paused_clock();
        let shared = Shared::new();
        let mut out = shared.out.subscribe();
        let (events, _) = tile_events(now, [None; 2]);
        let (encoded, mut count) = watch::channel(0);
        let enc = encoder(64, move |k| {
            encoded.send_replace(k);
            Duration::ZERO
        });
        let layout = halves(2, FROM, [false; 2]);
        let (mut new, ready) = compose(&shared, &opts, layout, 0, enc, events, now);
        ready.await.unwrap();
        count.wait_for(|k| *k >= FROM + 80).await.unwrap();
        let swapped = take_over(&shared, None, &mut new, &CancellationToken::new()).await;
        assert!(matches!(swapped, Handover::Done));
        let first = loop {
            if let Out::Frame { bytes, .. } = &*next_out(&mut out).await {
                break drawn(bytes).0;
            }
        };
        assert_eq!(first, FROM);
        new.token.cancel();
    }

    /// The minute's log line finds what it reads in the stats.
    #[test]
    fn the_report_reads_the_stats() {
        let shared = Shared::new();
        for (tiles_exact, tiles_held, tiles_black) in [(20, 0, 0), (13, 5, 2)] {
            shared.record(FrameTiming {
                t: 0.0,
                after_last_tile_ms: 0.0,
                after_first_tile_ms: 0.0,
                decode_ms: 35.0,
                wait_ms: 0.0,
                encode_ms: 20.0,
                tile_lateness_ms: 70.0,
                out_lateness_ms: 0.0,
                tiles_exact,
                tiles_held,
                tiles_black,
                bytes: 1,
            });
        }
        let of = |x: f64| serde_json::json!({"p50": x, "p95": x, "max": x});
        assert_eq!(
            Report::of(&shared.stats_json()),
            Some(Report {
                frames: 2,
                held_pct: 12.5,
                black_pct: 5.0,
                tile_lateness_ms: of(70.0),
                decode_ms: of(35.0),
                encode_ms: of(20.0),
            })
        );
    }

    /// A layout with nothing to stream (every tile black) drops the tile-event channel's
    /// last sender before the loop starts; the loop must still sleep on its timers.
    #[tokio::test]
    async fn a_region_with_no_streaming_tile_does_not_spin() {
        let shared = Shared::new();
        let layout = Layout {
            epoch_unix_ms: now_ms(),
            image_aspect: 16.0 / 9.0,
            region: Rect {
                x: 0.0,
                y: 0.0,
                w: 1.0,
                h: 1.0,
            },
            tiles: vec![TileSpec {
                id: "t0".into(),
                rect: Rect {
                    x: 0.0,
                    y: 0.0,
                    w: 1.0,
                    h: 1.0,
                },
                url: None,
            }],
            generation: 1,
            from_frame: 0,
            admit_keys: Vec::new(),
        };
        let opts = Options {
            image_height: 36,
            ..Options::default()
        };
        let (_publish_tx, publish) = watch::channel(shared.turn());
        let (_until_tx, until) = watch::channel(i64::MAX);
        let gate = Gate {
            publish,
            until,
            outlive: watch::channel(None).1,
            newer_from: Arc::new(AtomicI64::new(i64::MAX)),
            reached: Arc::default(),
            first: Arc::default(),
            start: watch::channel(Some(OWN_FIRST)).1,
            finish: watch::channel(false).1,
            urls: watch::channel(vec![None]).1,
            ready: None,
        };
        let cancel = CancellationToken::new();
        let task = tokio::spawn(pipeline(
            shared.clone(),
            Arc::new(codec::Raw),
            opts,
            layout,
            gate,
            cancel.clone(),
        ));
        tokio::time::sleep(Duration::from_millis(500)).await;
        cancel.cancel();
        task.await.unwrap().unwrap();
        let s = shared.stats.lock().unwrap();
        // The 5 ms tick, 30 encoded frames a second and the encoder's outputs wake it about
        // 160 times in 500 ms; a loop that does not wait runs many thousands of rounds.
        assert!(s.rounds < 1000, "{} compositor rounds in 500 ms", s.rounds);
        assert!(s.frames > 0, "the black region was not encoded");
    }

    /// A layout of one tile with nothing to stream: a black region.
    fn black(generation: u64, epoch_unix_ms: u64, from_frame: i64) -> Layout {
        let whole = Rect {
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
        };
        Layout {
            epoch_unix_ms,
            image_aspect: 16.0 / 9.0,
            region: whole,
            tiles: vec![TileSpec {
                id: "t0".into(),
                rect: whole,
                url: None,
            }],
            generation,
            from_frame,
            admit_keys: Vec::new(),
        }
    }

    fn small() -> Options {
        Options {
            image_height: 36,
            ..Options::default()
        }
    }

    /// The scene time of the newest frame the aggregator has encoded.
    fn newest_t(shared: &Shared) -> Option<f64> {
        shared.stats.lock().unwrap().recent.back().map(|(_, f)| f.t)
    }

    async fn until(what: &str, mut ok: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !ok() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what} within 10 s"));
    }

    /// The publishing pipeline stops (here its encoder refuses to start): it is started
    /// again, instead of the region going dark until the next layout.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_publishing_pipeline_that_stops_is_started_again() {
        let shared = Shared::new();
        shared.set_layout(black(1, now_ms(), 0));
        let cancel = CancellationToken::new();
        tokio::spawn(run(
            shared.clone(),
            Arc::new(codec::Narrow::new(vec![0])),
            small(),
            cancel.clone(),
        ));
        until("a frame from the pipeline started again", || {
            shared.stats.lock().unwrap().frames > 0
        })
        .await;
        cancel.cancel();
    }

    /// A publishing pipeline whose encoder stops while a tile is connected and sends
    /// nothing: the pipeline started again must not leave the old one's tile reader
    /// connected. Each restart would otherwise keep one more connection and decoder.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_pipeline_started_again_leaves_no_tile_reader_behind() {
        use axum::extract::ws::WebSocketUpgrade;
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        // Connections made, and connections open.
        let made = Arc::new(AtomicUsize::new(0));
        let open = Arc::new(AtomicUsize::new(0));
        let (m2, o2) = (made.clone(), open.clone());
        let app = Router::new().route(
            "/frames",
            get(move |ws: WebSocketUpgrade| {
                let (made, open) = (m2.clone(), o2.clone());
                async move {
                    ws.on_upgrade(move |mut s| async move {
                        made.fetch_add(1, SeqCst);
                        open.fetch_add(1, SeqCst);
                        // A tile that is up and sends nothing; read until the reader leaves.
                        while let Some(Ok(_)) = s.recv().await {}
                        open.fetch_sub(1, SeqCst);
                    })
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/frames", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let mut layout = black(1, now_ms(), 0);
        layout.tiles[0].url = Some(url);
        let shared = Shared::new();
        shared.set_layout(layout);
        let codec = codec::Narrow {
            stop: vec![0],
            ..codec::Narrow::new(vec![])
        };
        let cancel = CancellationToken::new();
        tokio::spawn(run(
            shared.clone(),
            Arc::new(codec),
            small(),
            cancel.clone(),
        ));
        until("the pipeline started again to connect", || {
            made.load(SeqCst) == 2
        })
        .await;
        until("one tile connection left open", || open.load(SeqCst) == 1).await;
        cancel.cancel();
    }

    /// A new generation's pipeline fails while it warms (its encoder refuses to start): the
    /// old pipeline, which was told to stop composing at the new generation's frame, keeps
    /// composing past it instead of freezing the region.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_new_generation_that_fails_leaves_the_old_composite_running() {
        let shared = Shared::new();
        let epoch = now_ms();
        shared.set_layout(black(1, epoch, 0));
        let cancel = CancellationToken::new();
        tokio::spawn(run(
            shared.clone(),
            Arc::new(codec::Narrow::new(vec![1])),
            small(),
            cancel.clone(),
        ));
        until("a frame of the first generation", || {
            newest_t(&shared).is_some()
        })
        .await;
        // The new generation takes effect half a second from now.
        let from = slot((now_ms() - epoch) as f64 / 1000.0, 30) + 15;
        shared.set_layout(black(2, epoch, from));
        let past = (from + 30) as f64 / 30.0;
        until(
            "a frame a second past the failed generation's frame",
            || newest_t(&shared).is_some_and(|t| t >= past),
        )
        .await;
        cancel.cancel();
    }

    /// The compositor has a backlog of overdue slots (here held back by `until`, as a swap
    /// does) and composes them in one round. Each picture waits for room in the encoder's
    /// input, which frees only as the encoder's output is taken: the round must take it
    /// meanwhile, or both fill and the pipeline stops for good.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_backlog_of_overdue_slots_does_not_stall_the_encoder() {
        let shared = Shared::new();
        let (_publish_tx, publish) = watch::channel(shared.turn());
        let (until_tx, until) = watch::channel(i64::MIN);
        let gate = Gate {
            publish,
            until,
            outlive: watch::channel(None).1,
            newer_from: Arc::new(AtomicI64::new(i64::MAX)),
            reached: Arc::default(),
            first: Arc::default(),
            start: watch::channel(Some(OWN_FIRST)).1,
            finish: watch::channel(false).1,
            urls: watch::channel(vec![None]).1,
            ready: None,
        };
        let cancel = CancellationToken::new();
        let task = tokio::spawn(pipeline(
            shared.clone(),
            Arc::new(codec::Narrow::new(vec![])),
            small(),
            black(1, now_ms(), 0),
            gate,
            cancel.clone(),
        ));
        // About 30 slots fall due while nothing may be composed.
        tokio::time::sleep(Duration::from_secs(1)).await;
        until_tx.send_replace(i64::MAX);
        tokio::time::sleep(Duration::from_millis(500)).await;
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the pipeline is stuck composing its backlog")
            .unwrap()
            .unwrap();
        let frames = shared.stats.lock().unwrap().frames;
        assert!(frames >= 30, "{frames} frames encoded");
    }

    /// A viewer that falls behind the broadcast (here: it reads nothing while 300 frames are
    /// published, more than the broadcast keeps) starts again from the newest keyframe,
    /// from the GOP the aggregator holds, instead of waiting for the next keyframe (two
    /// seconds at the encoder's interval, never here). The header it has is not sent again.
    #[tokio::test]
    async fn a_viewer_that_falls_behind_starts_again_from_the_newest_keyframe() {
        let shared = Shared::new();
        shared.publish(0, Out::Header("header".into()));
        shared.publish(
            0,
            Out::Frame {
                key: true,
                bytes: vec![0],
            },
        );
        let (tx, mut rx) = mpsc::channel::<Message>(1);
        let sink = Box::pin(futures_util::sink::unfold(
            tx,
            |tx, m: Message| async move {
                tx.send(m).await.map_err(|_| ())?;
                Ok::<_, ()>(tx)
            },
        ));
        let s2 = shared.clone();
        tokio::spawn(async move { feed(sink, &s2).await });
        async fn recv(
            rx: &mut mpsc::Receiver<Message>,
        ) -> Result<Option<Message>, tokio::time::error::Elapsed> {
            tokio::time::timeout(Duration::from_secs(5), rx.recv()).await
        }
        assert_eq!(
            recv(&mut rx).await.unwrap().unwrap(),
            Message::Text("header".into())
        );
        assert_eq!(
            recv(&mut rx).await.unwrap().unwrap(),
            Message::Binary(vec![0].into())
        );
        for i in 1..=300u32 {
            let mut bytes = vec![1];
            bytes.extend_from_slice(&i.to_le_bytes());
            shared.publish(0, Out::Frame { key: false, bytes });
        }
        loop {
            let m = recv(&mut rx)
                .await
                .expect("the keyframe again, without a new one published")
                .unwrap();
            match m {
                Message::Binary(b) if b[0] == 0 => break,
                Message::Binary(_) => {}
                other => panic!("{other:?} before the keyframe"),
            }
        }
    }

    /// A supervised aggregator takes a layout only with its token.
    #[tokio::test]
    async fn a_layout_needs_the_aggregators_token() {
        let shared = Shared::new();
        shared.require_layout_token("test-token".into());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/layout", l.local_addr().unwrap());
        let s2 = shared.clone();
        tokio::spawn(async move {
            axum::serve(
                l,
                router(s2).into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap()
        });
        let http = crate::tls_provider::client_builder()
            .no_proxy()
            .build()
            .unwrap();
        let layout = black(1, 1_000, 0);
        let post = |auth: Option<&str>| {
            let mut r = http.post(&url).json(&layout);
            if let Some(a) = auth {
                r = r.header("authorization", a);
            }
            r.send()
        };
        assert_eq!(post(None).await.unwrap().status(), 403);
        assert_eq!(post(Some("Bearer wrong")).await.unwrap().status(), 403);
        assert!(
            shared.layout.borrow().is_none(),
            "a refused layout was taken"
        );
        assert_eq!(post(Some("Bearer test-token")).await.unwrap().status(), 200);
        assert_eq!(*shared.layout.borrow(), Some(layout));
    }

    /// No route of either listener returns the layout's admission keys, whatever the method:
    /// every path in the routers' source is asked, so a route added later is asked too.
    #[tokio::test]
    async fn no_route_returns_the_admission_keys() {
        let key = "5a".repeat(32);
        let shared = Shared::new();
        shared.set_layout(Layout {
            admit_keys: vec![key.clone()],
            ..black(1, 1_000, 0)
        });
        shared.publish(0, Out::Header("a header".into()));
        let source = include_str!("mod.rs");
        for (name, app) in [
            ("router", router(shared.clone())),
            ("public_router", public_router(shared.clone())),
        ] {
            let asked = crate::fleet::plain::tests::ask_every_route(source, name, app, &key).await;
            assert!(asked.contains(&"/frames".to_string()), "{name}: {asked:?}");
        }
    }

    /// Without a token (an aggregator an operator runs by hand) only this host may post.
    #[test]
    fn without_a_token_only_this_host_may_post_a_layout() {
        let at = |s: &str| Some(s.parse::<std::net::SocketAddr>().unwrap());
        assert!(layout_allowed(None, None, at("127.0.0.1:5000")));
        assert!(layout_allowed(None, None, at("[::1]:5000")));
        assert!(layout_allowed(None, None, at("[::ffff:127.0.0.1]:5000")));
        assert!(!layout_allowed(None, None, at("203.0.113.5:5000")));
        assert!(!layout_allowed(None, None, None));
        assert!(!layout_allowed(Some("t"), None, at("127.0.0.1:5000")));
        assert!(layout_allowed(
            Some("t"),
            Some("Bearer t"),
            at("203.0.113.5:5000")
        ));
    }

    /// A replaced stream whose client stopped reading gives its place back within
    /// REPLACED_CLOSE_WAIT, and the replacement takes it only then: one token reconnecting over
    /// stalled links never holds more than the cap. Each client here never reads, with 64 MiB
    /// to send it (more than the socket buffers hold), so its feed is blocked in a send when
    /// the next client replaces it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_replaced_stream_that_stopped_reading_frees_its_place_within_the_bound() {
        use crate::fleet::coord::admission::AdmitKey;
        use tokio_tungstenite::tungstenite::Message as Client;
        let key = AdmitKey([3; 32]);
        let shared = Shared::new();
        shared.set_layout(Layout {
            epoch_unix_ms: now_ms(),
            image_aspect: 16.0 / 9.0,
            region: Rect {
                x: 0.0,
                y: 0.0,
                w: 1.0,
                h: 1.0,
            },
            tiles: vec![],
            generation: 0,
            from_frame: 0,
            admit_keys: vec![key.hex()],
        });
        shared.set_stream_cap(1);
        shared.publish(0, Out::Header("header".into()));
        shared.publish(
            0,
            Out::Frame {
                key: true,
                bytes: vec![0; 1 << 20],
            },
        );
        for _ in 0..63 {
            shared.publish(
                0,
                Out::Frame {
                    key: false,
                    bytes: vec![1; 1 << 20],
                },
            );
        }
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let app = shared.clone();
        tokio::spawn(async move { axum::serve(l, public_router(app)).await.unwrap() });
        // The most streams ever open, sampled every millisecond for the whole test.
        let most = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sampling = CancellationToken::new();
        let sampler = {
            let (shared, most, sampling) = (shared.clone(), most.clone(), sampling.clone());
            tokio::spawn(async move {
                while !sampling.is_cancelled() {
                    most.fetch_max(shared.open_streams(), std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
        };
        let newest = |shared: &Shared| shared.streams.lock().unwrap().by_viewer.get("v-1").copied();
        let mut held = Vec::new(); // every client, none of them ever read
        for i in 0..4u64 {
            let (mut ws, _) = crate::tls_provider::ws_connect(format!("ws://{addr}/frames"))
                .await
                .unwrap();
            let token = key.direct_token("v-1", now_ms() / 1000 + 600 + i);
            ws.send(Client::Text(admit_first_message(&token).into()))
                .await
                .unwrap();
            held.push(ws);
            let deadline = Instant::now() + REPLACED_CLOSE_WAIT + Duration::from_secs(1);
            while !(newest(&shared) == Some(i + 1) && shared.open_streams() == 1) {
                assert!(
                    Instant::now() < deadline,
                    "client {i}: {} streams open, the newest {:?}, {:?} after it connected",
                    shared.open_streams(),
                    newest(&shared),
                    REPLACED_CLOSE_WAIT + Duration::from_secs(1)
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // Let its feed fill the socket and block before the next client replaces it.
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        sampling.cancel();
        sampler.await.unwrap();
        let most = most.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            most <= 1,
            "{most} streams were open at once under a cap of 1"
        );
        drop(held);
    }
}
