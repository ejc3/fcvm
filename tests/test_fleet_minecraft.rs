//! Minecraft mode in the fleet agent, against a fake fcvm (tests/fixtures/fake-minecraft-fcvm.sh)
//! and fake tiles: the gold flow in its order, every server restored from it and reported up only
//! once its bots joined again, the scene posted with the tile's name, a driver reaching the tile
//! without a relaunch, a fork that snapshots its running source without stopping it, and the gold
//! snapshot reused.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use fcvm::fleet::agent::minecraft::{GoldRecord, Minecraft, MinecraftCfg, Place};
use fcvm::fleet::agent::slot::AgentCfg;
use fleet_core::protocol::{AgentMsg, AssignMinecraft, AssignSlot, ForkFrom, SlotReport};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

type Scenes = Arc<Mutex<Vec<(Option<String>, serde_json::Value)>>>;

#[derive(Clone)]
struct Tile {
    dir: PathBuf,
    name: String,
    scenes: Scenes,
}

impl Tile {
    fn sessions(&self) -> Option<u64> {
        std::fs::read_to_string(self.dir.join(format!("sessions-{}", self.name)))
            .ok()?
            .trim()
            .parse()
            .ok()
    }
}

async fn health(State(t): State<Tile>) -> Result<Json<serde_json::Value>, StatusCode> {
    let s = t.sessions().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(
        serde_json::json!({"ready": true, "tps": 20.0, "sessions": s, "chunks": 12, "bots": {"online": 3, "wanted": 3}}),
    ))
}

async fn scene(
    State(t): State<Tile>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> StatusCode {
    if t.sessions().is_none() {
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    t.scenes.lock().unwrap().push((auth, body));
    StatusCode::OK
}

async fn serve_tile(dir: &Path, name: &str) -> (SocketAddr, Scenes) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    (addr, serve_tile_on(l, dir, name))
}

/// `n` free loopback ports in a row, held by their listeners.
async fn ports_in_a_row(n: usize) -> (u16, Vec<tokio::net::TcpListener>) {
    for _ in 0..200 {
        let first = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = first.local_addr().unwrap().port();
        let mut held = vec![first];
        while held.len() < n {
            let Some(port) = base.checked_add(held.len() as u16) else {
                break;
            };
            match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
                Ok(l) => held.push(l),
                Err(_) => break,
            }
        }
        if held.len() == n {
            return (base, held);
        }
    }
    panic!("no {n} free ports in a row");
}

fn serve_tile_on(l: tokio::net::TcpListener, dir: &Path, name: &str) -> Scenes {
    let scenes: Scenes = Arc::default();
    let t = Tile {
        dir: dir.to_path_buf(),
        name: name.into(),
        scenes: scenes.clone(),
    };
    let app = Router::new()
        .route("/health", get(health))
        .route("/scene", post(scene))
        .with_state(t);
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    scenes
}

/// When a gated tile's port started accepting.
type Opened = Arc<Mutex<Option<std::time::Instant>>>;

/// A tile whose port answers nothing until its VM is up (the fake fcvm wrote its sessions file),
/// as a restored guest's does while nothing reads its tap: the listener's accept queue is full,
/// and Linux drops a SYN that finds it full, so a connection attempt gets no answer at all.
async fn serve_gated_tile(dir: &Path, name: &str) -> (SocketAddr, Scenes, Opened) {
    use std::os::fd::AsRawFd;
    let scenes: Scenes = Arc::default();
    let opened: Opened = Arc::default();
    let t = Tile {
        dir: dir.to_path_buf(),
        name: name.into(),
        scenes: scenes.clone(),
    };
    let app = Router::new()
        .route("/health", get(health))
        .route("/scene", post(scene))
        .with_state(t);
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    // A queue of one, then connections nobody accepts until one gets no answer.
    assert_eq!(unsafe { libc::listen(l.as_raw_fd(), 0) }, 0);
    let mut fillers = Vec::new();
    loop {
        match std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(200)) {
            Ok(c) => fillers.push(c),
            Err(e) => {
                assert_eq!(e.kind(), std::io::ErrorKind::TimedOut, "{e}");
                break;
            }
        }
        assert!(fillers.len() < 16, "the accept queue never filled");
    }
    let sessions = dir.join(format!("sessions-{name}"));
    let at = opened.clone();
    tokio::spawn(async move {
        while !sessions.is_file() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        drop(fillers);
        assert_eq!(unsafe { libc::listen(l.as_raw_fd(), 1024) }, 0);
        l.set_nonblocking(true).unwrap();
        let l = tokio::net::TcpListener::from_std(l).unwrap();
        *at.lock().unwrap() = Some(std::time::Instant::now());
        axum::serve(l, app).await.unwrap()
    });
    (addr, scenes, opened)
}

