//! The aggregator end to end with the raw codec (uncompressed pictures as access units, so
//! no ffmpeg is needed): fake renderers stream tiles with crop margins, the aggregator
//! joins them at one `t`, and a viewer checks every pixel of the region.

// The library's `cfg(test)` module, by path: an address that refuses while the test holds
// it, and a port for a program that binds it itself.
#[path = "../src/test_ports.rs"]
mod test_ports;

use axum::extract::ws::{Message as AxMessage, WebSocket};
use axum::extract::{Query, State, WebSocketUpgrade};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use fcvm::fleet::aggregate::codec::{EncodeParams, Raw};
use fcvm::fleet::aggregate::compose::Picture;
use fcvm::fleet::aggregate::frame::{Crop, Frame, Header};
use fcvm::fleet::aggregate::{router, run, Layout, Options, Shared, TileSpec};
use fcvm::fleet::coord::poster;
use fleet_core::tiling::Rect;
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

const FPS: u32 = 30;
const MARGIN: u32 = 4;
const MARGIN_Y: u8 = 250;

#[derive(Clone)]
struct FakeTile {
    header: Header,
    /// U value identifying the tile.
    id_u: u8,
    epoch: u64,
    queries: Arc<Mutex<Vec<HashMap<String, String>>>>,
    /// The first slot it sends (a renderer that comes up late).
    from_k: i64,
    /// From this slot on it draws another rectangle: a new header (a new size) mid-stream,
    /// as a renderer does at a re-tile's frame.
    switch: Option<(i64, Header)>,
    /// Milliseconds each frame goes out after its slot's wall time (a slower renderer).
    lag_ms: f64,
    /// It stays connected and sends nothing from this slot on.
    silent_from: Arc<AtomicI64>,
}

