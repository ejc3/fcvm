//! The poster frame: the latest converged still of the whole image, served at
//! `/poster.jpg` for link previews and the page's first paint.
//!
//! Once per camera stop, after the picture has had [`CONVERGE_SECS`] to settle, the
//! coordinator subscribes to every region's aggregator (each fcvm host's band and the EC2
//! half), or, for a region with no aggregator, to each of its placed tiles' renderers
//! ([`tile_source`]); the deployed fleets stream direct and run neither. While the broadcast
//! runs, its aggregator's stream of the whole image is the one source ([`run`]). It decodes
//! the first frame at or after that scene time, places each part at its spot in the whole
//! image and encodes one JPEG. Every stream draws the same frame times, so the parts are one
//! frame; the camera moves slowly at a stop, so a part that skipped that frame and gave the
//! next one is off by one frame of a slow move; a later frame is refused ([`LATE_SECS`]). A
//! source that fails, or has no header within half the time left to the capture time, is read
//! once more.
//!
//! The poster is the page's first paint, so only a whole one is published. A stop keeps the
//! previous poster when a place of the wall has no picture to give (its tile is lent, not
//! running or dark: [`Plan::missing`]), when a source fails twice, when an aggregator marked
//! its picture as not the layout's current one ([`FLAG_HOLED`]), when the parts leave part of the image
//! uncovered, when the wall changed under the capture ([`same_wall`]), or when the capture
//! does not finish before the flight starts.
//!
//! A stop that gets no capture says why (`poster skipped`), once each time the reason
//! changes ([`Skips`]): every skip was silent while the poster had no source on any deployed
//! fleet (#2449).

use super::Handle;
use crate::fleet::aggregate::codec::{Codec, DecoderIo};
use crate::fleet::aggregate::compose::{blit, tile_height, Geometry, Picture, BLACK};
use crate::fleet::aggregate::frame::{Frame, Header, FLAG_HOLED, SAME_PICTURE_SECS};
use crate::fleet::now_ms;
use anyhow::{bail, Context, Result};
use fleet_core::tiling::Rect;
use futures_util::StreamExt;
use std::collections::HashSet;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::Message;

/// Scene seconds into a stop before its frames count as settled (stops last 9 s or more,
/// `fleet_core::director::Viewpoint::stay_secs`).
pub const CONVERGE_SECS: f64 = 5.5;
/// Subscribe this long before the capture time, so the join's keyframe and the frames
/// after it are decoded by then.
const LEAD_SECS: f64 = 1.5;
/// A part's frame may be this far past the capture time: a stream that skipped the frame of
/// that time gives one of the next. A later one is another picture.
const LATE_SECS: f64 = SAME_PICTURE_SECS;
/// A capture that starts late in a stop asks for frames this far ahead, to have subscribed
/// by then.
const JOIN_SECS: f64 = 1.0;

/// The height of the whole image a poster read from the tiles is taken at.
pub const TILE_IMAGE_HEIGHT: u32 = 1080;
/// The renderer stream a poster reads: the standard quality, as the broadcast reads it.
const TILE_QUERY: &str = "q=std";

/// A tile renderer's stream for the poster: the tile at its height in a
/// [`TILE_IMAGE_HEIGHT`]-line image, so every tile's grid is the same whole image.
pub fn tile_source(url: &str, rect: Rect) -> String {
    let sep = if url.contains('?') { '&' } else { '?' };
    format!(
        "{url}{sep}h={}&{TILE_QUERY}",
        tile_height(rect, TILE_IMAGE_HEIGHT)
    )
}

/// Why stops get no poster, logged once each time it changes: a reason that holds for
/// many ticks or many stops (a sleeping fleet has no source at every stop) is one line,
/// not one every 250 ms.
#[derive(Debug, Default)]
pub struct Skips {
    last: Option<String>,
}

impl Skips {
    /// Records `reason`; true when it differs from the last one recorded (log it).
    pub fn note(&mut self, reason: &str) -> bool {
        if self.last.as_deref() == Some(reason) {
            return false;
        }
        self.last = Some(reason.to_string());
        true
    }

    /// Logs `reason` when [`Skips::note`] says it is new.
    fn say(&mut self, reason: String) {
        if self.note(&reason) {
            tracing::info!(%reason, "poster skipped");
        }
    }

    /// A capture was tried (its outcome is logged): the next skip is news whatever it is.
    pub fn clear(&mut self) {
        self.last = None;
    }
}