fn wrapper(dir: &Path, snaps: &Path, env: &[(&str, &str)]) -> PathBuf {
    let p = dir.join("fcvm");
    let mut script = format!(
        "#!/bin/sh\nexport FAKE_FCVM_DIR='{}'\nexport FAKE_SNAPSHOT_DIR='{}'\n",
        dir.display(),
        snaps.display()
    );
    for (k, v) in env {
        script.push_str(&format!("export {k}='{v}'\n"));
    }
    script.push_str(&format!(
        "exec '{}' \"$@\"\n",
        fixture("fake-minecraft-fcvm.sh").display()
    ));
    std::fs::write(&p, script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

fn agent_cfg(fcvm: &Path) -> AgentCfg {
    AgentCfg {
        fcvm: fcvm.to_path_buf(),
        image: String::new(),
        extra_args: vec![],
        publish_ip: "127.0.0.1".into(),
        frame_host: "mc-host.example".into(),
        ipv6_prefix: None,
        frame_zone: Some("fleet.example".into()),
        tls_publish_base: None,
        public_ipv4: None,
        place: None,
        sysfs_root: PathBuf::from("/nonexistent-sysfs"),
        start_timeout: Duration::from_secs(20),
        stop_grace: Duration::from_secs(5),
        gpu_free_timeout: Duration::from_secs(5),
        health_interval: Duration::from_millis(200),
        backoff_min: Duration::from_secs(1),
        backoff_max: Duration::from_secs(30),
        stable_after: Duration::from_secs(60),
        gone_for: Duration::from_secs(5),
        scrub: false,
        scrub_timeout: Duration::from_secs(10),
        quarantine_after: 3,
        phone: None,
        scene_token: fcvm::fleet::coord::scene_token::SceneToken::new(Some("tok-1".into())),
    }
}

fn mc_cfg(snaps: &Path) -> MinecraftCfg {
    MinecraftCfg {
        count: 3,
        image: "localhost/fcvm-minecraft:test".into(),
        image_id: "img-1".into(),
        server: Some("Pumpkin test".into()),
        mem_mib: 1024,
        cpus: 1,
        bots: 3,
        snapshot_dir: snaps.to_path_buf(),
        tls_dir: None,
        publish_tls: false,
        gold_deadline: Duration::from_secs(20),
        ready_deadline: Duration::from_secs(20),
        snapshot_deadline: Duration::from_secs(20),
        poll: Duration::from_millis(20),
        up_attempt: fcvm::fleet::agent::minecraft::UP_PROBE_TIMEOUT,
        steady: 2,
        restores: 3,
        host_cpus: None,
        rootless: true,
        snapshot: None,
    }
}

struct Fake {
    _dir: tempfile::TempDir,
    path: PathBuf,
    snaps: PathBuf,
    scenes: Vec<Scenes>,
    mc: Minecraft,
    rx: mpsc::UnboundedReceiver<AgentMsg>,
    /// Reports read while waiting for another.
    seen: Vec<SlotReport>,
    /// When the gated tile's port started accepting, if one is gated.
    opened: Option<Opened>,
    _scene: watch::Sender<Option<fleet_core::protocol::SharedScene>>,
}

impl Fake {
    fn events(&self) -> Vec<Vec<String>> {
        std::fs::read_to_string(self.path.join("events.log"))
            .unwrap_or_default()
            .lines()
            .map(|l| l.split(' ').map(String::from).collect())
            .collect()
    }

    /// The tags of the snapshots made of `source` for `target`'s copies, oldest first.
    fn fork_tags(&self, source: &str, target: &str) -> Vec<String> {
        let prefix = format!("mc-fork-{target}-");
        self.events()
            .into_iter()
            .filter(|e| e[0] == "snapshot_create" && e[1] == source && e[3].starts_with(&prefix))
            .map(|e| e[3].clone())
            .collect()
    }

    /// Whether each fork snapshot held its VM's changed memory (`diff`) or all of it (`full`).
    fn fork_snapshots(&self) -> Vec<(String, String)> {
        self.events()
            .into_iter()
            .filter(|e| e[3].starts_with("mc-fork-"))
            .filter_map(|e| {
                let how = e[0].strip_prefix("snapshot_")?;
                ["diff", "full"]
                    .contains(&how)
                    .then(|| (e[1].clone(), how.to_string()))
            })
            .collect()
    }

    /// The fork snapshots on disk once they are `want`, which a removal gets to on its own task.
    async fn left_on_disk(&self, want: &[&String]) {
        let end = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let mut left: Vec<String> = std::fs::read_dir(&self.snaps)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .filter(|n| n.starts_with("mc-fork-") && !n.ends_with("lock"))
                .collect();
            left.sort();
            if left.iter().collect::<Vec<_>>() == want {
                return;
            }
            assert!(
                tokio::time::Instant::now() < end,
                "fork snapshots on disk: {left:?}, want {want:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The next report of `id` in `phase` at `generation`.
    async fn report(&mut self, id: &str, phase: &str, generation: u64) -> SlotReport {
        let hit = |r: &SlotReport| r.id == id && r.phase == phase && r.generation == generation;
        if let Some(i) = self.seen.iter().position(hit) {
            return self.seen.remove(i);
        }
        let end = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let m = tokio::time::timeout_at(end, self.rx.recv())
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "no {phase} report of {id} at {generation}; events {:?}",
                        self.events()
                    )
                })
                .expect("the agent's channel closed");
            if let AgentMsg::Slot(r) = m {
                assert_ne!(r.phase, "failed", "{id} failed: {:?}", r.error);
                if hit(&r) {
                    return r;
                }
                self.seen.push(r);
            }
        }
    }
}

const IDS: [&str; 3] = ["mc-1", "mc-2", "mc-3"];

async fn fake() -> Fake {
    fake_with(&[], |_| {}).await
}

/// As [`fake`], with the fake fcvm's environment and a change to the agent's configuration,
/// and with whatever `before` leaves in the snapshot directory before the agent starts.
async fn fake_with(env: &[(&str, &str)], tweak: impl FnOnce(&mut MinecraftCfg)) -> Fake {
    fake_from(env, tweak, |_| {}).await
}

async fn fake_from(
    env: &[(&str, &str)],
    tweak: impl FnOnce(&mut MinecraftCfg),
    before: impl FnOnce(&Path),
) -> Fake {
    fake_gated(env, tweak, before, None).await
}

/// As [`fake_from`], with the tile `gated` names served by [`serve_gated_tile`].
async fn fake_gated(
    env: &[(&str, &str)],
    tweak: impl FnOnce(&mut MinecraftCfg),
    before: impl FnOnce(&Path),
    gated: Option<&str>,
) -> Fake {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    let snaps = path.join("snapshots");
    std::fs::create_dir_all(&snaps).unwrap();
    before(&snaps);
    let fcvm = wrapper(&path, &snaps, env);
    let mut places = Vec::new();
    let mut scenes = Vec::new();
    let mut opened = None;
    for id in IDS {
        let (addr, s) = if gated == Some(id) {
            let (addr, s, at) = serve_gated_tile(&path, id).await;
            opened = Some(at);
            (addr, s)
        } else {
            serve_tile(&path, id).await
        };
        places.push(Place {
            ipv6: None,
            http: addr,
            tls_port: None,
        });
        scenes.push(s);
    }
    let (gold_addr, _) = serve_tile(&path, "mc-gold").await;
    let (out, rx) = mpsc::unbounded_channel();
    let shared: fleet_core::protocol::SharedScene = serde_json::from_value(serde_json::json!({
        "epoch_unix_ms": 1, "image_aspect": 1.0, "camera": [], "time_of_day": 0.5, "words": [],
        "lights": [], "admit_keys": ["ab".repeat(32)]
    }))
    .unwrap();
    let (scene_tx, scene_rx) = watch::channel(Some(shared));
    let mut cfg = mc_cfg(&snaps);
    tweak(&mut cfg);
    let mc = Minecraft::start(
        Arc::new(cfg),
        Arc::new(agent_cfg(&fcvm)),
        String::new(),
        places,
        Some(Place {
            ipv6: None,
            http: gold_addr,
            tls_port: None,
        }),
        out,
        fcvm::tls_provider::client_builder()
            .no_proxy()
            .build()
            .unwrap(),
        scene_rx,
    )
    .await;
    Fake {
        _dir: dir,
        path,
        snaps,
        scenes,
        mc,
        rx,
        seen: Vec::new(),
        opened,
        _scene: scene_tx,
    }
}

fn assign(
    id: &str,
    index: u32,
    generation: u64,
    fork: Option<(&str, u32)>,
    driver: Option<&str>,
) -> AssignSlot {
    AssignSlot {
        id: id.into(),
        sbdf: String::new(),
        generation,
        rect: None,
        private_camera: None,
        layout_generation: 0,
        rect_from_frame: 0,
        previous_rect: None,
        standby: false,
        warm: false,
        phone: None,
        windows: None,
        minecraft: Some(AssignMinecraft {
            index,
            clicked_at: Some(1),
            fork: fork.map(|(slot, index)| ForkFrom {
                slot: slot.into(),
                index,
            }),
            driver: driver.map(String::from),
            driver_until: driver.map(|_| 99),
        }),
    }
}

