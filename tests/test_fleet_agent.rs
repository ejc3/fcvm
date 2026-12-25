//! The fleet agent against a fake fcvm (tests/fixtures/fake-fcvm.sh) and fake renderers:
//! reconcile, parallel relaunch, teardown before relaunch, backoff, and VMs dying with
//! the agent.

mod fleet_support;

// The library's `cfg(test)` module, by path: an address that refuses while the test holds
// it, and a port for a program that binds it itself.
#[path = "../src/test_ports.rs"]
mod test_ports;

use fcvm::fleet::agent::slot::AgentCfg;
use fcvm::fleet::agent::{serve, Agent, AggregateCfg, AggregatePublic};
use fcvm::fleet::lines::{spawn_writer, LineReader};
use fleet_core::protocol::{AgentMsg, AssignSlot, CoordMsg, SharedScene, SlotReport};
use fleet_core::scene::Scene;
use fleet_core::state::Gpu;
use fleet_core::tiling::Rect;
use fleet_support::*;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::{DuplexStream, ReadHalf, WriteHalf};
use tokio::sync::mpsc;

struct Fake {
    dir: tempfile::TempDir,
    fcvm: PathBuf,
    base: u16,
    scenes: Scenes,
    budgets: Scenes,
}

/// A temp dir, a wrapper that runs the fake fcvm with `env`, and `gpus` fake renderers.
fn fake(gpus: usize, env: &[(&str, &str)]) -> Fake {
    fake_with(gpus, env, None)
}

