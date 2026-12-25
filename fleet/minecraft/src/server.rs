//! The tile's HTTP side, the renderer's contract where it applies (fleet/PROTOCOL.md,
//! "Minecraft tile"): `GET /view` (WebSocket, the map and status), `POST /scene` (the agent:
//! the tile's name, the admission keys, who holds it), `GET /health`. Plain HTTP on `PORT` for
//! the host; with `TLS_CERT_FILE` the same routes over TLS on `TLS_PORT` for browsers, the
//! certificate file checked every 2 s and a new version used for later connections.

use crate::admit;
use crate::drive::{self, DriveMsg, MAX_PER_SEC, Outcome};
use crate::tile::{Tile, unix_ms};
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use parking_lot::RwLock;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// The TLS file's pair and token, as last loaded.
#[derive(Default)]
pub struct Tls {
    /// The file itself, in a fleet run.
    pub file: Option<PathBuf>,
    pub config: RwLock<Option<Arc<rustls::ServerConfig>>>,
    pub scene_token: RwLock<Option<String>>,
    pub loads: std::sync::atomic::AtomicU64,
}

#[derive(Clone)]
pub struct App {
    pub tile: Arc<Tile>,
    pub tls: Arc<Tls>,
    /// Whether a scene token is required (a fleet run has a TLS file).
    pub fleet: bool,
}

pub fn router(app: App) -> Router {
    Router::new()
        .route("/view", get(view))
        .route("/scene", post(scene))
        .route("/health", get(health))
        .with_state(app)
}

/// The host-side router: the public one plus `POST /restored`, which the restore hook calls
/// (`fcvm snapshot run --on-restore 'mctile restored'`, before the clone takes connections).
/// A restored tile holds the scene of the VM it was copied from, a fork's source borrower
/// included; this drops it, so nobody drives and, in a fleet run, no view opens until the
/// agent gives the tile its own scene. It takes the scene token, as `POST /scene` does, and is
/// never on TLS.
pub fn local_router(app: App) -> Router {
    router(app.clone()).merge(
        Router::new()
            .route("/restored", post(restored))
            .with_state(app),
    )
}

async fn restored(State(app): State<App>, headers: HeaderMap) -> Response {
    if authorized(&app, &headers).is_err() {
        // The token held is the snapshot's, which the file's may have replaced since.
        if let Some(token) = app.tls.file.as_ref().and_then(|f| scene_token_in(f)) {
            *app.tls.scene_token.write() = Some(token);
        }
        if let Err(r) = authorized(&app, &headers) {
            return *r;
        }
    }
    forget_scene(&app.tile);
    Json(serde_json::json!({"ok": true})).into_response()
}

/// The restore hook's request to the tile on `port`, with the scene token of the TLS file in a
/// fleet run. Plain HTTP/1.1 over loopback; no client library for one request.
pub async fn tell_restored(port: u16, tls_file: Option<&std::path::Path>) -> anyhow::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let auth = match tls_file {
        Some(f) => {
            let token = scene_token_in(f)
                .ok_or_else(|| anyhow::anyhow!("{} holds no scene token", f.display()))?;
            format!("authorization: Bearer {token}\r\n")
        }
        None => String::new(),
    };
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
    s.write_all(format!("POST /restored HTTP/1.1\r\nhost: localhost\r\n{auth}content-length: 0\r\nconnection: close\r\n\r\n").as_bytes()).await?;
    let mut out = String::new();
    s.read_to_string(&mut out).await?;
    anyhow::ensure!(
        out.starts_with("HTTP/1.1 200"),
        "the tile refused: {}",
        out.lines().next().unwrap_or("")
    );
    Ok(())
}

/// The TLS file's scene token now.
pub fn scene_token_in(path: &std::path::Path) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let token = v.get("scene_token")?.as_str()?;
    (!token.is_empty()).then(|| token.to_string())
}

pub fn forget_scene(tile: &Tile) {
    {
        let mut s = tile.scene.write();
        s.driver = None;
        s.driver_until = None;
        s.set = false;
    }
    tile.drive.lock().set_driver(None, None);
}