#[tokio::test]
async fn the_gold_flow_runs_first_and_every_server_restores_from_it() {
    let mut f = fake().await;
    f.mc.assign(&[
        assign("mc-1", 0, 1, None, None),
        assign("mc-2", 1, 1, None, None),
    ]);
    let r1 = f.report("mc-1", "running", 1).await;
    f.report("mc-2", "running", 1).await;
    let ev = f.events();
    let kinds: Vec<(&str, &str)> = ev.iter().map(|e| (e[0].as_str(), e[1].as_str())).collect();
    assert_eq!(kinds[0], ("podman_run", "mc-gold"), "{ev:?}");
    assert_eq!(kinds[1], ("snapshot_create", "mc-gold"), "{ev:?}");
    let gold_tag = mc_cfg(&f.snaps).gold_tag();
    assert_eq!(ev[1][3], gold_tag);
    assert_eq!(
        ev[1].get(4).map(String::as_str),
        Some("stop"),
        "the gold snapshot stops its VM: {ev:?}"
    );
    // Every server is a restore of the gold snapshot, made only after it.
    for id in ["mc-1", "mc-2"] {
        let e = ev
            .iter()
            .find(|e| e[0] == "snapshot_run" && e[1] == id)
            .unwrap_or_else(|| panic!("{ev:?}"));
        assert_eq!(e[3], gold_tag);
    }
    assert!(f.snaps.join(format!("{gold_tag}.minecraft.json")).is_file());
    assert!(r1.first_chunk_at.is_some());
    for k in ["restore_ms", "first_chunk_ms", "total_ms"] {
        assert!(r1.timings.contains_key(k), "{k} in {:?}", r1.timings);
    }
    assert_eq!(
        r1.frame_url.as_deref(),
        Some("wss://mc-1.fleet.example/view")
    );
    // The tile holds its scene: its name, its generation, the admission keys, the scene token.
    let s = f.scenes[0].lock().unwrap().clone();
    let (auth, body) = s.last().expect("mc-1 got a scene");
    assert_eq!(auth.as_deref(), Some("Bearer tok-1"));
    assert_eq!(body["tile"], "mc-1");
    assert_eq!(body["generation"], 1);
    assert_eq!(body["admit_keys"][0], "ab".repeat(32));
    assert!(body["driver"].is_null());
    f.mc.stop().await;
}

/// A restored tile is reported up when its port starts answering, not when an attempt that
/// was sent before then ends. The tile's port answers nothing until its VM is up, some tens of
/// milliseconds after the spawn, so the wait's first attempts are lost, as they are against a
/// real clone that is still being restored. An attempt may take 20 s here, so a wait that held
/// its next attempt for a lost one would see the tile only when the kernel sends that
/// attempt's SYN again, a second after the first: the bound is half of that.
///
/// RED BEFORE THE FIX: the wait sent its next attempt only when the lost first one ended, at
/// its 250 ms timeout then (226 ms after the port had opened), and at the SYN's retransmit with
/// this test's 20 s (about 970 ms after).
#[tokio::test]
async fn a_restored_tile_is_reported_up_when_its_port_starts_answering() {
    let attempt = Duration::from_secs(20);
    let mut f = fake_gated(
        &[("FAKE_UP_SECS", "0.02")],
        |c| {
            c.up_attempt = attempt;
            c.ready_deadline = attempt * 2;
        },
        |_| {},
        Some("mc-1"),
    )
    .await;
    f.mc.assign(&[assign("mc-1", 0, 1, None, None)]);
    f.report("mc-1", "running", 1).await;
    let seen = std::time::Instant::now();
    let opened = f
        .opened
        .as_ref()
        .unwrap()
        .lock()
        .unwrap()
        .expect("the port opened");
    let lag = seen.saturating_duration_since(opened);
    assert!(
        lag < Duration::from_millis(500),
        "the tile was reported up {lag:?} after its port started answering"
    );
    f.mc.stop().await;
}

#[tokio::test]
async fn a_driver_reaches_the_tile_without_a_relaunch() {
    let mut f = fake().await;
    f.mc.assign(&[assign("mc-1", 0, 1, None, None)]);
    f.report("mc-1", "running", 1).await;
    let runs = |f: &Fake| {
        f.events()
            .iter()
            .filter(|e| e[0] == "snapshot_run" && e[1] == "mc-1")
            .count()
    };
    assert_eq!(runs(&f), 1);
    f.mc.assign(&[assign("mc-1", 0, 1, None, Some("v-7"))]);
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let got = f.scenes[0]
            .lock()
            .unwrap()
            .last()
            .map(|(_, b)| b["driver"].clone());
        if got == Some(serde_json::json!("v-7")) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < end,
            "the driver never reached the tile"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        f.scenes[0].lock().unwrap().last().unwrap().1["driver_until"],
        99
    );
    assert_eq!(runs(&f), 1, "a driver relaunches nothing");
    f.mc.stop().await;
}

#[tokio::test]
async fn a_fork_copies_its_running_source_into_the_target_without_stopping_the_source() {
    let mut f = fake().await;
    f.mc.assign(&[
        assign("mc-1", 0, 1, None, None),
        assign("mc-2", 1, 1, None, None),
    ]);
    f.report("mc-1", "running", 1).await;
    f.report("mc-2", "running", 1).await;
    // The source's bots join again (say, after a restart of theirs): the copy carries that count.
    std::fs::write(f.path.join("sessions-mc-1"), "5").unwrap();
    f.mc.assign(&[
        assign("mc-1", 0, 1, None, None),
        assign("mc-2", 1, 2, Some(("mc-1", 0)), None),
    ]);
    f.report("mc-2", "forking", 2).await;
    let r = f.report("mc-2", "running", 2).await;
    let ev = f.events();
    let tag = &f.fork_tags("mc-1", "mc-2")[0];
    let snap = ev
        .iter()
        .position(|e| e[0] == "snapshot_create" && e[3] == *tag)
        .unwrap_or_else(|| panic!("{ev:?}"));
    assert_eq!(ev[snap][1], "mc-1", "the fork snapshots its source");
    assert_eq!(
        ev[snap].len(),
        5,
        "the fork's snapshot does not stop its source: {:?}",
        ev[snap]
    );
    // The target's old VM stops only after the snapshot, and the copy restores after that.
    let old_exit = ev
        .iter()
        .position(|e| e[0] == "exit" && e[1] == "mc-2")
        .unwrap();
    let run = ev
        .iter()
        .position(|e| e[0] == "snapshot_run" && e[1] == "mc-2" && e[3] == *tag)
        .unwrap();
    assert!(snap < old_exit && old_exit < run, "{ev:?}");
    assert!(
        !ev.iter().any(|e| e[0] == "exit" && e[1] == "mc-1"),
        "the source never stops: {ev:?}"
    );
    // The copy carries the source's world and its bots' sessions.
    assert_eq!(
        std::fs::read_to_string(f.path.join("sessions-mc-2"))
            .unwrap()
            .trim(),
        "6"
    );
    assert!(r.timings.contains_key("snapshot_ms"), "{:?}", r.timings);
    f.mc.stop().await;
}