/// [`fake`] with its renderers on listeners the test bound (the first port, and each one).
fn fake_with(
    gpus: usize,
    env: &[(&str, &str)],
    renderers: Option<(u16, Vec<std::net::TcpListener>)>,
) -> Fake {
    let dir = tempfile::tempdir().unwrap();
    let mut script = format!(
        "#!/bin/sh\nexport FAKE_FCVM_DIR='{}'\n",
        dir.path().display()
    );
    for (k, v) in env {
        script.push_str(&format!("export {k}='{v}'\n"));
    }
    script.push_str(&format!("exec '{}' \"$@\"\n", fake_fcvm().display()));
    let fcvm = dir.path().join("fcvm");
    std::fs::write(&fcvm, script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&fcvm, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (base, listeners) = renderers.unwrap_or_else(|| consecutive_listeners(gpus));
    let (scenes, budgets) = start_renderers_with_budgets(dir.path(), base, listeners);
    Fake {
        dir,
        fcvm,
        base,
        scenes,
        budgets,
    }
}

fn gpus(n: usize) -> Vec<Gpu> {
    (0..n)
        .map(|i| Gpu {
            sbdf: format!("0000:{:02x}:00.0", i + 1),
            name: "Tesla T4".into(),
        })
        .collect()
}

fn cfg(fcvm: &Path) -> AgentCfg {
    AgentCfg {
        fcvm: fcvm.to_path_buf(),
        image: "localhost/renderer".into(),
        extra_args: vec![],
        publish_ip: "127.0.0.1".into(),
        frame_host: "gpu-host.example".into(),
        ipv6_prefix: None,
        frame_zone: None,
        tls_publish_base: None,
        public_ipv4: None,
        place: None,
        sysfs_root: PathBuf::from("/nonexistent-sysfs"),
        start_timeout: Duration::from_secs(20),
        stop_grace: Duration::from_secs(10),
        gpu_free_timeout: Duration::from_secs(5),
        health_interval: Duration::from_millis(200),
        backoff_min: Duration::from_secs(1),
        backoff_max: Duration::from_secs(30),
        stable_after: Duration::from_secs(60),
        scrub: false,
        scrub_timeout: Duration::from_secs(10),
        quarantine_after: 3,
        gone_for: Duration::from_millis(50),
        phone: None,
        scene_token: Default::default(),
    }
}

/// The test plays the coordinator over an in-memory pipe.
struct Coord {
    to_agent: mpsc::UnboundedSender<CoordMsg>,
    from_agent: LineReader<ReadHalf<DuplexStream>>,
    agent: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
    seen: Vec<AgentMsg>,
}

impl Coord {
    fn start(f: &Fake, n: usize, cfg: AgentCfg) -> Coord {
        Self::start_with(f, n, cfg, None)
    }

    fn start_with(f: &Fake, n: usize, cfg: AgentCfg, spot_notice_url: Option<String>) -> Coord {
        Self::run(Self::agent(f, n, cfg, spot_notice_url))
    }

    fn agent(f: &Fake, n: usize, cfg: AgentCfg, spot_notice_url: Option<String>) -> Agent {
        Agent {
            host: "gpu-host".into(),
            gpus: gpus(n),
            phones: vec![],
            capacity: n,
            base_port: f.base,
            cfg,
            spot_notice_url,
            spot_poll: Duration::from_millis(50),
            aggregate: None,
            starts: None,
            store_ready_file: None,
            boot: Default::default(),
            ipv4_front: None,
            machine: None,
            renders: None,
            potato: None,
            windows: None,
            minecraft: None,
        }
    }

    fn run(agent: Agent) -> Coord {
        let (coord_side, agent_side) = tokio::io::duplex(1 << 20);
        let (agent_in, agent_out): (ReadHalf<DuplexStream>, WriteHalf<DuplexStream>) =
            tokio::io::split(agent_side);
        let (coord_in, coord_out) = tokio::io::split(coord_side);
        let task = tokio::spawn(serve(agent, agent_in, agent_out));
        let (to_agent, _w) = spawn_writer::<CoordMsg, _>(coord_out, "agent");
        Coord {
            to_agent,
            from_agent: LineReader::new(coord_in, "agent"),
            agent: Some(task),
            seen: Vec::new(),
        }
    }

    fn send(&self, m: CoordMsg) {
        self.to_agent.send(m).unwrap();
    }

    fn assign(&self, slots: &[(&str, usize, u64, Option<Rect>)]) {
        self.send(CoordMsg::Assign {
            slots: slots
                .iter()
                .map(|(id, gpu, generation, rect)| AssignSlot {
                    id: id.to_string(),
                    sbdf: format!("0000:{:02x}:00.0", gpu + 1),
                    generation: *generation,
                    rect: *rect,
                    private_camera: None,
                    layout_generation: 0,
                    rect_from_frame: 0,
                    previous_rect: None,
                    standby: false,
                    warm: false,
                    phone: None,
                    windows: None,
                    minecraft: None,
                })
                .collect(),
            region: None,
        });
    }

    async fn next(&mut self) -> AgentMsg {
        let m = tokio::time::timeout(Duration::from_secs(30), self.from_agent.next::<AgentMsg>())
            .await
            .expect("agent message within 30 s")
            .unwrap()
            .expect("agent connection open");
        self.seen.push(m.clone());
        m
    }

    /// Read until every slot in `ids` reported `phase` at `generation`; returns those
    /// reports.
    async fn until(
        &mut self,
        ids: &[&str],
        phase: &str,
        generation: u64,
    ) -> BTreeMap<String, SlotReport> {
        let mut got = BTreeMap::new();
        while got.len() < ids.len() {
            if let AgentMsg::Slot(r) = self.next().await {
                if ids.contains(&r.id.as_str()) && r.phase == phase && r.generation == generation {
                    got.insert(r.id.clone(), r);
                }
            }
        }
        got
    }

    /// Close the agent's input and wait for it to stop every VM and return.
    async fn close(mut self) {
        let task = self.agent.take().unwrap();
        drop(self.to_agent);
        tokio::time::timeout(Duration::from_secs(30), task)
            .await
            .expect("agent returns after its input closes")
            .unwrap()
            .unwrap();
    }
}

fn rect(x: f64) -> Option<Rect> {
    Some(Rect {
        x,
        y: 0.0,
        w: 0.25,
        h: 1.0,
    })
}

fn scene() -> CoordMsg {
    CoordMsg::Scene(SharedScene::new(&Scene::new(1_000), 32.0 / 9.0))
}

#[tokio::test]
async fn reconcile_starts_every_assigned_slot_and_reports_its_timings() {
    let f = fake(2, &[]);
    let mut c = Coord::start(&f, 2, cfg(&f.fcvm));
    match c.next().await {
        AgentMsg::Hello {
            host,
            gpus,
            capacity,
            ..
        } => {
            assert_eq!(host, "gpu-host");
            assert_eq!(gpus.len(), 2);
            assert_eq!(capacity, 2);
        }
        other => panic!("first message must be hello, got {other:?}"),
    }
    c.send(scene());
    c.assign(&[("slot-1", 0, 1, rect(0.0)), ("slot-2", 1, 1, rect(0.25))]);
    let running = c.until(&["slot-1", "slot-2"], "running", 1).await;
    for (i, (id, r)) in running.iter().enumerate() {
        assert_eq!(r.vm.as_deref(), Some(format!("fleet-{id}").as_str()));
        assert_eq!(
            r.frame_url.as_deref(),
            Some(format!("ws://gpu-host.example:{}/frames", f.base + i as u16).as_str())
        );
        for key in [
            "renderer_gpu_ready_ms",
            "renderer_first_frame_ms",
            "teardown_ms",
            "restore_ms",
            "ack_ms",
            "gpu_ms",
            "container_ms",
            "first_frame_ms",
            "total_ms",
        ] {
            assert!(
                r.timings.contains_key(key),
                "{id} lacks {key}: {:?}",
                r.timings
            );
        }
        assert_eq!(r.timings["ack_ms"], 300);
        assert_eq!(r.timings["gpu_ms"], 250);
        assert!(r.timings["restore_ms"] >= 200, "{:?}", r.timings);
    }
    // Phases arrive in order for each slot.
    for id in ["slot-1", "slot-2"] {
        let phases: Vec<String> = c
            .seen
            .iter()
            .filter_map(|m| match m {
                AgentMsg::Slot(r) if r.id == id => Some(r.phase.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(phases, vec!["restoring", "starting", "running"], "{id}");
    }
    // Each renderer got its own rectangle with the shared scene.
    for (i, x) in [0.0, 0.25].iter().enumerate() {
        let posted = f.scenes[i].lock().unwrap().clone();
        assert_eq!(posted.len(), 1, "renderer {i}: {posted:?}");
        assert_eq!(posted[0]["rect"]["x"], *x);
        assert_eq!(posted[0]["epoch_unix_ms"], 1_000);
    }
    // Health reports follow.
    loop {
        if let AgentMsg::Health(h) = c.next().await {
            assert_eq!(h.fps, 30.0);
            assert_eq!(h.gpu["name"], "fake");
            break;
        }
    }
    c.close().await;
}

#[tokio::test]
async fn relaunch_tears_down_first_and_all_slots_relaunch_in_parallel() {
    let f = fake(3, &[("FAKE_STOP_SECS", "0.6")]);
    let mut c = Coord::start(&f, 3, cfg(&f.fcvm));
    c.next().await;
    c.send(scene());
    let ids = ["slot-1", "slot-2", "slot-3"];
    c.assign(&[
        ("slot-1", 0, 1, rect(0.0)),
        ("slot-2", 1, 1, rect(0.25)),
        ("slot-3", 2, 1, None),
    ]);
    c.until(&ids, "running", 1).await;
    let clicked = Instant::now();
    c.assign(&[
        ("slot-1", 0, 2, rect(0.0)),
        ("slot-2", 1, 2, rect(0.25)),
        ("slot-3", 2, 2, None),
    ]);
    let running = c.until(&ids, "running", 2).await;
    let all_back = clicked.elapsed();

    let ev = events(f.dir.path());
    let mut exits = Vec::new();
    for id in ids {
        let name = format!("fleet-{id}");
        let starts: Vec<_> = ev
            .iter()
            .filter(|e| e.kind == "start" && e.name == name)
            .collect();
        let exit: Vec<_> = ev
            .iter()
            .filter(|e| e.kind == "exit" && e.name == name)
            .collect();
        assert_eq!(starts.len(), 2, "{name}: {ev:?}");
        assert_eq!(exit.len(), 1, "{name}: {ev:?}");
        // The old VM's process exited before the new one started.
        assert_eq!(exit[0].pid, starts[0].pid);
        assert!(
            exit[0].ns < starts[1].ns,
            "{name} started before its old VM exited: {ev:?}"
        );
        assert!(
            running[id].timings["teardown_ms"] >= 600,
            "{:?}",
            running[id].timings
        );
        exits.push(exit[0].ns);
    }
    // In parallel: the three 0.6 s teardowns ended within 0.3 s of each other, and the
    // whole relaunch took well under three teardowns back to back.
    let spread = exits.iter().max().unwrap() - exits.iter().min().unwrap();
    assert!(
        spread < 300_000_000,
        "teardowns ran one after another: spread {spread} ns"
    );
    assert!(
        all_back < Duration::from_millis(1800),
        "relaunch all took {all_back:?}"
    );
    // The stopping phase was reported for each slot at the new generation.
    for id in ids {
        assert!(c.seen.iter().any(|m| matches!(m, AgentMsg::Slot(r) if r.id == id && r.phase == "stopping" && r.generation == 2)));
    }
    c.close().await;
    let ev = events(f.dir.path());
    assert_eq!(
        ev.iter().filter(|e| e.kind == "exit").count(),
        6,
        "every VM stops when the input closes: {ev:?}"
    );
}

#[tokio::test]
async fn a_new_rect_is_posted_without_a_relaunch() {
    let f = fake(1, &[]);
    let mut c = Coord::start(&f, 1, cfg(&f.fcvm));
    c.next().await;
    c.send(scene());
    c.assign(&[("slot-1", 0, 1, rect(0.0))]);
    c.until(&["slot-1"], "running", 1).await;
    c.assign(&[("slot-1", 0, 1, rect(0.25))]);
    let deadline = Instant::now() + Duration::from_secs(10);
    while f.scenes[0].lock().unwrap().len() < 2 {
        assert!(Instant::now() < deadline, "the new rect was not posted");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(f.scenes[0].lock().unwrap()[1]["rect"]["x"], 0.25);
    // A scene change is posted too.
    let mut s = Scene::new(1_000);
    s.time_of_day = 20.0;
    c.send(CoordMsg::Scene(SharedScene::new(&s, 32.0 / 9.0)));
    while f.scenes[0].lock().unwrap().len() < 3 {
        assert!(Instant::now() < deadline, "the new scene was not posted");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(f.scenes[0].lock().unwrap()[2]["time_of_day"], 20.0);
    let starts = events(f.dir.path())
        .iter()
        .filter(|e| e.kind == "start")
        .count();
    assert_eq!(starts, 1, "a rect or scene change must not relaunch");
    c.close().await;
}

async fn wait_len(
    list: &std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    n: usize,
    what: &str,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while list.lock().unwrap().len() < n {
        assert!(Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A renderer that restarts inside its VM (the VM keeps running) answers `/health` with a
/// new `boot_id`, without the scene it was posted: the agent posts the scene and the budget
/// to it again, without a relaunch.
#[tokio::test]
async fn a_renderer_restarted_in_its_vm_gets_its_scene_again() {
    let f = fake(1, &[]);
    let boot = f.dir.path().join(format!("port-{}.boot", f.base));
    let set_boot = |id: &str| {
        let tmp = boot.with_extension("boot.tmp");
        std::fs::write(&tmp, id).unwrap();
        std::fs::rename(&tmp, &boot).unwrap();
    };
    set_boot("boot-1");
    let mut c = Coord::start(&f, 1, cfg(&f.fcvm));
    c.next().await;
    c.send(scene());
    c.send(CoordMsg::Budget(fleet_core::protocol::BudgetPlan {
        budget: 500_000,
        t: 11.2,
        every_pixel: Default::default(),
    }));
    c.assign(&[("slot-1", 0, 1, rect(0.0))]);
    c.until(&["slot-1"], "running", 1).await;
    wait_len(&f.budgets[0], 1, "the budget was not posted").await;
    // Health is read every 200 ms; an unchanged boot id posts nothing again.
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(f.scenes[0].lock().unwrap().len(), 1, "one scene post");
    assert_eq!(f.budgets[0].lock().unwrap().len(), 1, "one budget post");
    set_boot("boot-2");
    wait_len(
        &f.scenes[0],
        2,
        "the scene was not posted again after the renderer restarted",
    )
    .await;
    wait_len(
        &f.budgets[0],
        2,
        "the budget was not posted again after the renderer restarted",
    )
    .await;
    let scenes = f.scenes[0].lock().unwrap().clone();
    assert_eq!(scenes[1], scenes[0], "the same scene");
    let starts = events(f.dir.path())
        .iter()
        .filter(|e| e.kind == "start")
        .count();
    assert_eq!(starts, 1, "a renderer restart is not a relaunch");
    c.close().await;
}

/// A fleet renderer takes a scene or a budget only with the scene token as the bearer
/// token, and the agent sends the one it read from the certificate secret.
#[tokio::test]
async fn scene_and_budget_posts_carry_the_scene_token() {
    let f = fake(1, &[]);
    // The fake renderer on this port requires the token (fleet/PROTOCOL.md, "Access").
    std::fs::write(
        f.dir.path().join(format!("port-{}.token", f.base)),
        "tok-1\n",
    )
    .unwrap();
    let mut cfg = cfg(&f.fcvm);
    cfg.scene_token = fcvm::fleet::coord::scene_token::SceneToken::new(Some("tok-1".into()));
    let mut c = Coord::start(&f, 1, cfg);
    c.next().await;
    c.send(scene());
    c.assign(&[("slot-1", 0, 1, rect(0.0))]);
    c.until(&["slot-1"], "running", 1).await;
    wait_len(&f.scenes[0], 1, "the scene was refused").await;
    c.send(CoordMsg::Budget(fleet_core::protocol::BudgetPlan {
        budget: 500_000,
        t: 11.2,
        every_pixel: Default::default(),
    }));
    wait_len(&f.budgets[0], 1, "the budget was refused").await;
}

/// The grid budget reaches a wall tile's renderer, again after every scene post (a new
/// scene clears the renderer's schedule), never a renderer drawing the whole image for a
/// claim; the agent forwards the renderer's `budget_fit` and `t`.
#[tokio::test]
async fn the_grid_budget_is_posted_to_wall_tiles_after_every_scene() {
    let f = fake(1, &[]);
    let mut c = Coord::start(&f, 1, cfg(&f.fcvm));
    c.next().await;
    c.send(scene());
    c.assign(&[("slot-1", 0, 1, rect(0.0))]);
    c.until(&["slot-1"], "running", 1).await;
    let grid = fleet_core::protocol::BudgetPlan {
        budget: 500_000,
        t: 11.2,
        every_pixel: Default::default(),
    };
    c.send(CoordMsg::Budget(grid.clone()));
    wait_len(&f.budgets[0], 1, "the budget was not posted").await;
    assert_eq!(
        f.budgets[0].lock().unwrap()[0],
        serde_json::json!({"budget": 500_000, "t": 11.2})
    );
    loop {
        if let AgentMsg::Health(h) = c.next().await {
            assert_eq!(h.budget_fit, Some(1.0e6));
            assert_eq!(h.t, Some(1.5));
            assert_eq!(h.render_ms_max, Some(12.5));
            break;
        }
    }
    let mut s = Scene::new(1_000);
    s.time_of_day = 20.0;
    c.send(CoordMsg::Scene(SharedScene::new(&s, 32.0 / 9.0)));
    wait_len(
        &f.budgets[0],
        2,
        "the budget was not posted again after the scene",
    )
    .await;
    let posted = f.budgets[0].lock().unwrap().clone();
    assert_eq!(posted[1], posted[0]);

    // A claim: the renderer draws the whole image and chooses its own budget.
    c.send(CoordMsg::Assign {
        slots: vec![AssignSlot {
            id: "slot-1".into(),
            sbdf: "0000:01:00.0".into(),
            generation: 2,
            rect: None,
            private_camera: Some(vec![]),
            layout_generation: 0,
            rect_from_frame: 0,
            previous_rect: None,
            standby: false,
            warm: false,
            phone: None,
            windows: None,
            minecraft: None,
        }],
        region: None,
    });
    c.until(&["slot-1"], "running", 2).await;
    let mut healths = 0;
    while healths < 3 {
        if let AgentMsg::Health(_) = c.next().await {
            healths += 1;
        }
    }
    assert_eq!(
        f.budgets[0].lock().unwrap().len(),
        2,
        "a claimed GPU got the grid budget"
    );
    c.assign(&[("slot-1", 0, 3, rect(0.0))]);
    c.until(&["slot-1"], "running", 3).await;
    wait_len(
        &f.budgets[0],
        3,
        "the budget was not posted when the claim ended",
    )
    .await;
    c.close().await;
}

/// A borrowed GPU (`private_camera` in its assignment) relaunches and draws the whole
/// image with the private camera; when the claim ends it relaunches again and draws its
/// tile of the shared scene.
#[tokio::test]
async fn a_private_session_draws_the_whole_image_with_its_own_camera() {
    let f = fake(1, &[]);
    let mut c = Coord::start(&f, 1, cfg(&f.fcvm));
    c.next().await;
    c.send(scene());
    c.assign(&[("slot-1", 0, 1, rect(0.25))]);
    c.until(&["slot-1"], "running", 1).await;
    let private = vec![fleet_core::scene::Keyframe {
        t: 3.0,
        pos: [1.0, 2.0, 3.0],
        look: [4.0, 2.0, 3.0],
        fov_deg: 50.0,
        intent: Some("claim-intent".into()),
    }];
    let slot =
        |generation: u64, rect: Option<Rect>, camera: Option<Vec<fleet_core::scene::Keyframe>>| {
            CoordMsg::Assign {
                slots: vec![AssignSlot {
                    id: "slot-1".into(),
                    sbdf: "0000:01:00.0".into(),
                    generation,
                    rect,
                    private_camera: camera,
                    layout_generation: 0,
                    rect_from_frame: 0,
                    previous_rect: None,
                    standby: false,
                    warm: false,
                    phone: None,
                    windows: None,
                    minecraft: None,
                }],
                region: None,
            }
        };
    c.send(slot(2, None, Some(private.clone())));
    c.until(&["slot-1"], "running", 2).await;
    let body = f.scenes[0].lock().unwrap().last().unwrap().clone();
    assert_eq!(
        body["rect"],
        serde_json::json!({"x": 0.0, "y": 0.0, "w": 1.0, "h": 1.0}),
        "a private session draws the whole image"
    );
    assert_eq!(body["camera"], serde_json::to_value(&private).unwrap());
    c.send(slot(3, rect(0.25), None));
    c.until(&["slot-1"], "running", 3).await;
    let body = f.scenes[0].lock().unwrap().last().unwrap().clone();
    assert_eq!(body["rect"]["x"], 0.25);
    assert_ne!(body["camera"], serde_json::to_value(&private).unwrap());
    let starts = events(f.dir.path())
        .iter()
        .filter(|e| e.kind == "start")
        .count();
    assert_eq!(starts, 3, "the claim and its end each restore a fresh VM");
    c.close().await;
}

#[tokio::test]
async fn a_dying_vm_is_relaunched_with_doubling_backoff() {
    let f = fake(
        1,
        &[
            ("FAKE_DIE_AFTER_SECS", "0.1"),
            ("FAKE_RESTORE_SECS", "0.05"),
        ],
    );
    let mut config = cfg(&f.fcvm);
    config.backoff_min = Duration::from_millis(200);
    config.backoff_max = Duration::from_millis(800);
    let mut c = Coord::start(&f, 1, config);
    c.next().await;
    c.send(scene());
    c.assign(&[("slot-1", 0, 1, None)]);
    // Wait for six deaths.
    let mut failed = 0;
    while failed < 6 {
        if let AgentMsg::Slot(r) = c.next().await {
            if r.phase == "failed" {
                assert!(
                    r.error.as_deref().unwrap_or("").contains("fcvm exited"),
                    "{r:?}"
                );
                // Each failure says when the agent tries again.
                let want = [200u64, 400, 800, 800, 800, 800][failed];
                assert_eq!(r.retry_in_ms, Some(want), "{r:?}");
                failed += 1;
            }
        }
    }
    let ev = events(f.dir.path());
    let starts: Vec<u128> = ev
        .iter()
        .filter(|e| e.kind == "start")
        .map(|e| e.ns)
        .collect();
    let deaths: Vec<u128> = ev
        .iter()
        .filter(|e| e.kind == "died")
        .map(|e| e.ns)
        .collect();
    assert!(starts.len() >= 6 && deaths.len() >= 6, "{ev:?}");
    // The gap from each death to the next start: 200, 400, 800, 800, 800 ms (plus
    // scheduling), never a tight loop and never over the cap by much.
    let want = [200u128, 400, 800, 800, 800];
    for (i, w) in want.iter().enumerate() {
        let gap_ms = (starts[i + 1] - deaths[i]) / 1_000_000;
        assert!(gap_ms >= *w, "gap {i} was {gap_ms} ms, want at least {w}");
        assert!(gap_ms < *w + 400, "gap {i} was {gap_ms} ms, want about {w}");
    }
    c.close().await;
}

#[tokio::test]
async fn an_unassigned_slot_is_torn_down() {
    let f = fake(2, &[]);
    let mut c = Coord::start(&f, 2, cfg(&f.fcvm));
    c.next().await;
    c.send(scene());
    c.assign(&[("slot-1", 0, 1, None), ("slot-2", 1, 1, None)]);
    c.until(&["slot-1", "slot-2"], "running", 1).await;
    c.assign(&[("slot-2", 1, 1, None)]);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let ev = events(f.dir.path());
        if ev
            .iter()
            .any(|e| e.kind == "exit" && e.name == "fleet-slot-1")
        {
            assert!(!ev
                .iter()
                .any(|e| e.kind == "exit" && e.name == "fleet-slot-2"));
            break;
        }
        assert!(
            Instant::now() < deadline,
            "slot-1 was not torn down: {ev:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    c.close().await;
}

#[tokio::test]
async fn a_gpu_this_host_lacks_is_reported_failed() {
    let f = fake(1, &[]);
    let mut c = Coord::start(&f, 1, cfg(&f.fcvm));
    c.next().await;
    c.assign(&[("slot-9", 7, 1, None)]);
    let r = c.until(&["slot-9"], "failed", 1).await;
    assert!(r["slot-9"]
        .error
        .as_deref()
        .unwrap()
        .contains("not on this host"));
    c.close().await;
}

/// The agent binary, killed outright: every fcvm it started gets SIGTERM from the kernel
/// (PR_SET_PDEATHSIG) and exits.
#[tokio::test]
async fn killing_the_agent_takes_its_vms_with_it() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let f = fake(2, &[]);
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_fcvm"))
        .args([
            "fleet",
            "agent",
            "--stdio",
            "--host",
            "gpu-host",
            "--image",
            "localhost/renderer",
        ])
        .args([
            "--base-port",
            &f.base.to_string(),
            "--gpus",
            "0000:01:00.0=T4,0000:02:00.0=T4",
        ])
        .arg("--fcvm")
        .arg(&f.fcvm)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    for m in [
        scene(),
        CoordMsg::Assign {
            slots: vec![
                AssignSlot {
                    id: "slot-1".into(),
                    sbdf: "0000:01:00.0".into(),
                    generation: 1,
                    rect: rect(0.0),
                    private_camera: None,
                    layout_generation: 0,
                    rect_from_frame: 0,
                    previous_rect: None,
                    standby: false,
                    warm: false,
                    phone: None,
                    windows: None,
                    minecraft: None,
                },
                AssignSlot {
                    id: "slot-2".into(),
                    sbdf: "0000:02:00.0".into(),
                    generation: 1,
                    rect: rect(0.25),
                    private_camera: None,
                    layout_generation: 0,
                    rect_from_frame: 0,
                    previous_rect: None,
                    standby: false,
                    warm: false,
                    phone: None,
                    windows: None,
                    minecraft: None,
                },
            ],
            region: None,
        },
    ] {
        let mut l = serde_json::to_vec(&m).unwrap();
        l.push(b'\n');
        stdin.write_all(&l).await.unwrap();
    }
    let mut running = 0;
    while running < 2 {
        let line = tokio::time::timeout(Duration::from_secs(30), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .expect("agent output");
        if let Ok(AgentMsg::Slot(r)) = serde_json::from_str::<AgentMsg>(&line) {
            if r.phase == "running" {
                running += 1;
            }
        }
    }
    let pids: Vec<u32> = events(f.dir.path())
        .iter()
        .filter(|e| e.kind == "start")
        .map(|e| e.pid)
        .collect();
    assert_eq!(pids.len(), 2);
    child.start_kill().unwrap();
    child.wait().await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let ev = events(f.dir.path());
        let exited: Vec<u32> = ev
            .iter()
            .filter(|e| e.kind == "exit")
            .map(|e| e.pid)
            .collect();
        if pids.iter().all(|p| exited.contains(p)) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "fcvm children outlived the agent: {ev:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The fake fcvm processes are gone, not just logged.
    for p in pids {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Path::new(&format!("/proc/{p}")).exists() {
            assert!(Instant::now() < deadline, "pid {p} still alive");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// A rect change that arrives between a slot's `running` report and its next pass is still
/// posted. The failpoint parks the slot task in that window while the test changes the
/// rect; before the fix the change was marked seen and never posted.
#[tokio::test]
async fn a_rect_change_right_after_running_is_posted() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let f = fake(1, &[]);
    let release = f.dir.path().join("release");
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_fcvm"))
        .args([
            "fleet",
            "agent",
            "--stdio",
            "--host",
            "gpu-host",
            "--image",
            "localhost/renderer",
        ])
        .args([
            "--base-port",
            &f.base.to_string(),
            "--gpus",
            "0000:01:00.0=T4",
        ])
        .arg("--fcvm")
        .arg(&f.fcvm)
        .env(
            "FCVM_FAILPOINT",
            format!(
                "fleet.agent.slot_running:block_until_file:{}",
                release.display()
            ),
        )
        .env("RUST_LOG", "fcvm::fleet::agent=debug")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut err = BufReader::new(child.stderr.take().unwrap()).lines();
    let send = |m: CoordMsg| {
        let mut l = serde_json::to_vec(&m).unwrap();
        l.push(b'\n');
        l
    };
    let assign = |x: f64| CoordMsg::Assign {
        slots: vec![AssignSlot {
            id: "slot-1".into(),
            sbdf: "0000:01:00.0".into(),
            generation: 1,
            rect: rect(x),
            private_camera: None,
            layout_generation: 0,
            rect_from_frame: 0,
            previous_rect: None,
            standby: false,
            warm: false,
            phone: None,
            windows: None,
            minecraft: None,
        }],
        region: None,
    };
    stdin.write_all(&send(scene())).await.unwrap();
    stdin.write_all(&send(assign(0.0))).await.unwrap();
    let mut wait_for = async |needle: &str| loop {
        let line = tokio::time::timeout(Duration::from_secs(30), err.next_line())
            .await
            .unwrap_or_else(|_| panic!("no {needle:?} on the agent's stderr"))
            .unwrap()
            .expect("agent stderr open");
        if line.contains(needle) {
            return;
        }
    };
    wait_for("FAILPOINT fleet.agent.slot_running reached").await;
    assert_eq!(f.scenes[0].lock().unwrap().len(), 1);
    stdin.write_all(&send(assign(0.25))).await.unwrap();
    wait_for("assignment applied").await;
    std::fs::write(&release, "").unwrap();
    wait_for("FAILPOINT fleet.agent.slot_running released").await;
    let deadline = Instant::now() + Duration::from_secs(10);
    while f.scenes[0].lock().unwrap().len() < 2 {
        assert!(Instant::now() < deadline, "the rect change was dropped");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(f.scenes[0].lock().unwrap()[1]["rect"]["x"], 0.25);
    drop(stdin);
    tokio::time::timeout(Duration::from_secs(30), child.wait())
        .await
        .unwrap()
        .unwrap();
}

/// A spot interruption notice in instance metadata (IMDSv2) is reported as draining.
#[tokio::test]
async fn a_spot_notice_is_reported_as_draining() {
    use axum::routing::{get, put};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;
    let polls = Arc::new(AtomicU32::new(0));
    let p = polls.clone();
    let imds = axum::Router::new()
        .route("/latest/api/token", put(|| async { "token-1" }))
        .route(
            "/latest/meta-data/spot/instance-action",
            get(move |h: axum::http::HeaderMap| {
                let p = p.clone();
                async move {
                    assert_eq!(h["x-aws-ec2-metadata-token"], "token-1");
                    // Not scheduled for the first three polls.
                    if p.fetch_add(1, Ordering::SeqCst) < 3 {
                        (axum::http::StatusCode::NOT_FOUND, String::new())
                    } else {
                        (
                            axum::http::StatusCode::OK,
                            r#"{"action":"terminate","time":"2026-10-22T10:00:00Z"}"#.to_string(),
                        )
                    }
                }
            }),
        );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, imds).await.unwrap() });
    let f = fake(1, &[]);
    let mut c = Coord::start_with(&f, 1, cfg(&f.fcvm), Some(url));
    loop {
        if let AgentMsg::Draining { reason } = c.next().await {
            assert!(reason.contains("terminate"), "{reason}");
            break;
        }
    }
    assert!(polls.load(Ordering::SeqCst) >= 4);
    c.close().await;
}

/// An agent with an aggregator (`argv`) that was given a scene, two slots of which one is placed,
/// and the region, and has reported the aggregator serving.
struct Aggregating {
    f: Fake,
    publish_ip: std::net::Ipv4Addr,
    port: u16,
    tls_port: u16,
    cert: String,
    region: Rect,
    to_agent: mpsc::UnboundedSender<CoordMsg>,
    /// Held so that the agent can go on reporting.
    _from_agent: LineReader<ReadHalf<DuplexStream>>,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
    _tls_dir: tempfile::TempDir,
    _held: Vec<Box<dyn std::any::Any>>,
}

async fn aggregating(argv: Vec<String>) -> Aggregating {
    // The aggregator binds its two ports itself, on the publish address. That address is
    // this process's own, so the renderers move to it too, on ports bound by number.
    let (held_renderers, first) = test_ports::reserved_ports_in_a_row(2);
    let publish_ip = *first.ip();
    let renderers = (0..2)
        .map(|i| std::net::TcpListener::bind((publish_ip, first.port() + i)).unwrap())
        .collect();
    let f = fake_with(2, &[], Some((first.port(), renderers)));
    let (held_port, listen) = test_ports::reserved_port();
    let (held_tls_port, tls_listen) = test_ports::reserved_port();
    let (port, tls_port) = (listen.port(), tls_listen.port());
    let tls_dir = tempfile::tempdir().unwrap();
    let ck = rcgen::generate_simple_self_signed(vec!["agg.fleet.test".to_string()]).unwrap();
    std::fs::write(
        tls_dir.path().join("tls.json"),
        serde_json::json!({"cert": ck.cert.pem(), "key": ck.signing_key.serialize_pem()})
            .to_string(),
    )
    .unwrap();
    let (coord_side, agent_side) = tokio::io::duplex(1 << 20);
    let (agent_in, agent_out) = tokio::io::split(agent_side);
    let (coord_in, coord_out) = tokio::io::split(coord_side);
    let agent = Agent {
        host: "gpu-host".into(),
        gpus: gpus(2),
        phones: vec![],
        capacity: 2,
        base_port: f.base,
        cfg: AgentCfg {
            publish_ip: publish_ip.to_string(),
            ..cfg(&f.fcvm)
        },
        spot_notice_url: None,
        spot_poll: Duration::from_millis(50),
        store_ready_file: None,
        boot: Default::default(),
        ipv4_front: None,
        machine: None,
        renders: None,
        potato: None,
        windows: None,
        starts: None,
        aggregate: Some(AggregateCfg {
            port,
            argv,
            public: Some(AggregatePublic {
                tls_file: tls_dir.path().join("tls.json"),
                v4_port: tls_port,
                ipv4: Some("192.0.2.7".into()),
                ipv6: None,
            }),
        }),
        minecraft: None,
    };
    let task = tokio::spawn(serve(agent, agent_in, agent_out));
    let (to_agent, _w) = spawn_writer::<CoordMsg, _>(coord_out, "agent");
    let mut from_agent = LineReader::new(coord_in, "agent");
    let region = Rect {
        x: 0.0,
        y: 0.0,
        w: 0.5,
        h: 0.5,
    };
    to_agent.send(scene()).unwrap();
    to_agent
        .send(CoordMsg::Assign {
            slots: vec![
                AssignSlot {
                    id: "slot-1".into(),
                    sbdf: "0000:01:00.0".into(),
                    generation: 1,
                    rect: Some(Rect {
                        x: 0.0,
                        y: 0.0,
                        w: 0.25,
                        h: 0.5,
                    }),
                    private_camera: None,
                    layout_generation: 0,
                    rect_from_frame: 0,
                    previous_rect: None,
                    standby: false,
                    warm: false,
                    phone: None,
                    windows: None,
                    minecraft: None,
                },
                AssignSlot {
                    id: "slot-2".into(),
                    sbdf: "0000:02:00.0".into(),
                    generation: 1,
                    rect: None,
                    private_camera: None,
                    layout_generation: 0,
                    rect_from_frame: 0,
                    previous_rect: None,
                    standby: false,
                    warm: false,
                    phone: None,
                    windows: None,
                    minecraft: None,
                },
            ],
            region: Some(region),
        })
        .unwrap();
    loop {
        let m = tokio::time::timeout(Duration::from_secs(30), from_agent.next::<AgentMsg>())
            .await
            .expect("an agent message")
            .unwrap()
            .unwrap();
        if let AgentMsg::Aggregate {
            frame_url,
            ipv6,
            ipv4,
            v4_port,
        } = m
        {
            assert_eq!(frame_url, format!("ws://{publish_ip}:{port}/frames"));
            assert_eq!(
                (ipv6, ipv4.as_deref(), v4_port),
                (None, Some("192.0.2.7"), Some(tls_port))
            );
            break;
        }
    }
    Aggregating {
        f,
        publish_ip,
        port,
        tls_port,
        cert: ck.cert.pem(),
        region,
        to_agent,
        _from_agent: from_agent,
        task,
        _tls_dir: tls_dir,
        _held: vec![
            Box::new(held_renderers),
            Box::new(held_port),
            Box::new(held_tls_port),
        ],
    }
}

/// With an aggregator port the agent runs `fcvm fleet aggregate` for its band and reports its
/// frame URL. Serving browsers, the aggregator listens with TLS on its IPv4 port (with the
/// renderers' certificate file) and the agent reports the host's public IPv4 address with that
/// port. It ends with its agent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_agent_runs_its_aggregator() {
    let argv = ["fleet", "aggregate", "--codec", "raw"];
    let a = aggregating(
        std::iter::once(env!("CARGO_BIN_EXE_fcvm"))
            .chain(argv)
            .map(String::from)
            .collect(),
    )
    .await;
    let (publish_ip, port, tls_port) = (a.publish_ip, a.port, a.tls_port);
    // Browsers: TLS on the IPv4 port, the stream and the health check only.
    let https = fcvm::tls_provider::client_builder()
        .use_rustls_tls()
        .tls_certs_only([reqwest::Certificate::from_pem(a.cert.as_bytes()).unwrap()])
        .resolve(
            "agg.fleet.test",
            std::net::SocketAddr::from((publish_ip, tls_port)),
        )
        .no_proxy()
        .build()
        .unwrap();
    let r = https
        .get(format!("https://agg.fleet.test:{tls_port}/healthz"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let r = https
        .get(format!("https://agg.fleet.test:{tls_port}/layout"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404, "the layout is not served to browsers");
    let health = format!("http://{publish_ip}:{port}/healthz");
    assert!(fcvm::tls_provider::get(&health).await.is_ok());
    // Closing the agent stops the aggregator.
    let task = a.task;
    drop(a.to_agent);
    tokio::time::timeout(Duration::from_secs(30), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while fcvm::tls_provider::get(&health).await.is_ok() {
        assert!(
            Instant::now() < deadline,
            "the aggregator outlived its agent"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The agent gives its aggregator the layout, the assigned region and every placed slot's
/// renderer, with the token it started it with, and each new one. The aggregator here is a
/// stand-in that keeps the last layout posted to it (the real one returns none).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_agent_feeds_its_aggregator() {
    let dir = tempfile::tempdir().unwrap();
    let (posted, alive) = (dir.path().join("layout.json"), dir.path().join("alive"));
    nix::unistd::mkfifo(&alive, nix::sys::stat::Mode::S_IRWXU).unwrap();
    // The stand-in ends when this is closed, by the test or by the kernel when the test dies: a
    // `python3` that is a launcher leaves its interpreter out of the agent's reach.
    let _alive = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&alive)
        .unwrap();
    let script = dir.path().join("aggregator.py");
    std::fs::write(
        &script,
        format!(
            r#"import http.server, os, sys, threading
alive = os.open({alive:?}, os.O_RDONLY)
threading.Thread(target=lambda: (os.read(alive, 1), os._exit(0)), daemon=True).start()
host, port = sys.argv[sys.argv.index("--listen") + 1].rsplit(":", 1)
expected = "Bearer " + os.environ["FCVM_FLEET_AGGREGATE_TOKEN"]
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self):
        self.send_response(200); self.end_headers()
    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"]))
        ok = self.path == "/layout" and self.headers.get("Authorization") == expected
        if ok:
            with open({posted:?} + ".new", "wb") as f: f.write(body)
            os.rename({posted:?} + ".new", {posted:?})
        self.send_response(200 if ok else 403); self.end_headers()
http.server.HTTPServer((host, int(port)), H).serve_forever()
"#
        ),
    )
    .unwrap();
    let a = aggregating(vec![
        "python3".into(),
        script.to_string_lossy().into_owned(),
    ])
    .await;
    let (f, publish_ip, region, to_agent) = (&a.f, a.publish_ip, a.region, &a.to_agent);
    let last = || -> serde_json::Value {
        std::fs::read(&posted)
            .map(|b| serde_json::from_slice(&b).unwrap())
            .unwrap_or_default()
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    let layout = loop {
        let l = last();
        if !l.is_null() {
            break l;
        }
        assert!(
            Instant::now() < deadline,
            "no layout reached the aggregator"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(layout["region"], serde_json::to_value(region).unwrap());
    assert_eq!(layout["epoch_unix_ms"], 1_000);
    // Only placed slots are in the region; slot-2 is on standby.
    assert_eq!(layout["tiles"].as_array().unwrap().len(), 1);
    assert_eq!(layout["tiles"][0]["id"], "slot-1");
    assert_eq!(
        layout["tiles"][0]["url"],
        format!("ws://{publish_ip}:{}/frames", f.base)
    );

    // A new region reaches it too.
    let wider = Rect {
        x: 0.0,
        y: 0.0,
        w: 0.5,
        h: 1.0,
    };
    to_agent
        .send(CoordMsg::Assign {
            slots: vec![AssignSlot {
                id: "slot-1".into(),
                sbdf: "0000:01:00.0".into(),
                generation: 1,
                rect: Some(wider),
                private_camera: None,
                layout_generation: 0,
                rect_from_frame: 0,
                previous_rect: None,
                standby: false,
                warm: false,
                phone: None,
                windows: None,
                minecraft: None,
            }],
            region: Some(wider),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let l = last();
        if l["region"] == serde_json::to_value(wider).unwrap() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the new region did not reach the aggregator"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(a.to_agent);
    tokio::time::timeout(Duration::from_secs(30), a.task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

fn standby_slot(generation: u64, standby: bool, rect: Option<Rect>) -> CoordMsg {
    CoordMsg::Assign {
        slots: vec![AssignSlot {
            id: "slot-1".into(),
            sbdf: "0000:01:00.0".into(),
            generation,
            rect,
            private_camera: None,
            layout_generation: 0,
            rect_from_frame: 0,
            previous_rect: None,
            standby,
            warm: false,
            phone: None,
            windows: None,
            minecraft: None,
        }],
        region: None,
    }
}

/// A GPU in the standby pool runs no VM: the agent scrubs it, reports the scrub and then
/// `standby`; placed on the wall later, it starts a VM at once.
#[tokio::test]
async fn a_standby_gpu_is_scrubbed_and_runs_no_vm() {
    let f = fake(1, &[]);
    let mut config = cfg(&f.fcvm);
    config.scrub = true;
    let mut c = Coord::start(&f, 1, config);
    c.next().await;
    c.send(scene());
    c.send(standby_slot(1, true, None));
    let mut scrubbed = false;
    loop {
        match c.next().await {
            AgentMsg::Scrub { sbdf, ok, .. } => {
                assert_eq!(sbdf, "0000:01:00.0");
                assert!(ok);
                scrubbed = true;
            }
            AgentMsg::Slot(r) if r.phase == "standby" => {
                assert!(scrubbed, "standby is reported after the scrub");
                break;
            }
            AgentMsg::Slot(r) => panic!("a standby GPU reported {r:?}"),
            _ => {}
        }
    }
    let ev = events(f.dir.path());
    assert_eq!(ev.iter().filter(|e| e.kind == "start").count(), 0, "{ev:?}");
    assert_eq!(ev.iter().filter(|e| e.kind == "scrub").count(), 1, "{ev:?}");
    c.send(standby_slot(1, false, rect(0.0)));
    c.until(&["slot-1"], "running", 1).await;
    c.close().await;
}

/// A scrub that fails takes the GPU out of rotation: no VM, no standby report.
#[tokio::test]
async fn a_failed_scrub_quarantines_the_gpu() {
    let f = fake(1, &[("FAKE_SCRUB_EXIT", "1")]);
    let mut config = cfg(&f.fcvm);
    config.scrub = true;
    let mut c = Coord::start(&f, 1, config);
    c.next().await;
    c.send(scene());
    c.send(standby_slot(1, true, None));
    let q = loop {
        match c.next().await {
            AgentMsg::Quarantine { sbdf, error, .. } => break (sbdf, error),
            AgentMsg::Slot(r) => assert_ne!(r.phase, "standby", "{r:?}"),
            _ => {}
        }
    };
    assert_eq!(q.0, "0000:01:00.0");
    assert!(q.1.contains("left memory nonzero"), "{}", q.1);
    c.close().await;
}

/// Three relaunches in a row that fail before the first frame quarantine the GPU, and the
/// agent stops trying it.
#[tokio::test]
async fn three_failed_relaunches_quarantine_the_gpu() {
    let f = fake(1, &[("FAKE_FAIL_START", "restore")]);
    let mut config = cfg(&f.fcvm);
    config.backoff_min = Duration::from_millis(50);
    config.backoff_max = Duration::from_millis(50);
    let mut c = Coord::start(&f, 1, config);
    c.next().await;
    c.send(scene());
    c.assign(&[("slot-1", 0, 1, rect(0.0))]);
    let mut failed = Vec::new();
    loop {
        match c.next().await {
            AgentMsg::Slot(r) if r.phase == "failed" => failed.push(r.retry_in_ms),
            AgentMsg::Quarantine { error, .. } => {
                assert!(error.contains("the restore failed"), "{error}");
                break;
            }
            _ => {}
        }
    }
    assert_eq!(
        failed,
        vec![Some(50), Some(50), None],
        "the third failure quarantines"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    let starts = events(f.dir.path())
        .iter()
        .filter(|e| e.kind == "start")
        .count();
    assert_eq!(starts, 3, "no relaunch after the quarantine");
    c.close().await;
}

/// A failure whose error names the GPU quarantines it at once.
#[tokio::test]
async fn a_failure_naming_the_gpu_quarantines_it_at_once() {
    let f = fake(1, &[("FAKE_FAIL_START", "gpu")]);
    let mut c = Coord::start(&f, 1, cfg(&f.fcvm));
    c.next().await;
    c.send(scene());
    c.assign(&[("slot-1", 0, 1, rect(0.0))]);
    let error = loop {
        if let AgentMsg::Quarantine { error, .. } = c.next().await {
            break error;
        }
    };
    assert!(error.contains("0000:01:00.0"), "{error}");
    let starts = events(f.dir.path())
        .iter()
        .filter(|e| e.kind == "start")
        .count();
    assert_eq!(starts, 1);
    c.close().await;
}

/// The quarantine says whether the GPU left the PCIe link, by its config space and not by the
/// error: the same failure on a GPU that answers is an ordinary one.
#[tokio::test]
async fn a_quarantine_says_whether_the_gpu_left_the_link() {
    for (config_space, want) in [([0xffu8; 64], true), ([0x10u8; 64], false)] {
        let f = fake(1, &[("FAKE_FAIL_START", "gpu")]);
        let sysfs = tempfile::tempdir().unwrap();
        let dev = sysfs.path().join("bus/pci/devices/0000:01:00.0");
        std::fs::create_dir_all(&dev).unwrap();
        std::fs::write(dev.join("config"), config_space).unwrap();
        let mut config = cfg(&f.fcvm);
        config.sysfs_root = sysfs.path().to_path_buf();
        let mut c = Coord::start(&f, 1, config);
        c.next().await;
        c.send(scene());
        c.assign(&[("slot-1", 0, 1, rect(0.0))]);
        let gone = loop {
            if let AgentMsg::Quarantine { gone, .. } = c.next().await {
                break gone;
            }
        };
        assert_eq!(gone, want);
        c.close().await;
    }
}

/// The hello carries the modification time of the host's store-ready marker, so the
/// coordinator can show when the store was ready during a wake.
#[tokio::test]
async fn the_hello_reports_when_the_store_was_ready() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("store-ready");
    std::fs::write(&marker, "").unwrap();
    let want = std::fs::metadata(&marker)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let f = fake(1, &[]);
    let (agent_side, coord_side) = tokio::io::duplex(1 << 20);
    let (agent_in, agent_out) = tokio::io::split(agent_side);
    let (coord_in, _coord_out) = tokio::io::split(coord_side);
    let agent = Agent {
        host: "gpu-host".into(),
        gpus: gpus(1),
        phones: vec![],
        capacity: 1,
        base_port: f.base,
        cfg: cfg(&f.fcvm),
        spot_notice_url: None,
        spot_poll: Duration::from_millis(50),
        aggregate: None,
        starts: None,
        store_ready_file: Some(marker),
        boot: Default::default(),
        ipv4_front: None,
        machine: None,
        renders: None,
        potato: None,
        windows: None,
        minecraft: None,
    };
    let task = tokio::spawn(serve(agent, agent_in, agent_out));
    let mut from_agent = LineReader::new(coord_in, "agent");
    let hello = tokio::time::timeout(Duration::from_secs(10), from_agent.next::<AgentMsg>())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    match hello {
        AgentMsg::Hello { store_ready_at, .. } => assert_eq!(store_ready_at, Some(want)),
        other => panic!("first message {other:?}"),
    }
    task.abort();
}

type Seen = std::sync::Arc<std::sync::Mutex<Option<String>>>;

// tungstenite's handshake callback must return its own large `ErrorResponse` as the error.
#[allow(clippy::result_large_err)]
async fn accept_agent(
    listener: &tokio::net::TcpListener,
    seen: &Seen,
) -> tokio_tungstenite::WebSocketStream<tokio::net::TcpStream> {
    let seen = seen.clone();
    let (tcp, _) = listener.accept().await.unwrap();
    tokio_tungstenite::accept_hdr_async(
        tcp,
        move |req: &tokio_tungstenite::tungstenite::handshake::server::Request, resp| {
            *seen.lock().unwrap() = req
                .headers()
                .get("cf-access-client-id")
                .map(|v| v.to_str().unwrap().to_string());
            Ok(resp)
        },
    )
    .await
    .unwrap()
}

async fn next_agent_msg(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
) -> AgentMsg {
    use futures_util::StreamExt;
    loop {
        let m = tokio::time::timeout(Duration::from_secs(30), ws.next())
            .await
            .expect("a message")
            .unwrap()
            .unwrap();
        if let tokio_tungstenite::tungstenite::Message::Text(t) = m {
            return serde_json::from_str(&t).unwrap();
        }
    }
}

/// `--dial`: the agent connects with its headers, and after the connection drops it
/// reconnects and starts with its hello and each slot's latest report, while the VM it
/// started keeps running.
#[tokio::test]
async fn a_dialing_agent_reconnects_and_replays_its_state_without_restarting_vms() {
    use fcvm::fleet::agent::dial::{run as dial, DialCfg};
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;
    let f = fake(1, &[]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/agent", listener.local_addr().unwrap());
    let agent = Agent {
        host: "gpu-host".into(),
        gpus: gpus(1),
        phones: vec![],
        capacity: 1,
        base_port: f.base,
        cfg: cfg(&f.fcvm),
        spot_notice_url: None,
        spot_poll: Duration::from_millis(50),
        aggregate: None,
        starts: None,
        store_ready_file: None,
        boot: Default::default(),
        ipv4_front: None,
        machine: None,
        renders: None,
        potato: None,
        windows: None,
        minecraft: None,
    };
    let task = tokio::spawn(dial(
        agent,
        DialCfg {
            backoff_min: Duration::from_millis(50),
            backoff_max: Duration::from_millis(200),
            ..DialCfg::new(
                url,
                vec![("CF-Access-Client-Id".into(), "id-for-tests".into())],
            )
        },
    ));
    let seen_header = std::sync::Arc::new(std::sync::Mutex::new(None));
    let mut ws = accept_agent(&listener, &seen_header).await;
    assert_eq!(seen_header.lock().unwrap().as_deref(), Some("id-for-tests"));
    assert!(matches!(
        next_agent_msg(&mut ws).await,
        AgentMsg::Hello { .. }
    ));
    for m in [
        scene(),
        CoordMsg::Assign {
            slots: vec![AssignSlot {
                id: "slot-1".into(),
                sbdf: "0000:01:00.0".into(),
                generation: 1,
                rect: rect(0.0),
                private_camera: None,
                layout_generation: 0,
                rect_from_frame: 0,
                previous_rect: None,
                standby: false,
                warm: false,
                phone: None,
                windows: None,
                minecraft: None,
            }],
            region: None,
        },
    ] {
        ws.send(Message::Text(serde_json::to_string(&m).unwrap().into()))
            .await
            .unwrap();
    }
    loop {
        if let AgentMsg::Slot(r) = next_agent_msg(&mut ws).await {
            if r.phase == "running" {
                break;
            }
        }
    }
    drop(ws);
    let mut ws = accept_agent(&listener, &seen_header).await;
    assert!(matches!(
        next_agent_msg(&mut ws).await,
        AgentMsg::Hello { .. }
    ));
    match next_agent_msg(&mut ws).await {
        AgentMsg::Slot(r) => assert_eq!(
            (r.id.as_str(), r.phase.as_str(), r.generation),
            ("slot-1", "running", 1)
        ),
        other => panic!("expected the slot's replayed report, got {other:?}"),
    }
    let starts = events(f.dir.path())
        .iter()
        .filter(|e| e.kind == "start")
        .count();
    assert_eq!(starts, 1, "the VM kept running across the reconnect");
    task.abort();
}

/// `PutSecretValue` without a `ClientRequestToken` is refused by Secrets Manager (400
/// InvalidRequestException: "You must provide a ClientRequestToken value"); the coordinator's
/// certificate renewal stored nothing that way. Each put carries a fresh token.
#[tokio::test]
async fn a_stored_secret_version_carries_a_fresh_client_request_token() {
    use fcvm::fleet::coord::secrets::Secrets;
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    let tokens = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let t2 = tokens.clone();
    let app = axum::Router::new().fallback(move |headers: axum::http::HeaderMap, body: String| {
        let t2 = t2.clone();
        async move {
            assert_eq!(headers["x-amz-target"], "secretsmanager.PutSecretValue");
            let v: serde_json::Value = serde_json::from_str(&body).unwrap();
            match v["ClientRequestToken"].as_str() {
                // The service's rule: 32 to 64 characters.
                Some(t) if (32..=64).contains(&t.len()) => {
                    t2.lock().unwrap().push(t.to_string());
                    (axum::http::StatusCode::OK, axum::Json(serde_json::json!({"VersionId": t})))
                }
                _ => (
                    axum::http::StatusCode::BAD_REQUEST,
                    axum::Json(serde_json::json!({"__type": "InvalidRequestException", "Message": "You must provide a ClientRequestToken value"})),
                ),
            }
        }
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let secrets = Secrets::with_endpoint("us-east-2", &base).unwrap();
    secrets.put("fcvm-fleet/tls-wildcard", "{}").await.unwrap();
    secrets.put("fcvm-fleet/tls-wildcard", "{}").await.unwrap();
    let t = tokens.lock().unwrap().clone();
    assert_eq!(t.len(), 2);
    assert_ne!(t[0], t[1], "each version needs its own token");
}

/// The coordinator adds a scene token to a certificate secret that has none, keeping every
/// other field, and uses the one stored; a secret that has one is left alone.
#[tokio::test]
async fn the_coordinator_adds_a_scene_token_to_the_secret_once() {
    use fcvm::fleet::coord::scene_token;
    use fcvm::fleet::coord::secrets::Secrets;
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    let stored = std::sync::Arc::new(std::sync::Mutex::new(
        serde_json::json!({"cert": "CHAIN-1", "key": "KEY-1", "domains": ["*.fcvm.example"]})
            .to_string(),
    ));
    let puts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (s2, p2) = (stored.clone(), puts.clone());
    let app = axum::Router::new().fallback(move |headers: axum::http::HeaderMap, body: String| {
        let (s2, p2) = (s2.clone(), p2.clone());
        async move {
            let v: serde_json::Value = serde_json::from_str(&body).unwrap();
            match headers["x-amz-target"].to_str().unwrap() {
                "secretsmanager.GetSecretValue" => {
                    axum::Json(serde_json::json!({"SecretString": s2.lock().unwrap().clone()}))
                }
                "secretsmanager.PutSecretValue" => {
                    p2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    *s2.lock().unwrap() = v["SecretString"].as_str().unwrap().to_string();
                    axum::Json(serde_json::json!({"VersionId": v["ClientRequestToken"]}))
                }
                other => panic!("unexpected call {other}"),
            }
        }
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let secrets = Secrets::with_endpoint("us-east-2", &base).unwrap();
    let t = scene_token::ensure(&secrets, "fcvm-fleet/tls-wildcard")
        .await
        .unwrap();
    assert_eq!(t.len(), 64, "32 random bytes, hex");
    let doc: serde_json::Value = serde_json::from_str(&stored.lock().unwrap()).unwrap();
    assert_eq!(doc["scene_token"], t.as_str());
    assert_eq!(doc["cert"], "CHAIN-1");
    assert_eq!(doc["domains"][0], "*.fcvm.example");
    assert_eq!(
        scene_token::ensure(&secrets, "fcvm-fleet/tls-wildcard")
            .await
            .unwrap(),
        t
    );
    assert_eq!(
        puts.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "stored once"
    );
}

/// Two coordinators that add a token to the same tokenless secret at once agree on one: the
/// fake keeps the service's rule that a request token already used for another value is
/// refused, holds both reads until each has read the tokenless version, and lands the second
/// write after the first writer has read its own back.
#[tokio::test]
async fn two_coordinators_adding_a_scene_token_at_once_agree() {
    use fcvm::fleet::coord::scene_token;
    use fcvm::fleet::coord::secrets::Secrets;
    use std::sync::{Arc, Mutex};
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    #[derive(Default)]
    struct Store {
        value: String,
        version: String,
        by_token: std::collections::HashMap<String, String>,
        gets: usize,
        puts: usize,
    }
    let store = Arc::new(Mutex::new(Store {
        value: serde_json::json!({"cert": "C", "key": "K"}).to_string(),
        version: "v-0".into(),
        ..Default::default()
    }));
    let first_reads = Arc::new(tokio::sync::Barrier::new(2));
    let (s2, b2) = (store.clone(), first_reads.clone());
    let app = axum::Router::new().fallback(move |headers: axum::http::HeaderMap, body: String| {
        let (s2, b2) = (s2.clone(), b2.clone());
        async move {
            let v: serde_json::Value = serde_json::from_str(&body).unwrap();
            match headers["x-amz-target"].to_str().unwrap() {
                "secretsmanager.GetSecretValue" => {
                    let (n, value, version) = {
                        let mut s = s2.lock().unwrap();
                        s.gets += 1;
                        (s.gets, s.value.clone(), s.version.clone())
                    };
                    if n <= 2 {
                        b2.wait().await;
                    }
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(serde_json::json!({"SecretString": value, "VersionId": version})),
                    )
                }
                "secretsmanager.PutSecretValue" => {
                    let token = v["ClientRequestToken"].as_str().unwrap().to_string();
                    let value = v["SecretString"].as_str().unwrap().to_string();
                    // The second write lands after the first writer has read its own back.
                    let n = {
                        let mut s = s2.lock().unwrap();
                        s.puts += 1;
                        s.puts
                    };
                    if n == 2 {
                        while s2.lock().unwrap().gets < 3 {
                            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                        }
                    }
                    let mut s = s2.lock().unwrap();
                    if s.by_token.get(&token).is_some_and(|old| *old != value) {
                        return (
                            axum::http::StatusCode::BAD_REQUEST,
                            axum::Json(serde_json::json!({"__type": "ResourceExistsException", "Message": "a version with this token exists"})),
                        );
                    }
                    s.by_token.insert(token.clone(), value.clone());
                    s.value = value;
                    s.version = token.clone();
                    (axum::http::StatusCode::OK, axum::Json(serde_json::json!({"VersionId": token})))
                }
                other => panic!("unexpected call {other}"),
            }
        }
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let a = Secrets::with_endpoint("us-east-2", &base).unwrap();
    let b = Secrets::with_endpoint("us-east-2", &base).unwrap();
    let (ta, tb) = tokio::join!(
        scene_token::ensure(&a, "fcvm-fleet/tls-wildcard"),
        scene_token::ensure(&b, "fcvm-fleet/tls-wildcard")
    );
    let (ta, tb) = (ta.unwrap(), tb.unwrap());
    assert_eq!(ta, tb, "the coordinators hold different tokens");
    let stored = store.lock().unwrap().value.clone();
    assert_eq!(
        scene_token::from_secret(&stored).as_deref(),
        Some(ta.as_str())
    );
}

/// The coordinator keeps its scene token: a secret version that lost the token gets it back,
/// and a different token in the secret is not taken up (running tiles read theirs once, at
/// boot, so switching would cut them off).
#[tokio::test]
async fn the_coordinator_keeps_its_scene_token() {
    use fcvm::fleet::coord::scene_token::{self, SceneToken};
    use fcvm::fleet::coord::secrets::Secrets;
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    let stored = std::sync::Arc::new(std::sync::Mutex::new(
        serde_json::json!({"cert": "C", "key": "K"}).to_string(),
    ));
    let s2 = stored.clone();
    let app = axum::Router::new().fallback(move |headers: axum::http::HeaderMap, body: String| {
        let s2 = s2.clone();
        async move {
            let v: serde_json::Value = serde_json::from_str(&body).unwrap();
            match headers["x-amz-target"].to_str().unwrap() {
                "secretsmanager.GetSecretValue" => axum::Json(
                    serde_json::json!({"SecretString": s2.lock().unwrap().clone(), "VersionId": "v"}),
                ),
                "secretsmanager.PutSecretValue" => {
                    *s2.lock().unwrap() = v["SecretString"].as_str().unwrap().to_string();
                    axum::Json(serde_json::json!({"VersionId": v["ClientRequestToken"]}))
                }
                other => panic!("unexpected call {other}"),
            }
        }
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let held = SceneToken::new(Some("held-1".into()));
    tokio::spawn(scene_token::keep_every(
        Secrets::with_endpoint("us-east-2", &base).unwrap(),
        "fcvm-fleet/tls-wildcard".into(),
        held.clone(),
        std::time::Duration::from_millis(20),
    ));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while scene_token::from_secret(&stored.lock().unwrap()).as_deref() != Some("held-1") {
        assert!(
            std::time::Instant::now() < deadline,
            "the token was not put back"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    *stored.lock().unwrap() =
        serde_json::json!({"cert": "C", "key": "K", "scene_token": "rotated"}).to_string();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(
        held.get().as_deref(),
        Some("held-1"),
        "switched to a rotated token"
    );
    assert_eq!(
        scene_token::from_secret(&stored.lock().unwrap()).as_deref(),
        Some("rotated"),
        "overwrote a token in the secret"
    );
}

/// `--tls-file`: a host checked with a throwaway CA of its own reads the certificate from a
/// local file in the secret's format, and its renderers get the same `tls.json` and scene
/// token a secret would give them.
#[tokio::test]
async fn the_agent_takes_the_certificate_from_a_local_file() {
    use fcvm::fleet::agent::tls;
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("test-cert.json");
    std::fs::write(
        &file,
        serde_json::json!({"cert": "TEST-CHAIN", "key": "TEST-KEY", "scene_token": "TEST-SCENE"})
            .to_string(),
    )
    .unwrap();
    let tls_dir = dir.path().join("tls");
    let token = fcvm::fleet::coord::scene_token::SceneToken::default();
    let source = tls::Source::File(file.clone());
    assert!(tls::refresh(&source, &tls_dir, &token).await.unwrap());
    let out = tls_dir.join("tls.json");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&std::fs::read(&out).unwrap()).unwrap(),
        serde_json::json!({"cert": "TEST-CHAIN", "key": "TEST-KEY", "scene_token": "TEST-SCENE"})
    );
    assert_eq!(
        std::fs::metadata(&out).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(token.get().as_deref(), Some("TEST-SCENE"));
    assert!(!tls::refresh(&source, &tls_dir, &token).await.unwrap());
    std::fs::write(&file, "{\"cert\": \"TEST-CHAIN\"}").unwrap();
    let err = tls::refresh(&source, &tls_dir, &token).await.unwrap_err();
    assert!(format!("{err:#}").contains("has no key"), "{err:#}");
    #[derive(clap::Parser)]
    struct Cli {
        #[command(flatten)]
        agent: fcvm::cli::FleetAgentArgs,
    }
    let parse = |argv: &[&str]| {
        <Cli as clap::Parser>::try_parse_from(
            [
                &["fleet-agent", "--stdio", "--image", "x", "--base-port", "1"][..],
                argv,
            ]
            .concat(),
        )
        .map(|c| c.agent.tls_file)
    };
    assert!(parse(&["--tls-file", "/x"]).is_ok());
    assert!(
        parse(&["--tls-file", "/x", "--tls-secret", "s"]).is_err(),
        "one certificate source"
    );
    assert!(parse(&[
        "--aggregate-port",
        "2",
        "--aggregate-tls-port",
        "3",
        "--tls-file",
        "/x"
    ])
    .is_ok());
    assert!(parse(&["--aggregate-port", "2", "--aggregate-tls-port", "3"]).is_err());
}

/// The renderers' certificate in the renderer's TLS interface: `tls.json` with `cert` and
/// `key` from the secret (mode 0600), left alone while the secret is unchanged, replaced by
/// a new file after a renewal; each VM gets the directory read-only, `TLS_CERT_FILE` and
/// `TLS_PORT`.
#[tokio::test]
async fn the_agent_writes_the_certificate_for_its_renderers() {
    use fcvm::fleet::agent::tls;
    use fcvm::fleet::coord::secrets::Secrets;
    use std::os::unix::fs::PermissionsExt;
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    let doc = std::sync::Arc::new(std::sync::Mutex::new(
        serde_json::json!({"cert": "CHAIN-1", "key": "KEY-1", "domains": [], "not_after": "", "issued_at": "", "issuer": ""}),
    ));
    let d2 = doc.clone();
    let app = axum::Router::new().fallback(move |headers: axum::http::HeaderMap, body: String| {
        let d2 = d2.clone();
        async move {
            assert_eq!(headers["x-amz-target"], "secretsmanager.GetSecretValue");
            assert!(body.contains("fcvm-fleet/tls-wildcard"));
            axum::Json(serde_json::json!({"SecretString": d2.lock().unwrap().to_string()}))
        }
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let secrets = tls::Source::Secret(
        Secrets::with_endpoint("us-east-2", &base).unwrap(),
        "fcvm-fleet/tls-wildcard".into(),
    );
    let dir = tempfile::tempdir().unwrap();
    let tls_dir = dir.path().join("tls");
    let token = fcvm::fleet::coord::scene_token::SceneToken::default();
    assert!(tls::refresh(&secrets, &tls_dir, &token).await.unwrap());
    let file = tls_dir.join("tls.json");
    let read = |p: &std::path::Path| -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()
    };
    assert_eq!(
        read(&file),
        serde_json::json!({"cert": "CHAIN-1", "key": "KEY-1"})
    );
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    use std::os::unix::fs::MetadataExt;
    let inode = std::fs::metadata(&file).unwrap().ino();
    assert!(!tls::refresh(&secrets, &tls_dir, &token).await.unwrap());
    doc.lock().unwrap()["key"] = serde_json::json!("KEY-2");
    assert!(tls::refresh(&secrets, &tls_dir, &token).await.unwrap());
    assert_eq!(read(&file)["key"], "KEY-2");
    // A renewal is a new file renamed into place: the renderer notices the new inode.
    assert_ne!(std::fs::metadata(&file).unwrap().ino(), inode);
    assert_eq!(
        token.get(),
        None,
        "a secret without a scene token gives none"
    );
    // The scene token goes to the renderers in the same file, and to the agent's own posts.
    doc.lock().unwrap()["scene_token"] = serde_json::json!("SCENE-1");
    assert!(tls::refresh(&secrets, &tls_dir, &token).await.unwrap());
    assert_eq!(
        read(&file),
        serde_json::json!({"cert": "CHAIN-1", "key": "KEY-2", "scene_token": "SCENE-1"})
    );
    assert_eq!(token.get().as_deref(), Some("SCENE-1"));
    assert_eq!(
        tls::vm_args(&tls_dir),
        vec![
            "--map".to_string(),
            format!("{}:/run/fleet-tls:ro", tls_dir.display()),
            "--env".to_string(),
            "TLS_CERT_FILE=/run/fleet-tls/tls.json".to_string(),
            "--env".to_string(),
            "TLS_PORT=443".to_string(),
        ]
    );
}

/// A moved tile's renderer is told the new rectangle, the layout generation, the frame it
/// takes effect at and the rectangle before, so it switches at that frame.
#[tokio::test]
async fn the_renderer_gets_the_layout_generation_with_its_rect() {
    let f = fake(1, &[]);
    let mut c = Coord::start(&f, 1, cfg(&f.fcvm));
    c.next().await;
    c.send(scene());
    let before = rect(0.0).unwrap();
    c.send(CoordMsg::Assign {
        slots: vec![AssignSlot {
            id: "slot-1".into(),
            sbdf: "0000:01:00.0".into(),
            generation: 1,
            rect: rect(0.25),
            private_camera: None,
            layout_generation: 3,
            rect_from_frame: 1234,
            previous_rect: Some(before),
            standby: false,
            warm: false,
            phone: None,
            windows: None,
            minecraft: None,
        }],
        region: None,
    });
    c.until(&["slot-1"], "running", 1).await;
    let body = f.scenes[0].lock().unwrap().last().unwrap().clone();
    assert_eq!(body["rect"]["x"], 0.25);
    assert_eq!(body["layout_generation"], 3);
    assert_eq!(body["rect_from_frame"], 1234);
    assert_eq!(body["previous_rect"]["x"], 0.0);
    c.close().await;
}

/// With a host prefix each slot runs routed at its own address (`<prefix>::<GPU index + 2>`),
/// reports it for its DNS name, and with a frame zone its frame URL is that name over TLS.
#[tokio::test]
async fn each_slot_runs_routed_at_its_own_address() {
    let f = fake(2, &[]);
    let mut cfg = cfg(&f.fcvm);
    cfg.ipv6_prefix = Some(fcvm::fleet::agent::addr::Prefix::parse("2001:db8:1:2:3::/80").unwrap());
    cfg.frame_zone = Some("fleet.example".into());
    let mut c = Coord::start(&f, 2, cfg);
    c.next().await;
    c.send(scene());
    c.assign(&[("slot-1", 0, 1, rect(0.0)), ("slot-4", 1, 1, rect(0.25))]);
    let got = c.until(&["slot-1", "slot-4"], "running", 1).await;
    assert_eq!(got["slot-1"].ipv6.as_deref(), Some("2001:db8:1:2:3::2"));
    assert_eq!(got["slot-4"].ipv6.as_deref(), Some("2001:db8:1:2:3::3"));
    assert_eq!(
        got["slot-1"].frame_url.as_deref(),
        Some("wss://slot-1.fleet.example/frames")
    );
    let args = std::fs::read_to_string(f.dir.path().join("args-fleet-slot-4")).unwrap();
    assert!(
        args.contains(
            "--network\nrouted\n--ipv6-prefix\n2001:db8:1:2:3::/80\n--ipv6-address\n2001:db8:1:2:3::3\n"
        ),
        "{args}"
    );
    c.close().await;
}

/// Without routed VMs, the renderer's TLS port is published per slot (base + GPU index) and
/// the zone frame URL names it.
#[tokio::test]
async fn a_slot_publishes_its_tls_port_when_not_routed() {
    let f = fake(2, &[]);
    let mut cfg = cfg(&f.fcvm);
    cfg.frame_zone = Some("fleet.example".into());
    cfg.tls_publish_base = Some(40100);
    let mut c = Coord::start(&f, 2, cfg);
    c.next().await;
    c.send(scene());
    c.assign(&[("slot-2", 1, 1, rect(0.0))]);
    let got = c.until(&["slot-2"], "running", 1).await;
    assert_eq!(
        got["slot-2"].frame_url.as_deref(),
        Some("wss://slot-2.fleet.example:40101/frames")
    );
    let args = std::fs::read_to_string(f.dir.path().join("args-fleet-slot-2")).unwrap();
    assert!(args.contains("--publish\n127.0.0.1:40101:443\n"), "{args}");
    c.close().await;
}

/// A routed slot's IPv4 path: the host's one public IPv4 address with a port per slot. The
/// slot forwards its TLS port on the host (base + GPU index, into the routed VM) and reports
/// the host's address and its port; its frame URL stays its own IPv6 name on 443.
#[tokio::test]
async fn a_routed_slot_reports_the_hosts_ipv4_and_its_port() {
    let f = fake(2, &[]);
    let mut cfg = cfg(&f.fcvm);
    cfg.ipv6_prefix = Some(fcvm::fleet::agent::addr::Prefix::parse("2001:db8:1:2:3::/80").unwrap());
    cfg.frame_zone = Some("fleet.example".into());
    cfg.tls_publish_base = Some(20200);
    cfg.publish_ip = "0.0.0.0".into();
    cfg.public_ipv4 = Some("192.0.2.44".into());
    let mut c = Coord::start(&f, 2, cfg);
    c.next().await;
    c.send(scene());
    c.assign(&[("slot-1", 0, 1, rect(0.0)), ("slot-2", 1, 1, rect(0.25))]);
    let got = c.until(&["slot-1", "slot-2"], "running", 1).await;
    for (id, port) in [("slot-1", 20200), ("slot-2", 20201)] {
        assert_eq!(got[id].ipv4.as_deref(), Some("192.0.2.44"), "{id}");
        assert_eq!(got[id].v4_port, Some(port), "{id}");
        assert_eq!(
            got[id].frame_url.as_deref(),
            Some(format!("wss://{id}.fleet.example/frames").as_str())
        );
    }
    let args = std::fs::read_to_string(f.dir.path().join("args-fleet-slot-2")).unwrap();
    assert!(args.contains("--publish\n0.0.0.0:20201:443\n"), "{args}");
    assert!(args.contains("--network\nrouted\n"), "{args}");
    c.close().await;
}

/// A GPU host's IPv4 path is on 443: with the front, every routed slot reports the host's
/// address on the front's port, the coordinator's names for it carry no other port, and the
/// front routes each slot's `-v4` launch name to the slot's own forwarded port.
#[tokio::test]
async fn a_routed_slot_publishes_its_ipv4_path_on_443_through_the_front() {
    use fcvm::fleet::agent::sni::Front;
    let f = fake(2, &[]);
    let mut cfg = cfg(&f.fcvm);
    cfg.ipv6_prefix = Some(fcvm::fleet::agent::addr::Prefix::parse("2001:db8:1:2:3::/80").unwrap());
    cfg.frame_zone = Some("fleet.example".into());
    // Two free consecutive ports for the slots' own TLS listeners, which the test plays.
    let (base, listeners) = consecutive_listeners(2);
    cfg.tls_publish_base = Some(base);
    cfg.public_ipv4 = Some("192.0.2.44".into());
    // The production front listens on 443 and reports it; the test's listens where it can.
    let front = Front::bind("127.0.0.1:0".parse().unwrap(), 443, None)
        .await
        .unwrap();
    let mut agent = Coord::agent(&f, 2, cfg, None);
    agent.ipv4_front = Some(front.clone());
    let mut c = Coord::run(agent);
    c.next().await;
    c.send(scene());
    c.assign(&[("slot-1", 0, 1, rect(0.0)), ("slot-2", 1, 1, rect(0.25))]);
    let got = c.until(&["slot-1", "slot-2"], "running", 1).await;
    for (i, (id, l)) in ["slot-1", "slot-2"].into_iter().zip(listeners).enumerate() {
        let r = &got[id];
        assert_eq!(r.ipv4.as_deref(), Some("192.0.2.44"), "{id}");
        assert_eq!(r.v4_port, Some(443), "{id}");
        let label = fcvm::fleet::coord::dns::mint(id);
        let names = fcvm::fleet::coord::dns::names(
            "tiles.fleet.example",
            &label,
            1,
            r.ipv6.as_deref(),
            r.ipv4.as_deref(),
            r.v4_port,
        );
        assert_eq!(
            names.frame_url_v4.as_deref(),
            Some(format!("wss://{label}-v4.tiles.fleet.example/frames").as_str())
        );
        // The front sends the slot's name to the slot's own port, the ClientHello first.
        let args = std::fs::read_to_string(f.dir.path().join(format!("args-fleet-{id}"))).unwrap();
        let own = base + i as u16;
        assert!(
            args.contains(&format!("--publish\n127.0.0.1:{own}:443\n")),
            "{args}"
        );
        let mut viewer = tokio::net::TcpStream::connect(front.local_addr())
            .await
            .unwrap();
        let hello = client_hello(&format!("{label}-v4.tiles.fleet.example"));
        tokio::io::AsyncWriteExt::write_all(&mut viewer, &hello)
            .await
            .unwrap();
        l.set_nonblocking(true).unwrap();
        let l = tokio::net::TcpListener::from_std(l).unwrap();
        let (mut s, _) = tokio::time::timeout(Duration::from_secs(10), l.accept())
            .await
            .expect("the front reaches the slot's port")
            .unwrap();
        let mut arrived = vec![0; hello.len()];
        tokio::io::AsyncReadExt::read_exact(&mut s, &mut arrived)
            .await
            .unwrap();
        assert!(arrived == hello, "{id}: the ClientHello arrives unchanged");
    }
    c.close().await;
}

/// The first bytes a TLS client sends for `name`.
fn client_hello(name: &str) -> Vec<u8> {
    let config = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        fcvm::tls_provider::provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(rustls::RootCertStore::empty())
    .with_no_client_auth();
    let mut c = rustls::ClientConnection::new(
        std::sync::Arc::new(config),
        rustls::pki_types::ServerName::try_from(name.to_string()).unwrap(),
    )
    .unwrap();
    let mut out = Vec::new();
    while c.wants_write() {
        c.write_tls(&mut out).unwrap();
    }
    out
}

/// A warming slot runs its VM and draws the whole image (it is not on the wall yet); placed
/// at the same generation, it takes its rectangle without a relaunch.
#[tokio::test]
async fn a_warming_slot_draws_the_whole_image_then_takes_its_place() {
    let f = fake(1, &[]);
    let mut c = Coord::start(&f, 1, cfg(&f.fcvm));
    c.next().await;
    c.send(scene());
    let slot = |rect: Option<Rect>, warm: bool| CoordMsg::Assign {
        slots: vec![AssignSlot {
            id: "slot-1".into(),
            sbdf: "0000:01:00.0".into(),
            generation: 1,
            rect,
            private_camera: None,
            layout_generation: 2,
            rect_from_frame: 900,
            previous_rect: None,
            standby: false,
            warm,
            phone: None,
            windows: None,
            minecraft: None,
        }],
        region: None,
    };
    c.send(slot(None, true));
    c.until(&["slot-1"], "running", 1).await;
    let body = f.scenes[0].lock().unwrap().last().unwrap().clone();
    assert_eq!(
        body["rect"],
        serde_json::json!({"x": 0.0, "y": 0.0, "w": 1.0, "h": 1.0}),
        "a warming slot draws the whole image"
    );
    c.send(slot(rect(0.25), false));
    let deadline = Instant::now() + Duration::from_secs(10);
    while f.scenes[0].lock().unwrap().last().unwrap()["rect"]["x"] != 0.25 {
        assert!(Instant::now() < deadline, "the placed rect was not posted");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let starts = events(f.dir.path())
        .iter()
        .filter(|e| e.kind == "start")
        .count();
    assert_eq!(starts, 1, "joining the wall must not relaunch");
    c.close().await;
}

/// The hello's boot times: the kernel's start from `/proc/uptime`, the agent's start, and
/// every `*_at` number in the store unit's ready file; anything else in that file is left
/// out, and a file that is not a JSON object adds nothing.
#[test]
fn boot_times_come_from_uptime_the_agent_and_the_store_ready_file() {
    use fcvm::fleet::agent::boot_times;
    let b = boot_times(
        Some("86.25 1201.50\n"),
        1_000_000,
        999_000,
        Some(
            r#"{"store_started_at": 920000, "store_mounted_at": 921000, "store_source": "s3", "bytes": 5}"#,
        ),
    );
    assert_eq!(
        b,
        [
            ("kernel_started_at".to_string(), 1_000_000 - 86_250),
            ("agent_started_at".to_string(), 999_000),
            ("store_started_at".to_string(), 920_000),
            ("store_mounted_at".to_string(), 921_000),
        ]
        .into()
    );
    // The store unit of an older image wrote nothing (or an empty marker).
    assert_eq!(
        boot_times(None, 1_000_000, 999_000, Some("")),
        [("agent_started_at".to_string(), 999_000)].into()
    );
}

/// Phones mode: the hello names the phone GPUs apart from the wall's; a phone slot runs the
/// phone VM (phone profile, the SDK, the app and the AVD root mapped, nothing that names the
/// slot), posts its rectangle of the phones' image, and carries out each take-over action
/// of its launch once, in order, with `phone.sh action <name>` in the container.
#[tokio::test]
async fn a_phone_slot_runs_the_phone_vm_and_carries_out_each_action_once() {
    use fcvm::fleet::agent::vm::PhoneCfg;
    use fleet_core::phone::{PhoneAction, PhoneActionReq};
    use fleet_core::protocol::AssignPhone;
    // rotate takes 3.2 s: a tap behind it in the same batch is past TAP_KEEP_MS
    let f = fake(
        2,
        &[("FAKE_SLOW_ACTION", "rotate"), ("FAKE_SLOW_SECS", "3.2")],
    );
    let mut c_cfg = cfg(&f.fcvm);
    c_cfg.phone = Some(PhoneCfg {
        image: "localhost/fcvm-phone:test".into(),
        aosp: PathBuf::from("/store/aosp"),
        emulator: PathBuf::from("/store/emulator"),
        apk: PathBuf::from("/store/aosp/phone-work/app-1.apk"),
        snapshot: None,
        browser_apk: None,
    });
    let (coord_side, agent_side) = tokio::io::duplex(1 << 20);
    let (agent_in, agent_out) = tokio::io::split(agent_side);
    let (coord_in, coord_out) = tokio::io::split(coord_side);
    let all = gpus(2);
    let agent = Agent {
        host: "gpu-host".into(),
        gpus: vec![all[0].clone()],
        phones: vec![all[1].clone()],
        capacity: 1,
        base_port: f.base,
        cfg: c_cfg,
        spot_notice_url: None,
        spot_poll: Duration::from_millis(50),
        aggregate: None,
        starts: None,
        store_ready_file: None,
        boot: Default::default(),
        ipv4_front: None,
        machine: None,
        renders: None,
        potato: None,
        windows: None,
        minecraft: None,
    };
    let task = tokio::spawn(serve(agent, agent_in, agent_out));
    let (to_agent, _w) = spawn_writer::<CoordMsg, _>(coord_out, "agent");
    let mut c = Coord {
        to_agent,
        from_agent: LineReader::new(coord_in, "agent"),
        agent: Some(task),
        seen: Vec::new(),
    };
    match c.next().await {
        AgentMsg::Hello { gpus, phones, .. } => {
            assert_eq!(gpus, vec![all[0].clone()]);
            assert_eq!(phones, vec![all[1].clone()]);
        }
        m => panic!("expected the hello, got {m:?}"),
    }
    let phone = |generation: u64, actions: Vec<PhoneActionReq>| CoordMsg::Assign {
        slots: vec![AssignSlot {
            id: "phone-1".into(),
            sbdf: all[1].sbdf.clone(),
            generation,
            rect: Some(Rect {
                x: 0.5,
                y: 0.0,
                w: 0.5,
                h: 1.0,
            }),
            private_camera: None,
            layout_generation: 0,
            rect_from_frame: 0,
            previous_rect: None,
            standby: false,
            warm: false,
            phone: Some(AssignPhone {
                image_aspect: 1.14,
                actions,
                chrome: vec![fleet_core::phone::ChromeKey { t: 12.0, on: true }],
                mirror_viewer: Some("v-7".into()),
            }),
            windows: None,
            minecraft: None,
        }],
        region: None,
    };
    // the coordinator's scene with the mirror's keys, which the agent passes to phones
    c.send(CoordMsg::Scene(SharedScene {
        mirror_keys: vec!["ef".repeat(32)],
        ..SharedScene::new(&Scene::new(1_000), 32.0 / 9.0)
    }));
    c.send(phone(1, vec![]));
    c.until(&["phone-1"], "running", 1).await;
    let args = std::fs::read_to_string(f.dir.path().join("args-fleet-phone-1")).unwrap();
    let args: Vec<&str> = args.lines().collect();
    let has = |pair: [&str; 2]| args.windows(2).any(|w| w == pair);
    assert!(has(["--kernel-profile", "phone"]), "{args:?}");
    assert!(has(["--gpu", "0000:02:00.0"]), "{args:?}");
    assert!(has(["--map", "/store/aosp:/android:ro"]), "{args:?}");
    assert!(
        has(["--map", "/store/aosp/phone-work:/work:ro"]),
        "{args:?}"
    );
    assert!(has(["--env", "PHONE_APK=/work/app-1.apk"]), "{args:?}");
    assert!(args.contains(&"--privileged"));
    assert_eq!(
        args[args.len() - 3..],
        [
            "localhost/fcvm-phone:test",
            "/usr/local/bin/phone.sh",
            "serve"
        ]
    );
    assert_eq!(
        args.iter().filter(|a| a.contains("phone-1")).count(),
        1,
        "only the VM's name names the slot: {args:?}"
    );
    // The phone's GPU is the second of the inventory: its own port.
    let body = f.scenes[1].lock().unwrap().last().unwrap().clone();
    assert_eq!(body["rect"]["x"], 0.5);
    assert_eq!(body["image_aspect"], 1.14);
    assert_eq!(
        body["chrome"],
        serde_json::json!([{"t": 12.0, "on": true}]),
        "the phones' zoom reaches the phone in its scene"
    );
    assert_eq!(
        body["mirror_viewer"], "v-7",
        "the phone's holder reaches its streamer, which opens the GPU mirror for that viewer only"
    );
    assert_eq!(
        body["mirror_keys"],
        serde_json::json!(["ef".repeat(32)]),
        "and the keys its token is checked with"
    );
    assert!(
        f.budgets[1].lock().unwrap().is_empty(),
        "a phone gets no wall budget"
    );

    let req = |seq: u64, action: PhoneAction, generation: u64| PhoneActionReq {
        seq,
        action,
        at: 0,
        generation,
        point: None,
    };
    let tap = |seq: u64, x: f64, y: f64| PhoneActionReq {
        point: Some(fleet_core::phone::TapPoint { x, y }),
        ..req(seq, PhoneAction::Tap, 1)
    };
    let acts = vec![
        tap(1, 0.25, 0.9375),
        req(2, PhoneAction::Rotate, 1),
        req(3, PhoneAction::RebootPhone, 1),
        req(4, PhoneAction::Dance, 1),
        req(5, PhoneAction::Wave, 0), // an earlier launch's: never carried out
        tap(6, 0.5, 0.5),             // reached 3.2 s into the batch: dropped
    ];
    c.send(phone(1, acts.clone()));
    let execs = || -> Vec<String> {
        std::fs::read_to_string(f.dir.path().join("events.log"))
            .unwrap_or_default()
            .lines()
            .filter(|l| l.starts_with("exec "))
            .map(|l| {
                // the fake logs the arguments after the pid and a timestamp after them
                let w: Vec<&str> = l.split_whitespace().skip(2).collect();
                w[..w.len() - 1].join(" ")
            })
            .collect()
    };
    let actions = || -> Vec<String> {
        execs()
            .into_iter()
            .filter(|e| e.contains(" action "))
            .collect()
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    while actions().len() < 3 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The same actions again (a re-sent assignment) are not carried out twice.
    c.send(phone(1, acts));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        actions(),
        vec![
            "/usr/local/bin/phone.sh action tap 0.2500 0.9375",
            "/usr/local/bin/phone.sh action rotate",
            "/usr/local/bin/phone.sh action dance"
        ]
    );
    // Robot Park was told where it runs, once, for its info tab
    let places: Vec<String> = execs()
        .into_iter()
        .filter(|e| e.contains(" place "))
        .collect();
    assert_eq!(places.len(), 1, "{places:?}");
    let req: serde_json::Value =
        serde_json::from_str(places[0].trim_start_matches("/usr/local/bin/phone.sh place "))
            .unwrap();
    assert_eq!(
        (&req["type"], &req["vm"], &req["slot"]),
        (
            &serde_json::json!("place"),
            &serde_json::json!("fleet-phone-1"),
            &serde_json::json!("phone-1")
        )
    );
    assert!(req["restored_in_ms"].is_u64(), "{req}");
    c.close().await;
}

fn dial_agent(f: &Fake) -> Agent {
    Agent {
        host: "gpu-host".into(),
        gpus: gpus(1),
        phones: vec![],
        capacity: 1,
        base_port: f.base,
        cfg: cfg(&f.fcvm),
        spot_notice_url: None,
        spot_poll: Duration::from_millis(50),
        aggregate: None,
        starts: None,
        store_ready_file: None,
        boot: Default::default(),
        ipv4_front: None,
        machine: None,
        renders: None,
        potato: None,
        windows: None,
        minecraft: None,
    }
}

fn quick_dial(url: String) -> fcvm::fleet::agent::dial::DialCfg {
    fcvm::fleet::agent::dial::DialCfg {
        backoff_min: Duration::from_millis(50),
        backoff_max: Duration::from_millis(200),
        connect_timeout: Duration::from_millis(300),
        handshake_timeout: Duration::from_millis(300),
        silence: Duration::from_millis(600),
        ..fcvm::fleet::agent::dial::DialCfg::new(url, vec![])
    }
}

/// A connection that stops delivering after the hello (staging 2026-10-29 16:22:56: the
/// hello reached the coordinator, its assignment reached the agent 231 s later, and the
/// host ran no VM meanwhile) is dropped once it has been silent for `silence`, and the
/// agent dials again: the new connection's hello gets it its assignment again.
#[tokio::test]
async fn a_coordinator_connection_that_goes_silent_is_dialed_again() {
    let f = fake(1, &[]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/agent", listener.local_addr().unwrap());
    let task = tokio::spawn(fcvm::fleet::agent::dial::run(
        dial_agent(&f),
        quick_dial(url),
    ));
    let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
    let mut first = accept_agent(&listener, &seen).await;
    assert!(matches!(
        next_agent_msg(&mut first).await,
        AgentMsg::Hello { .. }
    ));
    // `first` is held and never read again: the agent's pings get no pong.
    let t0 = std::time::Instant::now();
    let mut second = tokio::time::timeout(Duration::from_secs(5), accept_agent(&listener, &seen))
        .await
        .expect("the agent dials again after the connection went silent");
    assert!(
        t0.elapsed() >= Duration::from_millis(500),
        "dropped before it was silent for `silence`: {:?}",
        t0.elapsed()
    );
    assert!(matches!(
        next_agent_msg(&mut second).await,
        AgentMsg::Hello { .. }
    ));
    drop(first);
    task.abort();
}

/// A coordinator that answers pings keeps the connection: silence is measured from the
/// last frame, a pong included.
#[tokio::test]
async fn a_coordinator_connection_that_answers_pings_is_kept() {
    use futures_util::StreamExt;
    let f = fake(1, &[]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/agent", listener.local_addr().unwrap());
    let task = tokio::spawn(fcvm::fleet::agent::dial::run(
        dial_agent(&f),
        quick_dial(url),
    ));
    let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
    let mut ws = accept_agent(&listener, &seen).await;
    // Reading answers each ping (tungstenite replies on the next read).
    let reader = tokio::spawn(async move { while let Some(Ok(_)) = ws.next().await {} });
    let again = tokio::time::timeout(Duration::from_secs(3), listener.accept()).await;
    assert!(
        again.is_err(),
        "the agent dialed again while its pings were answered"
    );
    task.abort();
    reader.abort();
}

/// A dial whose TCP connection is accepted but whose handshake never gets an answer is
/// given up after `handshake_timeout`, and dialed again. `connect_async` had no deadline:
/// staging's 15:16 host spent 254 s (two 127 s SYN timeouts) before its hello.
#[tokio::test]
async fn a_dial_whose_handshake_gets_no_answer_is_tried_again() {
    let f = fake(1, &[]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/agent", listener.local_addr().unwrap());
    let task = tokio::spawn(fcvm::fleet::agent::dial::run(
        dial_agent(&f),
        quick_dial(url),
    ));
    let (mute, _) = listener.accept().await.unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
    let mut ws = tokio::time::timeout(Duration::from_secs(5), accept_agent(&listener, &seen))
        .await
        .expect("the agent gave up on the mute connection and dialed again");
    assert!(matches!(
        next_agent_msg(&mut ws).await,
        AgentMsg::Hello { .. }
    ));
    drop(mute);
    task.abort();
}

/// A tile granted every pixel is posted the grid's budget with `every_pixel`, from its
/// grant's time, when the grant names its renderer's boot id; the end of the grant is posted at
/// its own time. Another tile's grant, or a grant naming another renderer process on this tile,
/// gives it none.
#[tokio::test]
async fn a_tile_granted_every_pixel_is_posted_its_own_budget() {
    use fleet_core::protocol::{BudgetPlan, EveryPixel};
    let f = fake(1, &[]);
    std::fs::write(f.dir.path().join(format!("port-{}.boot", f.base)), "boot-1").unwrap();
    let mut c = Coord::start(&f, 1, cfg(&f.fcvm));
    c.next().await;
    c.send(scene());
    c.assign(&[("slot-1", 0, 1, rect(0.0))]);
    c.until(&["slot-1"], "running", 1).await;
    // the agent has read the renderer's boot id once it reports the renderer's health
    loop {
        if let AgentMsg::Health(h) = c.next().await {
            assert_eq!(h.boot_id.as_deref(), Some("boot-1"));
            break;
        }
    }
    let plan = |grants: &[(&str, bool, f64, &str)]| BudgetPlan {
        budget: 210_224,
        t: 11.2,
        every_pixel: grants
            .iter()
            .map(|(id, on, t, boot)| {
                (
                    id.to_string(),
                    EveryPixel {
                        on: *on,
                        t: *t,
                        boot: boot.to_string(),
                    },
                )
            })
            .collect(),
    };
    c.send(CoordMsg::Budget(plan(&[("slot-2", true, 12.0, "boot-9")])));
    wait_len(&f.budgets[0], 1, "the budget was not posted").await;
    assert_eq!(
        f.budgets[0].lock().unwrap()[0],
        serde_json::json!({"budget": 210_224, "t": 11.2}),
        "another tile's grant is not this one's"
    );
    c.send(CoordMsg::Budget(plan(&[("slot-1", true, 12.5, "boot-0")])));
    wait_len(&f.budgets[0], 2, "the budget was not posted").await;
    assert_eq!(
        f.budgets[0].lock().unwrap()[1],
        serde_json::json!({"budget": 210_224, "t": 12.5}),
        "a grant for the tile's previous renderer is not this renderer's"
    );
    c.send(CoordMsg::Budget(plan(&[
        ("slot-1", true, 13.0, "boot-1"),
        ("slot-2", true, 12.0, "boot-9"),
    ])));
    wait_len(&f.budgets[0], 3, "the grant was not posted").await;
    assert_eq!(
        f.budgets[0].lock().unwrap()[2],
        serde_json::json!({"budget": 210_224, "t": 13.0, "every_pixel": true})
    );
    c.send(CoordMsg::Budget(plan(&[("slot-1", false, 15.0, "boot-1")])));
    wait_len(&f.budgets[0], 4, "the end of the grant was not posted").await;
    assert_eq!(
        f.budgets[0].lock().unwrap()[3],
        serde_json::json!({"budget": 210_224, "t": 15.0})
    );
    c.close().await;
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

/// `fcvm fleet agent --stdio` with `args`, and an fcvm that can start nothing.
fn starts_agent(args: &[&str]) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_fcvm"));
    cmd.args(["fleet", "agent", "--stdio", "--host", "s1", "--image", "x"])
        .args(["--base-port", "1", "--sysfs-root", "/nonexistent-sysfs"])
        .args(["--fcvm", "/bin/false", "--starts-memory-dir", ""])
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    arm_test_pdeathsig(&mut cmd);
    cmd
}

/// A host that runs only the Starts demo says so in its hello, with nothing of the wall's.
#[tokio::test]
async fn a_starts_only_agent_says_so_in_its_hello() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    for only in [true, false] {
        let mut words = vec!["--starts-image", "starts", "--starts-rate", "1050"];
        if only {
            words.push("--starts-only");
        }
        let mut child = starts_agent(&words).spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let line = tokio::time::timeout(Duration::from_secs(120), lines.next_line())
            .await
            .expect("the agent's hello")
            .unwrap()
            .expect("the agent stopped before its hello");
        let AgentMsg::Hello {
            starts_only,
            gpus,
            capacity,
            ..
        } = serde_json::from_str(&line).unwrap()
        else {
            panic!("not a hello: {line}");
        };
        assert_eq!((starts_only, gpus.len(), capacity), (only, 0, 0));
        drop(stdin);
        tokio::time::timeout(Duration::from_secs(120), child.wait())
            .await
            .expect("the agent stops with its connection")
            .unwrap();
    }
}

/// It refuses what belongs to the wall before anything starts, and the rate has no default:
/// each host image writes its own.
#[tokio::test]
async fn a_starts_only_agent_refuses_the_walls_and_a_rate_must_be_given() {
    let only = [
        "--starts-image",
        "starts",
        "--starts-rate",
        "1050",
        "--starts-only",
    ];
    let refused = |more: &'static [&'static str]| async move {
        let args: Vec<&str> = only.iter().chain(more).copied().collect();
        let out = tokio::time::timeout(Duration::from_secs(120), starts_agent(&args).output())
            .await
            .expect("the agent refuses its arguments and exits")
            .unwrap();
        assert!(!out.status.success(), "{more:?} was accepted");
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    for (more, said) in [
        (
            &["--gpus", "0000:01:00.0=Tesla T4"][..],
            "1 GPUs bound to vfio-pci",
        ),
        (&["--potato-players", "4"][..], "4 potato players"),
        (&["--minecraft", "2"][..], "2 Minecraft servers"),
    ] {
        let err = refused(more).await;
        assert!(err.contains("--starts-only"), "{err}");
        assert!(err.contains(said), "{said}: {err}");
    }
    let err = refused(&["--renders", "--renders-arg=--corpus=/x"]).await;
    assert!(err.contains("cannot be used with"), "{err}");

    #[derive(clap::Parser)]
    struct Cli {
        #[command(flatten)]
        agent: fcvm::cli::FleetAgentArgs,
    }
    let parse = |words: &str| {
        let argv = "fleet-agent --stdio --image x --base-port 1"
            .split(' ')
            .chain(words.split_whitespace());
        <Cli as clap::Parser>::try_parse_from(argv).map(|c| c.agent)
    };
    assert!(
        parse("--starts-image starts").is_err(),
        "no rate is assumed"
    );
    assert!(parse("--starts-only").is_err(), "nothing to run");
    // What the GPU host's image writes for its agent.
    let build = include_str!("../fleet/ami/host/build.sh");
    let words = build
        .split_once("STARTS_AGENT_ARGS=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .expect("the image writes the agent's Starts words")
        .0;
    let agent = parse(words).unwrap_or_else(|e| panic!("{words}: {e}"));
    // The board runs here while no Starts host serves. At 300 this host's CPUs were 87 to 91% busy
    // and every Potato ring dropped on its first lap (#2913).
    assert_eq!(agent.starts_rate, Some(150));
    assert!(!agent.starts_only);
}

/// Pages mode does not run as root: the frame process, which answers the internet, the module
/// that starts it and the agent that starts that each refuse, before they make or serve
/// anything. The same frame process as an unprivileged user serves.
#[cfg(feature = "privileged-tests")]
#[tokio::test]
async fn pages_mode_refuses_to_run_as_root() {
    use fcvm::fleet::renders::frames::{Feed, FrameKeys};
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    assert!(nix::unistd::geteuid().is_root(), "this test runs as root");
    let dir = tempfile::tempdir().unwrap();
    // A copy any user can reach: the build's directory can be closed to others.
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let exe = dir.path().join("fcvm");
    std::fs::copy(env!("CARGO_BIN_EXE_fcvm"), &exe).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let command = |program: &Path| {
        let mut cmd = tokio::process::Command::new(program);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        arm_test_pdeathsig(&mut cmd);
        cmd
    };

    let frames = |mut cmd: tokio::process::Command| {
        let store = dir.path().join("shots");
        async move {
            cmd.args(["fleet", "renders-frames", "--listen", "127.0.0.1:0"])
                .arg("--store")
                .arg(store);
            let mut child = cmd.spawn().unwrap();
            let mut stdin = child.stdin.take().unwrap();
            for line in [
                Feed::Roster { pages: vec![] },
                Feed::Admit {
                    keys: FrameKeys(vec!["ab".repeat(32)]),
                },
            ] {
                let line = format!("{}\n", serde_json::to_string(&line).unwrap());
                // A process that refused is gone, and its pipe with it.
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
            }
            let mut said = BufReader::new(child.stdout.take().unwrap()).lines();
            // The line that says it serves, or the end of a process that does not.
            let served = tokio::time::timeout(Duration::from_secs(120), said.next_line())
                .await
                .expect("the frame process serves or exits")
                .unwrap();
            drop(stdin);
            let mut err = String::new();
            let mut stderr = child.stderr.take().unwrap();
            let ended = async {
                stderr.read_to_string(&mut err).await.unwrap();
                child.wait().await.unwrap()
            };
            let status = tokio::time::timeout(Duration::from_secs(120), ended)
                .await
                .expect("the frame process ends with its feed");
            (served, status.success(), err)
        }
    };
    let (served, ok, err) = frames(command(&exe)).await;
    assert_eq!(served, None, "the frame process served as root");
    assert!(!ok && err.contains("does not run as root"), "{err}");
    let mut unprivileged = command(Path::new("setpriv"));
    unprivileged
        .args(["--reuid=65534", "--regid=65534", "--clear-groups", "--"])
        .arg(&exe);
    let (served, ok, err) = frames(unprivileged).await;
    assert!(served.is_some() && ok, "{served:?} {err}");

    let module = ["--out=o", "--run-dir=r", "--bench=b", "--corpus=c"]
        .into_iter()
        .chain(["--urls=https://a.test/", "--snapshot-tag=t"]);
    let mut bench = command(&exe);
    bench.args(["fleet", "renders-bench"]).args(module.clone());
    let mut agent = command(&exe);
    agent
        .args(["fleet", "agent", "--stdio", "--host", "r1", "--image", "x"])
        .args(["--base-port", "1", "--sysfs-root", "/nonexistent-sysfs"])
        .arg("--renders")
        .args(module.map(|a| format!("--renders-arg={a}")));
    for (name, mut cmd) in [("renders-bench", bench), ("agent --renders", agent)] {
        let out = cmd.current_dir(dir.path()).stdin(Stdio::null()).output();
        let out = tokio::time::timeout(Duration::from_secs(120), out)
            .await
            .unwrap_or_else(|_| panic!("{name} neither refused nor ended"))
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{name} ran as root: {err}");
        assert!(err.contains("does not run as root"), "{name}: {err}");
        assert!(out.stdout.is_empty(), "{name} said something: {out:?}");
        for made in ["o", "r"] {
            assert!(!dir.path().join(made).exists(), "{name} made {made}");
        }
    }
}

/// The words the renders image's build writes for its Starts role (starts.env, from
/// fleet/ami/renders/renders.conf) are ones this agent takes, and make a Starts-only host of it.
#[test]
fn the_renders_images_starts_words_make_a_starts_only_agent() {
    #[derive(clap::Parser)]
    struct Cli {
        #[command(flatten)]
        agent: fcvm::cli::FleetAgentArgs,
    }
    let recipe = concat!(env!("CARGO_MANIFEST_DIR"), "/fleet/ami/renders");
    let script = "import importlib.util, pathlib, sys\n\
        spec = importlib.util.spec_from_file_location('c', sys.argv[1] + '/host-check.py')\n\
        c = importlib.util.module_from_spec(spec); spec.loader.exec_module(c)\n\
        print(c.starts_env(c.read_conf(pathlib.Path(sys.argv[1], 'renders.conf').read_text())))";
    let out = std::process::Command::new("python3")
        .args(["-B", "-c", script, recipe])
        .output()
        .expect("python3 runs the image's own check");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let env = String::from_utf8(out.stdout).unwrap();
    let words = env
        .split_once("STARTS_AGENT_ARGS=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .expect("starts.env holds the agent's words")
        .0;
    // The unit's words with a validation boot's connection, the only other argument there.
    let argv = ["fleet-agent", "--stdio"]
        .into_iter()
        .chain(words.split_whitespace());
    let agent = <Cli as clap::Parser>::try_parse_from(argv)
        .unwrap_or_else(|e| panic!("{words}: {e}"))
        .agent;
    assert!(agent.starts_only && agent.starts_image.is_some() && agent.starts_rate.is_some());
    assert!(agent.ipv6_prefix_from_imds && agent.public_ipv4_from_imds);
    assert!(!agent.renders && agent.gpus.is_none() && agent.aggregate_port.is_none());
}