/// What the coordinator says about the current stop.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// Identifies the stop: the director's step and arrival time.
    pub step: u64,
    pub arrive_t: f64,
    pub hold_until_t: f64,
    pub viewpoint: String,
    pub epoch_unix_ms: u64,
    /// Frame WebSockets reachable from the coordinator: each region's aggregator, or the
    /// tile renderers of a region with none ([`tile_source`]).
    pub sources: Vec<String>,
    /// Places of the wall with no picture: tiles lent or not running, and dark places. An
    /// aggregator draws these black inside its own region, so they are counted here.
    pub missing: usize,
    /// The wall's layout generation: a re-tile moves tiles under unchanged sources.
    pub layout_generation: u64,
    /// A direct token each source is sent as its first message, when the coordinator holds
    /// admission keys (never in the URL).
    pub admit: Option<String>,
    /// The claims when the plan was made: how many there have been, and the tiles lent now.
    /// A borrowed tile draws its visitor's camera, so a capture is published only if this is
    /// unchanged once it is encoded.
    pub lent: (u64, Vec<String>),
}

/// One encoded still.
#[derive(Debug, Clone)]
pub struct Still {
    pub content_type: &'static str,
    pub bytes: Vec<u8>,
    pub viewpoint: String,
    pub t: f64,
    pub taken_unix_ms: u64,
}

/// How a composed picture becomes bytes.
pub enum StillEncoder {
    /// JPEG through the ffmpeg CLI.
    Jpeg { ffmpeg: String },
    /// Binary PPM (for tests: no ffmpeg needed and the pixels are easy to read back).
    Ppm,
}

#[derive(Default)]
pub struct Poster {
    latest: Mutex<Option<Arc<Still>>>,
}

impl Poster {
    pub fn latest(&self) -> Option<Arc<Still>> {
        self.latest.lock().unwrap().clone()
    }

    fn set(&self, s: Still) {
        *self.latest.lock().unwrap() = Some(Arc::new(s));
    }
}

/// BT.709 limited-range YUV to 8-bit RGB.
pub fn rgb_of(y: u8, u: u8, v: u8) -> [u8; 3] {
    let y = (y as f64 - 16.0) * 255.0 / 219.0;
    let u = (u as f64 - 128.0) * 255.0 / 224.0;
    let v = (v as f64 - 128.0) * 255.0 / 224.0;
    let r = y + 1.5748 * v;
    let g = y - 0.1873 * u - 0.4681 * v;
    let b = y + 1.8556 * u;
    let c = |x: f64| x.round().clamp(0.0, 255.0) as u8;
    [c(r), c(g), c(b)]
}

/// Interleaved RGB24 of a planar YUV 4:4:4 picture.
pub fn to_rgb(p: &Picture) -> Vec<u8> {
    let plane = p.width as usize * p.height as usize;
    let mut out = Vec::with_capacity(plane * 3);
    for i in 0..plane {
        out.extend_from_slice(&rgb_of(p.data[i], p.data[plane + i], p.data[2 * plane + i]));
    }
    out
}

impl StillEncoder {
    pub async fn encode(&self, p: &Picture) -> Result<(&'static str, Vec<u8>)> {
        let rgb = to_rgb(p);
        match self {
            StillEncoder::Ppm => {
                let mut out = format!("P6\n{} {}\n255\n", p.width, p.height).into_bytes();
                out.extend_from_slice(&rgb);
                Ok(("image/x-portable-pixmap", out))
            }
            StillEncoder::Jpeg { ffmpeg } => {
                let size = format!("{}x{}", p.width, p.height);
                let mut child = tokio::process::Command::new(ffmpeg)
                    .args([
                        "-hide_banner",
                        "-loglevel",
                        "error",
                        "-f",
                        "rawvideo",
                        "-pix_fmt",
                        "rgb24",
                        "-s",
                        &size,
                        "-i",
                        "pipe:0",
                        "-frames:v",
                        "1",
                        "-q:v",
                        "3",
                        "-f",
                        "image2pipe",
                        "-c:v",
                        "mjpeg",
                        "pipe:1",
                    ])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::inherit())
                    .kill_on_drop(true)
                    .spawn()
                    .with_context(|| format!("starting {ffmpeg}"))?;
                let mut stdin = child.stdin.take().context("ffmpeg stdin")?;
                let mut stdout = child.stdout.take().context("ffmpeg stdout")?;
                let write = async move {
                    stdin.write_all(&rgb).await?;
                    stdin.shutdown().await
                };
                let mut jpeg = Vec::new();
                let (w, r) = tokio::join!(write, stdout.read_to_end(&mut jpeg));
                w.context("writing the poster to ffmpeg")?;
                r.context("reading the JPEG from ffmpeg")?;
                let status = child.wait().await?;
                if !status.success() || !jpeg.starts_with(&[0xff, 0xd8]) {
                    bail!("ffmpeg did not produce a JPEG ({status})");
                }
                Ok(("image/jpeg", jpeg))
            }
        }
    }
}