/// `fcvm snapshot create` writes the memory a VM changed since its last snapshot when that
/// snapshot exists, and all of its memory when it does not (3.5 to 4.7 s against 0.5 s for a
/// 1 GiB server). A fork's snapshot is the last one of its source and of its copy, so it stays
/// while either could be forked again, and goes once neither can.
///
/// RED BEFORE THE FIX: the snapshot was removed as soon as the copy ran, and the second fork of
/// the source and the fork of the copy were both `full`.
#[tokio::test]
async fn a_forks_snapshot_stays_while_its_source_or_its_copy_can_be_forked() {
    let mut f = fake().await;
    let all = |g1, g2, fork2, g3, fork3| {
        [
            assign("mc-1", 0, g1, None, None),
            assign("mc-2", 1, g2, fork2, None),
            assign("mc-3", 2, g3, fork3, None),
        ]
    };
    f.mc.assign(&all(1, 1, None, 1, None));
    for id in IDS {
        f.report(id, "running", 1).await;
    }
    // mc-1 is copied to mc-2, then again to mc-3, and then the first copy is copied.
    let of_1 = Some(("mc-1", 0));
    f.mc.assign(&all(1, 2, of_1, 1, None));
    f.report("mc-2", "running", 2).await;
    let first = f.fork_tags("mc-1", "mc-2").remove(0);
    f.left_on_disk(&[&first]).await;
    f.mc.assign(&all(1, 2, of_1, 2, of_1));
    f.report("mc-3", "running", 2).await;
    let second = f.fork_tags("mc-1", "mc-3").remove(0);
    // mc-2 still has the first as its last snapshot; mc-1 and mc-3 have the second.
    f.left_on_disk(&[&first, &second]).await;
    f.mc.assign(&all(1, 2, of_1, 3, Some(("mc-2", 1))));
    f.report("mc-3", "running", 3).await;
    let third = f.fork_tags("mc-2", "mc-3").remove(0);
    assert_eq!(
        f.fork_snapshots(),
        [("mc-1", "diff"), ("mc-1", "diff"), ("mc-2", "diff")]
            .map(|(a, b)| (a.to_string(), b.to_string())),
        "a fork wrote its source's whole memory: {:?}",
        f.events()
    );
    // The first was mc-2's until mc-2 was snapshotted again; mc-1 keeps the second.
    f.left_on_disk(&[&second, &third]).await;
    // Reset to the gold snapshot, no server needs a fork's snapshot any more.
    f.mc.assign(&all(2, 3, None, 4, None));
    for (id, generation) in [("mc-1", 2), ("mc-2", 3), ("mc-3", 4)] {
        f.report(id, "running", generation).await;
    }
    f.left_on_disk(&[]).await;
    f.mc.stop().await;
}

/// Two servers copy the same source at once, and the create that made the first snapshot returns
/// last. The source's next snapshot is still written against the second one, which is the last
/// that was made of it.
///
/// RED BEFORE THE FIX: the first create's return replaced the source's base, a reset of the
/// second copy removed the second snapshot, and the next fork of the source was `full`.
#[tokio::test]
async fn two_forks_of_one_source_at_once_leave_it_its_last_snapshot() {
    let mut f = fake_with(&[("FAKE_LINGER_SECS", "1")], |_| {}).await;
    let all = |g2, fork2, g3, fork3| {
        [
            assign("mc-1", 0, 1, None, None),
            assign("mc-2", 1, g2, fork2, None),
            assign("mc-3", 2, g3, fork3, None),
        ]
    };
    let of_1 = Some(("mc-1", 0));
    f.mc.assign(&all(1, None, 1, None));
    for id in IDS {
        f.report(id, "running", 1).await;
    }
    f.mc.assign(&all(2, of_1, 2, of_1));
    f.report("mc-2", "running", 2).await;
    f.report("mc-3", "running", 2).await;
    f.mc.assign(&all(3, None, 3, None));
    f.report("mc-2", "running", 3).await;
    f.report("mc-3", "running", 3).await;
    let of_source = [f.fork_tags("mc-1", "mc-2"), f.fork_tags("mc-1", "mc-3")].concat();
    let last = f
        .events()
        .into_iter()
        .rfind(|e| e[0] == "snapshot_create" && of_source.contains(&e[3]))
        .unwrap()[3]
        .clone();
    f.left_on_disk(&[&last]).await;
    f.mc.assign(&all(4, of_1, 3, None));
    f.report("mc-2", "running", 4).await;
    assert_eq!(
        f.fork_snapshots(),
        vec![("mc-1".to_string(), "diff".to_string()); 3],
        "{:?}",
        f.events()
    );
    f.mc.stop().await;
}