/// A tile that never goes silent.
fn never() -> Arc<AtomicI64> {
    Arc::new(AtomicI64::new(i64::MAX))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// The picture a fake tile sends for slot `k`: inner pixels Y = 20 + k % 200, U = its id;
/// margin pixels Y = 250.
fn tile_picture(h: &Header, id_u: u8, k: i64) -> Picture {
    let mut p = Picture::filled(h.width, h.height, [MARGIN_Y, id_u, 128]);
    let iw = h.width - h.crop.left - h.crop.right;
    let ih = h.height - h.crop.top - h.crop.bottom;
    p.fill_rect(
        h.crop.left,
        h.crop.top,
        iw,
        ih,
        [20 + (k % 200) as u8, id_u, 128],
    );
    p
}

async fn tile_ws(
    ws: WebSocketUpgrade,
    Query(q): Query<HashMap<String, String>>,
    State(t): State<FakeTile>,
) -> impl IntoResponse {
    t.queries.lock().unwrap().push(q);
    ws.on_upgrade(move |s| serve_tile(s, t))
}

async fn serve_tile(mut s: WebSocket, mut t: FakeTile) {
    if s.send(AxMessage::Text(
        serde_json::to_string(&t.header).unwrap().into(),
    ))
    .await
    .is_err()
    {
        return;
    }
    let mut k = (((now_ms() - t.epoch) as f64 * FPS as f64 / 1000.0).ceil() as i64).max(t.from_k);
    loop {
        let due = t.epoch as f64 + k as f64 * 1000.0 / FPS as f64 + t.lag_ms;
        let wait = due - now_ms() as f64;
        if wait > 0.0 {
            tokio::time::sleep(Duration::from_micros((wait * 1000.0) as u64)).await;
        }
        if k >= t.silent_from.load(Ordering::SeqCst) {
            // Until the aggregator closes the connection.
            while let Some(Ok(_)) = s.recv().await {}
            return;
        }
        if let Some((_, h)) = t.switch.clone().filter(|(at, _)| k >= *at) {
            t.header = h;
            t.switch = None;
            let text = serde_json::to_string(&t.header).unwrap();
            if s.send(AxMessage::Text(text.into())).await.is_err() {
                return;
            }
        }
        let f = Frame {
            key: true,
            width: t.header.width as u16,
            height: t.header.height as u16,
            t: k as f64 / FPS as f64,
            number: k as u32,
            au: tile_picture(&t.header, t.id_u, k).data,
        };
        if s.send(AxMessage::Binary(f.encode().into())).await.is_err() {
            return;
        }
        k += 1;
    }
}

async fn start_tile(t: FakeTile) -> String {
    let app = Router::new().route("/frames", get(tile_ws)).with_state(t);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("ws://{a}/frames")
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn next_msg(ws: &mut Ws) -> Message {
    tokio::time::timeout(Duration::from_secs(10), ws.next())
        .await
        .expect("a message within 10 s")
        .unwrap()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tiles_are_joined_at_one_t_without_their_margins() {
    // The fcvm half of a 128 x 72 image (16:9): a 64 x 72 region of four 32 x 36 tiles.
    let epoch = now_ms() - 10_000;
    let queries = Arc::new(Mutex::new(Vec::new()));
    let tile = |x0: u32, y0: u32, id_u: u8| {
        // Margins on the sides that face another tile inside the image.
        let crop = Crop {
            left: if x0 > 0 { MARGIN } else { 0 },
            top: if y0 > 0 { MARGIN } else { 0 },
            right: MARGIN,
            bottom: if y0 == 0 { MARGIN } else { 0 },
        };
        FakeTile {
            header: Header {
                codec: "raw".into(),
                width: 32 + crop.left + crop.right,
                height: 36 + crop.top + crop.bottom,
                full_width: 128,
                full_height: 72,
                x0,
                y0,
                fps: FPS,
                crop,
            },
            id_u,
            epoch,
            queries: queries.clone(),
            from_k: i64::MIN,
            switch: None,
            lag_ms: 0.0,
            silent_from: never(),
        }
    };
    let urls = [
        Some(start_tile(tile(0, 0, 60)).await),
        Some(start_tile(tile(32, 0, 90)).await),
        // A dark tile (nothing to stream) and one whose renderer is down.
        None,
        Some("ws://127.0.0.1:9/frames".to_string()),
    ];
    let rects = [
        Rect {
            x: 0.0,
            y: 0.0,
            w: 0.25,
            h: 0.5,
        },
        Rect {
            x: 0.25,
            y: 0.0,
            w: 0.25,
            h: 0.5,
        },
        Rect {
            x: 0.0,
            y: 0.5,
            w: 0.25,
            h: 0.5,
        },
        Rect {
            x: 0.25,
            y: 0.5,
            w: 0.25,
            h: 0.5,
        },
    ];
    let shared = Shared::new();
    shared.set_layout(Layout {
        epoch_unix_ms: epoch,
        image_aspect: 16.0 / 9.0,
        region: Rect {
            x: 0.0,
            y: 0.0,
            w: 0.5,
            h: 1.0,
        },
        tiles: (0..4)
            .map(|i| TileSpec {
                id: format!("slot-{}", i + 1),
                rect: rects[i],
                url: urls[i].clone(),
            })
            .collect(),
        generation: 1,
        from_frame: 0,
        admit_keys: Vec::new(),
    });
    let cancel = CancellationToken::new();
    let opts = Options {
        image_height: 72,
        encode: EncodeParams {
            keyint: 15,
            ..Default::default()
        },
        ..Options::default()
    };
    tokio::spawn(run(shared.clone(), Arc::new(Raw), opts, cancel.clone()));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let s2 = shared.clone();
    tokio::spawn(async move { axum::serve(l, router(s2)).await.unwrap() });

    let (mut ws, _) = fcvm::tls_provider::ws_connect(format!("ws://{addr}/frames"))
        .await
        .unwrap();
    let h: serde_json::Value = match next_msg(&mut ws).await {
        Message::Text(t) => serde_json::from_str(&t).unwrap(),
        other => panic!("first message must be the header, got {other:?}"),
    };
    assert_eq!(
        (
            &h["width"],
            &h["height"],
            &h["full_width"],
            &h["full_height"],
            &h["x0"],
            &h["y0"]
        ),
        (
            &64.into(),
            &72.into(),
            &128.into(),
            &72.into(),
            &0.into(),
            &0.into()
        )
    );
    assert_eq!(
        h["crop"],
        serde_json::json!({"left": 0, "top": 0, "right": 0, "bottom": 0})
    );
    assert_eq!(h["aggregate"], true);

    let mut last_t = f64::MIN;
    let mut checked = 0;
    let mut all_exact = 0;
    while checked < 60 {
        let Message::Binary(b) = next_msg(&mut ws).await else {
            continue;
        };
        let f = Frame::parse(&b).unwrap();
        assert!(f.t > last_t, "t went back: {} after {}", f.t, last_t);
        let k = (f.t * FPS as f64).round() as i64;
        assert!(
            (f.t * FPS as f64 - k as f64).abs() < 1e-6,
            "t {} is off the 1/30 grid",
            f.t
        );
        last_t = f.t;
        let pic = Picture {
            width: 64,
            height: 72,
            data: f.au,
        };
        // Until both renderers are streaming the region is black where they go.
        if checked == 0 && (pic.get(0, 0)[1] != 60 || pic.get(32, 0)[1] != 90) {
            continue;
        }
        let want_y = 20 + (k % 200) as u8;
        let mut exact = true;
        for y in 0..72 {
            for x in 0..64 {
                let p = pic.get(x, y);
                assert_ne!(
                    p[0], MARGIN_Y,
                    "a crop margin pixel reached ({x},{y}) at t {}",
                    f.t
                );
                match (x < 32, y < 36) {
                    (true, true) => assert_eq!(p[1], 60, "tile 1 at ({x},{y})"),
                    (false, true) => assert_eq!(p[1], 90, "tile 2 at ({x},{y})"),
                    _ => assert_eq!(
                        p,
                        [16, 128, 128],
                        "a dark or down tile must be black at ({x},{y})"
                    ),
                }
                if y < 36 && p[0] != want_y {
                    exact = false;
                }
            }
        }
        all_exact += exact as u32;
        checked += 1;
    }
    // Both streaming tiles show the frame of the output's own t (a late tile may show its
    // previous frame, held, but that is rare on loopback).
    assert!(
        all_exact >= 55,
        "only {all_exact} of 60 frames had every tile at the frame's t"
    );

    // The aggregator asked each renderer for its tile's height in this image, at q=hi.
    for q in queries.lock().unwrap().iter() {
        assert_eq!(q.get("h").map(String::as_str), Some("36"));
        assert_eq!(q.get("q").map(String::as_str), Some("hi"));
    }

    // A viewer joining later starts with the header and a keyframe.
    let (mut late, _) = fcvm::tls_provider::ws_connect(format!("ws://{addr}/frames"))
        .await
        .unwrap();
    assert!(matches!(next_msg(&mut late).await, Message::Text(_)));
    let Message::Binary(b) = next_msg(&mut late).await else {
        panic!("a frame")
    };
    assert!(
        Frame::parse(&b).unwrap().key,
        "a joining viewer starts at a keyframe"
    );

    let stats: serde_json::Value = fcvm::tls_provider::get(format!("http://{addr}/stats"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(stats["frames"].as_u64().unwrap() >= 60, "{stats}");
    assert!(
        stats["after_last_tile_ms"]["p50"].as_f64().is_some(),
        "{stats}"
    );
    cancel.cancel();
}

/// A region with nothing to stream (the EC2 half before any instance) still produces a
/// black stream on the slot clock, so a viewer always gets a picture.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_region_with_no_tiles_streams_black() {
    let shared = Shared::new();
    shared.set_layout(Layout {
        epoch_unix_ms: now_ms(),
        image_aspect: 16.0 / 9.0,
        region: Rect {
            x: 0.5,
            y: 0.0,
            w: 0.5,
            h: 1.0,
        },
        tiles: vec![TileSpec {
            id: "ec2-1".into(),
            rect: Rect {
                x: 0.5,
                y: 0.0,
                w: 0.5,
                h: 1.0,
            },
            url: None,
        }],
        generation: 1,
        from_frame: 0,
        admit_keys: Vec::new(),
    });
    let cancel = CancellationToken::new();
    let opts = Options {
        image_height: 36,
        ..Options::default()
    };
    tokio::spawn(run(shared.clone(), Arc::new(Raw), opts, cancel.clone()));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, router(shared)).await.unwrap() });
    let (mut ws, _) = fcvm::tls_provider::ws_connect(format!("ws://{addr}/frames"))
        .await
        .unwrap();
    let h: serde_json::Value = match next_msg(&mut ws).await {
        Message::Text(t) => serde_json::from_str(&t).unwrap(),
        other => panic!("header first, got {other:?}"),
    };
    assert_eq!(
        (&h["x0"], &h["width"], &h["height"]),
        (&32.into(), &32.into(), &36.into())
    );
    for _ in 0..5 {
        let Message::Binary(b) = next_msg(&mut ws).await else {
            continue;
        };
        let f = Frame::parse(&b).unwrap();
        assert!(f
            .au
            .chunks(32 * 36)
            .enumerate()
            .all(|(p, plane)| plane.iter().all(|v| *v == [16, 128, 128][p])));
    }
    cancel.cancel();
}

/// A tile whose renderer is up and has sent no frame is drawn black inside the region,
/// which the region's header cannot show: the coordinator's poster must refuse that frame.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_poster_refuses_a_region_with_a_black_tile() {
    let epoch = now_ms() - 10_000;
    // The whole 128 x 72 image as two halves; `from_k` of the right one's renderer says
    // when it starts to draw.
    let aggregate = |right_from_k: i64| async move {
        let mut tiles = Vec::new();
        for (i, from_k) in [(0u32, i64::MIN), (1, right_from_k)] {
            let url = start_tile(FakeTile {
                header: Header {
                    codec: "raw".into(),
                    width: 64,
                    height: 72,
                    full_width: 128,
                    full_height: 72,
                    x0: 64 * i,
                    y0: 0,
                    fps: FPS,
                    crop: Crop::default(),
                },
                id_u: 60 + 30 * i as u8,
                epoch,
                queries: Arc::default(),
                from_k,
                switch: None,
                lag_ms: 0.0,
                silent_from: never(),
            })
            .await;
            tiles.push(TileSpec {
                id: format!("slot-{}", i + 1),
                rect: Rect {
                    x: 0.5 * i as f64,
                    y: 0.0,
                    w: 0.5,
                    h: 1.0,
                },
                url: Some(url),
            });
        }
        let shared = Shared::new();
        shared.set_layout(Layout {
            epoch_unix_ms: epoch,
            image_aspect: 16.0 / 9.0,
            region: Rect {
                x: 0.0,
                y: 0.0,
                w: 1.0,
                h: 1.0,
            },
            tiles,
            generation: 1,
            from_frame: 0,
            admit_keys: Vec::new(),
        });
        let cancel = CancellationToken::new();
        let opts = Options {
            image_height: 72,
            // Longer than the test, so a viewer's replay always holds the frame at `at`.
            encode: EncodeParams {
                keyint: FPS * 600,
                ..Default::default()
            },
            ..Options::default()
        };
        tokio::spawn(run(shared.clone(), Arc::new(Raw), opts, cancel.clone()));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, router(shared)).await.unwrap() });
        (format!("ws://{addr}/frames"), cancel.drop_guard())
    };
    let (whole, _a) = aggregate(i64::MIN).await;
    let (holed, _b) = aggregate(i64::MAX).await;
    // Each is read once its picture shows the tiles whose renderers draw, at a time half a
    // second past that frame.
    let read = |url: String, right_u: u8| async move {
        let (mut ws, _) = fcvm::tls_provider::ws_connect(&url).await.unwrap();
        let drawn_t = loop {
            let Message::Binary(b) = next_msg(&mut ws).await else {
                continue;
            };
            let f = Frame::parse(&b).unwrap();
            let pic = Picture {
                width: 128,
                height: 72,
                data: f.au,
            };
            if pic.get(0, 0)[1] == 60 && pic.get(64, 0)[1] == right_u {
                break f.t;
            }
        };
        let at = drawn_t + 0.5;
        tokio::time::timeout(
            Duration::from_secs(120),
            poster::compose(
                std::slice::from_ref(&url),
                None,
                &Raw,
                at,
                Duration::from_secs(120),
            ),
        )
        .await
        .expect("compose")
    };
    read(whole, 90)
        .await
        .expect("a region with every tile drawn");
    assert!(
        read(holed, 128).await.is_err(),
        "a region with a black tile made a poster"
    );
}