type Stream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A stream of `url`, joined as far as its header.
async fn join(url: &str, admit: Option<&str>) -> Result<(Stream, Header)> {
    let (mut ws, _) = crate::tls_provider::ws_connect(url)
        .await
        .with_context(|| format!("connecting to {url}"))?;
    if let Some(token) = admit {
        use futures_util::SinkExt;
        ws.send(Message::Text(
            crate::fleet::aggregate::admit_first_message(token).into(),
        ))
        .await
        .with_context(|| format!("admitting to {url}"))?;
    }
    while let Some(msg) = ws.next().await {
        match msg? {
            Message::Text(t) => return Ok((ws, serde_json::from_str(&t)?)),
            Message::Close(_) => break,
            _ => {}
        }
    }
    bail!("{url} closed before its header")
}

/// The first decoded picture of one stream at or after scene time `at`, refused when it is
/// more than [`LATE_SECS`] past it or an aggregator marked it ([`FLAG_HOLED`]). With `header_within`, a stream whose header takes longer is refused.
async fn grab(
    url: &str,
    admit: Option<&str>,
    codec: &dyn Codec,
    at: f64,
    header_within: Option<Duration>,
) -> Result<(Header, Picture)> {
    let joined = join(url, admit);
    let (mut ws, mut header) = match header_within {
        Some(limit) => tokio::time::timeout(limit, joined)
            .await
            .with_context(|| format!("no header from {url} in time"))??,
        None => joined.await?,
    };
    let mut dec: DecoderIo = codec.decoder(header.width, header.height)?;
    let mut want_key = true;
    // The times of the frames fed to the decoder that have a black tile.
    let mut holed = HashSet::new();
    loop {
        tokio::select! {
            msg = ws.next() => {
                let Some(msg) = msg else { bail!("{url} closed before a frame at t={at:.2}") };
                match msg? {
                    Message::Text(t) => {
                        header = serde_json::from_str(&t)?;
                        dec = codec.decoder(header.width, header.height)?;
                        want_key = true;
                    }
                    Message::Binary(b) => {
                        let f = Frame::parse(&b)?;
                        if want_key && !f.key {
                            continue;
                        }
                        want_key = false;
                        if b[5] & FLAG_HOLED != 0 {
                            holed.insert(f.t.to_bits());
                        }
                        dec.0.send((f.t, f.au)).await.context("the decoder stopped")?;
                    }
                    Message::Close(_) => bail!("{url} closed before a frame at t={at:.2}"),
                    _ => {}
                }
            }
            out = dec.1.recv() => {
                let Some((t, pic)) = out else { bail!("the decoder stopped") };
                if t >= at {
                    // A little over, for times that are sums of floats.
                    if t > at + LATE_SECS + 1e-6 {
                        bail!("{url} gave its first frame at t={t:.2}, well past t={at:.2}");
                    }
                    if holed.contains(&t.to_bits()) {
                        bail!("{url} has a tile with no current picture at t={t:.2}");
                    }
                    return Ok((header, pic));
                }
            }
        }
    }
}

/// Grab every source at `at` and place them in one picture of the whole image. A source
/// whose first read fails, or has no header within `header_within`, is read once more: that
/// bound is short enough for the second read to join before `at`, which a stream that
/// replays nothing needs. A read that has its header runs as long as the caller lets it.
pub async fn compose(
    sources: &[String],
    admit: Option<&str>,
    codec: &dyn Codec,
    at: f64,
    header_within: Duration,
) -> Result<Picture> {
    let grabs = futures_util::future::join_all(sources.iter().map(|u| async move {
        match grab(u, admit, codec, at, Some(header_within)).await {
            Ok(p) => Ok(p),
            Err(e) => {
                tracing::info!(url = %u, error = %format!("{e:#}"), "poster: reading a region again");
                grab(u, admit, codec, at, None).await
            }
        }
    }))
    .await;
    let mut parts = Vec::new();
    for (u, g) in sources.iter().zip(grabs) {
        match g {
            Ok(p) => parts.push(p),
            Err(e) => {
                tracing::info!(url = %u, error = %format!("{e:#}"), "poster: a region is missing")
            }
        }
    }
    let failed = sources.len() - parts.len();
    if failed > 0 {
        bail!("{failed} of {} regions are missing", sources.len());
    }
    assemble(&parts)
}