/// An agent that has stopped its servers leaves none of their forks' snapshots.
#[tokio::test]
async fn a_stopped_agent_leaves_no_fork_snapshot() {
    let mut f = fake().await;
    f.mc.assign(&[
        assign("mc-1", 0, 1, None, None),
        assign("mc-2", 1, 1, None, None),
    ]);
    f.report("mc-1", "running", 1).await;
    f.report("mc-2", "running", 1).await;
    f.mc.assign(&[
        assign("mc-1", 0, 1, None, None),
        assign("mc-2", 1, 2, Some(("mc-1", 0)), None),
    ]);
    f.report("mc-2", "running", 2).await;
    let snapshots = f.snaps.clone();
    f.mc.stop().await;
    let left: Vec<_> = std::fs::read_dir(snapshots)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .filter(|n| n.to_string_lossy().starts_with("mc-fork-"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[tokio::test]
async fn a_fork_whose_source_does_not_run_here_restores_the_gold_snapshot() {
    let mut f = fake().await;
    f.mc.assign(&[assign("mc-2", 1, 1, None, None)]);
    f.report("mc-2", "running", 1).await;
    f.mc.assign(&[assign("mc-2", 1, 2, Some(("mc-1", 0)), None)]);
    let r = f.report("mc-2", "running", 2).await;
    // The tile shows the gold world where a copy was asked for, and its state says why.
    assert_eq!(
        r.error.as_deref(),
        Some(
            "restored from the gold snapshot, not copied from mc-1: mc-1 does not run on this host"
        )
    );
    let ev = f.events();
    let gold = mc_cfg(&f.snaps).gold_tag();
    assert!(
        ev.iter()
            .any(|e| e[0] == "snapshot_run" && e[1] == "mc-2" && e[3] == gold),
        "{ev:?}"
    );
    assert!(
        !ev.iter()
            .any(|e| e[0] == "snapshot_create" && e[1] != "mc-gold"),
        "{ev:?}"
    );
    f.mc.stop().await;
}

/// With one restore at a time, a server starts its restore only once the one before it is up, on
/// the first start and on a reset of all; and a server waiting for its turn keeps its old VM.
#[tokio::test]
async fn servers_take_turns_to_restore_and_a_waiting_one_keeps_running() {
    let mut f = fake_with(&[("FAKE_UP_SECS", "0.3")], |c| c.restores = 1).await;
    for generation in [1, 2] {
        let all: Vec<AssignSlot> = (0..)
            .zip(IDS)
            .map(|(i, id)| assign(id, i, generation, None, None))
            .collect();
        f.mc.assign(&all);
        for id in IDS {
            f.report(id, "running", generation).await;
        }
    }
    let ev = f.events();
    let restores: Vec<u128> = ev
        .iter()
        .filter(|e| e[0] == "snapshot_run")
        .map(|e| e.last().unwrap().parse().unwrap())
        .collect();
    assert_eq!(restores.len(), 6, "{ev:?}");
    for w in restores.windows(2) {
        assert!(
            w[1] - w[0] >= 300_000_000,
            "a restore started before the one ahead of it was up: {ev:?}"
        );
    }
    // The reset of all: each server's old VM stops when its own restore starts, not before.
    let reset: Vec<(&str, &str)> = ev
        .iter()
        .skip_while(|e| !(e[0] == "exit" && IDS.contains(&e[1].as_str())))
        .map(|e| (e[0].as_str(), e[1].as_str()))
        .collect();
    assert_eq!(reset.len(), 6, "{ev:?}");
    for pair in reset.chunks(2) {
        assert_eq!((pair[0].0, pair[1].0), ("exit", "snapshot_run"), "{ev:?}");
        assert_eq!(pair[0].1, pair[1].1, "{ev:?}");
    }
    f.mc.stop().await;
}

#[tokio::test]
async fn a_gold_snapshot_made_before_is_reused() {
    let mut f = fake().await;
    let tag = mc_cfg(&f.snaps).gold_tag();
    std::fs::create_dir_all(f.snaps.join(&tag)).unwrap();
    std::fs::write(f.snaps.join(&tag).join("config.json"), "{}").unwrap();
    std::fs::write(f.snaps.join(&tag).join("sessions"), "1").unwrap();
    let record = GoldRecord {
        sessions: 1,
        server: None,
        rootless: true,
        tls_dir: None,
        publish_tls: false,
    };
    std::fs::write(
        f.snaps.join(format!("{tag}.minecraft.json")),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    f.mc.assign(&[assign("mc-1", 0, 1, None, None)]);
    f.report("mc-1", "running", 1).await;
    let ev = f.events();
    assert!(!ev.iter().any(|e| e[1] == "mc-gold"), "no gold VM: {ev:?}");
    f.mc.stop().await;
}

#[tokio::test]
async fn stopping_the_agent_stops_every_server() {
    let mut f = fake().await;
    f.mc.assign(&[
        assign("mc-1", 0, 1, None, None),
        assign("mc-3", 2, 1, None, None),
    ]);
    f.report("mc-1", "running", 1).await;
    f.report("mc-3", "running", 1).await;
    let path = f.path.clone();
    f.mc.stop().await;
    let ev = std::fs::read_to_string(path.join("events.log")).unwrap();
    for id in ["mc-1", "mc-3"] {
        assert!(
            ev.lines().any(|l| l.starts_with(&format!("exit {id} "))),
            "{id} stopped: {ev}"
        );
    }
}

/// The next status report of the host: each server's phase byte, in the order of its places.
async fn status_phases(f: &mut Fake) -> Vec<u8> {
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let m = tokio::time::timeout_at(end, f.rx.recv())
            .await
            .expect("no status report in 10 s")
            .expect("the agent's channel closed");
        match m {
            AgentMsg::Health(h) => {
                if let Some(status) = h.minecraft {
                    let rows = fleet_core::minecraft::unbase64(&status.rows).expect("base64 rows");
                    return rows
                        .chunks(fleet_core::minecraft::STATUS_ROW_BYTES)
                        .map(|r| r[0])
                        .collect();
                }
            }
            AgentMsg::Slot(r) => f.seen.push(r),
            _ => {}
        }
    }
}

/// A host whose last server is unassigned says so once: its rows went on calling the server
/// running, and then it sent nothing more, which left the coordinator its last rows.
#[tokio::test]
async fn the_status_rows_say_so_when_the_last_server_is_unassigned() {
    let mut f = fake().await;
    f.mc.assign(&[assign("mc-1", 0, 1, None, None)]);
    f.report("mc-1", "running", 1).await;
    // the rows name it running (phase 3), and the places with no server as not reported (0)
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let phases = status_phases(&mut f).await;
        if phases == [3, 0, 0] {
            break;
        }
        assert!(
            tokio::time::Instant::now() < end,
            "never running: {phases:?}"
        );
    }
    f.mc.assign(&[]);
    // one report with every server not reported, however many reports of the stopping server
    // were already on their way
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let phases = status_phases(&mut f).await;
        if phases == [0, 0, 0] {
            break;
        }
        assert!(
            tokio::time::Instant::now() < end,
            "never emptied: {phases:?}"
        );
    }
    f.mc.stop().await;
}

/// A restore runs the tile's restore hook, which drops the scene the VM was copied with, so a
/// fork's target never serves its source's borrower before the agent posts its own scene.
#[tokio::test]
async fn every_restore_runs_the_tiles_restore_hook() {
    let mut f = fake().await;
    f.mc.assign(&[assign("mc-1", 0, 1, None, None)]);
    f.report("mc-1", "running", 1).await;
    let args = std::fs::read_to_string(f.path.join("args-mc-1")).unwrap();
    let args: Vec<&str> = args.lines().collect();
    let i = args
        .iter()
        .position(|a| *a == "--on-restore")
        .expect("no restore hook");
    assert_eq!(args[i + 1], "mctile restored");
    f.mc.stop().await;
}

/// A fork whose copy cannot run is tried once; the next attempt restores the gold snapshot
/// rather than snapshotting the source again, and the copy's snapshot is removed.
#[tokio::test]
async fn a_failed_copy_falls_back_to_the_gold_snapshot() {
    let mut f = fake_with(&[("FAKE_FAIL_FORK", "1")], |_| {}).await;
    f.mc.assign(&[
        assign("mc-1", 0, 1, None, None),
        assign("mc-2", 1, 1, None, None),
    ]);
    f.report("mc-1", "running", 1).await;
    f.report("mc-2", "running", 1).await;
    f.mc.assign(&[
        assign("mc-1", 0, 1, None, None),
        assign("mc-2", 1, 2, Some(("mc-1", 0)), None),
    ]);
    let end = tokio::time::Instant::now() + Duration::from_secs(30);
    let r = loop {
        let m = tokio::time::timeout_at(end, f.rx.recv())
            .await
            .expect("no report")
            .unwrap();
        if let AgentMsg::Slot(r) = m {
            if r.id == "mc-2" && r.phase == "running" && r.generation == 2 {
                break r;
            }
        }
    };
    assert!(!r.timings.contains_key("snapshot_ms"), "{:?}", r.timings);
    // The tile shows the gold world where a copy was asked for, and its state says why.
    let why = r.error.as_deref().unwrap_or_default();
    assert!(
        why.contains("not copied from mc-1") && why.contains("fcvm exited"),
        "the server restored from the gold snapshot does not say why it is no copy: {:?}",
        r.error
    );
    let ev = f.events();
    let snaps: Vec<_> = ev
        .iter()
        .filter(|e| e[0] == "snapshot_create" && e[1] == "mc-1")
        .collect();
    assert_eq!(snaps.len(), 1, "the source is snapshotted once: {ev:?}");
    let gold = mc_cfg(&f.snaps).gold_tag();
    assert!(
        ev.iter()
            .any(|e| e[0] == "snapshot_run" && e[1] == "mc-2" && e[3] == gold),
        "{ev:?}"
    );
    // Its source's next snapshot is written against it, so it goes with the source's reset.
    let tag = f.fork_tags("mc-1", "mc-2").remove(0);
    f.left_on_disk(&[&tag]).await;
    f.mc.assign(&[
        assign("mc-1", 0, 2, None, None),
        assign("mc-2", 1, 2, Some(("mc-1", 0)), None),
    ]);
    f.left_on_disk(&[]).await;
    f.mc.stop().await;
}

/// A fork asked for while its source's own restore is not yet acknowledged waits for the
/// acknowledgement and then copies the source. A server is up for the agent when its tile
/// answers, which is before fcvm has recorded the restore's acknowledgement, and fcvm refuses
/// to snapshot a clone before that unless the create waits (`--await-restore`).
///
/// RED BEFORE THE FIX: the fork's `snapshot create` carried no wait, was refused, and the
/// server restored from the gold snapshot instead of the copy.
#[tokio::test]
async fn a_fork_asked_for_during_its_sources_restore_waits_and_then_copies() {
    let mut f = fake_with(&[("FAKE_ACK_SECS", "1.5")], |_| {}).await;
    f.mc.assign(&[assign("mc-1", 0, 1, None, None)]);
    f.report("mc-1", "running", 1).await;
    // At once: the source answers, and its restore is acknowledged 1.5 s from now.
    f.mc.assign(&[
        assign("mc-1", 0, 1, None, None),
        assign("mc-2", 1, 1, Some(("mc-1", 0)), None),
    ]);
    f.report("mc-2", "forking", 1).await;
    let r = f.report("mc-2", "running", 1).await;
    let ev = f.events();
    let tag = f.fork_tags("mc-1", "mc-2").remove(0);
    let at = |what: &dyn Fn(&Vec<String>) -> bool| {
        ev.iter().position(what).unwrap_or_else(|| panic!("{ev:?}"))
    };
    let asked = at(&|e| e[0] == "snapshot_create" && e[1] == "mc-1" && e[3] == tag);
    let acknowledged = at(&|e| e[0] == "acked" && e[1] == "mc-1" && e[3] != "-");
    let copied = at(&|e| e[0] == "snapshot_run" && e[1] == "mc-2" && e[3] == tag);
    assert!(
        asked < acknowledged && acknowledged < copied,
        "the fork did not wait for its source's acknowledgement: {ev:?}"
    );
    assert!(
        !ev.iter().any(|e| e[0] == "snapshot_refused"),
        "a snapshot was refused: {ev:?}"
    );
    assert!(r.timings.contains_key("snapshot_ms"), "{:?}", r.timings);
    assert_eq!(r.error, None, "a copy says nothing of the gold snapshot");
    f.mc.stop().await;
}

/// A gold restore that fails is not reported as the failure of a copy. Here the fork's source
/// does not run on this host, so the server restores from the gold snapshot, and that restore
/// fails once: the next one still says there is no copy because the source does not run here,
/// and does not give the gold restore's error as the copy's.
///
/// RED BEFORE THE FIX: any failed relaunch of a server that asked for a fork was stored as
/// the fork's failure, and the next report read "not copied from mc-1: fcvm exited ...".
#[tokio::test]
async fn a_failed_gold_restore_is_not_reported_as_the_copys_failure() {
    let mut f = fake_with(&[("FAKE_FAIL_ONCE", "mc-2")], |_| {}).await;
    f.mc.assign(&[assign("mc-2", 1, 1, Some(("mc-1", 0)), None)]);
    let end = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut failed = None;
    let r = loop {
        let m = tokio::time::timeout_at(end, f.rx.recv())
            .await
            .expect("no report")
            .unwrap();
        if let AgentMsg::Slot(r) = m {
            if r.id == "mc-2" && r.phase == "failed" {
                failed = r.error.clone();
            }
            if r.id == "mc-2" && r.phase == "running" && r.generation == 1 {
                break r;
            }
        }
    };
    let failed = failed.expect("the gold restore that was to fail once did not");
    assert!(failed.contains("fcvm exited"), "{failed}");
    assert_eq!(
        r.error.as_deref(),
        Some(
            "restored from the gold snapshot, not copied from mc-1: mc-1 does not run on this host"
        ),
        "the gold restore's failure was: {failed}"
    );
    f.mc.stop().await;
}

/// A copy whose restore stalls holds its snapshot's generation lock until it is stopped: the
/// launch stops it at its ready deadline and never waits for that lock, so the deadline still
/// ends the launch, and the server is relaunched from the gold snapshot.
#[tokio::test]
async fn a_stalled_copy_is_stopped_at_its_deadline() {
    let mut f = fake_with(&[("FAKE_STALL_FORK", "1")], |c| {
        c.ready_deadline = Duration::from_secs(2)
    })
    .await;
    f.mc.assign(&[
        assign("mc-1", 0, 1, None, None),
        assign("mc-2", 1, 1, None, None),
    ]);
    f.report("mc-1", "running", 1).await;
    f.report("mc-2", "running", 1).await;
    f.mc.assign(&[
        assign("mc-1", 0, 1, None, None),
        assign("mc-2", 1, 2, Some(("mc-1", 0)), None),
    ]);
    let end = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let m = tokio::time::timeout_at(end, f.rx.recv())
            .await
            .expect("the stalled copy's launch never ended")
            .unwrap();
        if let AgentMsg::Slot(r) = m {
            if r.id == "mc-2" && r.generation == 2 && r.phase == "running" {
                break;
            }
        }
    }
    let ev = f.events();
    let stalled = ev
        .iter()
        .position(|e| e[0] == "stalled" && e[1] == "mc-2")
        .unwrap_or_else(|| panic!("{ev:?}"));
    assert!(
        ev[stalled..]
            .iter()
            .any(|e| e[0] == "exit" && e[2] == ev[stalled][2]),
        "the stalled copy was not stopped: {ev:?}"
    );
    f.mc.assign(&[
        assign("mc-1", 0, 2, None, None),
        assign("mc-2", 1, 2, Some(("mc-1", 0)), None),
    ]);
    f.left_on_disk(&[]).await;
    f.mc.stop().await;
}