/// A new layout generation (the region re-tiled) keeps the old composite until every tile
/// of the new generation has delivered a frame at or after the generation's frame, then
/// swaps them all at once: no frame mixes the generations, no new tile is drawn black for
/// want of its first frame, and a stream that changes height at that frame is followed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_generation_replaces_the_old_composite_all_at_once() {
    new_generation(false).await;
}

/// The same in the broadcast, whose old composite goes on past the generation's frame until the
/// new one is ready: the new one follows at the next slot, and the place the moved tile left
/// keeps its last picture.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_broadcasts_old_composite_goes_on_until_the_new_one_is_ready() {
    new_generation(true).await;
}

async fn new_generation(old_until_ready: bool) {
    let epoch = now_ms() - 10_000;
    let queries = Arc::new(Mutex::new(Vec::new()));
    let head = |y0: u32, h: u32| Header {
        codec: "raw".into(),
        width: 64,
        height: h,
        full_width: 128,
        full_height: 72,
        x0: 0,
        y0,
        fps: FPS,
        crop: Crop {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
    };
    let tile = |header: Header, id_u: u8, from_k: i64, switch: Option<(i64, Header)>| FakeTile {
        header,
        id_u,
        epoch,
        queries: queries.clone(),
        from_k,
        switch,
        lag_ms: 0.0,
        silent_from: never(),
    };
    let region = Rect {
        x: 0.0,
        y: 0.0,
        w: 0.5,
        h: 1.0,
    };
    let layout = |generation: u64, from_frame: i64, tiles: Vec<(&str, Rect, String)>| Layout {
        epoch_unix_ms: epoch,
        image_aspect: 16.0 / 9.0,
        region,
        tiles: tiles
            .into_iter()
            .map(|(id, rect, url)| TileSpec {
                id: id.into(),
                rect,
                url: Some(url),
            })
            .collect(),
        generation,
        from_frame,
        admit_keys: Vec::new(),
    };
    let shared = Shared::new();
    // Slot a draws the whole region until frame F, then the top half (its renderer sends a
    // new header with the new height on the same stream); F is 2 s ahead.
    let now_k = ((now_ms() - epoch) as f64 * FPS as f64 / 1000.0) as i64;
    let f = now_k + 60;
    let a = start_tile(tile(head(0, 72), 60, i64::MIN, Some((f, head(0, 36))))).await;
    shared.set_layout(layout(1, 0, vec![("slot-a", region, a.clone())]));
    let cancel = CancellationToken::new();
    let opts = Options {
        image_height: 72,
        old_until_ready,
        encode: EncodeParams {
            keyint: 15,
            ..Default::default()
        },
        ..Options::default()
    };
    tokio::spawn(run(shared.clone(), Arc::new(Raw), opts, cancel.clone()));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let s2 = shared.clone();
    tokio::spawn(async move { axum::serve(l, router(s2)).await.unwrap() });
    let (mut ws, _) = fcvm::tls_provider::ws_connect(format!("ws://{addr}/frames"))
        .await
        .unwrap();
    let header = |m: Message| -> serde_json::Value {
        match m {
            Message::Text(t) => serde_json::from_str(&t).unwrap(),
            other => panic!("a header, got {other:?}"),
        }
    };
    assert_eq!(
        header(next_msg(&mut ws).await)["tiles"],
        serde_json::json!(["slot-a"])
    );
    // Generation 2 splits the region into top and bottom at frame F; the bottom tile's
    // renderer only starts streaming half a second after F.
    let half = |y: f64| Rect {
        x: 0.0,
        y,
        w: 0.5,
        h: 0.5,
    };
    let c = start_tile(tile(head(36, 36), 120, f + 15, None)).await;
    shared.set_layout(layout(
        2,
        f,
        vec![("slot-a", half(0.0), a), ("slot-c", half(0.5), c)],
    ));
    let mut old_ts = Vec::new();
    loop {
        match next_msg(&mut ws).await {
            Message::Binary(bytes) => {
                let frame = Frame::parse(&bytes).unwrap();
                old_ts.push(frame.t);
                let pic = Picture {
                    width: 64,
                    height: 72,
                    data: frame.au,
                };
                // Before the generation's frame its tile may not have connected yet.
                for y in [10, 50] {
                    if (frame.t * FPS as f64).round() < f as f64 {
                        break;
                    }
                    assert_eq!(pic.get(10, y)[1], 60, "the old composite at {}", frame.t);
                }
            }
            m => {
                assert_eq!(header(m)["tiles"], serde_json::json!(["slot-a", "slot-c"]));
                break;
            }
        }
    }
    let k_of = |t: f64| (t * FPS as f64).round() as i64;
    assert!(
        old_until_ready || old_ts.iter().all(|t| k_of(*t) < f),
        "the old generation ran past its last frame {}: {:?}",
        f - 1,
        old_ts
    );
    let last_old = old_ts.last().map(|t| k_of(*t));
    if !old_until_ready {
        assert_eq!(
            last_old,
            Some(f - 1),
            "the old composite is kept up to the new generation's frame"
        );
    }
    let Message::Binary(bytes) = next_msg(&mut ws).await else {
        panic!("a frame after the new header")
    };
    let first = Frame::parse(&bytes).unwrap();
    assert!(
        k_of(first.t) >= f + 15,
        "the new generation started at {} before its right tile's first frame {}",
        k_of(first.t),
        f + 15
    );
    if old_until_ready {
        assert_eq!(last_old, Some(k_of(first.t) - 1), "a slot is missing");
    }
    assert!(first.key, "the new generation starts at a keyframe");
    let pic = Picture {
        width: 64,
        height: 72,
        data: first.au,
    };
    assert_eq!(
        pic.get(10, 10)[1],
        60,
        "the top tile: the same stream at its new height"
    );
    assert_eq!(
        pic.get(10, 50)[1],
        120,
        "the bottom tile of the new generation, not black"
    );
    // The aggregator asked each stream for its tile's height in its own generation.
    let hs: Vec<String> = queries
        .lock()
        .unwrap()
        .iter()
        .filter_map(|q| q.get("h").cloned())
        .collect();
    assert!(
        hs.contains(&"72".to_string()) && hs.contains(&"36".to_string()),
        "{hs:?}"
    );
    cancel.cancel();
}

/// A re-tile whose tiles all stream already starts the new composite at the generation's
/// frame exactly, the frame after the old composite's last, even when one renderer runs
/// 200 ms behind the others: no slot of the image is skipped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_re_tile_of_streaming_tiles_skips_no_slot() {
    re_tile_skips_no_slot(Options::default().late, false).await;
}

/// A re-tile that drops a tile gone silent skips no slot either, though the old composite is
/// by then the whole wait (the broadcast's 500 ms) behind the new one's first frame.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_re_tile_away_from_a_silent_tile_skips_no_slot() {
    re_tile_skips_no_slot(Duration::from_millis(500), true).await;
}