async fn health(State(app): State<App>) -> Json<serde_json::Value> {
    let mut h = app.tile.health();
    h["tls"] = serde_json::json!({"loaded": app.tls.config.read().is_some(), "loads": app.tls.loads.load(Ordering::Relaxed)});
    Json(h)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SceneBody {
    tile: String,
    generation: u64,
    #[serde(default)]
    admit_keys: Vec<String>,
    #[serde(default)]
    driver: Option<String>,
    #[serde(default)]
    driver_until: Option<u64>,
}

fn authorized(app: &App, headers: &HeaderMap) -> Result<(), Box<Response>> {
    if !app.fleet {
        return Ok(());
    }
    let Some(token) = app.tls.scene_token.read().clone() else {
        return Err(Box::new(
            (StatusCode::SERVICE_UNAVAILABLE, "no scene token yet").into_response(),
        ));
    };
    let got = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    match got {
        Some(g)
            if g.len() == token.len()
                && g.bytes()
                    .zip(token.bytes())
                    .fold(0u8, |a, (x, y)| a | (x ^ y))
                    == 0 =>
        {
            Ok(())
        }
        _ => Err(Box::new(
            (StatusCode::UNAUTHORIZED, "scene token required").into_response(),
        )),
    }
}

async fn scene(State(app): State<App>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    if let Err(r) = authorized(&app, &headers) {
        return *r;
    }
    let b: SceneBody = match serde_json::from_slice(&body) {
        Ok(b) => b,
        Err(e) => return (StatusCode::BAD_REQUEST, format!("scene: {e}")).into_response(),
    };
    if b.tile.is_empty()
        || b.tile.len() > 64
        || b.driver
            .as_ref()
            .is_some_and(|d| d.is_empty() || d.len() > 128)
    {
        return (
            StatusCode::BAD_REQUEST,
            "scene: tile or driver out of range",
        )
            .into_response();
    }
    let keys = match admit::parse_keys(&b.admit_keys) {
        Ok(k) => k,
        Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
    };
    {
        let mut s = app.tile.scene.write();
        s.tile = b.tile;
        s.generation = b.generation;
        s.admit_keys = keys;
        s.driver = b.driver.clone();
        s.driver_until = b.driver_until;
        s.set = true;
    }
    app.tile.drive.lock().set_driver(b.driver, b.driver_until);
    Json(serde_json::json!({"ok": true})).into_response()
}

async fn view(State(app): State<App>, ws: WebSocketUpgrade) -> Response {
    if app.fleet && !app.tile.scene.read().set {
        return (StatusCode::SERVICE_UNAVAILABLE, "no scene yet").into_response();
    }
    // A first message holds a token and a drive message a few keys: nothing on this socket is
    // near 16 KiB, and the default limits (tens of MiB) would let an unadmitted client make the
    // tile buffer that much per socket before its token is read.
    ws.max_message_size(VIEW_MAX_MESSAGE)
        .max_frame_size(VIEW_MAX_MESSAGE)
        .on_upgrade(move |socket| view_socket(app, socket))
}

/// The largest message a view socket takes.
const VIEW_MAX_MESSAGE: usize = 16 * 1024;

fn text(v: serde_json::Value) -> Message {
    Message::Text(v.to_string().into())
}

/// Who the socket acts as, from its first message: the viewer its direct token names, or with
/// no admission keys (a local run) the `viewer` it says; and whether it asks for blocks.
async fn admit_first(app: &App, socket: &mut WebSocket) -> Option<(String, bool)> {
    let first = tokio::time::timeout(Duration::from_secs(5), socket.recv())
        .await
        .ok()??
        .ok()?;
    let Message::Text(t) = first else { return None };
    let v: serde_json::Value = serde_json::from_str(&t).ok()?;
    // The page's 3D view asks for the columns' blocks; the field's reads and an older page do not.
    let blocks = v.get("blocks").and_then(|b| b.as_bool()) == Some(true);
    let keys = app.tile.scene.read().admit_keys.clone();
    // A fleet tile admits only a direct token: a scene with no keys opens it to nobody.
    if keys.is_empty() && app.fleet {
        return None;
    }
    if keys.is_empty() {
        let viewer = v.get("viewer").and_then(|x| x.as_str());
        return Some((viewer.unwrap_or("local").to_string(), blocks));
    }
    let viewer = admit::viewer_of(&keys, v.get("admit")?.as_str()?, unix_ms() / 1000)?;
    Some((viewer, blocks))
}

/// The `map` message for a socket. With blocks it reads every column of the world, on a thread
/// that may block.
async fn map_message(tile: &Arc<Tile>, blocks: bool) -> Option<(serde_json::Value, bool)> {
    if !blocks {
        return tile.map_message(false);
    }
    let tile = tile.clone();
    tokio::task::spawn_blocking(move || tile.map_message(true))
        .await
        .ok()?
}

async fn view_socket(app: App, mut socket: WebSocket) {
    let Some((viewer, blocks)) = admit_first(&app, &mut socket).await else {
        let _ = socket
            .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                code: 1008,
                reason: "admission refused".into(),
            })))
            .await;
        return;
    };
    let tile = &app.tile;
    tile.viewers.fetch_add(1, Ordering::Relaxed);
    if blocks {
        tile.blocks.lock().join();
    }
    let mut rx = tile.tx.subscribe();
    let mut hello = {
        let s = tile.scene.read();
        serde_json::json!({
            "type": "hello", "tile": s.tile, "generation": s.generation, "viewer": viewer,
            "materials": crate::palette::MATERIALS.to_vec(), "bots": tile.cfg.bots,
            "bot_names": (0..tile.cfg.bots).map(|n| crate::bots::name(tile, n)).collect::<Vec<_>>(),
            "driver": s.driver,
            // This tile sends an `action` message for each place and dig.
            "actions": true,
        })
    };
    if blocks {
        hello["blocks"] = serde_json::json!(crate::blocks::names());
    }
    let mut ok = socket.send(text(hello)).await.is_ok();
    // Whether this socket's last map had blocks: what changes it is sent follows from it.
    let mut holds = false;
    if let Some((m, runs)) = map_message(tile, blocks).await {
        holds = runs;
        ok = ok && socket.send(text(m)).await.is_ok();
    }
    let mut window = (unix_ms(), 0u32);
    while ok {
        tokio::select! {
            m = rx.recv() => match m {
                Ok(m) => if let Some(m) = m.to(blocks, &mut holds) {
                    ok = socket.send(Message::Text(m.to_string().into())).await.is_ok();
                },
                // A socket that fell behind gets the whole map again.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    if let Some((m, runs)) = map_message(tile, blocks).await {
                        holds = runs;
                        ok = socket.send(text(m)).await.is_ok();
                    }
                }
                Err(_) => break,
            },
            m = socket.recv() => match m {
                Some(Ok(Message::Text(t))) => {
                    let now = unix_ms();
                    if now >= window.0 + 1000 { window = (now, 0); }
                    window.1 += 1;
                    let reply = if window.1 > MAX_PER_SEC {
                        Err("too many drive messages; at most 30 a second".to_string())
                    } else {
                        match serde_json::from_str::<DriveMsg>(&t) {
                            Ok(d) if d.kind == "drive" => {
                                let taken = tile.drive.lock().take(&viewer, &d, now);
                                if let Ok(Some(a)) = taken {
                                    tile.send(&drive::action_message(d.seq, a, Outcome::Unchanged));
                                }
                                taken.map(|_| d.seq)
                            }
                            Ok(_) => Err("unknown message type".into()),
                            Err(e) => Err(format!("not a drive message: {e}")),
                        }
                    };
                    let seq = serde_json::from_str::<serde_json::Value>(&t).ok().and_then(|v| v.get("seq").and_then(|s| s.as_u64()));
                    ok = socket.send(text(match reply {
                        Ok(seq) => serde_json::json!({"type": "drive_ack", "seq": seq, "ok": true, "at": now}),
                        Err(e) => serde_json::json!({"type": "drive_ack", "seq": seq, "ok": false, "reason": e}),
                    })).await.is_ok();
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(_)) => {}
            }
        }
    }
    if blocks {
        tile.blocks.lock().leave();
    }
    tile.viewers.fetch_sub(1, Ordering::Relaxed);
}