/// A snapshot create that outlives its deadline is never killed: killed after it paused the
/// source, it would leave that server paused for good. It runs to its end.
#[tokio::test]
async fn a_slow_fork_snapshot_is_never_killed() {
    // The gold snapshot is there already: it has the same deadline, which no create can meet here.
    let gold = |snaps: &Path| {
        let tag = mc_cfg(snaps).gold_tag();
        std::fs::create_dir_all(snaps.join(&tag)).unwrap();
        std::fs::write(snaps.join(&tag).join("config.json"), "{}").unwrap();
        std::fs::write(snaps.join(&tag).join("sessions"), "1").unwrap();
        std::fs::write(
            snaps.join(format!("{tag}.minecraft.json")),
            r#"{"sessions": 1, "server": null, "rootless": true, "tls_dir": null, "publish_tls": false}"#,
        )
        .unwrap();
    };
    let slow = [("FAKE_SNAPSHOT_SECS", "2")];
    let deadline = |c: &mut MinecraftCfg| c.snapshot_deadline = Duration::from_millis(500);
    let mut f = fake_from(&slow, deadline, gold).await;
    f.mc.assign(&[
        assign("mc-1", 0, 1, None, None),
        assign("mc-2", 1, 1, None, None),
    ]);
    f.report("mc-1", "running", 1).await;
    f.report("mc-2", "running", 1).await;
    f.mc.assign(&[
        assign("mc-1", 0, 1, None, None),
        assign("mc-2", 1, 2, Some(("mc-1", 0)), None),
    ]);
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if f.events()
            .iter()
            .any(|e| e[0] == "snapshot_done" && e[1] == "mc-1")
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < end,
            "the snapshot create was killed: {:?}",
            f.events()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    f.mc.stop().await;
}