/// Re-tile two streaming tiles, the second 200 ms behind; with `silent` the second stops
/// sending 10 slots before the new generation's frame, which leaves its place dark.
async fn re_tile_skips_no_slot(late: Duration, silent: bool) {
    let epoch = now_ms() - 10_000;
    let queries = Arc::new(Mutex::new(Vec::new()));
    let head = |x0: u32, w: u32| Header {
        codec: "raw".into(),
        width: w,
        height: 72,
        full_width: 128,
        full_height: 72,
        x0,
        y0: 0,
        fps: FPS,
        crop: Crop {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
    };
    let silent_from = never();
    let tile = |header: Header, id_u: u8, lag_ms: f64| FakeTile {
        header,
        id_u,
        epoch,
        queries: queries.clone(),
        from_k: i64::MIN,
        switch: None,
        lag_ms,
        silent_from: if lag_ms > 0.0 {
            silent_from.clone()
        } else {
            never()
        },
    };
    let region = Rect {
        x: 0.0,
        y: 0.0,
        w: 0.5,
        h: 1.0,
    };
    let half = |x: f64| Rect {
        x,
        y: 0.0,
        w: 0.25,
        h: 1.0,
    };
    let a = start_tile(tile(head(0, 32), 60, 0.0)).await;
    let b = start_tile(tile(head(32, 32), 90, 200.0)).await;
    let spec = |id: &str, rect: Rect, url: &str| TileSpec {
        id: id.into(),
        rect,
        url: Some(url.into()),
    };
    let shared = Shared::new();
    shared.set_layout(Layout {
        epoch_unix_ms: epoch,
        image_aspect: 16.0 / 9.0,
        region,
        tiles: vec![
            spec("slot-a", half(0.0), &a),
            spec("slot-b", half(0.25), &b),
        ],
        generation: 1,
        from_frame: 0,
        admit_keys: Vec::new(),
    });
    let cancel = CancellationToken::new();
    let opts = Options {
        image_height: 72,
        late,
        encode: EncodeParams {
            keyint: 15,
            ..Default::default()
        },
        ..Options::default()
    };
    tokio::spawn(run(shared.clone(), Arc::new(Raw), opts, cancel.clone()));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let s2 = shared.clone();
    tokio::spawn(async move { axum::serve(l, router(s2)).await.unwrap() });
    let (mut ws, _) = fcvm::tls_provider::ws_connect(format!("ws://{addr}/frames"))
        .await
        .unwrap();
    assert!(matches!(next_msg(&mut ws).await, Message::Text(_)));
    // The same tiles in a new generation (as a re-tile elsewhere on the wall makes one).
    let f = ((now_ms() - epoch) as f64 * FPS as f64 / 1000.0) as i64 + 45;
    let mut second = spec("slot-b", half(0.25), &b);
    if silent {
        silent_from.store(f - 10, Ordering::SeqCst);
        second.url = None;
    }
    shared.set_layout(Layout {
        epoch_unix_ms: epoch,
        image_aspect: 16.0 / 9.0,
        region,
        tiles: vec![spec("slot-a", half(0.0), &a), second],
        generation: 2,
        from_frame: f,
        admit_keys: Vec::new(),
    });
    let k_of = |t: f64| (t * FPS as f64).round() as i64;
    let mut last_old = None;
    while let Message::Binary(bytes) = next_msg(&mut ws).await {
        last_old = Some(k_of(Frame::parse(&bytes).unwrap().t));
    }
    let Message::Binary(bytes) = next_msg(&mut ws).await else {
        panic!("a frame after the new header")
    };
    let first_new = k_of(Frame::parse(&bytes).unwrap().t);
    assert_eq!(
        last_old,
        Some(f - 1),
        "the old composite runs to the frame before"
    );
    assert_eq!(
        first_new, f,
        "the new composite starts at the generation's frame"
    );
    cancel.cancel();
}

/// Renderers that go and come back (tiles restarted), in layouts of the same generation, change
/// their own tiles and nothing else: the stream goes on under the header it has, sends every
/// slot once and in order, and draws the picture of the tile that stayed in each. A tile is black
/// while it has no URL, and then its renderer is drawn: at another URL, two tiles together, and
/// one of them at the URL it had.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tiles_that_return_do_not_interrupt_the_stream() {
    let epoch = now_ms() - 10_000;
    let queries = Arc::new(Mutex::new(Vec::new()));
    let tile = |x0: u32, id_u: u8| FakeTile {
        header: Header {
            codec: "raw".into(),
            width: 16,
            height: 72,
            full_width: 128,
            full_height: 72,
            x0,
            y0: 0,
            fps: FPS,
            crop: Crop {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
        },
        id_u,
        epoch,
        queries: queries.clone(),
        from_k: i64::MIN,
        switch: None,
        lag_ms: 0.0,
        silent_from: never(),
    };
    let a = start_tile(tile(0, 60)).await;
    let b = start_tile(tile(16, 90)).await;
    let b2 = start_tile(tile(16, 200)).await;
    let c = start_tile(tile(32, 100)).await;
    let c2 = start_tile(tile(32, 210)).await;
    let rect = |x: f64, w: f64| Rect {
        x,
        y: 0.0,
        w,
        h: 1.0,
    };
    let layout = |urls: [Option<&String>; 2]| Layout {
        epoch_unix_ms: epoch,
        image_aspect: 16.0 / 9.0,
        region: rect(0.0, 0.375),
        tiles: [Some(&a), urls[0], urls[1]]
            .into_iter()
            .enumerate()
            .map(|(i, url)| TileSpec {
                id: format!("slot-{i}"),
                rect: rect(i as f64 / 8.0, 0.125),
                url: url.cloned(),
            })
            .collect(),
        generation: 1,
        from_frame: 0,
        admit_keys: Vec::new(),
    };
    let shared = Shared::new();
    shared.set_layout(layout([Some(&b), Some(&c)]));
    let cancel = CancellationToken::new();
    let opts = Options {
        image_height: 72,
        late: Duration::from_millis(500),
        ..Options::default()
    };
    tokio::spawn(run(shared.clone(), Arc::new(Raw), opts, cancel.clone()));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let s2 = shared.clone();
    tokio::spawn(async move { axum::serve(l, router(s2)).await.unwrap() });
    let (mut ws, _) = fcvm::tls_provider::ws_connect(format!("ws://{addr}/frames"))
        .await
        .unwrap();
    assert!(matches!(next_msg(&mut ws).await, Message::Text(_)));
    // The two tiles' URLs, and what their places then show: their renderers' U values, or black.
    const BLACK_U: u8 = 128;
    let mut last: Option<i64> = None;
    for (urls, shows) in [
        ([Some(&b), Some(&c)], [90, 100]),
        ([None, Some(&c)], [BLACK_U, 100]),
        ([Some(&b2), Some(&c)], [200, 100]),
        ([None, None], [BLACK_U; 2]),
        ([Some(&b2), Some(&c2)], [200, 210]),
    ] {
        shared.set_layout(layout(urls));
        let mut in_a_row = 0;
        while in_a_row < 10 {
            let Message::Binary(bytes) = next_msg(&mut ws).await else {
                panic!("a new header: the stream was started again");
            };
            let f = Frame::parse(&bytes).unwrap();
            let k = (f.t * FPS as f64).round() as i64;
            let pic = Picture {
                width: 48,
                height: 72,
                data: f.au,
            };
            if let Some(last) = last {
                assert_eq!(k, last + 1, "a slot skipped or sent twice");
                assert_eq!(
                    pic.get(10, 10)[..2],
                    [20 + (k % 200) as u8, 60],
                    "slot {k}: the tile that stayed"
                );
            }
            in_a_row = match [pic.get(24, 10)[1], pic.get(40, 10)[1]] == shows {
                true => in_a_row + 1,
                false => 0,
            };
            // The stream's first slots can come before all tiles do.
            if last.is_some() || in_a_row == 5 {
                last = Some(k);
            }
        }
    }
    cancel.cancel();
}

/// A renderer across a re-tile (fleet/PROTOCOL.md, "Layout generations"): it reads a height
/// under the rectangle it draws at that moment, and at frame `k` moves to its new rectangle
/// keeping the whole image as tall as it was.
#[derive(Clone)]
struct MovingTile {
    from: Rect,
    to: Rect,
    k: i64,
    id_u: u8,
    epoch: u64,
    /// The newest header sent on each stream, in the order the streams were opened.
    sent: Arc<Mutex<Vec<Option<Header>>>>,
}

impl MovingTile {
    fn header(&self, rect: Rect, h: u32) -> Header {
        let full_height = (h as f64 / rect.h).round() as u32;
        let full_width = (full_height as f64 * 16.0 / 9.0).round() as u32;
        Header {
            codec: "raw".into(),
            width: ((rect.w * full_width as f64).round() as u32 + 1) & !1,
            height: h,
            full_width,
            full_height,
            x0: (rect.x * full_width as f64).round() as u32,
            y0: (rect.y * full_height as f64).round() as u32,
            fps: FPS,
            crop: Crop::default(),
        }
    }
}

async fn moving_tile_ws(
    ws: WebSocketUpgrade,
    Query(q): Query<HashMap<String, String>>,
    State(t): State<MovingTile>,
) -> impl IntoResponse {
    let h: u32 = q["h"].parse().unwrap();
    ws.on_upgrade(move |s| serve_moving_tile(s, t, h))
}

async fn serve_moving_tile(s: WebSocket, t: MovingTile, mut h: u32) {
    let (mut tx, mut rx) = s.split();
    let mut k = ((now_ms() - t.epoch) as f64 * FPS as f64 / 1000.0).ceil() as i64;
    let mut moved = k >= t.k;
    let mut shown: Option<Header> = None;
    let stream = {
        let mut sent = t.sent.lock().unwrap();
        sent.push(None);
        sent.len() - 1
    };
    loop {
        let due = t.epoch as f64 + k as f64 * 1000.0 / FPS as f64;
        let wait = Duration::from_micros(((due - now_ms() as f64).max(0.0) * 1000.0) as u64);
        let slot = tokio::time::sleep(wait);
        tokio::pin!(slot);
        loop {
            tokio::select! {
                m = rx.next() => match m {
                    Some(Ok(AxMessage::Text(m))) => {
                        let m: serde_json::Value = serde_json::from_str(&m).unwrap();
                        h = m["h"].as_u64().unwrap() as u32;
                    }
                    Some(Ok(_)) => {}
                    _ => return,
                },
                () = &mut slot => break,
            }
        }
        if k >= t.k && !moved {
            moved = true;
            let full = t.header(t.from, h).full_height;
            h = ((full as f64 * t.to.h).round() as u32 + 1) & !1;
        }
        let header = t.header(if moved { t.to } else { t.from }, h);
        if shown.as_ref() != Some(&header) {
            let text = serde_json::to_string(&header).unwrap();
            if tx.send(AxMessage::Text(text.into())).await.is_err() {
                return;
            }
            t.sent.lock().unwrap()[stream] = Some(header.clone());
            shown = Some(header.clone());
        }
        let f = Frame {
            key: true,
            width: header.width as u16,
            height: header.height as u16,
            t: k as f64 / FPS as f64,
            number: k as u32,
            au: tile_picture(&header, t.id_u, k).data,
        };
        if tx.send(AxMessage::Binary(f.encode().into())).await.is_err() {
            return;
        }
        k += 1;
    }
}

/// A new layout's streams are opened while the renderers still draw the old one, so the
/// height in the URL is read under the old rectangle. Each stream still ends at its tile's
/// size in the region's image, and the new composite has every tile over its whole cell from
/// its first frame, whether its rectangle grew or shrank.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_re_tile_leaves_every_tile_at_the_size_of_its_cell() {
    let epoch = now_ms() - 10_000;
    let f = ((now_ms() - epoch) as f64 * FPS as f64 / 1000.0) as i64 + 45;
    let rect = |y: f64, h: f64| Rect {
        x: 0.0,
        y,
        w: 0.5,
        h,
    };
    let (top, bottom) = (rect(0.0, 0.5), rect(0.5, 0.5));
    let mut tiles = Vec::new();
    let mut sent = Vec::new();
    for (id, from, to, id_u) in [
        ("slot-a", rect(0.0, 1.0 / 3.0), top, 60),
        ("slot-b", rect(1.0 / 3.0, 2.0 / 3.0), bottom, 90),
    ] {
        let t = MovingTile {
            from,
            to,
            k: f,
            id_u,
            epoch,
            sent: Arc::default(),
        };
        sent.push(t.sent.clone());
        let app = Router::new()
            .route("/frames", get(moving_tile_ws))
            .with_state(t);
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        tiles.push((id, from, to, format!("ws://{a}/frames")));
    }
    let layout = |generation: u64, from_frame: i64, new: bool| Layout {
        epoch_unix_ms: epoch,
        image_aspect: 16.0 / 9.0,
        region: rect(0.0, 1.0),
        tiles: tiles
            .iter()
            .map(|(id, from, to, url)| TileSpec {
                id: (*id).into(),
                rect: if new { *to } else { *from },
                url: Some(url.clone()),
            })
            .collect(),
        generation,
        from_frame,
        admit_keys: Vec::new(),
    };
    let shared = Shared::new();
    shared.set_layout(layout(1, 0, false));
    let cancel = CancellationToken::new();
    let opts = Options {
        image_height: 72,
        encode: EncodeParams {
            keyint: 15,
            ..Default::default()
        },
        ..Options::default()
    };
    tokio::spawn(run(shared.clone(), Arc::new(Raw), opts, cancel.clone()));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let s2 = shared.clone();
    tokio::spawn(async move { axum::serve(l, router(s2)).await.unwrap() });
    let (mut ws, _) = fcvm::tls_provider::ws_connect(format!("ws://{addr}/frames"))
        .await
        .unwrap();
    assert!(matches!(next_msg(&mut ws).await, Message::Text(_)));
    shared.set_layout(layout(2, f, true));
    while let Message::Binary(_) = next_msg(&mut ws).await {}
    for n in 0..30 {
        let Message::Binary(bytes) = next_msg(&mut ws).await else {
            panic!("a frame of the new composite")
        };
        let pic = Picture {
            width: 64,
            height: 72,
            data: Frame::parse(&bytes).unwrap().au,
        };
        for y in 0..72 {
            for x in 0..64 {
                let want = if y < 36 { 60 } else { 90 };
                assert_eq!(pic.get(x, y)[1], want, "frame {n} at ({x},{y})");
            }
        }
    }
    for (s, (id, ..)) in sent.iter().zip(&tiles) {
        let sent = s.lock().unwrap().clone();
        assert_eq!(sent.len(), 2, "{id}: a stream for each layout");
        let h = sent[1].clone().expect("a header");
        assert_eq!(
            (h.width, h.height, h.full_height),
            (64, 36, 72),
            "{id} streams at its cell's size"
        );
    }
    cancel.cancel();
}