/// The poster's one pixel grid: the first part's whole image.
fn poster_grid(first: &Header) -> (u32, u32) {
    (
        first.full_width.max(first.width),
        first.full_height.max(first.height),
    )
}

/// Place the grabbed parts in one picture on the poster grid. Hosts with different GPU counts
/// reconstruct whole images of slightly different heights (270 and 404 line tiles give 1080
/// and 1077); `blit` resamples a part onto the grid.
fn assemble(parts: &[(Header, Picture)]) -> Result<Picture> {
    let Some((h0, _)) = parts.first() else {
        bail!("no aggregator delivered a frame");
    };
    let (fw, fh) = poster_grid(h0);
    let g = Geometry {
        full_width: fw,
        full_height: fh,
        x: 0,
        y: 0,
        width: fw,
        height: fh,
    };
    let mut canvas = Picture::filled(fw, fh, BLACK);
    // What the parts draw: the same blits, of white pictures on a zero canvas.
    let mut drawn = Picture::filled(fw, fh, [0; 3]);
    for (h, pic) in parts {
        blit(&mut canvas, &g, h, pic);
        let white = Picture::filled(pic.width, pic.height, [255; 3]);
        blit(&mut drawn, &g, h, &white);
    }
    let luma = &drawn.data[..fw as usize * fh as usize];
    if has_hole(luma, fw as usize) {
        bail!("the parts do not cover the whole image");
    }
    Ok(canvas)
}

/// The widest gap between neighbouring parts that is rounding: each renderer rounds its
/// edges in its own grid, so two of them can miss each other by a few lines. A missing tile
/// is far larger.
const SEAM: u16 = 4;

/// Whether some square wider than [`SEAM`] has no pixel drawn (zero in `luma`).
fn has_hole(luma: &[u8], width: usize) -> bool {
    // `side[x]`: the largest undrawn square ending at this row's pixel `x`.
    let mut side = vec![0u16; width + 1];
    for row in luma.chunks_exact(width) {
        let mut diagonal = 0;
        for (x, &v) in row.iter().enumerate() {
            let above = side[x + 1];
            side[x + 1] = if v == 0 {
                above.min(side[x]).min(diagonal) + 1
            } else {
                0
            };
            if side[x + 1] > SEAM {
                return true;
            }
            diagonal = above;
        }
    }
    false
}

/// The scene time of a capture that can start at `now_t`, in the stop that arrived at
/// `arrive_t`: [`CONVERGE_SECS`] into it, or [`JOIN_SECS`] after `now_t` when that is later
/// (less than that is left to it, or it has passed: a place that filled late). `None` when
/// the hold ends before the last frame a part may be taken from.
fn capture_at(arrive_t: f64, hold_until_t: f64, now_t: f64) -> Option<f64> {
    let at = (arrive_t + CONVERGE_SECS).max(now_t + JOIN_SECS);
    // Every frame a part may be taken from is inside the hold.
    (at + LATE_SECS < hold_until_t).then_some(at)
}

/// Whether a capture made under `before` still shows the wall of `after`: no tile lent
/// since, every place filled, and the same streams in the same layout.
fn same_wall(before: &Plan, after: &Plan) -> bool {
    after.lent == before.lent
        && after.missing == 0
        && after.sources == before.sources
        && after.layout_generation == before.layout_generation
}

