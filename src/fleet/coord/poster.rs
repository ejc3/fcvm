//! The poster frame: the latest converged still of the whole image, served at
//! `/poster.jpg` for link previews and the page's first paint.
//!
//! Once per camera stop, after the picture has had [`CONVERGE_SECS`] to settle, the
//! coordinator subscribes to every region's aggregator (each fcvm host's band and the EC2
//! half), or, for a region with no aggregator, to each of its placed tiles' renderers
//! ([`tile_source`]); the deployed fleets stream direct and run no aggregator. It decodes
//! the first frame at or after that scene time, places each part at its spot in the whole
//! image and encodes one JPEG. Every stream draws the same frame times, so the parts are one
//! frame; the camera moves slowly at a stop, so a part that skipped that frame and gave the
//! next one is off by one frame of a slow move. A stop whose capture does not finish before
//! the flight starts keeps the previous poster.
//!
//! A stop that gets no capture says why (`poster skipped`), once each time the reason
//! changes ([`Skips`]): every skip was silent while the poster had no source on any deployed
//! fleet (#2449).

use super::Handle;
use crate::fleet::aggregate::codec::{Codec, DecoderIo};
use crate::fleet::aggregate::compose::{blit, tile_height, Geometry, Picture, BLACK};
use crate::fleet::aggregate::frame::{Frame, Header};
use crate::fleet::now_ms;
use anyhow::{bail, Context, Result};
use fleet_core::tiling::Rect;
use futures_util::StreamExt;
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

/// The first decoded picture of one aggregator stream at or after scene time `at`.
async fn grab(
    url: &str,
    admit: Option<&str>,
    codec: &dyn Codec,
    at: f64,
) -> Result<(Header, Picture)> {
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
    let mut header: Option<Header> = None;
    let mut dec: Option<DecoderIo> = None;
    let mut want_key = true;
    loop {
        tokio::select! {
            msg = ws.next() => {
                let Some(msg) = msg else { bail!("{url} closed before a frame at t={at:.2}") };
                match msg? {
                    Message::Text(t) => {
                        let h: Header = serde_json::from_str(&t)?;
                        dec = Some(codec.decoder(h.width, h.height)?);
                        header = Some(h);
                        want_key = true;
                    }
                    Message::Binary(b) => {
                        let Some((tx, _)) = dec.as_ref() else { continue };
                        let f = Frame::parse(&b)?;
                        if want_key && !f.key {
                            continue;
                        }
                        want_key = false;
                        tx.send((f.t, f.au)).await.context("the decoder stopped")?;
                    }
                    Message::Close(_) => bail!("{url} closed before a frame at t={at:.2}"),
                    _ => {}
                }
            }
            out = async { dec.as_mut().unwrap().1.recv().await }, if dec.is_some() => {
                let Some((t, pic)) = out else { bail!("the decoder stopped") };
                if t >= at {
                    return Ok((header.expect("a decoder implies a header"), pic));
                }
            }
        }
    }
}

/// Grab every source at `at` and place them in one picture of the whole image.
pub async fn compose(
    sources: &[String],
    admit: Option<&str>,
    codec: &dyn Codec,
    at: f64,
) -> Result<Picture> {
    let grabs =
        futures_util::future::join_all(sources.iter().map(|u| grab(u, admit, codec, at))).await;
    let mut parts = Vec::new();
    for (u, g) in sources.iter().zip(grabs) {
        match g {
            Ok(p) => parts.push(p),
            Err(e) => {
                tracing::info!(url = %u, error = %format!("{e:#}"), "poster: a region is missing")
            }
        }
    }
    assemble(&parts)
}

/// The poster's one pixel grid: [`TILE_IMAGE_HEIGHT`] lines, as wide as the first part's
/// whole image is at that height (even).
fn poster_grid(first: &Header) -> (u32, u32) {
    let (fw, fh) = (
        first.full_width.max(first.width),
        first.full_height.max(first.height),
    );
    let w = (fw as f64 * TILE_IMAGE_HEIGHT as f64 / fh as f64).round() as u32;
    (w & !1, TILE_IMAGE_HEIGHT)
}