/// The TLS file: `{"cert", "key", "scene_token"}`.
pub fn load_tls(path: &PathBuf) -> anyhow::Result<(Arc<rustls::ServerConfig>, Option<String>)> {
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
    let field = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
    let certs = rustls_pemfile::certs(&mut field("cert").unwrap_or_default().as_bytes())
        .collect::<Result<Vec<_>, _>>()?;
    anyhow::ensure!(!certs.is_empty(), "the TLS file holds no certificate");
    let key = rustls_pemfile::private_key(&mut field("key").unwrap_or_default().as_bytes())?
        .ok_or_else(|| anyhow::anyhow!("the TLS file holds no key"))?;
    let mut c = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])?
    .with_no_client_auth()
    .with_single_cert(certs, key)?;
    c.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok((Arc::new(c), field("scene_token").filter(|t| !t.is_empty())))
}

/// Check the TLS file every 2 s and load a new version of it.
pub async fn watch_tls(path: PathBuf, tls: Arc<Tls>) {
    let mut last = None;
    loop {
        let stamp = std::fs::metadata(&path).ok().map(|m| {
            use std::os::unix::fs::MetadataExt;
            (m.ino(), m.len(), m.mtime(), m.mtime_nsec())
        });
        if stamp.is_none() {
            // A removed file authorizes nothing.
            *tls.scene_token.write() = None;
        } else if stamp != last {
            match load_tls(&path) {
                Ok((c, token)) => {
                    *tls.config.write() = Some(c);
                    *tls.scene_token.write() = token;
                    tls.loads.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => {
                    tracing::warn!(error = %e, "the TLS file did not load; keeping the pair in use")
                }
            }
        }
        last = stamp;
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

pub async fn serve_plain(addr: std::net::SocketAddr, router: Router) -> anyhow::Result<()> {
    let l = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(l, router).await?;
    Ok(())
}

pub async fn serve_tls(
    addr: std::net::SocketAddr,
    router: Router,
    tls: Arc<Tls>,
) -> anyhow::Result<()> {
    let l = tokio::net::TcpListener::bind(addr).await?;
    loop {
        // An accept error (EMFILE, ECONNABORTED) is about one connection or a moment: the
        // listener keeps going, or the tile would stay healthy over plain HTTP and dark over TLS.
        let tcp = match l.accept().await {
            Ok((tcp, _)) => tcp,
            Err(e) => {
                tracing::warn!(error = %e, "accepting a TLS connection failed");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let Some(config) = tls.config.read().clone() else {
            continue;
        };
        let router = router.clone();
        tokio::spawn(async move {
            let Ok(Ok(stream)) = tokio::time::timeout(
                Duration::from_secs(10),
                tokio_rustls::TlsAcceptor::from(config).accept(tcp),
            )
            .await
            else {
                return;
            };
            let svc = hyper_util::service::TowerToHyperService::new(router);
            let _ =
                hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new())
                    .serve_connection_with_upgrades(hyper_util::rt::TokioIo::new(stream), svc)
                    .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::Action;
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message as WsMsg;

    const KEY: [u8; 32] = [9u8; 32];

    async fn serve(fleet: bool) -> (std::net::SocketAddr, Arc<Tile>) {
        serve_with(fleet, None).await
    }

    async fn serve_with(fleet: bool, file: Option<PathBuf>) -> (std::net::SocketAddr, Arc<Tile>) {
        let tile = Tile::new(crate::tile::Cfg {
            bots: 0,
            server: "127.0.0.1:1".into(),
            region_side: 16,
            bot_prefix: "b".into(),
        });
        let tls = Arc::new(Tls {
            file,
            ..Default::default()
        });
        if fleet {
            *tls.scene_token.write() = Some("tok".into());
        }
        let app = App {
            tile: tile.clone(),
            tls,
            fleet,
        };
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, local_router(app)).await.unwrap() });
        (addr, tile)
    }

    async fn post_scene(
        addr: std::net::SocketAddr,
        auth: Option<&str>,
        body: serde_json::Value,
    ) -> u16 {
        let mut req = "POST /scene HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\nconnection: close\r\n".to_string();
        if let Some(a) = auth {
            req.push_str(&format!("authorization: Bearer {a}\r\n"));
        }
        let b = body.to_string();
        req.push_str(&format!("content-length: {}\r\n\r\n{b}", b.len()));
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        out.split(' ').nth(1).unwrap().parse().unwrap()
    }

    fn scene(driver: Option<&str>) -> serde_json::Value {
        serde_json::json!({"tile": "mc-1", "generation": 2, "admit_keys": [hex::encode(KEY)], "driver": driver})
    }

    /// Invariant 3: the view socket opens only with a direct token valid under the scene's keys.
    #[tokio::test]
    async fn the_view_needs_a_scene_then_a_valid_direct_token() {
        let (addr, _) = serve(true).await;
        let url = format!("ws://{addr}/view");
        assert!(
            tokio_tungstenite::connect_async(&url).await.is_err(),
            "no view before a scene"
        );
        assert_eq!(post_scene(addr, None, scene(None)).await, 401);
        assert_eq!(post_scene(addr, Some("nope"), scene(None)).await, 401);
        assert_eq!(post_scene(addr, Some("tok"), scene(None)).await, 200);
        let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        let forged = crate::admit::make_token(&[1u8; 32], "v-1", unix_ms() / 1000 + 60);
        ws.send(WsMsg::text(
            serde_json::json!({"admit": forged}).to_string(),
        ))
        .await
        .unwrap();
        match ws.next().await {
            Some(Ok(WsMsg::Close(Some(f)))) => assert_eq!(u16::from(f.code), 1008),
            other => panic!("a forged token was not refused: {other:?}"),
        }
        let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        let good = crate::admit::make_token(&KEY, "v-1", unix_ms() / 1000 + 60);
        ws.send(WsMsg::text(serde_json::json!({"admit": good}).to_string()))
            .await
            .unwrap();
        let hello: serde_json::Value = match ws.next().await {
            Some(Ok(WsMsg::Text(t))) => serde_json::from_str(&t).unwrap(),
            other => panic!("no hello: {other:?}"),
        };
        assert_eq!(hello["type"], "hello");
        assert_eq!(hello["viewer"], "v-1");
        assert_eq!(hello["tile"], "mc-1");
        // the page times its first action by the tile's word, not by a nearby change
        assert_eq!(hello["actions"], true);
    }

    async fn next(
        ws: &mut (impl StreamExt<Item = Result<WsMsg, tokio_tungstenite::tungstenite::Error>> + Unpin),
    ) -> serde_json::Value {
        // no wait for a duration: a guard, so that a message never sent fails and does not hang
        let guard = std::time::Duration::from_secs(120);
        match tokio::time::timeout(guard, ws.next()).await {
            Ok(Some(Ok(WsMsg::Text(t)))) => serde_json::from_str(&t).unwrap(),
            other => panic!("no message: {other:?}"),
        }
    }

    /// A page that opens a tile still starting: its first map comes when the world is first read.
    #[tokio::test]
    async fn a_socket_that_asked_for_blocks_before_the_first_map_gets_them_with_it() {
        use azalea::registry::builtin::BlockKind;
        let (addr, tile) = serve(false).await;
        let mut open = vec![];
        for first in [r#"{"viewer":"a"}"#, r#"{"viewer":"b","blocks":true}"#] {
            let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/view"))
                .await
                .unwrap();
            ws.send(WsMsg::text(first)).await.unwrap();
            assert_eq!(next(&mut ws).await["type"], "hello");
            // answered once the socket has looked for a map and found none
            ws.send(WsMsg::text(r#"{"type":"drive","seq":1}"#))
                .await
                .unwrap();
            assert_eq!(next(&mut ws).await["type"], "drive_ack");
            open.push(ws);
        }
        let (world, _hold) = crate::blocks::tests::stone();
        let world = Arc::new(parking_lot::RwLock::new(world));
        let region = crate::blocks::tests::REGION;
        crate::bots::read_world(&tile, &world, region, 1);
        for (ws, asked) in open.iter_mut().zip([false, true]) {
            let map = next(ws).await;
            assert_eq!(map["type"], "map");
            assert_eq!(map["blocks"].is_string(), asked, "{asked}");
            assert_eq!(map["ground"].is_string(), !asked);
        }
        // and what changes after it, each with its own layer
        let at = azalea::BlockPos::new(5, 65, 5);
        world.read().set_block_state(at, BlockKind::RedWool.into());
        crate::bots::read_world(&tile, &world, region, 2);
        for (ws, asked) in open.iter_mut().zip([false, true]) {
            let d = next(ws).await;
            assert_eq!(
                (&d["type"], &d["cells"][0][0]),
                (&"delta".into(), &85.into())
            );
            assert_eq!(d["blocks"].is_array(), asked);
            assert_eq!(d["ground"].is_array(), !asked);
        }
    }

    /// A page's 3D view asks for blocks in its first message; the field's reads and a page that
    /// knows nothing of them get the map and the changes they always got.
    #[tokio::test]
    async fn blocks_go_only_to_the_sockets_that_ask_for_them() {
        let (addr, tile) = serve(false).await;
        let (world, _hold) = crate::blocks::tests::stone();
        let mut g = crate::map::Grid::new(crate::blocks::tests::REGION);
        g.cells.fill(crate::map::Cell::new(6, 64));
        g.ground = g.cells.clone();
        *tile.grid.write() = Some(g);
        *tile.world.write() = Some(Arc::new(parking_lot::RwLock::new(world)));
        let mut open = vec![];
        for first in [
            r#"{"viewer":"a"}"#,
            r#"{"viewer":"b","blocks":true}"#,
            r#"{"viewer":"c","blocks":1}"#,
        ] {
            let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/view"))
                .await
                .unwrap();
            ws.send(WsMsg::text(first)).await.unwrap();
            let (hello, map) = (next(&mut ws).await, next(&mut ws).await);
            let asked = first.contains("true");
            assert_eq!(hello["blocks"].is_array(), asked);
            assert_eq!(map["blocks"].is_string(), asked);
            // the runs show the ground
            assert_eq!(map["ground"].is_string(), !asked);
            assert!(map["cells"].is_string());
            open.push(ws);
        }
        // a change of the ground alone, of the runs alone, of a top block, and a message to all
        let (cell, runs) = ([7u32, 6, 129], vec![(7u32, vec![7u8, 4])]);
        tile.send_change(&[], &[cell], Some(&vec![]), 1);
        tile.send_change(&[], &[], Some(&runs), 2);
        tile.send_change(&[cell], &[cell], Some(&runs), 3);
        tile.send(&serde_json::json!({"seq": 4}));
        for (ws, asked) in open.iter_mut().zip([false, true, false]) {
            for seq in if asked {
                [2, 3, 4].iter()
            } else {
                [1, 3, 4].iter()
            } {
                let m = next(ws).await;
                assert_eq!(m["seq"], *seq);
                assert_eq!(m["blocks"].is_array(), asked && *seq < 4);
                assert_eq!(m["ground"].is_array(), !asked && *seq < 4);
            }
        }
        // a world too large for runs: the socket that asked holds a map with the ground, and the
        // ground's changes keep it right
        let world = tile.world.read().clone().unwrap();
        let grid = tile.grid.read().clone().unwrap();
        for i in 0..256 {
            for y in 65..=140 {
                // every column another pile of the two
                let kind = match (i as u32 + 1).wrapping_mul(0x9e37_79b1) >> (y % 24) & 1 {
                    0 => azalea::registry::builtin::BlockKind::Glass,
                    _ => azalea::registry::builtin::BlockKind::Torch,
                };
                let at = azalea::BlockPos::new(i % 16, y, i / 16);
                world.read().set_block_state(at, kind.into());
            }
        }
        let mut high = grid.clone();
        high.cells.fill(crate::map::Cell::new(6, 140));
        let tops = serde_json::json!({"seq": 5});
        tile.send_map(
            Some(&tops),
            &high,
            &world.read(),
            &mut tile.blocks.lock(),
            5,
        );
        tile.send_change(&[], &[cell], Some(&vec![]), 6);
        tile.send(&serde_json::json!({"seq": 7}));
        for (ws, asked) in open.iter_mut().zip([false, true, false]) {
            let m = next(ws).await;
            assert_eq!((&m["seq"], m["ground"].is_string()), (&5.into(), asked));
            assert!(m["blocks"].is_null());
            let m = next(ws).await;
            assert_eq!((&m["seq"], m["ground"].is_array()), (&6.into(), true));
        }
    }

    /// Anyone may read `/health`: it names no viewer.
    #[tokio::test]
    async fn health_names_no_viewer() {
        let (addr, tile) = serve(true).await;
        let named = scene(Some("viewer-42"));
        assert_eq!(post_scene(addr, Some("tok"), named).await, 200);
        assert_eq!(tile.scene.read().driver.as_deref(), Some("viewer-42"));
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        s.write_all(b"GET /health HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        assert!(out.contains("\"tile\":\"mc-1\""), "{out}");
        assert!(!out.contains("viewer-42"), "{out}");
    }

    /// A fleet tile whose scene carries no keys admits nobody, whatever viewer a socket names.
    #[tokio::test]
    async fn a_fleet_scene_with_no_keys_admits_nobody() {
        let (addr, _) = serve(true).await;
        let body =
            serde_json::json!({"tile": "mc-1", "generation": 2, "admit_keys": [], "driver": "v-1"});
        assert_eq!(post_scene(addr, Some("tok"), body).await, 200);
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/view"))
            .await
            .unwrap();
        ws.send(WsMsg::text(
            serde_json::json!({"viewer": "v-1"}).to_string(),
        ))
        .await
        .unwrap();
        match ws.next().await {
            Some(Ok(WsMsg::Close(Some(f)))) => assert_eq!(u16::from(f.code), 1008),
            other => panic!("a keyless fleet scene admitted a viewer: {other:?}"),
        }
    }

    /// A first message over the view socket's limit ends the socket before its token is read.
    #[tokio::test]
    async fn an_oversized_first_message_is_refused() {
        let (addr, _) = serve(true).await;
        assert_eq!(post_scene(addr, Some("tok"), scene(None)).await, 200);
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/view"))
            .await
            .unwrap();
        // A valid token padded past the limit: read whole, it would be admitted.
        let good = crate::admit::make_token(&KEY, "v-1", unix_ms() / 1000 + 60);
        let big = serde_json::json!({"admit": good, "pad": "x".repeat(VIEW_MAX_MESSAGE)});
        let _ = ws.send(WsMsg::text(big.to_string())).await;
        if let Some(Ok(WsMsg::Text(t))) = ws.next().await {
            panic!("an oversized first message was read: {t}");
        }
    }

    /// One failed accept does not end the TLS listener (the tile would stay healthy over plain
    /// HTTP and dark over TLS).
    #[test]
    fn the_tls_listener_survives_an_accept_error() {
        let src = include_str!("server.rs");
        let f = &src[src.find("pub async fn serve_tls").unwrap()..];
        let f = &f[..f.find("\n}\n").unwrap()];
        assert!(
            !f.contains(".accept().await?"),
            "serve_tls returns on an accept error"
        );
    }

    /// The control loop carries out one action a tick, so a page can fill the queue.
    #[tokio::test]
    async fn an_action_past_the_full_queue_is_answered() {
        let (addr, tile) = serve(true).await;
        assert_eq!(post_scene(addr, Some("tok"), scene(Some("v-1"))).await, 200);
        let url = format!("ws://{addr}/view");
        let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        let admit = crate::admit::make_token(&KEY, "v-1", unix_ms() / 1000 + 60);
        ws.send(WsMsg::text(serde_json::json!({"admit": admit}).to_string()))
            .await
            .unwrap();
        for seq in 1..=9 {
            let m = serde_json::json!({"type": "drive", "seq": seq, "yaw": 0.0, "action": "dig"});
            ws.send(WsMsg::text(m.to_string())).await.unwrap();
        }
        // a drive message after them, so that a missing answer ends the test and not a timeout
        ws.send(WsMsg::text(
            serde_json::json!({"type": "drive", "seq": 10, "yaw": 0.0}).to_string(),
        ))
        .await
        .unwrap();
        let mut answers = vec![];
        let mut acked = 0;
        while acked < 10 || answers.is_empty() {
            let Some(Ok(WsMsg::Text(t))) = ws.next().await else {
                panic!("the socket closed")
            };
            let v: serde_json::Value = serde_json::from_str(&t).unwrap();
            match v["type"].as_str() {
                Some("action") => answers.push(v),
                Some("drive_ack") => {
                    assert_eq!(v["ok"], true, "{v}");
                    acked += 1;
                    if v["seq"] == 10 {
                        // the tile's own messages come in order: this one is after any answer
                        tile.send(&serde_json::json!({"type": "end"}));
                    }
                }
                Some("end") => break,
                _ => {}
            }
        }
        let (action, result) = (Action::Dig, Outcome::Unchanged);
        assert_eq!(answers, [drive::action_message(9, action, result)]);
        assert_eq!(tile.drive.lock().actions.len(), 8);
    }

    async fn drive_reply(
        ws: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        seq: u64,
    ) -> serde_json::Value {
        ws.send(WsMsg::text(
            serde_json::json!({"type": "drive", "seq": seq, "keys": ["forward"], "yaw": 0.0})
                .to_string(),
        ))
        .await
        .unwrap();
        loop {
            if let Some(Ok(WsMsg::Text(t))) = ws.next().await {
                let v: serde_json::Value = serde_json::from_str(&t).unwrap();
                if v["type"] == "drive_ack" {
                    return v;
                }
            } else {
                panic!("the socket closed");
            }
        }
    }

    /// A restored tile forgets the scene it was copied with (a fork's source borrower among
    /// it): nobody drives, and no view opens until the agent posts the tile's own scene.
    #[tokio::test]
    async fn the_restore_hook_drops_the_copied_driver_and_closes_the_view() {
        // The file's token is newer than the one the tile holds: the tile was restored from a
        // snapshot made before a rotation.
        let file = std::env::temp_dir().join(format!("mctile-tls-{}.json", std::process::id()));
        std::fs::write(&file, r#"{"scene_token": "tok-2"}"#).unwrap();
        let (addr, tile) = serve_with(true, Some(file.clone())).await;
        assert_eq!(post_scene(addr, Some("tok"), scene(Some("v-1"))).await, 200);
        assert_eq!(tile.drive.lock().driver.as_deref(), Some("v-1"));
        // Without the token, or with another, nothing changes.
        let e = tell_restored(addr.port(), None).await.unwrap_err();
        assert!(e.to_string().contains("401"), "{e}");
        let other = file.with_extension("other");
        std::fs::write(&other, r#"{"scene_token": "nope"}"#).unwrap();
        let e = tell_restored(addr.port(), Some(&other)).await.unwrap_err();
        assert!(e.to_string().contains("401"), "{e}");
        assert_eq!(tile.drive.lock().driver.as_deref(), Some("v-1"));
        tell_restored(addr.port(), Some(&file)).await.unwrap();
        for f in [&file, &other] {
            std::fs::remove_file(f).unwrap();
        }
        assert_eq!(tile.drive.lock().driver, None);
        assert!(
            tokio_tungstenite::connect_async(format!("ws://{addr}/view"))
                .await
                .is_err(),
            "a view before the new scene"
        );
        assert_eq!(post_scene(addr, Some("tok-2"), scene(None)).await, 200);
        assert!(
            tokio_tungstenite::connect_async(format!("ws://{addr}/view"))
                .await
                .is_ok()
        );
    }

    /// Invariant 1: only the viewer the scene names as driver moves a bot, and a new driver
    /// replaces the old one at once.
    #[tokio::test]
    async fn only_the_scenes_driver_drives() {
        let (addr, tile) = serve(true).await;
        assert_eq!(post_scene(addr, Some("tok"), scene(Some("v-2"))).await, 200);
        let url = format!("ws://{addr}/view");
        let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        let t = crate::admit::make_token(&KEY, "v-1", unix_ms() / 1000 + 60);
        ws.send(WsMsg::text(serde_json::json!({"admit": t}).to_string()))
            .await
            .unwrap();
        let r = drive_reply(&mut ws, 1).await;
        assert_eq!(r["ok"], false, "{r}");
        assert_eq!(r["reason"], "another viewer holds this tile");
        assert!(tile.drive.lock().keys.is_empty());
        assert_eq!(post_scene(addr, Some("tok"), scene(Some("v-1"))).await, 200);
        let r = drive_reply(&mut ws, 2).await;
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(tile.drive.lock().keys, vec![crate::drive::Key::Forward]);
        assert_eq!(post_scene(addr, Some("tok"), scene(None)).await, 200);
        assert!(
            tile.drive.lock().keys.is_empty(),
            "the borrow's end drops its keys"
        );
        let r = drive_reply(&mut ws, 3).await;
        assert_eq!(r["reason"], "nobody holds this tile; take it over first");
    }
}