/// A fork snapshot an earlier agent left is removed when the agent starts.
#[tokio::test]
async fn fork_snapshots_left_by_an_earlier_agent_are_removed_at_start() {
    let f = fake_from(
        &[],
        |_| {},
        |snaps| {
            std::fs::create_dir_all(snaps.join("mc-fork-mc-2-7/disk")).unwrap();
            std::fs::write(snaps.join("mc-fork-mc-2-7.lock"), "").unwrap();
            std::fs::create_dir_all(snaps.join("mc-gold-keep")).unwrap();
        },
    )
    .await;
    assert!(!f.snaps.join("mc-fork-mc-2-7").exists());
    assert!(!f.snaps.join("mc-fork-mc-2-7.lock").exists());
    assert!(
        f.snaps.join("mc-gold-keep").exists(),
        "only fork snapshots are swept"
    );
    f.mc.stop().await;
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

/// Every fcvm this file starts by hand dies with the test process (PR_SET_PDEATHSIG), as the
/// repository's per-hop teardown rule asks: nextest's SIGKILL skips kill_on_drop.
#[test]
fn every_fcvm_this_file_spawns_dies_with_the_test() {
    let src = include_str!("test_fleet_minecraft.rs");
    let needle = concat!("Command::new(env!(\"CARGO_BIN_", "EXE_fcvm\"))");
    let mut found = 0;
    for (i, _) in src.match_indices(needle) {
        found += 1;
        let after: String = src[i..].lines().take(18).collect::<Vec<_>>().join("\n");
        assert!(
            after.contains("arm_test_pdeathsig"),
            "a spawn without a parent-death signal:\n{after}"
        );
    }
    assert!(found > 0, "the check found no spawn to look at");
}

/// `fcvm fleet agent` on a host with no IPv6 prefix, speaking on its stdin and stdout.
fn rootless_agent(fcvm: &Path, podman: &Path, snaps: &Path, base: u16) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_fcvm"));
    cmd.args(["fleet", "agent", "--stdio", "--host", "h", "--image", "x"])
        .args(["--base-port", &base.to_string()])
        .args(["--sysfs-root", "/nonexistent-sysfs"])
        .arg("--fcvm")
        .arg(fcvm)
        .arg("--windows-podman")
        .arg(podman)
        // The fcvm the agent runs would keep its snapshots in the same place.
        .env("FCVM_DATA_DIR", snaps.parent().unwrap())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true);
    arm_test_pdeathsig(&mut cmd);
    cmd
}

/// An agent given a gold snapshot (`--minecraft-snapshot`) restores its servers from it, boots no
/// gold VM and runs no podman, and its hello names the server from the snapshot's record.
#[tokio::test]
async fn an_agent_given_a_gold_snapshot_makes_none_and_needs_no_podman() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let snaps = path.join("snapshots");
    std::fs::create_dir_all(snaps.join("given")).unwrap();
    std::fs::write(snaps.join("given/config.json"), "{}").unwrap();
    std::fs::write(snaps.join("given/sessions"), "1").unwrap();
    std::fs::write(
        snaps.join("given.minecraft.json"),
        r#"{"sessions": 1, "server": "Pumpkin given", "rootless": true, "tls_dir": null, "publish_tls": false}"#,
    )
    .unwrap();
    let fcvm = wrapper(path, &snaps, &[]);
    let (base, listeners) = ports_in_a_row(1).await;
    for l in listeners {
        serve_tile_on(l, path, "mc-1");
    }
    let mut child = rootless_agent(&fcvm, Path::new("/nonexistent/podman"), &snaps, base)
        .args(["--minecraft=1", "--minecraft-snapshot=given"])
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let msg = serde_json::to_string(&fleet_core::protocol::CoordMsg::Assign {
        slots: vec![assign("mc-1", 0, 1, None, None)],
        region: None,
    })
    .unwrap();
    let _ = stdin.write_all(format!("{msg}\n").as_bytes()).await;
    let end = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut server = None;
    loop {
        let line = tokio::time::timeout_at(end, lines.next_line())
            .await
            .expect("the server running within 30 s")
            .unwrap()
            .expect("the agent stopped before its server ran");
        match serde_json::from_str(&line) {
            Ok(AgentMsg::Hello {
                minecraft_server, ..
            }) => server = minecraft_server,
            Ok(AgentMsg::Slot(r)) if r.phase == "running" => break,
            _ => {}
        }
    }
    assert_eq!(server.as_deref(), Some("Pumpkin given"));
    let args = std::fs::read_to_string(path.join("args-mc-1")).unwrap();
    assert!(args.contains("--snapshot\ngiven\n"), "{args}");
    assert!(!path.join("args-mc-gold").exists(), "a gold VM was started");
    drop(stdin);
    tokio::time::timeout(Duration::from_secs(20), child.wait())
        .await
        .expect("the agent stops with its connection")
        .unwrap();
}

/// An agent given its image as a file, as `fcvm fleet agent` starts it: the copy it takes is in
/// the image cache of the configured `assets_dir`, where the fcvm it runs looks for it, and the
/// gold VM boots that copy.
///
/// RED BEFORE THE FIX: the agent copied the image to /mnt/fcvm-btrfs whatever the config said,
/// and in a container, where nobody can write there, it stopped with "Permission denied".
#[tokio::test]
async fn an_agent_keeps_a_given_image_in_the_configured_assets_dir() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let (snaps, assets) = (path.join("snapshots"), path.join("assets"));
    std::fs::create_dir_all(&snaps).unwrap();
    std::fs::create_dir_all(path.join("config/fcvm")).unwrap();
    let config = include_str!("../rootfs-config.toml");
    let line = "assets_dir = \"/mnt/fcvm-btrfs\"\n";
    assert_eq!(config.matches(line).count(), 1);
    std::fs::write(
        path.join("config/fcvm/rootfs-config.toml"),
        config.replace(line, &format!("assets_dir = \"{}\"\n", assets.display())),
    )
    .unwrap();
    let image = path.join("image.tar");
    let mut archive = tar::Builder::new(std::fs::File::create(&image).unwrap());
    for (name, bytes) in [
        (
            "config.json",
            r#"{"config":{"Labels":{"fcvm.minecraft.server":"Given"}}}"#,
        ),
        (
            "manifest.json",
            r#"[{"Config":"config.json","RepoTags":["localhost/mc:1"]}]"#,
        ),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        archive
            .append_data(&mut header, name, bytes.as_bytes())
            .unwrap();
    }
    archive.finish().unwrap();
    let fcvm = wrapper(path, &snaps, &[]);
    let (base, listeners) = ports_in_a_row(2).await;
    drop(listeners);
    let mut child = rootless_agent(&fcvm, Path::new("/nonexistent/podman"), &snaps, base)
        .env("FCVM_CONFIG_DIR", path.join("config"))
        .arg("--minecraft=1")
        .arg(format!(
            "--minecraft-image=docker-archive:{}",
            image.display()
        ))
        .spawn()
        .unwrap();
    let end = tokio::time::Instant::now() + Duration::from_secs(30);
    let args = loop {
        if let Ok(args) = std::fs::read_to_string(path.join("args-mc-gold")) {
            if args.contains("docker-archive:") {
                break args;
            }
        }
        let ended = child.try_wait().unwrap();
        assert!(ended.is_none(), "the agent stopped: {ended:?}");
        assert!(tokio::time::Instant::now() < end, "no gold VM in 30 s");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let cache = format!("docker-archive:{}/image-cache/", assets.display());
    assert!(args.contains(&cache), "{args}");
}