/// Take one poster per stop, for as long as the coordinator runs. `broadcast` is the broadcast
/// aggregator's stream, when it draws the image at the poster's size: while it runs, a capture
/// reads the whole image from it with one decoder. A decoder for every tile takes the CPUs its
/// encoder needs, and viewers saw the broadcast stop for half a second at each stop (#3155).
/// After a capture that failed on it, the next one reads the plan's sources.
pub async fn run(
    handle: Handle,
    poster: Arc<Poster>,
    codec: Arc<dyn Codec>,
    encoder: StillEncoder,
    broadcast: Option<String>,
) {
    let mut broadcast_failed = false;
    let mut done: Option<(u64, u64)> = None;
    let mut skips = Skips::default();
    let mut every = tokio::time::interval(Duration::from_millis(250));
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        let Some(plan) = handle.poster_plan().await else {
            if handle.cmds.is_closed() {
                return;
            }
            skips.say("the image is not settled: a race runs or a placed tile is starting".into());
            continue;
        };
        let key = (plan.step, plan.arrive_t.to_bits());
        // A stop already handled logged its outcome or its skip.
        if done == Some(key) {
            continue;
        }
        // Not marked done: a place that fills while the stop holds is captured.
        if plan.missing > 0 {
            skips.say(format!(
                "{} places of the wall have no picture: lent, not running or dark",
                plan.missing
            ));
            continue;
        }
        if plan.sources.is_empty() {
            skips.say(
                "nothing to read: no region has an aggregator or a tile with a frame URL".into(),
            );
            continue;
        }
        let now_t = (now_ms() as f64 - plan.epoch_unix_ms as f64) / 1000.0;
        if now_t < plan.arrive_t + CONVERGE_SECS - LEAD_SECS {
            continue;
        }
        done = Some(key);
        let Some(at) = capture_at(plan.arrive_t, plan.hold_until_t, now_t) else {
            skips.say(format!(
                "stop {} at {}: its hold ends at t={:.1}, too soon for a capture from t={now_t:.1}",
                plan.step, plan.viewpoint, plan.hold_until_t
            ));
            continue;
        };
        skips.clear();
        let whole = broadcast
            .as_ref()
            .filter(|_| !broadcast_failed && handle.broadcast_layout.borrow().is_some());
        let sources = whole.map_or(&plan.sources[..], std::slice::from_ref);
        let budget = Duration::from_secs_f64((plan.hold_until_t - now_t).max(0.0) + 0.5);
        let started = now_ms();
        let r = tokio::time::timeout(budget, async {
            let admit = plan.admit.as_deref();
            // Half the time to `at`: the second read of a source joins before it too.
            let header_within = Duration::from_secs_f64((at - now_t).max(0.0) / 2.0);
            let pic = compose(sources, admit, codec.as_ref(), at, header_within).await?;
            let (content_type, bytes) = encoder.encode(&pic).await?;
            anyhow::Ok((pic, content_type, bytes))
        })
        .await;
        broadcast_failed = whole.is_some() && !matches!(r, Ok(Ok(_)));
        // A tile lent during the capture drew its visitor's private camera into what was read,
        // and parts read across a re-tile can overlap.
        let unchanged = match handle.poster_plan().await {
            Some(p) => same_wall(&plan, &p),
            None => false,
        };
        match r {
            Ok(Ok(_)) if !unchanged => {
                tracing::warn!(
                    viewpoint = %plan.viewpoint,
                    "poster not taken: a tile was lent, or the image changed, during the capture"
                )
            }
            Ok(Ok((pic, content_type, bytes))) => {
                tracing::info!(
                    viewpoint = %plan.viewpoint,
                    width = pic.width,
                    height = pic.height,
                    bytes = bytes.len(),
                    ms = now_ms() - started,
                    sources = sources.len(),
                    "poster taken"
                );
                poster.set(Still {
                    content_type,
                    bytes,
                    viewpoint: plan.viewpoint.clone(),
                    t: at,
                    taken_unix_ms: now_ms(),
                });
            }
            Ok(Err(e)) => {
                tracing::warn!(viewpoint = %plan.viewpoint, error = %format!("{e:#}"), "poster not taken")
            }
            Err(_) => {
                tracing::warn!(viewpoint = %plan.viewpoint, "poster not taken before the stop ended")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_skip_is_logged_once_until_its_reason_changes() {
        let mut s = Skips::default();
        assert!(s.note("no source"));
        assert!(!s.note("no source"), "the same reason a tick later");
        assert!(s.note("not settled"));
        assert!(s.note("no source"), "the reason changed back");
        s.clear();
        assert!(s.note("no source"), "a capture was tried in between");
    }

    #[test]
    fn a_tile_is_asked_for_its_height_in_the_posters_image() {
        let half = Rect {
            x: 0.0,
            y: 0.5,
            w: 0.5,
            h: 0.5,
        };
        assert_eq!(
            tile_source("wss://slot-1.example/frames", half),
            "wss://slot-1.example/frames?h=540&q=std"
        );
        assert_eq!(
            tile_source("ws://h/frames?a=1", half),
            "ws://h/frames?a=1&h=540&q=std"
        );
    }

    fn part(full_w: u32, full_h: u32, y0: u32, w: u32, h: u32, v: u8) -> (Header, Picture) {
        let header = Header {
            codec: "raw".into(),
            width: w,
            height: h,
            full_width: full_w,
            full_height: full_h,
            x0: 0,
            y0,
            fps: 30,
            crop: Default::default(),
        };
        (header, Picture::filled(w, h, [v, 128, 128]))
    }

    #[test]
    fn tiles_of_hosts_with_different_gpu_counts_cover_the_whole_poster() {
        // One host's tile is 270 lines of a 1080-line image, the other's 404 lines of a
        // 1077-line one: the 1+3 GPU layout.
        let parts = vec![
            part(1920, 1080, 0, 1920, 540, 100),
            part(1916, 1077, 539, 1916, 538, 200),
        ];
        let canvas = assemble(&parts).unwrap();
        assert_eq!((canvas.width, canvas.height), (1920, 1080));
        let plane = (canvas.width * canvas.height) as usize;
        let black = canvas.data[..plane]
            .iter()
            .filter(|&&y| y == BLACK[0])
            .count();
        assert_eq!(black, 0, "pixels of the poster no tile covers");
    }

    #[test]
    fn parts_that_leave_a_region_uncovered_are_no_poster() {
        let top = part(1920, 1080, 0, 1920, 540, 100);
        assert!(
            assemble(std::slice::from_ref(&top)).is_err(),
            "half the poster is uncovered"
        );
        // One tile of eight columns missing from the bottom half.
        let bottom = part(1920, 1080, 540, 1680, 540, 200);
        assert!(assemble(&[top, bottom]).is_err(), "a corner is uncovered");
    }

    #[test]
    fn a_rounding_seam_is_not_a_hole() {
        let parts = vec![
            part(1920, 1080, 0, 1920, 539, 100),
            part(1920, 1080, 540, 1918, 540, 200),
        ];
        assemble(&parts).expect("a line and two columns are rounding");
    }

    /// The exact rule: no uncovered square wider than [`SEAM`] pixels.
    #[test]
    fn a_gap_of_the_seam_passes_and_one_pixel_more_does_not() {
        let gap = |lines: u32| {
            assemble(&[
                part(1920, 1080, 0, 1920, 540, 100),
                part(1920, 1080, 540 + lines, 1920, 540 - lines, 200),
            ])
        };
        gap(4).expect("4 uncovered lines are a seam");
        assert!(gap(5).is_err(), "5 uncovered lines are a hole");
    }

    #[test]
    fn a_capture_is_asked_for_ahead_of_when_it_can_start() {
        let due = 100.0 + CONVERGE_SECS;
        assert_eq!(capture_at(100.0, 110.0, due - LEAD_SECS), Some(due));
        // A place filled after the capture time: streams that replay nothing have no frame
        // of that time left to give.
        assert_eq!(capture_at(100.0, 110.0, 108.0), Some(108.0 + JOIN_SECS));
        assert_eq!(
            capture_at(100.0, 110.0, 109.0),
            None,
            "no frame before the flight"
        );
    }

    #[test]
    fn a_capture_across_another_wall_is_thrown_away() {
        let before = Plan {
            step: 1,
            arrive_t: 0.0,
            hold_until_t: 9.0,
            viewpoint: "a".into(),
            epoch_unix_ms: 0,
            sources: vec!["ws://left".into()],
            missing: 0,
            layout_generation: 3,
            admit: Some("t1".into()),
            lent: (0, Vec::new()),
        };
        // The token is new in every plan.
        let after = Plan {
            admit: Some("t2".into()),
            ..before.clone()
        };
        assert!(same_wall(&before, &after));
        let retiled = Plan {
            layout_generation: 4,
            ..after.clone()
        };
        assert!(!same_wall(&before, &retiled), "the wall re-tiled");
        let moved = Plan {
            sources: vec!["ws://right".into()],
            ..after
        };
        assert!(!same_wall(&before, &moved), "another stream");
    }

    #[test]
    fn limited_range_extremes_map_to_full_range_rgb() {
        assert_eq!(rgb_of(16, 128, 128), [0, 0, 0]);
        assert_eq!(rgb_of(235, 128, 128), [255, 255, 255]);
        // BT.709 limited red: Y 63, U 102, V 240.
        let [r, g, b] = rgb_of(63, 102, 240);
        assert!(r >= 250 && g <= 5 && b <= 5, "{r} {g} {b}");
    }
}