/// Resample a part's inner rectangle onto the poster grid (nearest neighbour) and give it
/// that grid's header. Hosts with different GPU counts reconstruct whole images of
/// slightly different heights (270 and 404 line tiles give 1080 and 1077), and `blit`
/// moves a part's position between grids without resizing its pixels.
fn onto_grid(h: &Header, pic: &Picture, fw: u32, fh: u32) -> (Header, Picture) {
    let (gw, gh) = (h.full_width.max(h.width), h.full_height.max(h.height));
    if (gw, gh) == (fw, fh) {
        return (h.clone(), pic.clone());
    }
    let sw = h.width.saturating_sub(h.crop.left + h.crop.right);
    let sh = h.height.saturating_sub(h.crop.top + h.crop.bottom);
    // Starts round down and ends round up, so neighbouring parts overlap by a line
    // instead of leaving one between them.
    let start = |v: u32, from: u32, to: u32| (v as u64 * to as u64 / from as u64) as u32;
    let end = |v: u32, from: u32, to: u32| (v as u64 * to as u64).div_ceil(from as u64) as u32;
    let (x0, y0) = (start(h.x0, gw, fw), start(h.y0, gh, fh));
    let dw = end(h.x0 + sw, gw, fw).min(fw).saturating_sub(x0);
    let dh = end(h.y0 + sh, gh, fh).min(fh).saturating_sub(y0);
    let mut out = Picture::filled(dw, dh, BLACK);
    if pic.width == h.width && pic.height == h.height && dw > 0 && dh > 0 && sw > 0 && sh > 0 {
        let (pw, ph) = (pic.width as usize, pic.height as usize);
        for p in 0..3 {
            for y in 0..dh as usize {
                let sy = h.crop.top as usize + y * sh as usize / dh as usize;
                for x in 0..dw as usize {
                    let sx = h.crop.left as usize + x * sw as usize / dw as usize;
                    out.data[p * dw as usize * dh as usize + y * dw as usize + x] =
                        pic.data[p * pw * ph + sy * pw + sx];
                }
            }
        }
    }
    let header = Header {
        width: dw,
        height: dh,
        full_width: fw,
        full_height: fh,
        x0,
        y0,
        crop: Default::default(),
        ..h.clone()
    };
    (header, out)
}

/// Place the grabbed parts in one picture on the poster grid.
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
    for (h, pic) in parts {
        let (h, pic) = onto_grid(h, pic, fw, fh);
        blit(&mut canvas, &g, &h, &pic);
    }
    Ok(canvas)
}

/// Take one poster per stop, for as long as the coordinator runs.
pub async fn run(
    handle: Handle,
    poster: Arc<Poster>,
    codec: Arc<dyn Codec>,
    encoder: StillEncoder,
) {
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
        if plan.sources.is_empty() {
            skips.say(
                "nothing to read: no region has an aggregator or a tile with a frame URL".into(),
            );
            continue;
        }
        let at = plan.arrive_t + CONVERGE_SECS;
        let now_t = (now_ms() as f64 - plan.epoch_unix_ms as f64) / 1000.0;
        if now_t < at - LEAD_SECS {
            continue;
        }
        done = Some(key);
        if now_t >= plan.hold_until_t {
            skips.say(format!(
                "stop {} at {} ended (t={:.1}) before its capture time t={at:.1}",
                plan.step, plan.viewpoint, plan.hold_until_t
            ));
            continue;
        }
        skips.clear();
        let budget = Duration::from_secs_f64((plan.hold_until_t - now_t).max(0.0) + 0.5);
        let started = now_ms();
        let r = tokio::time::timeout(budget, async {
            let pic = compose(&plan.sources, plan.admit.as_deref(), codec.as_ref(), at).await?;
            let (content_type, bytes) = encoder.encode(&pic).await?;
            anyhow::Ok((pic, content_type, bytes))
        })
        .await;
        // A tile lent during the capture drew its visitor's private camera into what was read.
        let unchanged = match handle.poster_plan().await {
            Some(p) => p.lent == plan.lent,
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
    fn limited_range_extremes_map_to_full_range_rgb() {
        assert_eq!(rgb_of(16, 128, 128), [0, 0, 0]);
        assert_eq!(rgb_of(235, 128, 128), [255, 255, 255]);
        // BT.709 limited red: Y 63, U 102, V 240.
        let [r, g, b] = rgb_of(63, 102, 240);
        assert!(r >= 250 && g <= 5 && b <= 5, "{r} {g} {b}");
    }
}