/// A gold snapshot whose network or TLS this agent's servers cannot take is refused at start.
#[test]
fn a_given_gold_snapshot_must_match_the_agents_network() {
    use fcvm::fleet::agent::minecraft::given_gold;
    let dir = tempfile::tempdir().unwrap();
    let tls = Some(Path::new("/run/a-tls"));
    let error = |tag: &str, rootless, tls_dir, publish_tls| {
        let e = given_gold(dir.path(), tag, rootless, tls_dir, publish_tls).unwrap_err();
        format!("{e:#}")
    };
    let record = |tls_dir: &str, publish_tls: bool| {
        std::fs::write(
            dir.path().join("g.minecraft.json"),
            format!(
                r#"{{"sessions": 1, "rootless": true, "tls_dir": {tls_dir}, "publish_tls": {publish_tls}}}"#
            ),
        )
        .unwrap();
    };
    assert!(error("g", true, None, false).contains("missing or unreadable"));
    std::fs::create_dir_all(dir.path().join("g")).unwrap();
    std::fs::write(dir.path().join("g/config.json"), "{}").unwrap();
    record("null", false);
    assert!(given_gold(dir.path(), "g", true, None, false).is_ok());
    assert!(error("g", false, None, false).contains("is of a rootless server"));
    // A tile started without a certificate has no TLS listener, published or not.
    assert!(error("g", true, tls, false).contains("with no TLS certificate"));
    record(r#""/run/a-tls""#, false);
    assert!(given_gold(dir.path(), "g", true, tls, false).is_ok());
    assert!(error("g", true, None, false).contains("this agent has no TLS certificate"));
    // Every restore maps the gold's directory, which another agent's refreshes never reach.
    let other = Some(Path::new("/run/b-tls"));
    assert!(error("g", true, other, false).contains("in /run/a-tls, and this agent"));
    assert!(error("g", true, tls, true).contains("publishes no TLS port"));
    record(r#""/run/a-tls""#, true);
    assert!(given_gold(dir.path(), "g", true, tls, true).is_ok());
    assert!(error("g", true, tls, false).contains("publishes a TLS port"));
}

/// An agent on a host with no IPv6 prefix, as `fcvm fleet agent` starts it: every server runs in
/// rootless mode, its tile published at the host's own port, and the page's URL names that port.
///
/// RED BEFORE THE FIX: the agent exited with "--minecraft needs the host's IPv6 prefix".
#[tokio::test]
async fn an_agent_without_an_ipv6_prefix_runs_its_servers_rootless() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let snaps = path.join("snapshots");
    std::fs::create_dir_all(&snaps).unwrap();
    let fcvm = wrapper(path, &snaps, &[]);
    let podman = path.join("podman");
    std::fs::write(&podman, "#!/bin/sh\nprintf 'img-1\\tPumpkin test\\n'\n").unwrap();
    std::fs::set_permissions(&podman, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    // Three ports in a row: two servers' and the gold's. The tiles hold them from here on.
    let names = ["mc-1", "mc-2", "mc-gold"];
    let (base, listeners) = ports_in_a_row(names.len()).await;
    for (l, name) in listeners.into_iter().zip(names) {
        serve_tile_on(l, path, name);
    }
    let mut child = rootless_agent(&fcvm, &podman, &snaps, base)
        .arg("--minecraft=2")
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let list = [
        assign("mc-1", 0, 1, None, None),
        assign("mc-2", 1, 1, None, None),
    ];
    let msg = serde_json::to_string(&fleet_core::protocol::CoordMsg::Assign {
        slots: list.to_vec(),
        region: None,
    })
    .unwrap();
    // The agent may have refused its arguments and gone: what it says on stdout decides.
    let _ = stdin.write_all(format!("{msg}\n").as_bytes()).await;
    let mut urls = std::collections::BTreeMap::new();
    let end = tokio::time::Instant::now() + Duration::from_secs(30);
    while urls.len() < 2 {
        let line = tokio::time::timeout_at(end, lines.next_line())
            .await
            .expect("both servers running within 30 s")
            .unwrap()
            .expect("the agent stopped before its servers ran");
        if let Ok(AgentMsg::Slot(r)) = serde_json::from_str(&line) {
            if r.phase == "running" {
                assert_eq!(r.ipv6, None);
                urls.insert(r.id, r.frame_url.unwrap());
            }
        }
    }
    assert_eq!(urls["mc-1"], format!("ws://127.0.0.1:{base}/view"));
    assert_eq!(urls["mc-2"], format!("ws://127.0.0.1:{}/view", base + 1));
    let args = |name: &str| std::fs::read_to_string(path.join(format!("args-{name}"))).unwrap();
    assert!(args("mc-gold").contains(&format!(
        "--network\nrootless\n--publish\n127.0.0.1:{}:8080\n",
        base + 2
    )));
    assert!(args("mc-2").contains(&format!("--publish\n127.0.0.1:{}:8080\n", base + 1)));
    drop(stdin);
    let status = tokio::time::timeout(Duration::from_secs(20), child.wait())
        .await
        .expect("the agent stops with its connection")
        .unwrap();
    assert!(status.success(), "{status}");
}

/// The servers' HTTP ports run up from `--base-port`, so with enough of them they reach the TLS
/// ports that run up from `--tls-publish-base`, and the later of the two VMs could never publish
/// its port. The agent refuses such a pair before it starts anything, whichever place it is:
/// eight GPUs and 100 servers on the documented bases, or the gold alone. An agent given a gold
/// snapshot starts no gold VM, so that place is nobody's.
///
/// RED BEFORE THE FIX: both agents started and said hello.
#[tokio::test]
async fn an_agent_refuses_a_server_port_another_listener_has() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let podman = path.join("podman");
    std::fs::write(&podman, "#!/bin/sh\nprintf 'img-1\\tPumpkin test\\n'\n").unwrap();
    std::fs::set_permissions(&podman, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let gpus: Vec<String> = (0..8).map(|i| format!("0000:0{i}:00.0=GPU")).collect();
    // 8 GPUs take 20100 to 20107 and N servers the ports from 20108; the gold follows them.
    std::fs::create_dir_all(path.join("given")).unwrap();
    std::fs::write(path.join("given/config.json"), "{}").unwrap();
    std::fs::write(
        path.join("given.minecraft.json"),
        r#"{"sessions": 1, "server": null, "rootless": true, "tls_dir": null, "publish_tls": false}"#,
    )
    .unwrap();
    let given: &[&str] = &["--minecraft-snapshot", "given"];
    for (servers, more, clash) in [
        ("100", &[][..], Some("GPU 0 (TLS) and Minecraft server 92")),
        ("92", &[], Some("GPU 0 (TLS) and the Minecraft gold VM")),
        ("92", given, None),
        ("91", &[], None),
    ] {
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_fcvm"));
        cmd.args(["fleet", "agent", "--stdio", "--host", "h", "--image", "x"])
            .args(["--base-port", "20100", "--tls-publish-base", "20200"])
            .args(["--gpus", &gpus.join(","), "--minecraft", servers])
            .args(more)
            .args(["--fcvm", "/bin/false", "--sysfs-root"])
            .arg(path.join("sysfs"))
            .arg("--windows-podman")
            .arg(&podman)
            .arg("--minecraft-snapshot-dir")
            .arg(path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        arm_test_pdeathsig(&mut cmd);
        let out = tokio::time::timeout(Duration::from_secs(20), cmd.output())
            .await
            .expect("the agent ends with its connection")
            .unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        let hello = String::from_utf8_lossy(&out.stdout).contains("\"hello\"");
        match clash {
            Some(pair) => {
                assert!(!out.status.success() && !hello, "{servers} servers: {said}");
                assert!(
                    said.contains(&format!("{pair} would both listen on host port 20200")),
                    "{servers} servers: {said}"
                );
            }
            None => assert!(out.status.success() && hello, "{servers} servers: {said}"),
        }
    }
}