/// A self-signed certificate for `name`, as the agent's `tls.json` holds it, and the
/// certificate alone (PEM) for a client to trust.
fn cert_file(name: &str) -> (String, String) {
    let ck = rcgen::generate_simple_self_signed(vec![name.to_string()]).unwrap();
    let body = serde_json::json!({"cert": ck.cert.pem(), "key": ck.signing_key.serialize_pem()});
    (body.to_string(), ck.cert.pem())
}

fn trusting(pem: &str) -> Arc<rustls::ClientConfig> {
    use rustls::pki_types::pem::PemObject;
    let mut roots = rustls::RootCertStore::empty();
    for c in rustls::pki_types::CertificateDer::pem_slice_iter(pem.as_bytes()) {
        roots.add(c.unwrap()).unwrap();
    }
    Arc::new(
        rustls::ClientConfig::builder_with_provider(Arc::new(fcvm::tls_provider::provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

/// The admission key of the listener [`open_wss`] opens streams on.
const WSS_KEY: fcvm::fleet::coord::admission::AdmitKey =
    fcvm::fleet::coord::admission::AdmitKey([6; 32]);

/// Open `/frames` at `addr` over TLS as `wss://<name>/frames`, trusting only `pem`, admitted as a
/// viewer of its own. It passes its own connector, so it calls tokio-tungstenite directly.
#[allow(clippy::disallowed_methods)]
async fn open_wss(addr: std::net::SocketAddr, name: &str, pem: &str) -> anyhow::Result<Ws> {
    let tcp = tokio::net::TcpStream::connect(addr).await?;
    let (mut ws, _) = tokio_tungstenite::client_async_tls_with_config(
        format!("wss://{name}:{}/frames", addr.port()),
        tcp,
        None,
        Some(tokio_tungstenite::Connector::Rustls(trusting(pem))),
    )
    .await?;
    let viewer = uuid::Uuid::new_v4().simple().to_string();
    let token = WSS_KEY.direct_token(&viewer, now_ms() / 1000 + 600);
    let first = fcvm::fleet::aggregate::admit_first_message(&token);
    ws.send(Message::Text(first.into())).await?;
    Ok(ws)
}

/// The public listener (`--tls-listen`) serves the region stream with the certificate
/// file's identity and a renewed file to the connections that follow; it does not serve
/// the layout or the stats, which stay on the private listener.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_public_listener_serves_frames_with_tls_and_no_control_routes() {
    use fcvm::fleet::aggregate::public_router;
    use fcvm::fleet::aggregate::tls::{CertFile, TlsListener};
    const NAME: &str = "agg.fleet.test";
    let shared = Shared::new();
    let region = Rect {
        x: 0.5,
        y: 0.0,
        w: 0.5,
        h: 1.0,
    };
    shared.set_layout(Layout {
        epoch_unix_ms: now_ms(),
        image_aspect: 16.0 / 9.0,
        region,
        tiles: vec![TileSpec {
            id: "ec2-1".into(),
            rect: region,
            url: None,
        }],
        generation: 1,
        from_frame: 0,
        admit_keys: vec![WSS_KEY.hex()],
    });
    let cancel = CancellationToken::new();
    let opts = Options {
        image_height: 36,
        ..Options::default()
    };
    tokio::spawn(run(shared.clone(), Arc::new(Raw), opts, cancel.clone()));

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tls.json");
    let (first, first_pem) = cert_file(NAME);
    std::fs::write(&path, &first).unwrap();
    let certs = CertFile::load(&path).unwrap();
    let l = TlsListener::bind("127.0.0.1:0", certs.clone())
        .await
        .unwrap();
    let addr = l.address();
    let app = public_router(shared.clone());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

    let mut ws = open_wss(addr, NAME, &first_pem).await.unwrap();
    let h: serde_json::Value = match next_msg(&mut ws).await {
        Message::Text(t) => serde_json::from_str(&t).unwrap(),
        other => panic!("header first, got {other:?}"),
    };
    assert_eq!((&h["x0"], &h["height"]), (&32.into(), &36.into()));
    assert!(matches!(next_msg(&mut ws).await, Message::Binary(_)));

    let http = |pem: &str| {
        fcvm::tls_provider::client_builder()
            .use_rustls_tls()
            .tls_certs_only([reqwest::Certificate::from_pem(pem.as_bytes()).unwrap()])
            .resolve(NAME, addr)
            .no_proxy()
            .build()
            .unwrap()
    };
    let base = format!("https://{NAME}:{}", addr.port());
    let c = http(&first_pem);
    let r = c.get(format!("{base}/healthz")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.text().await.unwrap(), "ok");
    for (method, path) in [("GET", "/layout"), ("POST", "/layout"), ("GET", "/stats")] {
        let r = c
            .request(method.parse().unwrap(), format!("{base}{path}"))
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 404, "{method} {path} over the public listener");
    }

    // A renewal: the next connection gets the new certificate, and one that trusts only
    // the old certificate is refused.
    let (second, second_pem) = cert_file(NAME);
    std::fs::write(&path, &second).unwrap();
    assert!(certs.reload().unwrap(), "a new file is a new version");
    assert!(!certs.reload().unwrap(), "the same file is not");
    open_wss(addr, NAME, &second_pem).await.unwrap();
    assert!(open_wss(addr, NAME, &first_pem).await.is_err());
    // A file that does not load keeps the version in use.
    std::fs::write(&path, "{}").unwrap();
    assert!(certs.reload().is_err());
    open_wss(addr, NAME, &second_pem).await.unwrap();
    // The stream that was open before the renewal keeps going.
    assert!(matches!(next_msg(&mut ws).await, Message::Binary(_)));
    cancel.cancel();
}

/// A broadcast aggregator runs only while it has a layout: started for one, stopped when
/// the layout goes away (the fleet asleep: nothing to push), and started again for the next.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_supervised_aggregator_that_needs_a_layout_stops_without_one() {
    use fcvm::fleet::aggregate::child::{supervise_with, Supervision};
    let (_held, listen) = test_ports::reserved_port();
    let listen = listen.to_string();
    let (tx, rx) = tokio::sync::watch::channel(None::<Layout>);
    let argv = vec![
        env!("CARGO_BIN_EXE_fcvm").to_string(),
        "fleet".into(),
        "aggregate".into(),
        "--codec".into(),
        "raw".into(),
        "--image-height".into(),
        "36".into(),
    ];
    let sup = tokio::spawn(supervise_with(
        argv,
        listen.clone(),
        rx,
        || {},
        Supervision {
            env: vec![],
            only_with_layout: true,
        },
    ));
    let http = fcvm::tls_provider::client_builder()
        .no_proxy()
        .build()
        .unwrap();
    let healthy = |http: reqwest::Client, listen: String| async move {
        http.get(format!("http://{listen}/healthz"))
            .timeout(Duration::from_millis(500))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
    };
    let until = |want: bool| {
        let http = http.clone();
        let listen = listen.clone();
        async move {
            for _ in 0..200 {
                if healthy(http.clone(), listen.clone()).await == want {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!(
                "the aggregator never became {}",
                if want { "healthy" } else { "stopped" }
            );
        }
    };
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        !healthy(http.clone(), listen.clone()).await,
        "started without a layout"
    );
    let layout = Layout {
        epoch_unix_ms: now_ms(),
        image_aspect: 16.0 / 9.0,
        region: Rect {
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
        },
        // One black tile, which the stats name once the layout runs.
        tiles: vec![TileSpec {
            id: "posted".into(),
            rect: Rect {
                x: 0.0,
                y: 0.0,
                w: 1.0,
                h: 1.0,
            },
            url: None,
        }],
        generation: 0,
        from_frame: 0,
        admit_keys: Vec::new(),
    };
    tx.send(Some(layout.clone())).unwrap();
    until(true).await;
    // The supervisor posts the layout once the child answers.
    let mut tile = serde_json::Value::Null;
    for _ in 0..100 {
        let stats: serde_json::Value = http
            .get(format!("http://{listen}/stats"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        tile = stats["tiles"][0]["id"].clone();
        if !tile.is_null() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(tile, "posted");
    tx.send(None).unwrap();
    until(false).await;
    tx.send(Some(layout)).unwrap();
    until(true).await;
    drop(tx);
    tokio::time::timeout(Duration::from_secs(10), sup)
        .await
        .expect("supervision ends with its layouts")
        .unwrap();
}

/// The test's own fcvm dies with the test (SIGKILL on the parent's death, the parent rechecked
/// after the fork), as tests/common/mod.rs::set_test_pdeathsig does for the VM tests.
fn arm_test_pdeathsig(cmd: &mut tokio::process::Command) {
    let parent = std::process::id() as libc::pid_t;
    // SAFETY: two async-signal-safe calls in the forked child; nothing allocated.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}

/// The push's ffmpeg dies with its aggregator (PR_SET_PDEATHSIG), whatever ffmpeg is
/// doing: a SIGKILL to the aggregator (the supervisor's stop) leaves no ingest child behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_push_child_dies_with_its_aggregator() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("ffmpeg.pid");
    let fake = dir.path().join("ffmpeg");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\necho $$ > {}\nexec sleep 600\n",
            pid_file.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (_held, listen) = test_ports::reserved_port();
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_fcvm"));
    cmd.args([
        "fleet",
        "aggregate",
        "--codec",
        "raw",
        "--image-height",
        "36",
    ])
    .args(["--listen", &listen.to_string()])
    .arg("--ffmpeg")
    .arg(&fake)
    .args(["--push-url-env", "TEST_PUSH_URL"])
    .env("TEST_PUSH_URL", "rtmps://ingest.example/app/k")
    .kill_on_drop(true);
    arm_test_pdeathsig(&mut cmd);
    let mut agg = cmd.spawn().unwrap();
    let pid = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(s) = std::fs::read_to_string(&pid_file) {
                if let Ok(p) = s.trim().parse::<i32>() {
                    return p;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the push started its ffmpeg");
    let alive = |p: i32| unsafe { libc::kill(p, 0) } == 0;
    assert!(alive(pid));
    agg.start_kill().unwrap();
    agg.wait().await.unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while alive(pid) {
        // A zombie still answers kill(0) until its new parent reaps it; its state says.
        let state = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        if state.split_whitespace().nth(2) == Some("Z") {
            break;
        }
        if std::time::Instant::now() > deadline {
            unsafe { libc::kill(pid, libc::SIGKILL) };
            panic!("the push's ffmpeg outlived its aggregator");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Every fcvm this file starts by hand dies with the test process (PR_SET_PDEATHSIG), as the
/// repository's per-hop teardown rule asks: nextest's SIGKILL skips kill_on_drop.
#[test]
fn every_fcvm_this_file_spawns_dies_with_the_test() {
    let src = include_str!("test_fleet_aggregate.rs");
    let needle = concat!("Command::new(env!(\"CARGO_BIN_", "EXE_fcvm\"))");
    let mut found = 0;
    for (i, _) in src.match_indices(needle) {
        found += 1;
        let after: String = src[i..].lines().take(16).collect::<Vec<_>>().join("\n");
        assert!(
            after.contains("arm_test_pdeathsig"),
            "a spawn without a parent-death signal:\n{after}"
        );
    }
    assert!(found > 0, "the check found no spawn to look at");
}

/// With the coordinator's admission keys in its layout, the aggregator's public `/frames`
/// streams only to a request with a direct token made with one of them, and its own tile
/// subscriptions carry such a token (the renderers check it too).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_admission_keys_frames_need_a_direct_token_and_tiles_get_one() {
    use fcvm::fleet::aggregate::public_router;
    use fcvm::fleet::coord::admission::AdmitKey;
    let key = AdmitKey([9; 32]);
    let epoch = now_ms() - 5_000;
    let queries = Arc::new(Mutex::new(Vec::new()));
    let tile = FakeTile {
        header: Header {
            codec: "raw".into(),
            width: 64,
            height: 36,
            full_width: 64,
            full_height: 36,
            x0: 0,
            y0: 0,
            fps: FPS,
            crop: Crop::default(),
        },
        id_u: 50,
        epoch,
        queries: queries.clone(),
        from_k: i64::MIN,
        switch: None,
        lag_ms: 0.0,
        silent_from: never(),
    };
    let url = start_tile(tile).await;
    let whole = Rect {
        x: 0.0,
        y: 0.0,
        w: 1.0,
        h: 1.0,
    };
    let shared = Shared::new();
    shared.set_layout(Layout {
        epoch_unix_ms: epoch,
        image_aspect: 16.0 / 9.0,
        region: whole,
        tiles: vec![TileSpec {
            id: "slot-1".into(),
            rect: whole,
            url: Some(url),
        }],
        generation: 0,
        from_frame: 0,
        admit_keys: vec![key.hex()],
    });
    let cancel = CancellationToken::new();
    let opts = Options {
        image_height: 36,
        ..Options::default()
    };
    tokio::spawn(run(shared.clone(), Arc::new(Raw), opts, cancel.clone()));
    // The tile was subscribed, with no token in its URL (its token is the first message:
    // `each_tile_reconnect_carries_a_token_made_for_it`).
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let asked = loop {
        if let Some(q) = queries.lock().unwrap().first().cloned() {
            break q;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the tile was never subscribed"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(
        !asked.contains_key("admit"),
        "a token in the URL: {asked:?}"
    );
    // The public listener: closed with 1008 without a first message that carries a token
    // made with the key, served with one. A token in the URL is not read.
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, public_router(shared)).await.unwrap() });
    let good = key.direct_token("v-1", now_ms() / 1000 + 600);
    let forged = AdmitKey([1; 32]).direct_token("v-9", now_ms() / 1000 + 600);
    let first =
        |token: Option<String>| token.map(|t| fcvm::fleet::aggregate::admit_first_message(&t));
    for (url, msg) in [
        (format!("ws://{addr}/frames"), None),
        (format!("ws://{addr}/frames?admit={good}"), None),
        (format!("ws://{addr}/frames"), first(Some(forged.clone()))),
        (
            format!("ws://{addr}/frames"),
            Some(r#"{"h":540}"#.to_string()),
        ),
    ] {
        let (mut ws, _) = fcvm::tls_provider::ws_connect(&url).await.unwrap();
        if let Some(m) = &msg {
            ws.send(Message::Text(m.clone().into())).await.unwrap();
        }
        match tokio::time::timeout(Duration::from_secs(10), ws.next()).await {
            Ok(Some(Ok(Message::Close(Some(f))))) => {
                assert_eq!(u16::from(f.code), 1008, "{url} {msg:?}")
            }
            other => panic!("{url} {msg:?}: not closed with 1008: {other:?}"),
        }
    }
    let (mut ws, _) = fcvm::tls_provider::ws_connect(format!("ws://{addr}/frames"))
        .await
        .unwrap();
    ws.send(Message::Text(first(Some(good)).unwrap().into()))
        .await
        .unwrap();
    assert!(matches!(next_msg(&mut ws).await, Message::Text(_)));
    cancel.cancel();
}

/// A tile that drops its stream is subscribed again with a fresh token, not the one made when
/// the layout arrived: a token expires after 10 minutes, and a tile that drops after that
/// would be refused for as long as the layout stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_tile_reconnect_carries_a_token_made_for_it() {
    use fcvm::fleet::coord::admission::AdmitKey;
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let s2 = seen.clone();
    async fn drop_at_once(
        ws: WebSocketUpgrade,
        Query(q): Query<HashMap<String, String>>,
        State(seen): State<Arc<Mutex<Vec<String>>>>,
    ) -> impl IntoResponse {
        assert!(!q.contains_key("admit"), "a token in the URL");
        // The token is the subscription's first message.
        ws.on_upgrade(move |mut s| async move {
            let first = match s.recv().await {
                Some(Ok(AxMessage::Text(t))) => {
                    fcvm::fleet::aggregate::admit_message(&t).unwrap_or_default()
                }
                _ => String::new(),
            };
            seen.lock().unwrap().push(first);
        })
    }
    let app = Router::new()
        .route("/frames", get(drop_at_once))
        .with_state(s2);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let whole = Rect {
        x: 0.0,
        y: 0.0,
        w: 1.0,
        h: 1.0,
    };
    let shared = Shared::new();
    shared.set_layout(Layout {
        epoch_unix_ms: now_ms(),
        image_aspect: 16.0 / 9.0,
        region: whole,
        tiles: vec![TileSpec {
            id: "slot-1".into(),
            rect: whole,
            url: Some(format!("ws://{a}/frames")),
        }],
        generation: 0,
        from_frame: 0,
        admit_keys: vec![AdmitKey([4; 32]).hex()],
    });
    let cancel = CancellationToken::new();
    tokio::spawn(run(
        shared.clone(),
        Arc::new(Raw),
        Options {
            image_height: 36,
            ..Options::default()
        },
        cancel.clone(),
    ));
    // Reconnects come every 250 ms; tokens name their expiry to the second, so 2.5 s of
    // reconnects made at their own moment hold more than one.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    cancel.cancel();
    let seen = seen.lock().unwrap().clone();
    assert!(seen.len() >= 4, "{} subscriptions", seen.len());
    assert!(
        seen.iter().all(|t| !t.is_empty()),
        "a subscription without a token"
    );
    assert!(
        seen.iter()
            .all(|t| fcvm::fleet::coord::admission::direct_token_valid(
                &[AdmitKey([4; 32])],
                t,
                now_ms() / 1000
            )),
        "a token the key does not validate"
    );
    let distinct: std::collections::BTreeSet<&String> = seen.iter().collect();
    assert!(
        distinct.len() >= 2,
        "every reconnect reused the first token"
    );
    // One viewer for the reader's every reconnect (a reconnect replaces its own stale stream),
    // named as an aggregator, which a renderer serves q=hi, and unique to this reader (another
    // aggregator reading the tile must not replace it).
    let viewers: std::collections::BTreeSet<&str> = seen
        .iter()
        .filter_map(|t| fcvm::fleet::coord::admission::direct_token_viewer(t))
        .collect();
    assert_eq!(viewers.len(), 1, "{viewers:?}");
    let name = viewers.into_iter().next().unwrap();
    assert!(
        name.len() > "aggregator-".len() && name.starts_with("aggregator-"),
        "{name}"
    );
    assert_ne!(
        fcvm::fleet::aggregate::subscriber_name(),
        fcvm::fleet::aggregate::subscriber_name()
    );
}

/// Before its first layout an aggregator has no key to admit anyone with, so its public listener
/// opens no socket.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_public_listener_serves_nothing_before_the_first_layout() {
    use fcvm::fleet::aggregate::public_router;
    let shared = Shared::new();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let app = shared.clone();
    tokio::spawn(async move { axum::serve(l, public_router(app)).await.unwrap() });
    let refused = |r: Result<_, tokio_tungstenite::tungstenite::Error>| match r {
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
            resp.status().is_client_error() || resp.status().is_server_error()
        }
        _ => false,
    };
    assert!(refused(
        fcvm::tls_provider::ws_connect(format!("ws://{addr}/frames")).await
    ));
    let whole = Rect {
        x: 0.0,
        y: 0.0,
        w: 1.0,
        h: 1.0,
    };
    shared.set_layout(Layout {
        epoch_unix_ms: now_ms(),
        image_aspect: 16.0 / 9.0,
        region: whole,
        tiles: vec![],
        generation: 0,
        from_frame: 0,
        admit_keys: vec![WSS_KEY.hex()],
    });
    assert!(
        fcvm::tls_provider::ws_connect(format!("ws://{addr}/frames"))
            .await
            .is_ok()
    );
}

/// The public listener streams once per viewer: a newer stream with a token naming the same
/// viewer (a reload, or the page's refreshed token) closes the older with 1008, and other
/// viewers keep theirs. Past its cap a new viewer is closed with 1013; a viewer that already
/// streams still replaces its own. Without an admission key it serves nobody.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_public_listener_streams_once_per_viewer_and_up_to_its_cap() {
    use fcvm::fleet::aggregate::{admit_first_message, public_router};
    use fcvm::fleet::coord::admission::AdmitKey;
    type Ws = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    let key = AdmitKey([9; 32]);
    let whole = Rect {
        x: 0.0,
        y: 0.0,
        w: 1.0,
        h: 1.0,
    };
    let layout = |admit_keys: Vec<String>| Layout {
        epoch_unix_ms: now_ms(),
        image_aspect: 16.0 / 9.0,
        region: whole,
        tiles: vec![],
        generation: 0,
        from_frame: 0,
        admit_keys,
    };
    let serve = |shared: Arc<Shared>| async move {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, public_router(shared)).await.unwrap() });
        addr
    };
    async fn open(addr: std::net::SocketAddr, token: Option<String>) -> Ws {
        let (mut ws, _) = fcvm::tls_provider::ws_connect(format!("ws://{addr}/frames"))
            .await
            .unwrap();
        if let Some(t) = token {
            ws.send(Message::Text(admit_first_message(&t).into()))
                .await
                .unwrap();
        }
        ws
    }
    async fn closed_with(ws: &mut Ws) -> Option<u16> {
        match tokio::time::timeout(Duration::from_secs(5), ws.next()).await {
            Ok(Some(Ok(Message::Close(Some(f))))) => Some(u16::from(f.code)),
            _ => None,
        }
    }
    async fn still_open(ws: &mut Ws) -> bool {
        tokio::time::timeout(Duration::from_millis(300), ws.next())
            .await
            .is_err()
    }
    async fn until(shared: &Shared, n: usize) {
        for _ in 0..500 {
            if shared.open_streams() == n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{} streams open, not {n}", shared.open_streams());
    }
    let token = |viewer: &str, exp_delta: u64| {
        Some(key.direct_token(viewer, now_ms() / 1000 + 600 + exp_delta))
    };

    let shared = Shared::new();
    shared.set_layout(layout(vec![key.hex()]));
    shared.set_stream_cap(2);
    let addr = serve(shared.clone()).await;
    let mut a = open(addr, token("v-1", 0)).await;
    until(&shared, 1).await;
    // The page's refreshed token: the same viewer, a later expiry.
    let mut a2 = open(addr, token("v-1", 300)).await;
    assert_eq!(
        closed_with(&mut a).await,
        Some(1008),
        "the older stream of v-1"
    );
    until(&shared, 1).await;
    assert!(still_open(&mut a2).await, "the newer stream of v-1");
    let mut b = open(addr, token("v-2", 0)).await;
    until(&shared, 2).await;
    let mut c = open(addr, token("v-3", 0)).await;
    assert_eq!(closed_with(&mut c).await, Some(1013), "past the cap");
    assert_eq!(shared.open_streams(), 2);
    let mut a3 = open(addr, token("v-1", 0)).await;
    assert_eq!(
        closed_with(&mut a2).await,
        Some(1008),
        "at the cap a viewer still replaces its own stream"
    );
    assert!(still_open(&mut b).await && still_open(&mut a3).await);
    drop((a3, b));
    until(&shared, 0).await;

    // A layout without a key, or with none that is one, opens it to nobody.
    for keys in [Vec::new(), vec!["not a key".to_string()]] {
        shared.set_layout(layout(keys.clone()));
        let e = fcvm::tls_provider::ws_connect(format!("ws://{addr}/frames"))
            .await
            .unwrap_err();
        assert!(
            matches!(&e, tokio_tungstenite::tungstenite::Error::Http(r) if r.status() == 503),
            "{keys:?}: {e}"
        );
        assert_eq!(shared.open_streams(), 0);
    }
}
