//! Properties of `apply` over long generated sequences, beyond the hand-written vectors.

use fleet_core::protocol::{AgentMsg, SlotReport};
use fleet_core::state::Gpu;
use fleet_core::tiling::{Half, Rect};
use fleet_core::view::host_assignments;
use fleet_core::{apply, view, Config, Event, State};
use std::collections::BTreeSet;

fn hello(at: u64, host: &str, gpus: usize) -> Event {
    Event::Agent {
        at,
        host: host.into(),
        msg: AgentMsg::Hello {
            host: host.into(),
            arch: "x86_64".into(),
            gpus: (0..gpus)
                .map(|i| Gpu {
                    sbdf: format!("0000:{:02x}:00.0", i + 1),
                    name: "Tesla T4".into(),
                })
                .collect(),
            capacity: 8,
            store_ready_at: None,
            boot: Default::default(),
            phones: vec![],
            phone_actions: vec![],
            potato_players: 0,
            potato_cpus: 0,
            potato_confined: false,
            windows: 0,
            windows_actions: Vec::new(),
            minecraft: 0,
            minecraft_server: None,
            renders: None,
            starts_only: false,
        },
    }
}

fn running(at: u64, host: &str, slot: &str) -> Event {
    Event::Agent {
        at,
        host: host.into(),
        msg: AgentMsg::Slot(SlotReport {
            id: slot.into(),
            phase: "running".into(),
            generation: 1,
            ..Default::default()
        }),
    }
}

/// The tiles exactly cover the image (each side as wide as its share of the live GPUs, one
/// tile per GPU), every host's tiles lie inside its region and the regions do not overlap,
/// every positioned slot holds a distinct tile, and no GPU backs two slots.
fn check_layout(state: &State) {
    let v = view(state);
    let (n, e) = (v.fleet.n, v.fleet.ec2_n);
    assert_eq!(v.tiles.len(), n + e);
    let eps = 1e-9;
    let overlap = |a: &Rect, b: &Rect| {
        let w = (a.x + a.w).min(b.x + b.w) - a.x.max(b.x);
        let h = (a.y + a.h).min(b.y + b.h) - a.y.max(b.y);
        w > eps && h > eps
    };
    let inside = |r: &Rect, a: &Rect| {
        r.x >= a.x - eps
            && r.y >= a.y - eps
            && r.x + r.w <= a.x + a.w + eps
            && r.y + r.h <= a.y + a.h + eps
    };
    let rects: Vec<Rect> = v.tiles.iter().map(|t| t.rect).collect();
    let area: f64 = rects.iter().map(|r| r.w * r.h).sum();
    if n + e > 0 {
        assert!((area - 1.0).abs() < 1e-9, "area {area}");
    }
    for (i, a) in rects.iter().enumerate() {
        for b in &rects[i + 1..] {
            assert!(!overlap(a, b), "{a:?} overlaps {b:?}");
        }
    }
    for t in &v.tiles {
        let side = match t.half {
            Half::Fcvm => v.layout.fcvm,
            // Lambda tiles share the AWS half with the EC2 tiles.
            Half::Ec2 | Half::Lambda => v.layout.ec2,
        }
        .expect("a side with tiles has a rectangle");
        assert!(inside(&t.rect, &side));
    }
    if n + e > 0 {
        let fw = v.layout.fcvm.map_or(0.0, |r| r.w);
        assert!(
            (fw * (n + e) as f64 - n as f64).abs() < 1e-9,
            "fcvm width {fw} for {n} of {}",
            n + e
        );
    }
    let regions: Vec<_> = v
        .aggregates
        .iter()
        .filter(|a| a.half == Half::Fcvm)
        .collect();
    for (i, a) in regions.iter().enumerate() {
        for b in &regions[i + 1..] {
            assert!(
                !overlap(&a.rect, &b.rect),
                "regions {} and {} overlap",
                a.id,
                b.id
            );
        }
        for id in &a.tiles {
            let t = v.tiles.iter().find(|t| &t.id == id).unwrap();
            assert!(inside(&t.rect, &a.rect), "{} is outside {}", id, a.id);
            assert_eq!(t.host.as_deref(), a.host.as_deref());
        }
    }
    let slots: Vec<_> = v.tiles.iter().filter_map(|t| t.slot.clone()).collect();
    let unique: BTreeSet<_> = slots.iter().collect();
    assert_eq!(slots.len(), unique.len(), "a slot holds two tiles");
    let mut gpus = BTreeSet::new();
    for (host, list) in host_assignments(state) {
        for a in list {
            assert!(gpus.insert((host.clone(), a.sbdf)), "a GPU backs two slots");
        }
    }
}

#[test]
fn hosts_joining_one_by_one_retile_every_n_up_to_max_tiles() {
    let config = Config {
        ec2_max: 100,
        ..Config::default()
    };
    let mut s = State::new(config, 0);
    for i in 1..=110u64 {
        let host = format!("host-{i}");
        s = apply(s, &hello(i * 10, &host, 1));
        if (2..=100).contains(&i) {
            // A GPU joining a wall that has tiles warms until its VM renders.
            let v = view(&s);
            assert_eq!(v.fleet.n, i as usize - 1);
            assert_eq!(v.fleet.warming, vec![format!("slot-{i}")]);
            assert!(host_assignments(&s)[&host][0].warm);
        }
        s = apply(s, &running(i * 10 + 1, &host, &format!("slot-{i}")));
        let v = view(&s);
        assert!(v.fleet.warming.is_empty());
        assert_eq!(v.fleet.n, (i as usize).min(100));
        assert_eq!(v.fleet.standby.len(), (i as usize).saturating_sub(100));
        // No EC2 instance has reported, so the right half is all dark EC2 tiles.
        assert!(v.tiles[v.fleet.n..].iter().all(|t| t.phase == "pending"));
        check_layout(&s);
    }
    // Hosts leave from the low end; the remaining slots keep their names and move up.
    for i in 1..=110u64 {
        s = apply(
            s,
            &Event::AgentGone {
                at: 10_000 + i,
                host: format!("host-{i}"),
            },
        );
        let v = view(&s);
        assert_eq!(v.fleet.n, (110 - i as usize).min(100));
        if let Some(first) = v.tiles.iter().find(|t| t.half == Half::Fcvm) {
            assert_eq!(
                first.slot.as_deref(),
                Some(format!("slot-{}", i + 1).as_str())
            );
        }
        check_layout(&s);
    }
}

#[test]
fn version_moves_exactly_when_the_view_or_a_receipt_changes() {
    let mut s = State::new(Config::default(), 0);
    let mut last = serde_json::to_value(view(&s)).unwrap();
    let mut events = vec![hello(1, "h", 4)];
    for t in 0..50u64 {
        events.push(Event::Tick { at: 100 + t });
        events.push(Event::Agent {
            at: 100 + t,
            host: "h".into(),
            msg: AgentMsg::Slot(SlotReport {
                id: format!("slot-{}", t % 4 + 1),
                phase: "running".into(),
                generation: 1,
                vm: Some("vm".into()),
                frame_url: None,
                timings: Default::default(),
                error: None,
                retry_in_ms: None,
                ipv6: None,
                ipv4: None,
                v4_port: None,
                place: None,
                desktop_at: None,
                first_chunk_at: None,
            }),
        });
    }
    for e in &events {
        let before = s.version;
        s = apply(s, e);
        let now = serde_json::to_value(view(&s)).unwrap();
        if now == last {
            assert_eq!(s.version, before, "version moved with no change: {e:?}");
        } else {
            assert_eq!(s.version, before + 1, "change without a version: {e:?}");
        }
        last = now;
    }
}

/// A tick that only forgets per-client limits (here a light's) changes nothing anyone sees,
/// so it keeps the version; a coordinator ticking between two intents must not move it.
#[test]
fn forgetting_a_rate_limit_keeps_the_version() {
    let mut s = State::new(Config::default(), 0);
    s = apply(s, &hello(1, "h", 1));
    s = apply(
        s,
        &Event::ViewerJoined {
            at: 2,
            viewer: "v".into(),
            client: Some("192.0.2.7".into()),
            returning: false,
        },
    );
    s = apply(
        s,
        &Event::Intent {
            at: 100,
            viewer: "v".into(),
            client: Some("192.0.2.7".into()),
            id: "l".into(),
            name: "light".into(),
            args: serde_json::json!({"pos": [1.0, 2.0, -90.0], "color": [1.0, 0.5, 0.0]}),
            check: None,
            secret: None,
        },
    );
    assert_eq!(
        s.receipt("l").map(|r| r.outcome),
        Some(fleet_core::state::Outcome::Committed)
    );
    let before = (s.version, serde_json::to_value(view(&s)).unwrap());
    s = apply(s, &Event::Tick { at: 1_200 });
    assert_eq!(
        serde_json::to_value(view(&s)).unwrap(),
        before.1,
        "the tick changed the view"
    );
    assert_eq!(
        s.version, before.0,
        "a tick that only forgot a limit moved the version"
    );
}

/// Forgetting a viewer EC2 launch that left the budget's window is bookkeeping too: the tick
/// that drops it keeps the version.
#[test]
fn forgetting_an_ec2_launch_keeps_the_version() {
    use fleet_core::apply::EC2_LAUNCH_WINDOW_MS;
    let settled = |launch: Option<u64>| {
        let mut s = State::new(Config::default(), 0);
        s = apply(s, &Event::Tick { at: 700_000 });
        if let Some(t) = launch {
            s.fleet.ec2_viewer_launches.push_back(t);
        }
        s
    };
    for launch in [None, Some(700_000 - EC2_LAUNCH_WINDOW_MS)] {
        let s = settled(launch);
        let version = s.version;
        let s = apply(s, &Event::Tick { at: 700_001 });
        assert!(s.fleet.ec2_viewer_launches.is_empty());
        assert_eq!(
            s.version, version,
            "a tick that only forgot {launch:?} moved the version"
        );
    }
}

/// The EC2 half can complete the image (the fleet turns awake) before any GPU host's agent
/// has said hello, as it did on staging on 2026-10-25 (awake 53 s into a wake whose host
/// rendered at 150 s). The host's later phases still belong to that wake: its hello, its
/// store and boot times, and its tiles rendering are recorded after the fleet is awake.
#[test]
fn a_host_that_comes_up_after_the_fleet_is_awake_still_records_its_wake() {
    let config: Config = serde_json::from_value(serde_json::json!({
        "power_managed": true, "idle_scale_down_secs": 60, "ec2_max": 2,
        "race_interval_secs": 300, "restart_cooldown_secs": 1, "claim_secs": 120
    }))
    .map(|o: serde_json::Value| {
        let mut base = serde_json::to_value(Config::default()).unwrap();
        for (k, v) in o.as_object().unwrap() {
            base[k] = v.clone();
        }
        serde_json::from_value(base).unwrap()
    })
    .unwrap();
    let events: Vec<Event> = serde_json::from_value(serde_json::json!([
        {"type": "viewer_joined", "at": 1000, "viewer": "v1", "client": "192.0.2.70"},
        {"type": "visibility", "at": 1100, "viewer": "v1", "visible": false},
        {"type": "tick", "at": 62000},
        {"type": "visibility", "at": 100000, "viewer": "v1", "visible": true},
        {"type": "scale_instances", "at": 116000, "instances": [{"id": "h1", "lifecycle": "Pending"}]},
        {"type": "scale_instances", "at": 121000, "instances": [{"id": "h1", "lifecycle": "InService"}]},
        {"type": "ec2", "at": 150000, "report": {"id": "ec2-1", "phase": "running", "generation": 1, "vm": "instance-1", "frame_url": "ws://ec2-1.example:443/frames", "timings": {}}},
        {"type": "ec2", "at": 153000, "report": {"id": "ec2-2", "phase": "running", "generation": 1, "vm": "instance-2", "frame_url": "ws://ec2-2.example:443/frames", "timings": {}}},
    ]))
    .unwrap();
    let mut s = State::new(config, 0);
    for e in &events {
        s = apply(s, e);
    }
    assert_eq!(
        s.fleet.power.state, "awake",
        "the EC2 half completed the image"
    );
    let host = |s: &State| s.fleet.power.hosts.get("h1").cloned().unwrap();
    assert_eq!(host(&s).booted_at, Some(121000));
    let mut later = vec![Event::Agent {
        at: 230000,
        host: "h1".into(),
        msg: AgentMsg::Hello {
            host: "h1".into(),
            arch: "x86_64".into(),
            gpus: vec![Gpu {
                sbdf: "0000:01:00.0".into(),
                name: "Tesla T4".into(),
            }],
            capacity: 1,
            store_ready_at: Some(229000),
            boot: [
                ("kernel_started_at".to_string(), 160000),
                ("store_started_at".to_string(), 176000),
                // Before the wake began: not this wake's.
                ("agent_started_at".to_string(), 99000),
            ]
            .into(),
            phones: vec![],
            phone_actions: vec![],
            potato_players: 0,
            potato_cpus: 0,
            potato_confined: false,
            windows: 0,
            windows_actions: Vec::new(),
            minecraft: 0,
            minecraft_server: None,
            renders: None,
            starts_only: false,
        },
    }];
    later.push(running(240000, "h1", "slot-1"));
    for e in &later {
        s = apply(s, e);
    }
    let w = host(&s);
    assert_eq!(w.agent_at, Some(230000));
    assert_eq!(w.store_ready_at, Some(229000));
    assert_eq!(
        w.boot,
        [
            ("kernel_started_at".to_string(), 160000),
            ("store_started_at".to_string(), 176000)
        ]
        .into()
    );
    assert_eq!(w.rendering_at, Some(240000));
    // The wake's record is closed once every host of it renders: a later reconnect of the
    // same agent changes nothing.
    let mut again = later[0].clone();
    if let Event::Agent { at, .. } = &mut again {
        *at = 900000;
    }
    s = apply(s, &again);
    assert_eq!(host(&s).agent_at, Some(230000));
}

/// Config defaults with `overrides` merged in by name.
fn config_with(overrides: serde_json::Value) -> Config {
    let mut base = serde_json::to_value(Config::default()).unwrap();
    for (k, v) in overrides.as_object().unwrap() {
        base[k] = v.clone();
    }
    serde_json::from_value(base).unwrap()
}

fn events(v: serde_json::Value) -> Vec<Event> {
    serde_json::from_value(v).unwrap()
}

/// Every EC2 relaunch launches an instance, so viewers' relaunches are bounded twice: a tile
/// is not relaunched again until its last launch has had time to come up, and launches across
/// the fleet are counted against a budget per 10 minutes, `restart_now` counting one per EC2
/// tile. Each refusal says why and when to try again; the owner's own races do not count.
#[test]
fn viewer_ec2_launches_wait_for_the_tile_and_stay_within_the_budget() {
    use fleet_core::apply::{EC2_LAUNCH_BUDGET, EC2_LAUNCH_WINDOW_MS, EC2_RELAUNCH_COOLDOWN_MS};
    use fleet_core::state::Outcome;
    let config = config_with(serde_json::json!({
        "ec2_max": 2, "fcvm_tiles": 0, "relaunch_interval_ms": 0, "restart_cooldown_secs": 0
    }));
    let mut s = State::new(config, 0);
    for e in events(serde_json::json!([
        {"type": "tick", "at": 1000},
        {"type": "ec2", "at": 1100, "report": {"id": "ec2-1", "phase": "running", "generation": 1, "vm": "i-1", "frame_url": "wss://ec2-1.example/frames", "timings": {}}},
        {"type": "ec2", "at": 1100, "report": {"id": "ec2-2", "phase": "running", "generation": 1, "vm": "i-2", "frame_url": "wss://ec2-2.example/frames", "timings": {}}},
    ])) {
        s = apply(s, &e);
    }
    let mut n = 0;
    let mut intent = |s: State, at: u64, name: &str, args: serde_json::Value| {
        n += 1;
        let id = format!("i{n}");
        let e = events(
            serde_json::json!([{"type": "intent", "at": at, "viewer": format!("v{n}"),
            "client": format!("198.51.100.{n}"), "id": id, "name": name, "args": args}]),
        );
        let s = apply(s, &e[0]);
        let r = s.receipts[&id].clone();
        (s, r)
    };
    // The tiles' own launches (at 1.1 s) count as their last relaunch: well past it now.
    let (s, r) = intent(s, 100_000, "relaunch", serde_json::json!({"tile": "ec2-1"}));
    assert_eq!(r.outcome, Outcome::Committed, "{r:?}");
    // Another client, the same tile, while its launch comes up.
    let (s, r) = intent(s, 101_000, "relaunch", serde_json::json!({"tile": "ec2-1"}));
    assert_eq!(r.outcome, Outcome::Refused);
    assert_eq!(
        r.reason.as_deref(),
        Some("ec2-1 launched 1 s ago; it can be relaunched in 89 s")
    );
    // Another tile is not held back.
    let (s, r) = intent(s, 101_000, "relaunch", serde_json::json!({"tile": "ec2-2"}));
    assert_eq!(r.outcome, Outcome::Committed, "{r:?}");
    let (mut s, r) = intent(
        s,
        100_000 + EC2_RELAUNCH_COOLDOWN_MS,
        "relaunch",
        serde_json::json!({"tile": "ec2-1"}),
    );
    assert_eq!(r.outcome, Outcome::Committed, "{r:?}");
    // Three launches so far; races of the two tiles fill the budget.
    let mut at = 200_000;
    let mut used = 3;
    while used + 2 <= EC2_LAUNCH_BUDGET {
        let (next, r) = intent(s, at, "restart_now", serde_json::json!({}));
        assert_eq!(r.outcome, Outcome::Committed, "race at {at}: {r:?}");
        s = next;
        used += 2;
        at += 1000;
    }
    let (s, r) = intent(s, at, "restart_now", serde_json::json!({}));
    assert_eq!(r.outcome, Outcome::Refused, "a race past the budget");
    let reason = r.reason.unwrap();
    assert!(
        reason.starts_with(&format!(
            "viewers have used this fleet's EC2 launches for now ({EC2_LAUNCH_BUDGET} in 10 minutes); try again in "
        )),
        "{reason}"
    );
    // Once the first launches leave the window the budget has room again.
    let (s, r) = intent(
        s,
        100_000 + EC2_LAUNCH_WINDOW_MS + 2000,
        "restart_now",
        serde_json::json!({}),
    );
    assert_eq!(r.outcome, Outcome::Committed, "{r:?}");
    // The forgotten launches leave the state at a tick.
    let s = apply(
        s,
        &events(serde_json::json!([{"type": "tick", "at": 10 * EC2_LAUNCH_WINDOW_MS}]))[0],
    );
    assert!(s.fleet.ec2_viewer_launches.is_empty());
}

/// An EC2 tile still booting its first instance (no running report yet, so no last relaunch)
/// is held by the cooldown from its creation: a relaunch 1 s in is refused, one 90 s in is
/// not.
#[test]
fn an_ec2_tile_booting_its_first_instance_is_not_relaunched_within_the_cooldown() {
    use fleet_core::apply::EC2_RELAUNCH_COOLDOWN_MS;
    use fleet_core::state::Outcome;
    let config = config_with(serde_json::json!({
        "ec2_max": 1, "fcvm_tiles": 0, "relaunch_interval_ms": 0
    }));
    let mut s = State::new(config, 0);
    s = apply(s, &Event::Tick { at: 1000 });
    let created = s.fleet.ec2[&1].created_at;
    assert!(
        s.fleet.ec2[&1].last_relaunch.is_none(),
        "no running report yet"
    );
    let relaunch = |s: State, at: u64, id: &str| {
        let e = events(
            serde_json::json!([{"type": "intent", "at": at, "viewer": "v1",
            "client": "198.51.100.1", "id": id, "name": "relaunch", "args": {"tile": "ec2-1"}}]),
        );
        let s = apply(s, &e[0]);
        let r = s.receipts[id].clone();
        (s, r)
    };
    let (s, r) = relaunch(s, created + 1000, "early");
    assert_eq!(r.outcome, Outcome::Refused, "{r:?}");
    assert_eq!(
        r.reason.as_deref(),
        Some("ec2-1 launched 1 s ago; it can be relaunched in 89 s")
    );
    let (_, r) = relaunch(s, created + EC2_RELAUNCH_COOLDOWN_MS, "later");
    assert_eq!(r.outcome, Outcome::Committed, "{r:?}");
}

/// A race that needs more launches than the whole budget can never fit, so it is refused
/// without a retry delay that would never come true.
#[test]
fn a_race_larger_than_the_budget_is_refused_without_a_wait() {
    use fleet_core::apply::EC2_LAUNCH_BUDGET;
    use fleet_core::state::Outcome;
    let tiles = EC2_LAUNCH_BUDGET + 1;
    let config = config_with(serde_json::json!({"ec2_max": tiles, "fcvm_tiles": 0}));
    let mut s = State::new(config, 0);
    s = apply(s, &Event::Tick { at: 1000 });
    assert_eq!(s.fleet.ec2.len(), tiles);
    let e = events(
        serde_json::json!([{"type": "intent", "at": 2000, "viewer": "v1",
        "client": "198.51.100.1", "id": "race", "name": "restart_now", "args": {}}]),
    );
    let s = apply(s, &e[0]);
    let r = &s.receipts["race"];
    assert_eq!(r.outcome, Outcome::Refused, "{r:?}");
    let reason = r.reason.clone().unwrap();
    assert!(!reason.contains("try again"), "{reason}");
    assert_eq!(
        reason,
        format!("this fleet has more EC2 tiles ({tiles}) than viewers may launch in 10 minutes ({EC2_LAUNCH_BUDGET})")
    );
}

fn half(x: f64) -> Option<Rect> {
    Some(Rect {
        x,
        y: 0.0,
        w: 0.5,
        h: 1.0,
    })
}

/// A race darkens every tile: the fcvm VMs stop and restore, the EC2 instances are
/// replaced. Both sides keep their configured widths and every tile keeps its place, so
/// the wall does not re-tile mid-race and the dark tiles stay where viewers see them.
#[test]
fn a_race_that_darkens_every_tile_keeps_both_sides_and_every_place() {
    let config = config_with(serde_json::json!({"ec2_max": 2, "fcvm_tiles": 2}));
    let mut s = State::new(config, 0);
    let mut setup = vec![hello(1000, "h1", 2)];
    setup.push(running(1100, "h1", "slot-1"));
    setup.push(running(1200, "h1", "slot-2"));
    setup.extend(events(serde_json::json!([
        {"type": "ec2", "at": 1300, "report": {"id": "ec2-1", "phase": "running", "generation": 1, "vm": "instance-1", "frame_url": "ws://ec2-1.example:443/frames", "timings": {}}},
        {"type": "ec2", "at": 1400, "report": {"id": "ec2-2", "phase": "running", "generation": 1, "vm": "instance-2", "frame_url": "ws://ec2-2.example:443/frames", "timings": {}}},
    ])));
    for e in &setup {
        s = apply(s, e);
    }
    let before = view(&s);
    assert_eq!(before.layout.fcvm, half(0.0));
    assert_eq!(before.layout.ec2, half(0.5));
    let places = |v: &fleet_core::view::View| -> Vec<(String, Rect)> {
        v.tiles.iter().map(|t| (t.id.clone(), t.rect)).collect()
    };
    assert_eq!(before.tiles.len(), 4);
    let race = events(serde_json::json!([
        {"type": "intent", "at": 2000, "viewer": "v1", "id": "ra", "name": "restart_now", "args": {}},
        {"type": "agent", "at": 2100, "host": "h1", "msg": {"type": "slot", "id": "slot-1", "phase": "stopping", "generation": 2}},
        {"type": "agent", "at": 2100, "host": "h1", "msg": {"type": "slot", "id": "slot-2", "phase": "restoring", "generation": 2}},
        {"type": "ec2", "at": 2200, "report": {"id": "ec2-1", "phase": "launching", "generation": 2, "vm": null, "frame_url": null, "timings": {}}},
        {"type": "ec2", "at": 2300, "report": {"id": "ec2-2", "phase": "waiting_capacity", "generation": 2, "vm": null, "frame_url": null, "timings": {}}},
    ]));
    for e in &race {
        s = apply(s, e);
        let v = view(&s);
        assert_eq!(
            v.layout.generation, before.layout.generation,
            "re-tiled mid-race"
        );
        assert_eq!(v.layout.fcvm, half(0.0));
        assert_eq!(v.layout.ec2, half(0.5));
        assert_eq!(places(&v), places(&before));
        check_layout(&s);
    }
    let v = view(&s);
    assert!(
        v.tiles.iter().all(|t| t.phase != "running"),
        "every tile is dark"
    );
    let ec2: Vec<_> = v.tiles.iter().filter(|t| t.half == Half::Ec2).collect();
    assert_eq!(
        ec2.iter()
            .map(|t| (t.slot.as_deref(), t.phase.as_str(), t.frame_url.is_none()))
            .collect::<Vec<_>>(),
        vec![
            (Some("ec2-1"), "launching", true),
            (Some("ec2-2"), "waiting_capacity", true)
        ]
    );
}

/// A side with no live GPU still holds its configured half, as dark tiles with no slot and
/// no stream: before the fcvm host has said hello, and after it has gone.
#[test]
fn a_side_with_no_live_gpu_still_holds_its_half_as_dark_tiles() {
    let config = config_with(serde_json::json!({"ec2_max": 2, "fcvm_tiles": 2}));
    let mut s = State::new(config, 0);
    for e in events(serde_json::json!([
        {"type": "ec2", "at": 1300, "report": {"id": "ec2-1", "phase": "running", "generation": 1, "vm": "instance-1", "frame_url": "ws://ec2-1.example:443/frames", "timings": {}}},
        {"type": "ec2", "at": 1400, "report": {"id": "ec2-2", "phase": "running", "generation": 1, "vm": "instance-2", "frame_url": "ws://ec2-2.example:443/frames", "timings": {}}},
    ])) {
        s = apply(s, &e);
    }
    let dark = |s: &State| {
        let v = view(s);
        assert_eq!(v.layout.fcvm, half(0.0));
        assert_eq!(v.layout.ec2, half(0.5));
        check_layout(s);
        v.tiles
            .iter()
            .filter(|t| t.half == Half::Fcvm)
            .map(|t| {
                (
                    t.id.clone(),
                    t.phase.clone(),
                    t.slot.clone(),
                    t.frame_url.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    let empty = |k: usize| {
        (
            format!("fcvm:{k}"),
            "waiting_capacity".to_string(),
            None,
            None,
        )
    };
    assert_eq!(
        dark(&s),
        vec![empty(1), empty(2)],
        "before the host's hello"
    );
    let generation = view(&s).layout.generation;
    s = apply(s, &hello(2000, "h1", 2));
    s = apply(s, &running(2100, "h1", "slot-1"));
    s = apply(s, &running(2200, "h1", "slot-2"));
    assert!(view(&s)
        .tiles
        .iter()
        .filter(|t| t.half == Half::Fcvm)
        .all(|t| t.slot.is_some()));
    s = apply(
        s,
        &Event::AgentGone {
            at: 3000,
            host: "h1".into(),
        },
    );
    assert_eq!(
        dark(&s),
        vec![empty(1), empty(2)],
        "after the host has gone"
    );
    assert!(view(&s).layout.generation > generation);
}

/// A host in phones mode gives its last GPUs to phones, which are not wall tiles. The fcvm
/// side's configured places do not count them: `--fcvm-tiles 8` on a host with 8 GPUs, 2 of
/// them phones, gives the side 6 places, all rendering, and no dark place that no GPU will
/// ever fill.
#[test]
fn phone_gpus_take_no_place_on_the_wall() {
    let config = config_with(serde_json::json!({"ec2_max": 8, "fcvm_tiles": 8}));
    let mut s = State::new(config, 0);
    let fcvm = |s: &State| -> Vec<(String, String)> {
        view(s)
            .tiles
            .iter()
            .filter(|t| t.half == Half::Fcvm)
            .map(|t| (t.id.clone(), t.phase.clone()))
            .collect()
    };
    s = apply(
        s,
        &events(serde_json::json!([{"type": "tick", "at": 500}]))[0],
    );
    let before = fcvm(&s);
    assert_eq!(before.len(), 8, "before the host's hello: {before:?}");
    assert!(before.iter().all(|(_, p)| p == "waiting_capacity"));
    let gpu = |i: usize| Gpu {
        sbdf: format!("0000:{:02x}:00.0", i + 1),
        name: "Tesla T4".into(),
    };
    s = apply(
        s,
        &Event::Agent {
            at: 1000,
            host: "h1".into(),
            msg: AgentMsg::Hello {
                host: "h1".into(),
                arch: "x86_64".into(),
                gpus: (0..6).map(gpu).collect(),
                capacity: 8,
                store_ready_at: None,
                boot: Default::default(),
                phones: (6..8).map(gpu).collect(),
                phone_actions: vec![],
                potato_players: 0,
                potato_cpus: 0,
                potato_confined: false,
                windows: 0,
                windows_actions: Vec::new(),
                minecraft: 0,
                minecraft_server: None,
                renders: None,
                starts_only: false,
            },
        },
    );
    for k in 1..=6 {
        s = apply(
            s,
            &running(1000 + k as u64 * 100, "h1", &format!("slot-{k}")),
        );
    }
    assert_eq!(s.fleet.phones.len(), 2);
    let after = fcvm(&s);
    assert_eq!(
        after,
        (1..=6)
            .map(|k| (format!("fcvm:{k}"), "running".to_string()))
            .collect::<Vec<_>>(),
        "the wall's fcvm side is its 6 wall GPUs"
    );
    check_layout(&s);
}

/// A host whose hello lists fewer GPUs than the side's places (a GPU that failed before it
/// was enumerated) leaves no place that no GPU will fill, once every host the coordinator
/// launched has connected (#1517). While a launched host has not connected, its places
/// hold, so its arrival re-tiles nothing; a replacement host the launcher lists brings them
/// back.
#[test]
fn every_launched_host_connected_leaves_no_place_for_a_gpu_no_host_listed() {
    let config = config_with(serde_json::json!({"ec2_max": 2, "fcvm_tiles": 8}));
    let mut s = State::new(config, 0);
    let fcvm = |s: &State| -> Vec<(String, Option<String>)> {
        view(s)
            .tiles
            .iter()
            .filter(|t| t.half == Half::Fcvm)
            .map(|t| (t.id.clone(), t.slot.clone()))
            .collect()
    };
    let expected = |at: u64, hosts: &[&str]| -> Event {
        events(serde_json::json!([{"type": "hosts_expected", "at": at, "hosts": hosts}])).remove(0)
    };
    s = apply(s, &expected(500, &["h1", "h2"]));
    s = apply(s, &hello(1000, "h1", 4));
    for k in 1..=4 {
        s = apply(s, &running(1000 + k * 10, "h1", &format!("slot-{k}")));
    }
    assert_eq!(fcvm(&s).len(), 8, "h2 has not connected: its places hold");
    let generation = view(&s).layout.generation;
    // h2's hello lists three of its four GPUs.
    s = apply(s, &hello(2000, "h2", 3));
    for k in 5..=7 {
        s = apply(s, &running(2000 + k * 10, "h2", &format!("slot-{k}")));
    }
    let after = fcvm(&s);
    assert_eq!(after.len(), 7, "every launched host connected: {after:?}");
    assert!(after.iter().all(|(_, slot)| slot.is_some()), "{after:?}");
    assert!(s.fleet.fcvm_dark.is_empty());
    assert!(view(&s).layout.generation > generation);
    check_layout(&s);
    // h2 gets a spot notice: still connected, its GPUs leave the wall, and its places hold
    // for the replacement (one re-tile, not two).
    let draining = view(&s).layout.generation;
    s = apply(
        s,
        &events(serde_json::json!([{"type": "agent", "at": 2900, "host": "h2", "msg": {"type": "draining", "reason": "spot interruption"}}])).remove(0),
    );
    assert_eq!(
        fcvm(&s).len(),
        8,
        "a draining host's places are kept for its replacement"
    );
    assert_eq!(view(&s).layout.generation, draining + 1);
    // h2 is reclaimed and the launcher lists its replacement: the places come back for it.
    s = apply(
        s,
        &Event::AgentGone {
            at: 3000,
            host: "h2".into(),
        },
    );
    s = apply(s, &expected(3100, &["h1", "h3"]));
    assert_eq!(fcvm(&s).len(), 8, "h3 has not connected yet");
    assert_eq!(
        view(&s).layout.generation,
        draining + 1,
        "the reclaim re-tiled once"
    );
    // A launcher that cannot say which hosts it expects keeps the configured places.
    s = apply(s, &hello(4000, "h3", 3));
    s = apply(
        s,
        &events(serde_json::json!([{"type": "hosts_expected", "at": 4100, "hosts": null}]))
            .remove(0),
    );
    assert_eq!(fcvm(&s).len(), 8);
    check_layout(&s);
}

/// An EC2 tile without an instance holds its place but has no renderer to report a fit, so
/// it does not hold back the grid budget of the tiles that render.
#[test]
fn an_ec2_tile_waiting_for_capacity_does_not_hold_back_the_budget() {
    let config = config_with(serde_json::json!({"ec2_max": 2, "fcvm_tiles": 1}));
    let mut s = State::new(config, 0);
    let mut list = vec![hello(1000, "h1", 1)];
    list.extend(events(serde_json::json!([
        {"type": "agent", "at": 1100, "host": "h1", "msg": {"type": "slot", "id": "slot-1", "phase": "running", "generation": 1, "vm": "fleet-slot-1", "frame_url": "ws://h1:20001/frames", "timings": {}}},
        {"type": "ec2", "at": 1300, "report": {"id": "ec2-1", "phase": "running", "generation": 1, "vm": "i-1", "frame_url": "wss://ec2-1.example/frames", "timings": {}}},
        {"type": "ec2", "at": 1350, "report": {"id": "ec2-2", "phase": "waiting_capacity", "generation": 1, "vm": null, "frame_url": null, "timings": {}}},
        {"type": "agent", "at": 1400, "host": "h1", "msg": {"type": "health", "id": "slot-1", "budget_fit": 2000000.0, "fps": 30.0, "gpu": null, "t": 10.0}},
        {"type": "ec2_health", "at": 1500, "report": {"id": "ec2-1", "budget_fit": 1000000.0, "fps": 30.0, "gpu": null, "t": 10.1}},
        {"type": "tick", "at": 2000},
        {"type": "tick", "at": 4000},
    ])));
    for e in &list {
        s = apply(s, e);
    }
    let v = view(&s);
    assert_eq!(v.tiles.len(), 3);
    assert!(
        v.budget.is_some(),
        "the budget waits on a tile with no renderer"
    );
}

/// An EC2 place without an instance has no renderer: it is not a GPU of the wake that
/// completes while it waits, and an EC2 tile still launching does not hold the image (and
/// so the poster) as unsettled.
#[test]
fn an_ec2_place_without_an_instance_is_not_counted_as_a_live_gpu() {
    let config = config_with(serde_json::json!({
        "power_managed": true, "idle_scale_down_secs": 60, "ec2_max": 3
    }));
    let mut s = State::new(config, 0);
    for e in events(serde_json::json!([
        {"type": "viewer_joined", "at": 1000, "viewer": "v1", "client": "192.0.2.70"},
        {"type": "visibility", "at": 1100, "viewer": "v1", "visible": false},
        {"type": "tick", "at": 62000},
        {"type": "visibility", "at": 100000, "viewer": "v1", "visible": true},
        {"type": "ec2", "at": 110000, "report": {"id": "ec2-2", "phase": "waiting_capacity", "generation": 1, "vm": null, "frame_url": null, "timings": {}}},
        {"type": "ec2", "at": 111000, "report": {"id": "ec2-3", "phase": "waiting_capacity", "generation": 1, "vm": null, "frame_url": null, "timings": {}}},
        {"type": "ec2", "at": 150000, "report": {"id": "ec2-1", "phase": "running", "generation": 1, "vm": "instance-1", "frame_url": "ws://ec2-1.example:443/frames", "timings": {}}},
    ])) {
        s = apply(s, &e);
    }
    assert_eq!(s.fleet.power.state, "awake");
    assert_eq!(s.fleet.power.wakes.back().map(|w| w.gpus), Some(1));
    s = apply(
        s,
        &events(serde_json::json!([
            {"type": "ec2", "at": 160000, "report": {"id": "ec2-2", "phase": "launching", "generation": 1, "vm": null, "frame_url": null, "timings": {}}},
        ]))[0],
    );
    assert!(fleet_core::apply::image_settled(&s.fleet));
}

/// What a viewer's hover card is built from: a running EC2 tile names its GPU (from the
/// renderer's health), where it runs (the region, never the instance id) and its last launch.
#[test]
fn a_running_ec2_tile_reports_its_gpu_place_and_last_launch() {
    let config = config_with(serde_json::json!({"ec2_max": 1, "fcvm_tiles": 0}));
    let mut s = State::new(config, 0);
    for e in events(serde_json::json!([
        {"type": "tick", "at": 1000},
        {"type": "ec2", "at": 5000, "report": {"id": "ec2-1", "phase": "running", "generation": 1, "vm": "us-east-1/i-example", "frame_url": "wss://ec2-1.example/frames", "place": "EC2 in us-east-1", "timings": {"total_ms": 4000}}},
        {"type": "ec2_health", "at": 6000, "report": {"id": "ec2-1", "fps": 30.0, "gpu": {"name": "Tesla T4", "temp_c": 40.0}, "t": 1.0}},
    ])) {
        s = apply(s, &e);
    }
    let v = view(&s);
    let t = v
        .tiles
        .iter()
        .find(|t| t.id == "ec2:1")
        .expect("the EC2 tile");
    assert_eq!(t.gpu.as_ref().map(|g| g.name.as_str()), Some("Tesla T4"));
    assert_eq!(t.place.as_deref(), Some("EC2 in us-east-1"));
    let l = t
        .last_relaunch
        .as_ref()
        .expect("the wake's launch is recorded");
    assert_eq!((l.clicked_at, l.first_frame_at), (1000, Some(5000)));
    assert_eq!(l.by, "wake");
    assert!(!t.place.as_deref().unwrap().contains("i-example"));
}

/// An fcvm slot that came up at a wake was never relaunched, and still has a last launch.
#[test]
fn an_fcvm_tile_that_came_up_at_a_wake_has_a_last_launch_and_its_hosts_place() {
    let mut s = State::new(Config::default(), 0);
    s = apply(s, &hello(1000, "h1", 1));
    s = apply(
        s,
        &Event::Agent {
            at: 9000,
            host: "h1".into(),
            msg: AgentMsg::Slot(SlotReport {
                id: "slot-1".into(),
                phase: "running".into(),
                generation: 1,
                place: Some("EC2 in us-east-1".into()),
                timings: [("total_ms".to_string(), 3000)].into(),
                ..Default::default()
            }),
        },
    );
    let v = view(&s);
    let t = v
        .tiles
        .iter()
        .find(|t| t.half == Half::Fcvm && t.slot.is_some())
        .unwrap();
    assert_eq!(t.place.as_deref(), Some("EC2 in us-east-1"));
    assert_eq!(t.gpu.as_ref().map(|g| g.name.as_str()), Some("Tesla T4"));
    let l = t.last_relaunch.as_ref().expect("a last launch");
    assert_eq!((l.clicked_at, l.first_frame_at), (6000, Some(9000)));
}

#[test]
fn a_resumed_coordinator_does_not_count_a_decided_vote_again() {
    // A state stored before the stop vote stayed open: after a decision it kept the decided
    // round's offer and votes until the camera arrived, and the new code no longer clears them
    // on arrival, so the camera would fly to the stop it was at.
    let mut state = apply(State::new(Config::default(), 0), &Event::Tick { at: 8000 });
    let d = &mut state.fleet.director;
    let n = d.next.expect("decided at 8 s");
    d.offer.insert(0, n);
    d.offer.truncate(3);
    d.votes.insert(
        "192.0.2.1".into(),
        fleet_core::director::Vote {
            target: n,
            intent: "n1".into(),
            at: 0,
        },
    );
    let mut state = state.resumed(Config::default(), 9000);
    let arrive = state.fleet.director.arrive_next_at().unwrap();
    state = apply(
        state,
        &Event::Tick {
            at: (arrive * 1000.0) as u64,
        },
    );
    assert_eq!(state.fleet.director.current, n);
    let decide = state.fleet.director.decide_at();
    state = apply(
        state,
        &Event::Tick {
            at: (decide * 1000.0) as u64,
        },
    );
    assert_ne!(
        state.fleet.director.next,
        Some(n),
        "the camera would fly to where it is"
    );
}

/// The wall's camera as every renderer draws it from the scenes the coordinator published,
/// a tick a second for `secs` with camera seed `seed`: the union of the keyframes, in order,
/// and each stop the camera arrived at (scene time, viewpoint).
fn published_camera(seed: u64, secs: u64) -> (fleet_core::scene::Scene, Vec<(f64, usize)>) {
    let mut state = State::new(config_with(serde_json::json!({ "camera_seed": seed })), 0);
    let mut all: Vec<fleet_core::scene::Keyframe> = Vec::new();
    let mut stops = vec![(0.0, state.fleet.director.current)];
    for s in 1..=secs {
        let step = state.fleet.director.step;
        state = apply(state, &Event::Tick { at: s * 1000 });
        let d = &state.fleet.director;
        if d.step != step {
            stops.push((d.arrive_t, d.current));
        }
        for k in &state.fleet.scene.camera {
            if all.last().is_none_or(|l| k.t > l.t) {
                all.push(k.clone());
            }
        }
    }
    let mut scene = state.fleet.scene.clone();
    scene.camera = all;
    (scene, stops)
}

fn dist(p: [f64; 3], q: [f64; 3]) -> f64 {
    ((p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2) + (p[2] - q[2]).powi(2)).sqrt()
}

#[test]
fn the_wall_camera_never_stands_still() {
    // Sampled every 0.1 s as the renderer interpolates the path: the camera may slow but
    // must not stop (moving under 5 m/s and turning under 0.2 degrees a second) for half a
    // second. The hold-based director stood still for 7 s at every viewpoint.
    let (scene, _) = published_camera(1, 900);
    let (mut still, mut longest, mut at) = (0.0f64, 0.0f64, 0.0);
    let mut t = 2.0;
    while t < 880.0 {
        let (a, b) = (scene.camera_at(t), scene.camera_at(t + 0.1));
        let speed = dist(a.pos, b.pos) / 0.1;
        let (va, vb) = (
            [
                a.look[0] - a.pos[0],
                a.look[1] - a.pos[1],
                a.look[2] - a.pos[2],
            ],
            [
                b.look[0] - b.pos[0],
                b.look[1] - b.pos[1],
                b.look[2] - b.pos[2],
            ],
        );
        let cos = (va[0] * vb[0] + va[1] * vb[1] + va[2] * vb[2])
            / (dist(va, [0.0; 3]) * dist(vb, [0.0; 3]));
        let turn = cos.clamp(-1.0, 1.0).acos().to_degrees() / 0.1;
        if speed < 0.005 && turn < 0.2 {
            still += 0.1;
            if still > longest {
                longest = still;
                at = t;
            }
        } else {
            still = 0.0;
        }
        t += 0.1;
    }
    assert!(
        longest < 0.5,
        "the camera stood still for {longest:.1} s, until t={at:.1}"
    );
}

#[test]
fn the_wall_camera_velocity_is_continuous_at_every_keyframe() {
    // Where a flight meets a stop (and everywhere else) the velocity just before a keyframe
    // equals the velocity just after it, to 0.5% of the speed there.
    let (scene, _) = published_camera(2, 900);
    let h = 1e-5;
    let vel = |t0: f64, t1: f64| {
        let (a, b) = (scene.camera_at(t0).pos, scene.camera_at(t1).pos);
        [
            (b[0] - a[0]) / (t1 - t0),
            (b[1] - a[1]) / (t1 - t0),
            (b[2] - a[2]) / (t1 - t0),
        ]
    };
    let ks: Vec<f64> = scene.camera.iter().map(|k| k.t).collect();
    for &t in &ks[2..ks.len() - 2] {
        let (before, after) = (vel(t - 2.0 * h, t - h), vel(t + h, t + 2.0 * h));
        let speed = dist(before, [0.0; 3]).max(dist(after, [0.0; 3])).max(0.02);
        let jump = dist(before, after) / speed;
        assert!(
            jump < 0.005,
            "a velocity jump of {:.1}% at t={t}",
            jump * 100.0
        );
    }
}

#[test]
fn the_wall_program_does_not_repeat_within_ten_minutes() {
    // The hold-based director flew one permutation of its eight viewpoints in a loop, so
    // the same stops came round in the same order every two and a half minutes.
    for seed in 1..=16 {
        let (_, stops) = published_camera(seed, 1800);
        for i in 0..stops.len() {
            for j in i + 1..stops.len() {
                if stops[j].0 - stops[i].0 > 600.0 || j + 4 > stops.len() {
                    continue;
                }
                let run = |k: usize| stops[k..k + 4].iter().map(|s| s.1).collect::<Vec<_>>();
                assert_ne!(
                    run(i),
                    run(j),
                    "seed {seed}: the stops from t={} come round again at t={}",
                    stops[i].0,
                    stops[j].0
                );
            }
        }
    }
}

/// A GPU that fails on a host is quarantined for that host's instance: a reconnect of the
/// same host does not assign it again (no retry), also after the fleet sleeps, since a
/// disconnected agent's instance may still run. While its host is not connected the GPU is
/// not listed in `failures`: staging, 2026-11-01, a GPU dead from boot on a host terminated
/// at sleep was still listed to every viewer with the fleet asleep and no host.
#[test]
fn a_quarantined_gpu_holds_for_its_instance_and_is_listed_while_its_host_is_connected() {
    let config = config_with(serde_json::json!({
        "power_managed": true, "idle_scale_down_secs": 60, "ec2_max": 0, "fcvm_tiles": 2
    }));
    let mut s = State::new(config, 0);
    let quarantine = |at: u64| Event::Agent {
        at,
        host: "h1".into(),
        msg: AgentMsg::Quarantine {
            slot: "slot-2".into(),
            sbdf: "0000:02:00.0".into(),
            error: "VFIO error: Device does not provide MSIx irq".into(),
            report: Some("r1".into()),
            gone: false,
        },
    };
    let gone = |at: u64| Event::AgentGone {
        at,
        host: "h1".into(),
    };
    for e in events(serde_json::json!([
        {"type": "viewer_joined", "at": 1000, "viewer": "v1", "client": "192.0.2.70"},
    ])) {
        s = apply(s, &e);
    }
    s = apply(s, &hello(2000, "h1", 2));
    s = apply(s, &running(2100, "h1", "slot-1"));
    s = apply(s, &quarantine(2200));
    let gpus = |s: &State| -> Vec<String> {
        host_assignments(s)
            .get("h1")
            .map(|v| v.iter().map(|a| a.sbdf.clone()).collect())
            .unwrap_or_default()
    };
    let listed = |s: &State| {
        view(s)
            .failures
            .iter()
            .filter(|f| serde_json::to_value(f).unwrap()["kind"] == "gpu_quarantined")
            .count()
    };
    let only_first = vec!["0000:01:00.0".to_string()];
    assert_eq!(gpus(&s), only_first);
    assert_eq!(listed(&s), 1);
    // The agent reconnects while awake: the GPU stays out, not retried.
    s = apply(s, &gone(3000));
    s = apply(s, &hello(4000, "h1", 2));
    assert_eq!(
        gpus(&s),
        only_first,
        "a reconnect retried the quarantined GPU"
    );
    // The fleet sleeps and the agent disconnects.
    for e in events(serde_json::json!([
        {"type": "viewer_left", "at": 5000, "viewer": "v1"},
        {"type": "tick", "at": 70_000},
    ])) {
        s = apply(s, &e);
    }
    assert_eq!(s.fleet.power.state, "asleep");
    s = apply(s, &gone(71_000));
    assert_eq!(
        listed(&s),
        0,
        "a GPU of a host that is gone is listed to viewers"
    );
    // The instance was not terminated after all and reconnects: still out, listed again.
    s = apply(s, &hello(72_000, "h1", 2));
    assert_eq!(
        gpus(&s),
        only_first,
        "the same instance's reconnect retried the quarantined GPU"
    );
    assert_eq!(listed(&s), 1);
}

/// Taps (`phone_action` `tap`, PROTOCOL.md "Phones mode"): only from the phone's holder, only
/// at a point of two finite fractions in [0, 1], only on a phone whose host lists `tap`, only
/// with Robot Park in front, at most one every TAP_INTERVAL_MS, apart from the one-a-second
/// limit of every other action. An accepted tap reaches the assignment with its point and
/// leaves it after TAP_KEEP_MS.
#[test]
fn taps_reach_only_the_holders_phone_with_robot_park_in_front() {
    use fleet_core::phone::{PhoneAction, TapPoint, TAP_INTERVAL_MS, TAP_KEEP_MS};
    use fleet_core::state::Outcome;
    let all: Vec<&str> = PhoneAction::ALL
        .iter()
        .map(|a| a.as_str())
        .filter(|a| *a != "reboot_phone")
        .collect();
    let no_tap: Vec<&str> = all.iter().copied().filter(|a| *a != "tap").collect();
    let hello = |host: &str, sbdf: &str, actions: &[&str]| {
        serde_json::json!({"type": "agent", "at": 1000, "host": host, "msg": {"type": "hello", "host": host, "arch": "x86_64",
            "gpus": [{"sbdf": "0000:01:00.0", "name": "Tesla T4"}], "capacity": 2,
            "phones": [{"sbdf": sbdf, "name": "Tesla T4"}], "phone_actions": actions}})
    };
    let running = |host: &str, id: &str| {
        serde_json::json!({"type": "agent", "at": 2000, "host": host, "msg": {"type": "slot", "id": id, "phase": "running",
            "generation": 1, "vm": format!("fleet-{id}"), "frame_url": format!("ws://{host}:20101/frames"), "timings": {}}})
    };
    let mut s = State::new(
        config_with(serde_json::json!({"max_phones_lent": 2, "max_tiles": 2})),
        0,
    );
    for e in events(serde_json::json!([
        hello("new", "0000:02:00.0", &all), hello("old", "0000:03:00.0", &no_tap),
        running("new", "phone-1"), running("old", "phone-2"),
        {"type": "viewer_joined", "at": 2500, "viewer": "v1", "client": "198.51.100.20"},
        {"type": "viewer_joined", "at": 2500, "viewer": "v2", "client": "198.51.100.21"},
        {"type": "intent", "at": 3000, "id": "c1", "name": "claim_phone", "viewer": "v1", "client": "198.51.100.20", "args": {"phone": "phone-1"}},
        {"type": "intent", "at": 3000, "id": "c2", "name": "claim_phone", "viewer": "v2", "client": "198.51.100.21", "args": {"phone": "phone-2"}},
    ])) {
        s = apply(s, &e);
    }
    assert_eq!(s.fleet.phones[&1].id, "phone-1");
    let mut at = 4000;
    let mut n = 0;
    // one intent; its receipt's reason, or None when it committed
    let mut send =
        |s: State, viewer: &str, args: serde_json::Value, at: u64| -> (State, Option<String>) {
            n += 1;
            let id = format!("t{n}");
            let client = if viewer == "v1" {
                "198.51.100.20"
            } else {
                "198.51.100.21"
            };
            let e = events(
                serde_json::json!([{"type": "intent", "at": at, "id": id, "name": "phone_action",
            "viewer": viewer, "client": client, "args": args}]),
            );
            let s = apply(s, &e[0]);
            let r = s.receipts[&id].clone();
            (
                s,
                if r.outcome == Outcome::Committed {
                    None
                } else {
                    Some(r.reason.unwrap_or_default())
                },
            )
        };
    let points = |s: &State, n: u32| -> Vec<(f64, f64)> {
        s.fleet.phones[&n]
            .phone
            .as_ref()
            .unwrap()
            .actions
            .iter()
            .filter_map(|a| a.point.map(|p| (p.x, p.y)))
            .collect()
    };
    let tap = |x: serde_json::Value, y: serde_json::Value| serde_json::json!({"action": "tap", "x": x, "y": y});

    // the holder taps its phone: the point reaches the assignment
    let (t, r) = send(s, "v1", tap(0.25.into(), 0.9375.into()), at);
    s = t;
    assert_eq!(r, None);
    assert_eq!(points(&s, 1), vec![(0.25, 0.9375)]);
    let assign = serde_json::to_value(host_assignments(&s)).unwrap();
    assert!(
        assign.to_string().contains(r#""action":"tap""#)
            && assign
                .to_string()
                .contains(r#""point":{"x":0.25,"y":0.9375}"#),
        "{assign}"
    );

    // the points a tap takes: two finite numbers in [0, 1], nothing else
    for (x, y, why) in [
        (
            serde_json::json!(-0.01),
            serde_json::json!(0.5),
            "args.x must be between 0 and 1",
        ),
        (
            serde_json::json!(0.5),
            serde_json::json!(1.0001),
            "args.y must be between 0 and 1",
        ),
        (
            serde_json::json!("Infinity"),
            serde_json::json!(0.5),
            "args.x must be a number",
        ),
        (
            serde_json::json!(0.5),
            serde_json::json!(null),
            "args.y must be a number",
        ),
        (
            serde_json::json!(0.5),
            serde_json::json!("NaN"),
            "args.y must be a number",
        ),
    ] {
        at += TAP_INTERVAL_MS;
        let (t, r) = send(s, "v1", tap(x.clone(), y.clone()), at);
        s = t;
        assert_eq!(r.as_deref(), Some(why), "{x} {y}");
    }
    let (t, r) = send(s, "v1", serde_json::json!({"action": "tap", "x": 0.5}), at);
    s = t;
    assert_eq!(r.as_deref(), Some("args.y must be a number"));
    // JSON has no non-finite number; the parse refuses one built in memory all the same
    assert_eq!(
        TapPoint::new(f64::NAN, 0.5),
        Err("args.x must be finite".into())
    );
    assert_eq!(
        TapPoint::new(0.5, f64::INFINITY),
        Err("args.y must be finite".into())
    );
    // a point is for a tap only
    let (t, r) = send(
        s,
        "v1",
        serde_json::json!({"action": "dance", "x": 0.5, "y": 0.5}),
        at,
    );
    s = t;
    assert_eq!(r.as_deref(), Some("args.x is only for tap"));
    assert_eq!(points(&s, 1).len(), 1, "a refused tap reaches nothing");

    // only from the holder: v2 holds phone-2, whose host does not list tap
    at += TAP_INTERVAL_MS;
    let (t, r) = send(s, "v2", tap(0.5.into(), 0.5.into()), at);
    s = t;
    assert_eq!(r.as_deref(), Some("phone-2's host does not support tap"));
    assert!(points(&s, 2).is_empty());
    let e = events(
        serde_json::json!([{"type": "viewer_joined", "at": at, "viewer": "v3", "client": "198.51.100.22"}]),
    );
    s = apply(s, &e[0]);
    let (t, r) = send(s, "v3", tap(0.5.into(), 0.5.into()), at);
    s = t;
    assert_eq!(
        r.as_deref(),
        Some("phone actions need a phone of your own (claim_phone)")
    );

    // the tap rate limit, apart from the actions'
    at += TAP_INTERVAL_MS;
    let (t, r) = send(s, "v1", tap(0.1.into(), 0.1.into()), at);
    s = t;
    assert_eq!(r, None);
    let (t, r) = send(
        s,
        "v1",
        tap(0.2.into(), 0.2.into()),
        at + TAP_INTERVAL_MS - 1,
    );
    s = t;
    assert_eq!(
        r,
        Some(format!("one tap every {TAP_INTERVAL_MS} ms; wait 1 ms"))
    );
    let (t, r) = send(
        s,
        "v1",
        serde_json::json!({"action": "dance"}),
        at + TAP_INTERVAL_MS - 1,
    );
    s = t;
    assert_eq!(r, None, "a tap does not hold back an action");
    let (t, r) = send(s, "v1", tap(0.2.into(), 0.2.into()), at + TAP_INTERVAL_MS);
    s = t;
    assert_eq!(r, None, "nor an action a tap");
    at += TAP_INTERVAL_MS;

    // the browser in front takes no taps; Robot Park back in front does
    at += 1000;
    let (t, r) = send(s, "v1", serde_json::json!({"action": "open_browser"}), at);
    s = t;
    assert_eq!(r, None);
    assert_eq!(view(&s).phones.tiles[0].front, Some("browser"));
    at += TAP_INTERVAL_MS;
    let (t, r) = send(s, "v1", tap(0.5.into(), 0.5.into()), at);
    s = t;
    assert_eq!(
        r.as_deref(),
        Some("taps reach the phone only in Robot Park; phone-1 shows the browser")
    );
    at += 1000;
    let (t, r) = send(s, "v1", serde_json::json!({"action": "restart_app"}), at);
    s = t;
    assert_eq!(r, None);
    assert_eq!(
        view(&s).phones.tiles[0].front,
        Some("browser"),
        "restart_app restarts the browser in front"
    );
    at += 1000;
    let (t, r) = send(s, "v1", serde_json::json!({"action": "open_app"}), at);
    s = t;
    assert_eq!(r, None);
    assert_eq!(view(&s).phones.tiles[0].front, Some("app"));
    let (t, r) = send(s, "v1", tap(0.5.into(), 0.5.into()), at);
    s = t;
    assert_eq!(r, None);
    // a reboot restores the phone with Robot Park in front
    at += 1000;
    let (t, _) = send(s, "v1", serde_json::json!({"action": "open_browser"}), at);
    s = t;
    at += 1000;
    let (t, r) = send(s, "v1", serde_json::json!({"action": "reboot_phone"}), at);
    s = t;
    assert_eq!(r, None);
    assert_eq!(view(&s).phones.tiles[0].front, Some("app"));
    // ... and takes no tap until it runs its new launch
    let (t, r) = send(s, "v1", tap(0.5.into(), 0.5.into()), at + TAP_INTERVAL_MS);
    s = t;
    assert_eq!(r.as_deref(), Some("phone-1 is not running"));

    // a tap leaves the assignment after TAP_KEEP_MS, an action after ACTION_KEEP_MS
    let e = events(
        serde_json::json!([{"type": "agent", "at": at + 1, "host": "new", "msg": {"type": "slot", "id": "phone-1", "phase": "running",
        "generation": 2, "vm": "fleet-phone-1", "frame_url": "ws://new:20101/frames", "timings": {}}}]),
    );
    s = apply(s, &e[0]);
    at += 2000;
    let (t, r) = send(s, "v1", tap(0.75.into(), 0.5.into()), at);
    s = t;
    assert_eq!(r, None);
    let (t, r) = send(s, "v1", serde_json::json!({"action": "wave"}), at);
    s = t;
    assert_eq!(r, None);
    let tick = |s: State, at: u64| {
        apply(
            s,
            &events(serde_json::json!([{"type": "tick", "at": at}]))[0],
        )
    };
    s = tick(s, at + TAP_KEEP_MS - 1);
    assert_eq!(points(&s, 1), vec![(0.75, 0.5)]);
    s = tick(s, at + TAP_KEEP_MS);
    assert!(points(&s, 1).is_empty());
    let left: Vec<&str> = s.fleet.phones[&1]
        .phone
        .as_ref()
        .unwrap()
        .actions
        .iter()
        .map(|a| a.action.as_str())
        .collect();
    assert_eq!(left, vec!["wave"]);
}

/// A borrowed phone holds the fleet awake past `sleep_without_new_viewer_secs`, as a claimed
/// wall GPU does; once the loan ends the fleet sleeps at once, with its viewer still there.
#[test]
fn a_borrowed_phone_holds_the_fleet_awake_past_the_arrival_limit() {
    let mut s = State::new(
        config_with(serde_json::json!({
            "power_managed": true, "sleep_without_new_viewer_secs": 100,
            "phone_claim_secs": 120, "max_tiles": 1
        })),
        0,
    );
    for e in events(serde_json::json!([
        {"type": "agent", "at": 1000, "host": "h1", "msg": {"type": "hello", "host": "h1", "arch": "x86_64",
            "gpus": [{"sbdf": "0000:01:00.0", "name": "Tesla T4"}], "capacity": 2,
            "phones": [{"sbdf": "0000:02:00.0", "name": "Tesla T4"}], "phone_actions": ["rotate"]}},
        {"type": "agent", "at": 2000, "host": "h1", "msg": {"type": "slot", "id": "slot-1", "phase": "running",
            "generation": 1, "vm": "fleet-slot-1", "frame_url": "ws://h1:20001/frames", "timings": {}}},
        {"type": "agent", "at": 2000, "host": "h1", "msg": {"type": "slot", "id": "phone-1", "phase": "running",
            "generation": 1, "vm": "fleet-phone-1", "frame_url": "ws://h1:20101/frames", "timings": {}}},
        {"type": "viewer_joined", "at": 2500, "viewer": "v1", "client": "198.51.100.20"},
        {"type": "intent", "at": 90_000, "id": "c1", "name": "claim_phone", "viewer": "v1",
            "client": "198.51.100.20", "args": {"phone": "phone-1"}},
    ])) {
        s = apply(s, &e);
    }
    assert_eq!(
        s.receipts["c1"].outcome,
        fleet_core::state::Outcome::Committed
    );
    // The limit ran out at 102.5 s; the loan lasts until 210 s.
    s = apply(s, &Event::Tick { at: 150_000 });
    assert_eq!(s.fleet.power.state, "awake", "the loan holds it");
    s = apply(s, &Event::Tick { at: 210_000 });
    assert_eq!(s.fleet.power.state, "asleep", "the loan ended");
    assert_eq!(s.fleet.power.asleep_since, Some(210_000));
    assert_eq!(view(&s).viewers.active, 1);
    // Asleep with the page still there: a new loan is refused, not held while hosts are gone.
    let g = s.fleet.phones[&1].generation;
    for e in events(serde_json::json!([
        {"type": "agent", "at": 250_000, "host": "h1", "msg": {"type": "slot", "id": "phone-1", "phase": "running",
            "generation": g, "vm": "fleet-phone-1", "frame_url": "ws://h1:20101/frames", "timings": {}}},
        {"type": "intent", "at": 300_000, "id": "c2", "name": "claim_phone", "viewer": "v1",
            "client": "198.51.100.20", "args": {"phone": "phone-1"}},
    ])) {
        s = apply(s, &e);
    }
    assert_eq!(
        s.receipts["c2"].reason.as_deref(),
        Some("the GPUs are asleep")
    );
}

/// Potato mode: each size's record, the ladder's position and the records are acknowledged
/// state. They survive a coordinator restart (the state file, then `State::resumed`), and
/// the round and the players, which went with the agent's connection, do not.
#[test]
fn the_potato_ladder_and_records_survive_a_coordinator_restart() {
    let vector: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vectors/33_potato.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let config = config_with(serde_json::json!({ "potato": vector["config"]["potato"] }));
    let all = events(vector["events"].clone());
    // through the proof drop (event 13): size 2 holds a record and the ladder moved to 4
    let state = all[..14].iter().fold(State::new(config.clone(), 0), apply);
    assert_eq!(state.fleet.potato.ladder[0].record_pace, Some(0.5));
    let saved = serde_json::to_string(&state).unwrap();
    let restored: State = serde_json::from_str(&saved).unwrap();
    let resumed = restored.resumed(config, 20_000);
    let p = &resumed.fleet.potato;
    assert_eq!(p.ladder[0].record_pace, Some(0.5));
    assert_eq!(
        p.ladder[0].broke.as_ref().map(|d| d.reason.as_str()),
        Some("proof")
    );
    assert_eq!(
        p.next_size,
        Some(4),
        "the ladder resumes at the size it was on"
    );
    assert_eq!(p.records.longest_round.as_ref().map(|r| r.value), Some(3.0));
    assert_eq!(
        p.records.fastest_cycle_ms.as_ref().map(|r| r.value),
        Some(650.0)
    );
    assert!(p.round.is_none() && p.players.is_empty() && p.host.is_none());
    // a host that connects again plays the next round at that size, with the next round id
    let hello: Event = serde_json::from_value(serde_json::json!({"type": "agent", "at": 21_000, "host": "h1", "msg": {
        "type": "hello", "host": "h1", "arch": "x86_64", "gpus": [], "capacity": 0, "potato_players": 4}}))
    .unwrap();
    let tick: Event =
        serde_json::from_value(serde_json::json!({"type": "tick", "at": 22_000})).unwrap();
    let state = apply(apply(resumed, &hello), &tick);
    let r = state.fleet.potato.round.as_ref().expect("a round");
    assert_eq!((r.id, r.size), (2, 4));
}

/// A borrow given back just before the coordinator restarts (or its host is lost) has already
/// left its claim, so the reset it asked for must survive on its own: the host comes back
/// running the borrower's desktop at the old generation, and that desktop is reset before
/// anyone else can borrow it.
#[test]
fn a_returned_sandbox_whose_reset_never_ran_is_reset_after_a_restart() {
    let host = |at: u64| {
        serde_json::json!({"type": "agent", "at": at, "host": "h1", "msg": {"type": "hello",
            "host": "h1", "arch": "x86_64", "gpus": [], "capacity": 0, "windows": 2,
            "windows_actions": ["notepad"]}})
    };
    let running = |at: u64, generation: u64| {
        serde_json::json!({"type": "agent", "at": at, "host": "h1", "msg": {"type": "slot",
            "id": "win-2", "phase": "running", "generation": generation, "timings": {}}})
    };
    let cfg = config_with(serde_json::json!({}));
    let s = events(serde_json::json!([
        host(1000),
        running(2000, 1),
        {"type": "viewer_joined", "at": 2100, "viewer": "v1", "client": "198.51.100.20"},
        {"type": "intent", "at": 3000, "viewer": "v1", "client": "198.51.100.20", "id": "c1",
         "name": "claim_windows", "args": {"slot": "win-2"}},
        {"type": "intent", "at": 3500, "viewer": "v1", "client": "198.51.100.20", "id": "c2",
         "name": "release_windows", "args": {}}
    ]))
    .iter()
    .fold(State::new(cfg.clone(), 0), apply);
    assert_eq!(s.receipts["c2"].outcome, fleet_core::Outcome::Committed);
    // The restart comes before the host ran the reset.
    let s = s.resumed(cfg, 4000);
    let s = events(serde_json::json!([
        host(6000),
        running(6500, 1),
        {"type": "viewer_joined", "at": 6600, "viewer": "v2", "client": "198.51.100.30"},
        {"type": "intent", "at": 7000, "viewer": "v2", "client": "198.51.100.30", "id": "c3",
         "name": "claim_windows", "args": {"slot": "win-2"}}
    ]))
    .iter()
    .fold(s, apply);
    let a = &host_assignments(&s)["h1"];
    let w2 = a.iter().find(|a| a.id == "win-2").unwrap();
    assert!(
        w2.generation >= 2,
        "the returned desktop is reset: {}",
        w2.generation
    );
    assert_eq!(
        s.receipts["c3"].outcome,
        fleet_core::Outcome::Refused,
        "nobody borrows the old desktop"
    );
    // Once the reset launch runs, the debt is settled and the sandbox can be borrowed.
    let s = events(serde_json::json!([
        running(8000, w2.generation),
        {"type": "intent", "at": 8500, "viewer": "v2", "client": "198.51.100.30", "id": "c4",
         "name": "claim_windows", "args": {"slot": "win-2"}}
    ]))
    .iter()
    .fold(s, apply);
    assert_eq!(s.receipts["c4"].outcome, fleet_core::Outcome::Committed);
    assert!(s.fleet.windows_to_reset.is_empty());
}

/// A coordinator that restarts while a sandbox is lent loses the claim with its process; the
/// host that comes back is still running the borrower's desktop. That sandbox is reset before
/// anyone can borrow it, and the borrower's cooldown runs from the restart.
#[test]
fn a_coordinator_restart_resets_a_lent_sandbox_and_keeps_the_cooldown() {
    let host = |at: u64| {
        serde_json::json!({"type": "agent", "at": at, "host": "h1", "msg": {"type": "hello",
            "host": "h1", "arch": "x86_64", "gpus": [], "capacity": 0, "windows": 2,
            "windows_actions": ["notepad"]}})
    };
    let running = |at: u64, generation: u64| {
        serde_json::json!({"type": "agent", "at": at, "host": "h1", "msg": {"type": "slot",
            "id": "win-2", "phase": "running", "generation": generation, "timings": {}}})
    };
    let cfg = config_with(serde_json::json!({}));
    let s = events(serde_json::json!([
        host(1000),
        running(2000, 1),
        {"type": "viewer_joined", "at": 2100, "viewer": "v1", "client": "198.51.100.20"},
        {"type": "intent", "at": 3000, "viewer": "v1", "client": "198.51.100.20", "id": "c1",
         "name": "claim_windows", "args": {"slot": "win-2"}}
    ]))
    .iter()
    .fold(State::new(cfg.clone(), 0), apply);
    assert_eq!(s.receipts["c1"].outcome, fleet_core::Outcome::Committed);
    let s = s.resumed(cfg, 5000);
    let s = events(serde_json::json!([
        host(6000),
        running(6500, 1),
        {"type": "viewer_joined", "at": 6600, "viewer": "v-1", "client": "198.51.100.20"},
        {"type": "intent", "at": 7000, "viewer": "v-1", "client": "198.51.100.20", "id": "c2",
         "name": "claim_windows", "args": {}}
    ]))
    .iter()
    .fold(s, apply);
    let a = &host_assignments(&s)["h1"];
    let w2 = a.iter().find(|a| a.id == "win-2").unwrap();
    assert_eq!(w2.generation, 2, "the lent desktop is reset");
    let v = serde_json::to_value(view(&s)).unwrap();
    assert_eq!(
        v["windows"]["tiles"][1]["last_relaunch"]["by"],
        "return:windows-claim-1"
    );
    assert_eq!(
        s.receipts["c2"].reason.as_deref(),
        Some("your last sandbox was returned 2 s ago; borrow again in 58 s")
    );
}

/// A coordinator that restarts while a Minecraft server is lent loses the claim with its
/// process; the host that comes back is still running the borrower's world. That server is
/// reset before anyone can borrow it, its driver is gone from the assignment, and the
/// borrower's cooldown runs from the restart.
#[test]
fn a_coordinator_restart_resets_a_lent_server_and_keeps_the_cooldown() {
    let host = |at: u64| {
        serde_json::json!({"type": "agent", "at": at, "host": "h1", "msg": {"type": "hello",
            "host": "h1", "arch": "aarch64", "gpus": [], "capacity": 0, "minecraft": 2,
            "minecraft_server": "Pumpkin 3ea7d281 (Java Edition 26.3)"}})
    };
    let running = |at: u64, generation: u64| {
        serde_json::json!({"type": "agent", "at": at, "host": "h1", "msg": {"type": "slot",
            "id": "mc-2", "phase": "running", "generation": generation, "timings": {},
            "first_chunk_at": at - 50}})
    };
    let cfg = config_with(serde_json::json!({}));
    let s = events(serde_json::json!([
        host(1000),
        running(2000, 1),
        {"type": "viewer_joined", "at": 2100, "viewer": "v1", "client": "198.51.100.20"},
        {"type": "intent", "at": 3000, "viewer": "v1", "client": "198.51.100.20", "id": "c1",
         "name": "claim_minecraft", "args": {"slot": "mc-2"}}
    ]))
    .iter()
    .fold(State::new(cfg.clone(), 0), apply);
    assert_eq!(s.receipts["c1"].outcome, fleet_core::Outcome::Committed);
    let a = &host_assignments(&s)["h1"];
    let m2 = a.iter().find(|a| a.id == "mc-2").unwrap();
    assert_eq!(m2.minecraft.as_ref().unwrap().driver.as_deref(), Some("v1"));
    let s = s.resumed(cfg, 5000);
    let s = events(serde_json::json!([
        host(6000),
        running(6500, 1),
        {"type": "viewer_joined", "at": 6600, "viewer": "v-1", "client": "198.51.100.20"},
        {"type": "intent", "at": 7000, "viewer": "v-1", "client": "198.51.100.20", "id": "c2",
         "name": "claim_minecraft", "args": {}}
    ]))
    .iter()
    .fold(s, apply);
    let a = &host_assignments(&s)["h1"];
    let m2 = a.iter().find(|a| a.id == "mc-2").unwrap();
    assert_eq!(m2.generation, 2, "the lent world is reset");
    assert_eq!(m2.minecraft.as_ref().unwrap().driver, None);
    let v = serde_json::to_value(view(&s)).unwrap();
    assert_eq!(
        v["minecraft"]["tiles"][1]["last_relaunch"]["by"],
        "return:minecraft-claim-1"
    );
    assert_eq!(
        s.receipts["c2"].reason.as_deref(),
        Some("your last server was returned 2 s ago; borrow again in 58 s")
    );
    // Once the reset launch runs the debt is settled.
    let s = events(serde_json::json!([running(8000, 2)]))
        .iter()
        .fold(s, apply);
    assert!(s.fleet.minecraft_to_reset.is_empty());
}

/// A fork's target that reports running without a snapshot time ran the gold snapshot, not a
/// copy (its source was not running on the host); and a copy that later fails is relaunched
/// from gold. Neither is shown as a copy, and only a real copy is the last fork.
#[test]
fn only_a_launch_that_copied_its_source_is_shown_as_a_fork() {
    let host = serde_json::json!({"type": "agent", "at": 1000, "host": "h1", "msg": {"type": "hello",
        "host": "h1", "arch": "aarch64", "gpus": [], "capacity": 0, "minecraft": 2}});
    let report = |at: u64, id: &str, phase: &str, generation: u64, timings: serde_json::Value| {
        serde_json::json!({"type": "agent", "at": at, "host": "h1", "msg": {"type": "slot",
            "id": id, "phase": phase, "generation": generation, "timings": timings,
            "first_chunk_at": at - 50}})
    };
    let fork = |at: u64, id: &str| {
        serde_json::json!({"type": "intent", "at": at, "viewer": "v1", "client": "198.51.100.20",
            "id": id, "name": "minecraft_fork", "args": {"slot": "mc-1"}})
    };
    let cfg = config_with(serde_json::json!({}));
    let s = events(serde_json::json!([
        host,
        report(2000, "mc-1", "running", 1, serde_json::json!({})),
        report(2000, "mc-2", "running", 1, serde_json::json!({})),
        {"type": "viewer_joined", "at": 2100, "viewer": "v1", "client": "198.51.100.20"},
        fork(3000, "f1"),
        report(4000, "mc-2", "running", 2, serde_json::json!({"restore_ms": 400, "first_chunk_ms": 900}))
    ]))
    .iter()
    .fold(State::new(cfg.clone(), 0), apply);
    assert_eq!(s.receipts["f1"].outcome, fleet_core::Outcome::Committed);
    let v = serde_json::to_value(view(&s)).unwrap();
    assert!(
        v["minecraft"]["tiles"][1]["forked_from"].is_null(),
        "{}",
        v["minecraft"]
    );
    assert!(v["minecraft"]["last_fork"].is_null(), "{}", v["minecraft"]);
    // A real copy, then its failure.
    let s = events(serde_json::json!([
        fork(14_000, "f2"),
        report(
            15_000,
            "mc-2",
            "running",
            3,
            serde_json::json!({"snapshot_ms": 380, "restore_ms": 400, "first_chunk_ms": 700})
        )
    ]))
    .iter()
    .fold(s, apply);
    let v = serde_json::to_value(view(&s)).unwrap();
    assert_eq!(v["minecraft"]["tiles"][1]["forked_from"], "mc-1");
    assert_eq!(v["minecraft"]["last_fork"]["snapshot_ms"], 380);
    let s = events(serde_json::json!([report(
        16_000,
        "mc-2",
        "failed",
        3,
        serde_json::json!({})
    )]))
    .iter()
    .fold(s, apply);
    let v = serde_json::to_value(view(&s)).unwrap();
    assert!(
        v["minecraft"]["tiles"][1]["forked_from"].is_null(),
        "{}",
        v["minecraft"]["tiles"][1]
    );
}

/// A server nobody holds is reset to the gold snapshot once its launch is AUTO_RESET_MS old,
/// with no viewer; a borrowed one is not, and a reset times the next one from itself.
#[test]
fn a_server_nobody_holds_is_reset_on_a_schedule() {
    let every = fleet_core::minecraft::AUTO_RESET_MS;
    let host = serde_json::json!({"type": "agent", "at": 1000, "host": "h1", "msg": {"type": "hello",
        "host": "h1", "arch": "aarch64", "gpus": [], "capacity": 0, "minecraft": 2}});
    let report = |at: u64, id: &str, generation: u64| {
        serde_json::json!({"type": "agent", "at": at, "host": "h1", "msg": {"type": "slot",
            "id": id, "phase": "running", "generation": generation, "timings": {},
            "first_chunk_at": at - 50}})
    };
    let tick = |at: u64| serde_json::json!({"type": "tick", "at": at});
    // A borrow longer than the period, to see a held server keep its world.
    let cfg = config_with(serde_json::json!({"minecraft_claim_secs": 7200}));
    let gen = |s: &State, id: &str| {
        s.fleet
            .minecraft
            .values()
            .find(|m| m.id == id)
            .unwrap()
            .generation
    };
    let by = |s: &State, id: &str| {
        s.fleet
            .minecraft
            .values()
            .find(|m| m.id == id)
            .unwrap()
            .last_relaunch
            .as_ref()
            .map(|r| r.by.clone())
    };
    let s = events(serde_json::json!([
        host,
        report(2000, "mc-1", 1),
        report(2000, "mc-2", 1),
        {"type": "viewer_joined", "at": 2100, "viewer": "v1", "client": "198.51.100.20"},
        {"type": "intent", "at": 2200, "viewer": "v1", "client": "198.51.100.20", "id": "c1",
            "name": "claim_minecraft", "args": {"slot": "mc-2"}},
        tick(1950 + every - 1),
    ]))
    .iter()
    .fold(State::new(cfg.clone(), 0), apply);
    assert_eq!(
        (gen(&s, "mc-1"), gen(&s, "mc-2")),
        (1, 1),
        "nothing is due yet"
    );
    let s = events(serde_json::json!([tick(1950 + every)]))
        .iter()
        .fold(s, apply);
    assert_eq!(
        gen(&s, "mc-1"),
        2,
        "an unheld server is reset when its launch is due"
    );
    assert_eq!(by(&s, "mc-1").as_deref(), Some("schedule"));
    assert_eq!(gen(&s, "mc-2"), 1, "a held server keeps its world");
    // The reset launch is not reset again until it is due itself, and only once it runs.
    let s = events(serde_json::json!([tick(1950 + 2 * every - 1)]))
        .iter()
        .fold(s, apply);
    assert_eq!(
        gen(&s, "mc-1"),
        2,
        "a launch that never reported running is the agent's to retry"
    );
    let s = events(serde_json::json!([
        report(1950 + every + 5000, "mc-1", 2),
        tick(1950 + 2 * every)
    ]))
    .iter()
    .fold(s, apply);
    assert_eq!(gen(&s, "mc-1"), 3);
}

fn minecraft_fleet(n: u64) -> Vec<serde_json::Value> {
    let mut events = vec![
        serde_json::json!({"type": "agent", "at": 1000, "host": "h1", "msg": {"type": "hello",
        "host": "h1", "arch": "aarch64", "gpus": [], "capacity": 0, "minecraft": n}}),
    ];
    for k in 1..=n {
        events.push(
            serde_json::json!({"type": "agent", "at": 2000, "host": "h1", "msg": {"type": "slot",
            "id": format!("mc-{k}"), "phase": "running", "generation": 1,
            "frame_url": format!("ws://[2001:db8::{k:x}]:8080/view"), "first_chunk_at": 1950}}),
        );
    }
    events
}

/// The coordinator counts a reset of every server itself: each server the reset was sent to,
/// once, when the launch the reset began reports its first chunk, and the time from the click
/// to the last of them. A server the reset did not touch (lent at the click) and one of its own
/// that a viewer reset again before it was back are not counted, whatever they do later.
#[test]
fn a_reset_of_every_server_counts_the_servers_it_brought_back() {
    let cfg = config_with(serde_json::json!({}));
    let running = |at: u64, id: &str, generation: u64, chunk: u64| {
        serde_json::json!({"type": "agent", "at": at, "host": "h1", "msg": {"type": "slot",
            "id": id, "phase": "running", "generation": generation, "timings": {},
            "frame_url": "ws://[2001:db8::1]:8080/view", "first_chunk_at": chunk}})
    };
    let reset =
        |s: &State| serde_json::to_value(view(s)).unwrap()["minecraft"]["last_reset_all"].clone();
    let step = |s: State, more: serde_json::Value| events(more).iter().fold(s, apply);
    let mut e = minecraft_fleet(4);
    e.extend([
        serde_json::json!({"type": "viewer_joined", "at": 2100, "viewer": "v1", "client": "198.51.100.20"}),
        serde_json::json!({"type": "viewer_joined", "at": 2100, "viewer": "v2", "client": "198.51.100.21"}),
        serde_json::json!({"type": "intent", "at": 2200, "viewer": "v2", "client": "198.51.100.21", "id": "c1",
            "name": "claim_minecraft", "args": {"slot": "mc-4"}}),
        serde_json::json!({"type": "intent", "at": 10_000, "viewer": "v1", "client": "198.51.100.20", "id": "r1",
            "name": "minecraft_reset", "args": {"all": true}}),
    ]);
    let s = events(serde_json::json!(e))
        .iter()
        .fold(State::new(cfg.clone(), 0), apply);
    assert_eq!(
        reset(&s),
        serde_json::json!({"clicked_at": 10_000, "by": "viewer:v1", "servers": 3, "back": 0}),
        "mc-4 is lent: the reset is of three, none back yet"
    );
    // mc-1's new launch: first chunk 4 s after the click
    let s = step(s, serde_json::json!([running(14_100, "mc-1", 2, 14_000)]));
    assert_eq!(reset(&s)["back"], 1);
    assert_eq!(reset(&s)["took_ms"], 4000);
    // the same launch reported again is not another server back
    let s = step(s, serde_json::json!([running(15_100, "mc-1", 2, 14_000)]));
    assert_eq!(reset(&s)["back"], 1);
    // a viewer resets mc-2 before it is back: its next launch is that viewer's, not the reset's
    let s = step(
        s,
        serde_json::json!([
            {"type": "intent", "at": 16_000, "viewer": "v2", "client": "198.51.100.21", "id": "r2",
                "name": "minecraft_reset", "args": {"slot": "mc-2"}},
            running(18_100, "mc-2", 3, 18_000),
        ]),
    );
    assert_eq!(reset(&s)["back"], 1, "{}", reset(&s));
    // mc-4, which the reset never touched, is given back and relaunched: not counted either
    let s = step(
        s,
        serde_json::json!([
            {"type": "intent", "at": 19_000, "viewer": "v2", "client": "198.51.100.21", "id": "g1",
                "name": "release_minecraft", "args": {}},
            running(20_100, "mc-4", 2, 20_000),
        ]),
    );
    assert_eq!(reset(&s)["back"], 1, "{}", reset(&s));
    // mc-3 is the reset's: the last of its servers that will come back, 11.5 s after the click
    let s = step(s, serde_json::json!([running(21_600, "mc-3", 2, 21_500)]));
    assert_eq!(
        reset(&s),
        serde_json::json!({"clicked_at": 10_000, "by": "viewer:v1", "servers": 3, "back": 2, "took_ms": 11_500})
    );
    // mc-1 reset by itself afterwards takes nothing from the count, and adds nothing when it is back
    let s = step(
        s,
        serde_json::json!([
            {"type": "intent", "at": 40_000, "viewer": "v1", "client": "198.51.100.20", "id": "r3",
                "name": "minecraft_reset", "args": {"slot": "mc-1"}},
            running(43_100, "mc-1", 3, 43_000),
        ]),
    );
    assert_eq!(reset(&s)["back"], 2);
    assert_eq!(reset(&s)["took_ms"], 11_500);
    // a state file written before the count holds a reset with none: it is published without one
    let mut old = serde_json::to_value(&s).unwrap();
    let all = old["fleet"]["last_minecraft_reset_all"]
        .as_object_mut()
        .unwrap();
    all.remove("back");
    all.remove("took_ms");
    let old: State = serde_json::from_value(old).unwrap();
    assert_eq!(
        reset(&old),
        serde_json::json!({"clicked_at": 10_000, "by": "viewer:v1", "servers": 3})
    );
}

/// A fleet of up to `TILES_LISTED` servers is listed whole, as before. A larger one lists the
/// first that many and every lent server as tiles, in an image of their own, and names every
/// server in `field`: by host, in the order of the host's status rows, with its view URL.
#[test]
fn a_large_minecraft_fleet_lists_some_servers_as_tiles_and_names_them_all_in_the_field() {
    let listed = fleet_core::minecraft::TILES_LISTED as u64;
    let cfg = config_with(serde_json::json!({}));
    let state = |n: u64, more: serde_json::Value| {
        let mut e = minecraft_fleet(n);
        e.extend(more.as_array().unwrap().iter().cloned());
        events(serde_json::json!(e))
            .iter()
            .fold(State::new(cfg.clone(), 0), apply)
    };
    let small = serde_json::to_value(view(&state(listed, serde_json::json!([])))).unwrap();
    assert_eq!(
        small["minecraft"]["tiles"].as_array().unwrap().len(),
        listed as usize
    );
    assert!(
        small["minecraft"].get("field").is_none(),
        "{}",
        small["minecraft"]
    );

    let n = listed + 4;
    let v = serde_json::to_value(view(&state(n, serde_json::json!([])))).unwrap();
    let m = &v["minecraft"];
    let tiles = m["tiles"].as_array().unwrap();
    assert_eq!(tiles.len(), listed as usize);
    assert_eq!(tiles[0]["id"], "mc:1");
    assert_eq!(tiles[15]["slot"], "mc-16");
    // the listed tiles fill an image of their own: 16 are 4 by 4
    let (rects, aspect) = fleet_core::minecraft::layout(listed as usize);
    assert_eq!(m["image_aspect"], aspect);
    assert_eq!(tiles[15]["rect"], serde_json::to_value(rects[15]).unwrap());
    let field = &m["field"];
    assert_eq!(field["servers"], n);
    let host = &field["hosts"][0];
    assert_eq!(field["hosts"].as_array().unwrap().len(), 1);
    assert_eq!(host["key"], fleet_core::minecraft::host_key("h1"));
    assert_ne!(host["key"], "h1");
    assert_eq!(
        host["servers"],
        serde_json::json!((1..=n).collect::<Vec<u64>>())
    );
    assert!(host.get("frames_v4").is_none(), "{host}");
    let url = |k: usize| {
        format!(
            "{}{}{}",
            host["frames"]["prefix"].as_str().unwrap(),
            host["frames"]["names"][k].as_str().unwrap(),
            host["frames"]["suffix"].as_str().unwrap()
        )
    };
    assert_eq!(url(0), "ws://[2001:db8::1]:8080/view");
    assert_eq!(url(19), "ws://[2001:db8::14]:8080/view");
    // the field carries no state of any server: a server that restarts moves nothing in it
    let restarted = state(
        n,
        serde_json::json!([
            {"type": "agent", "at": 3000, "host": "h1", "msg": {"type": "slot", "id": "mc-19",
                "phase": "restoring", "generation": 1, "frame_url": "ws://[2001:db8::13]:8080/view"}}
        ]),
    );
    assert_eq!(
        serde_json::to_value(view(&restarted)).unwrap()["minecraft"]["field"],
        *field
    );

    // a lent server beyond the first sixteen is a tile too: its holder's page needs its borrow
    let lent = state(
        n,
        serde_json::json!([
            {"type": "viewer_joined", "at": 2100, "viewer": "v1", "client": "198.51.100.20"},
            {"type": "intent", "at": 2200, "viewer": "v1", "client": "198.51.100.20", "id": "c1",
                "name": "claim_minecraft", "args": {"slot": "mc-19"}}
        ]),
    );
    assert_eq!(lent.receipts["c1"].outcome, fleet_core::Outcome::Committed);
    let v = serde_json::to_value(view(&lent)).unwrap();
    let tiles = v["minecraft"]["tiles"].as_array().unwrap();
    assert_eq!(tiles.len(), listed as usize + 1);
    assert_eq!(tiles[16]["slot"], "mc-19");
    assert_eq!(tiles[16]["id"], "mc:19");
    assert_eq!(tiles[16]["borrowed"]["viewer"], "v1");
}

/// A host's status rows ride in a health report that names no slot. The coordinator passes
/// them on and keeps none: applied as an event, the report changes nothing, so it moves no
/// version and is never stored. A coordinator from before the field reads the same report as
/// a health report for a slot it does not have.
#[test]
fn a_minecraft_status_report_is_not_part_of_the_state() {
    let cfg = config_with(serde_json::json!({}));
    let before = events(serde_json::json!(minecraft_fleet(3)))
        .iter()
        .fold(State::new(cfg, 0), apply);
    let report = serde_json::json!({"type": "agent", "at": 5000, "host": "h1", "msg": {
        "type": "health", "id": fleet_core::minecraft::STATUS_ID, "fps": 0.0,
        "minecraft": {"t": 4990, "rows": "AwDIAw==", "cpus": 192, "busy": 4.9,
            "mem_total_mib": 385024, "mem_used_mib": 20480}}});
    let event: Event = serde_json::from_value(report.clone()).unwrap();
    let after = apply(before.clone(), &event);
    assert_eq!(after.version, before.version);
    assert_eq!(
        serde_json::to_value(view(&after)).unwrap(),
        serde_json::to_value(view(&before)).unwrap()
    );
    // the report comes back out as it went in, and without the field it is an ordinary one
    assert_eq!(
        serde_json::to_value(&event).unwrap()["msg"]["minecraft"],
        report["msg"]["minecraft"]
    );
    let plain: fleet_core::protocol::HealthReport =
        serde_json::from_value(serde_json::json!({"id": "slot-1", "fps": 30.0})).unwrap();
    assert_eq!(plain.minecraft, None);
    assert!(serde_json::to_value(&plain)
        .unwrap()
        .get("minecraft")
        .is_none());
}

#[test]
fn the_status_message_and_the_pages_request_for_it_have_these_shapes() {
    use fleet_core::protocol::{ClientMsg, ServerMsg};
    let status: fleet_core::minecraft::MinecraftStatus =
        serde_json::from_value(serde_json::json!({"t": 7, "rows": "AwDIAw=="})).unwrap();
    assert_eq!(
        serde_json::to_value(ServerMsg::MinecraftStatus {
            host: "0123456789ab".into(),
            received_at: 9000,
            status
        })
        .unwrap(),
        serde_json::json!({"type": "minecraft_status", "host": "0123456789ab", "received_at": 9000, "t": 7, "rows": "AwDIAw=="})
    );
    // a page from before the field sends no `minecraft`: it is not sent the rows
    let old: ClientMsg =
        serde_json::from_value(serde_json::json!({"type": "visibility", "visible": true})).unwrap();
    assert!(matches!(
        old,
        ClientMsg::Visibility {
            visible: true,
            minecraft: false,
            starts: false
        }
    ));
    let new: ClientMsg = serde_json::from_value(
        serde_json::json!({"type": "visibility", "visible": true, "minecraft": true}),
    )
    .unwrap();
    assert!(matches!(
        new,
        ClientMsg::Visibility {
            visible: true,
            minecraft: true,
            starts: false
        }
    ));
    let starts: ClientMsg = serde_json::from_value(
        serde_json::json!({"type": "visibility", "visible": true, "starts": true}),
    )
    .unwrap();
    assert!(matches!(
        starts,
        ClientMsg::Visibility {
            visible: true,
            minecraft: false,
            starts: true
        }
    ));
}

fn phone_host(at: u64) -> Event {
    let gpu = Gpu {
        sbdf: "0000:01:00.0".into(),
        name: "Tesla T4".into(),
    };
    Event::Agent {
        at,
        host: "h1".into(),
        msg: AgentMsg::Hello {
            host: "h1".into(),
            arch: "x86_64".into(),
            gpus: vec![],
            capacity: 8,
            store_ready_at: None,
            boot: Default::default(),
            phones: vec![gpu],
            phone_actions: vec![],
            potato_players: 0,
            potato_cpus: 0,
            potato_confined: false,
            windows: 0,
            windows_actions: Vec::new(),
            minecraft: 0,
            minecraft_server: None,
            renders: None,
            starts_only: false,
        },
    }
}

fn phone_health(at: u64, vm: Option<fleet_core::protocol::VmStats>) -> Event {
    let mut report = fleet_core::protocol::HealthReport::from_renderer(
        "phone-1",
        &serde_json::json!({"fps": 30.0, "gpu": {"name": "Tesla T4", "util_pct": 40, "mem_used_mb": 600.0}}),
    );
    report.vm_stats = vm;
    Event::Agent {
        at,
        host: "h1".into(),
        msg: AgentMsg::Health(report),
    }
}

fn phone_stats(s: &State) -> (serde_json::Value, serde_json::Value) {
    let v = serde_json::to_value(view(s)).unwrap();
    let t = &v["phones"]["tiles"][0];
    (
        t.get("gpu_stats").cloned().unwrap_or_default(),
        t.get("vm_stats").cloned().unwrap_or_default(),
    )
}

/// The coordinator stamps its receipt time into the GPU readings and the VM's readings, a
/// report without `vm_stats` (an old agent, or a failed read) leaves none, and a phone that is
/// not running keeps neither.
#[test]
fn a_phones_readings_carry_the_receipt_time_and_clear_with_the_phone() {
    let mut s = State::new(config_with(serde_json::json!({})), 0);
    s = apply(s, &phone_host(1000));
    s = apply(
        s,
        &Event::Agent {
            at: 1100,
            host: "h1".into(),
            msg: AgentMsg::Slot(SlotReport {
                id: "phone-1".into(),
                phase: "running".into(),
                generation: 1,
                ..Default::default()
            }),
        },
    );
    let vm = fleet_core::protocol::VmStats {
        cpu_pct: 12.5,
        vcpus: 6,
        at: Some(1),
    };
    s = apply(s, &phone_health(2000, Some(vm)));
    let (gpu, vm) = phone_stats(&s);
    assert_eq!(gpu["at"], 2000);
    assert_eq!(gpu["mem_used_mb"], 600.0);
    assert_eq!(
        vm,
        serde_json::json!({"cpu_pct": 12.5, "vcpus": 6, "at": 2000})
    );

    s = apply(s, &phone_health(3000, None));
    let (gpu, vm) = phone_stats(&s);
    assert_eq!(gpu["at"], 3000);
    assert!(vm.is_null(), "{vm}");

    s = apply(
        s,
        &Event::Agent {
            at: 3100,
            host: "h1".into(),
            msg: AgentMsg::Slot(SlotReport {
                id: "phone-1".into(),
                phase: "restoring".into(),
                generation: 2,
                ..Default::default()
            }),
        },
    );
    let (gpu, vm) = phone_stats(&s);
    assert!(gpu.is_null() && vm.is_null(), "{gpu} {vm}");
}

/// A `cpu_pct` over 100 is held at 100, and a negative or non-finite one leaves no reading.
#[test]
fn a_phones_cpu_is_held_to_0_to_100_and_a_bad_one_is_dropped() {
    let mut s = State::new(config_with(serde_json::json!({})), 0);
    s = apply(s, &phone_host(1000));
    s = apply(
        s,
        &Event::Agent {
            at: 1100,
            host: "h1".into(),
            msg: AgentMsg::Slot(SlotReport {
                id: "phone-1".into(),
                phase: "running".into(),
                generation: 1,
                ..Default::default()
            }),
        },
    );
    let report = |cpu_pct: f64, at: u64| {
        phone_health(
            at,
            Some(fleet_core::protocol::VmStats {
                cpu_pct,
                vcpus: 2,
                at: None,
            }),
        )
    };
    s = apply(s, &report(250.0, 2000));
    assert_eq!(phone_stats(&s).1["cpu_pct"], 100.0);
    for (i, bad) in [-1.0, f64::NAN, f64::INFINITY].into_iter().enumerate() {
        s = apply(s, &report(bad, 3000 + i as u64));
        assert!(phone_stats(&s).1.is_null(), "{bad}");
    }
}

/// A hello from pages mode's host: no GPU, the mode's pages, and its frame socket's
/// addresses.
fn renders_hello(at: u64, host: &str) -> Event {
    serde_json::from_value(serde_json::json!({
        "type": "agent", "at": at, "host": host,
        "msg": {"type": "hello", "host": host, "arch": "aarch64", "capacity": 0, "gpus": [],
            "renders": {"cpus": 40, "pages": [{"id": "example", "url": "https://example.com/"}],
                "ipv6": "2001:db8:7:7::5", "ipv4": "198.51.100.5", "v4_port": 8443}}
    }))
    .unwrap()
}

/// Pages mode's host is never one of the wall's GPU hosts: it has no slot, no assignment,
/// no place in the potato ring or the phones, sandboxes and servers, and no entry in the
/// wake's record, so the wake closes once the GPU hosts render (a host recorded there that
/// never renders would hold the record open until the fleet sleeps).
#[test]
fn a_renders_host_is_no_gpu_host_of_the_wall_or_the_wake() {
    let config = config_with(serde_json::json!({
        "power_managed": true, "idle_scale_down_secs": 60, "ec2_max": 0
    }));
    let mut s = State::new(config, 0);
    for e in events(serde_json::json!([
        {"type": "viewer_joined", "at": 1000, "viewer": "v1", "client": "192.0.2.70"},
        {"type": "visibility", "at": 1100, "viewer": "v1", "visible": false},
        {"type": "tick", "at": 62000},
        {"type": "visibility", "at": 100000, "viewer": "v1", "visible": true},
        {"type": "tick", "at": 100500},
    ])) {
        s = apply(s, &e);
    }
    assert_eq!(s.fleet.power.state, "waking");
    s = apply(s, &renders_hello(110000, "r1"));
    s = apply(s, &hello(111000, "h1", 1));
    s = apply(s, &running(120000, "h1", "slot-1"));
    s = apply(s, &Event::Tick { at: 121000 });
    assert!(
        !s.fleet.power.hosts.contains_key("r1"),
        "{:?}",
        s.fleet.power.hosts
    );
    assert_eq!(s.fleet.power.state, "awake");
    assert!(
        !fleet_core::apply::wake_open(&s.fleet.power),
        "the wake's record stays open: {:?}",
        s.fleet.power.hosts
    );
    assert!(s
        .fleet
        .slots
        .values()
        .all(|x| x.host.as_deref() != Some("r1")));
    assert!(host_assignments(&s).get("r1").is_none_or(|a| a.is_empty()));
    assert_eq!(s.fleet.potato.host, None);
    assert!(s.fleet.phones.is_empty() && s.fleet.windows.is_empty());
    assert!(s.fleet.minecraft.is_empty());
    assert!(s.fleet.renders.hosts.contains_key("r1"));
}

/// A name that was a GPU host of a waking fleet and then says hello as pages mode's host
/// leaves the wake's record too: it renders no tile, so a record that kept it would stay open
/// until the fleet sleeps. A reclaimed entry for the name goes as well.
#[test]
fn a_gpu_host_that_becomes_a_renders_host_leaves_the_wake_and_the_failure_list() {
    let config = config_with(serde_json::json!({
        "power_managed": true, "idle_scale_down_secs": 60, "ec2_max": 0
    }));
    let mut s = State::new(config, 0);
    for e in events(serde_json::json!([
        {"type": "viewer_joined", "at": 1000, "viewer": "v1", "client": "192.0.2.70"},
        {"type": "visibility", "at": 1100, "viewer": "v1", "visible": false},
        {"type": "tick", "at": 62000},
        {"type": "visibility", "at": 100000, "viewer": "v1", "visible": true},
        {"type": "tick", "at": 100500},
    ])) {
        s = apply(s, &e);
    }
    assert_eq!(s.fleet.power.state, "waking");
    s = apply(s, &hello(111000, "r1", 1));
    assert!(s.fleet.power.hosts.contains_key("r1"));
    s.fleet.reclaimed.insert("r1".into(), (111500, None));
    s = apply(s, &renders_hello(112000, "r1"));
    assert!(
        !s.fleet.power.hosts.contains_key("r1"),
        "{:?}",
        s.fleet.power.hosts
    );
    assert!(!s.fleet.reclaimed.contains_key("r1"));
    assert!(s.fleet.hosts.is_empty());
    // a GPU host (h1) renders, and the record closes
    s = apply(s, &hello(113000, "h1", 1));
    s = apply(s, &running(120000, "h1", "slot-1"));
    s = apply(s, &Event::Tick { at: 121000 });
    assert!(
        !fleet_core::apply::wake_open(&s.fleet.power),
        "the wake's record stays open: {:?}",
        s.fleet.power.hosts
    );
}

/// A name that had already rendered in the wake keeps its closed record: dropping the only
/// entry would open it again.
#[test]
fn a_renders_hello_does_not_reopen_a_closed_wake_record() {
    let config = config_with(serde_json::json!({
        "power_managed": true, "idle_scale_down_secs": 60, "ec2_max": 0
    }));
    let mut s = State::new(config, 0);
    for e in events(serde_json::json!([
        {"type": "viewer_joined", "at": 1000, "viewer": "v1", "client": "192.0.2.70"},
        {"type": "visibility", "at": 1100, "viewer": "v1", "visible": false},
        {"type": "tick", "at": 62000},
        {"type": "visibility", "at": 100000, "viewer": "v1", "visible": true},
        {"type": "tick", "at": 100500},
    ])) {
        s = apply(s, &e);
    }
    s = apply(s, &hello(111000, "h1", 1));
    s = apply(s, &running(120000, "h1", "slot-1"));
    s = apply(s, &Event::Tick { at: 121000 });
    assert!(!fleet_core::apply::wake_open(&s.fleet.power));
    s = apply(s, &renders_hello(122000, "h1"));
    assert!(
        !fleet_core::apply::wake_open(&s.fleet.power),
        "{:?}",
        s.fleet.power.hosts
    );
}

/// Pages mode's host's frame socket is named like a host's aggregator: `renders-<host>`
/// gets the coordinator's names for the addresses its hello gave, and a page is given those
/// names; names minted for other addresses are not taken. Without the subzone the page gets
/// the URLs of the host's report.
#[test]
fn a_renders_hosts_frame_socket_is_named_for_the_addresses_it_gave() {
    assert_eq!(
        fleet_core::state::renders_id("i-0123456789abcdef0").as_deref(),
        Some("renders-i-0123456789abcdef0")
    );
    assert_eq!(fleet_core::state::renders_id("Not A Label"), None);
    let names = |ipv6: &str, label: &str| {
        serde_json::json!({
            "type": "published", "at": 2000, "slot": "renders-r1",
            "names": {"generation": 0, "label": label, "ipv6": ipv6, "ipv4": "198.51.100.5",
                "v4_port": 8443,
                "frame_url": format!("wss://{label}.fleet.example.test/frames"),
                "frame_url_v4": format!("wss://{label}-v4.fleet.example.test:8443/frames")}
        })
    };
    let report: Event = serde_json::from_value(serde_json::json!({
        "type": "agent", "at": 1500, "host": "r1",
        "msg": {"type": "renders", "at": 1490, "frame_url": "wss://r1.example.test/frames"}
    }))
    .unwrap();
    let published = Config {
        names_published: true,
        ..Config::default()
    };
    let mut s = State::new(published, 0);
    s = apply(s, &renders_hello(1000, "r1"));
    s = apply(s, &report);
    let v = serde_json::to_value(view(&s)).unwrap();
    assert!(v["renders"]["frame_url"].is_null(), "{}", v["renders"]);
    // Minted for an address the host did not give: not its names.
    let other: Event =
        serde_json::from_value(names("2001:db8:7:7::6", "renders-r1-aaaaaaaa")).unwrap();
    s = apply(s, &other);
    assert_eq!(s.fleet.renders.hosts["r1"].published, None);
    let mine: Event =
        serde_json::from_value(names("2001:db8:7:7::5", "renders-r1-bbbbbbbb")).unwrap();
    s = apply(s, &mine);
    let v = serde_json::to_value(view(&s)).unwrap();
    assert_eq!(
        v["renders"]["frame_url"],
        "wss://renders-r1-bbbbbbbb.fleet.example.test/frames"
    );
    assert_eq!(
        v["renders"]["frame_url_v4"],
        "wss://renders-r1-bbbbbbbb-v4.fleet.example.test:8443/frames"
    );
    // No subzone: the report's URL.
    let mut s = State::new(Config::default(), 0);
    s = apply(s, &renders_hello(1000, "r1"));
    s = apply(s, &report);
    let v = serde_json::to_value(view(&s)).unwrap();
    assert_eq!(v["renders"]["frame_url"], "wss://r1.example.test/frames");
    assert!(v["renders"]["frame_url_v4"].is_null());
}

/// Pages mode's host is no host of the wall's views. Connected beside a GPU host, it is not
/// in `fleet.hosts` (the count the phones, Windows and Minecraft pages read); its spot notice
/// and its loss change pages mode's state only (`renders.draining`, then no `renders`),
/// never `reclaimed` or the wall's failures. A host that said hello as a GPU host and then
/// as pages mode's host on the same name leaves the wall too.
#[test]
fn a_renders_host_is_not_a_host_of_the_wall_views() {
    let config = config_with(serde_json::json!({"ec2_max": 0}));
    let mut s = State::new(config, 0);
    s = apply(s, &renders_hello(1000, "r1"));
    let v = serde_json::to_value(view(&s)).unwrap();
    assert_eq!(v["fleet"]["hosts"], serde_json::json!([]), "{}", v["fleet"]);
    s = apply(s, &hello(2000, "h1", 1));
    s = apply(s, &running(3000, "h1", "slot-1"));
    let wall_hosts = serde_json::to_value(view(&s)).unwrap()["fleet"]["hosts"].clone();
    assert_eq!(wall_hosts.as_array().unwrap().len(), 1, "{wall_hosts}");
    let draining: Event = serde_json::from_value(serde_json::json!({
        "type": "agent", "at": 4000, "host": "r1",
        "msg": {"type": "draining", "reason": "spot interruption notice"}
    }))
    .unwrap();
    s = apply(s, &draining);
    assert!(s.fleet.reclaimed.is_empty(), "{:?}", s.fleet.reclaimed);
    let v = serde_json::to_value(view(&s)).unwrap();
    assert_eq!(v["renders"]["draining"], true, "{}", v["renders"]);
    assert_eq!(v["failures"], serde_json::json!([]), "{}", v["failures"]);
    assert_eq!(v["fleet"]["hosts"], wall_hosts);
    s = apply(
        s,
        &Event::AgentGone {
            at: 5000,
            host: "r1".into(),
        },
    );
    assert!(s.fleet.reclaimed.is_empty(), "{:?}", s.fleet.reclaimed);
    let v = serde_json::to_value(view(&s)).unwrap();
    assert!(v["renders"].is_null(), "{}", v["renders"]);
    assert_eq!(v["failures"], serde_json::json!([]), "{}", v["failures"]);
    assert_eq!(v["fleet"]["hosts"], wall_hosts);
    // The same name says hello as a GPU host, then as pages mode's host: its slot and its
    // place among the wall's hosts go.
    s = apply(s, &hello(6000, "h2", 1));
    assert!(s.fleet.hosts.contains_key("h2"));
    s = apply(s, &renders_hello(7000, "h2"));
    assert!(!s.fleet.hosts.contains_key("h2"));
    assert!(s
        .fleet
        .slots
        .values()
        .all(|x| x.host.as_deref() != Some("h2")));
    assert!(s.fleet.renders.hosts.contains_key("h2"));
}

/// The agent of `host` took its first GPU out of rotation; `gone` when it left the PCIe link.
fn first_gpu_out(at: u64, host: &str, gone: bool) -> Event {
    Event::Agent {
        at,
        host: host.into(),
        msg: AgentMsg::Quarantine {
            slot: "slot-1".into(),
            sbdf: "0000:01:00.0".into(),
            error: "GPU 0000:01:00.0 is unreadable".into(),
            report: Some(format!("{host}-{at}")),
            gone,
        },
    }
}

fn expected(at: u64, hosts: &[&str]) -> Event {
    Event::HostsExpected {
        at,
        hosts: Some(hosts.iter().map(|h| h.to_string()).collect()),
    }
}

/// `host` with two GPUs joins, each of its slots (`slots`) running.
fn join(mut s: State, at: u64, host: &str, slots: [u32; 2]) -> State {
    s = apply(s, &hello(at, host, 2));
    for n in slots {
        s = apply(s, &running(at, host, &format!("slot-{n}")));
    }
    s
}

/// A fleet that launches its hosts, awake with `b` (slots 1 and 2) and `a` (3 and 4).
fn two_hosts(overrides: serde_json::Value) -> State {
    let mut config = serde_json::json!({
        "power_managed": true, "idle_scale_down_secs": 60, "ec2_max": 0, "fcvm_tiles": 4,
        "fill_from_serving_hosts": true, "replace_dead_gpu_hosts": true
    });
    for (k, v) in overrides.as_object().unwrap() {
        config[k] = v.clone();
    }
    let mut s = State::new(config_with(config), 0);
    for e in events(serde_json::json!([
        {"type": "viewer_joined", "at": 1000, "viewer": "v1", "client": "192.0.2.70"},
    ])) {
        s = apply(s, &e);
    }
    s = join(s, 1100, "b", [1, 2]);
    s = join(s, 1200, "a", [3, 4]);
    s = apply(s, &expected(1300, &["a", "b"]));
    assert_eq!(s.fleet.power.state, "awake");
    s
}

fn agent_gone(at: u64, host: &str) -> Event {
    let host = host.to_string();
    Event::AgentGone { at, host }
}

fn replaced_hosts(s: &State) -> Vec<&str> {
    s.fleet.replacing.keys().map(String::as_str).collect()
}

fn on_wall(s: &State, slot: u32) -> bool {
    s.fleet.slots[&slot].position.is_some()
}

fn told_draining(s: &State) -> Vec<String> {
    fleet_core::apply::leaving_hosts(&s.fleet)
        .into_iter()
        .collect()
}

/// The hosts the failure list calls `host_replacing`, each with its step.
fn replacing_steps(s: &State) -> Vec<(String, String)> {
    let failures = serde_json::to_value(view(s).failures).unwrap();
    let text = |f: &serde_json::Value, k: &str| f[k].as_str().unwrap().to_string();
    let failures = failures.as_array().unwrap().iter();
    failures
        .filter(|f| f["kind"] == "host_replacing")
        .map(|f| (text(f, "host"), text(f, "step")))
        .collect()
}

fn failure_kinds(s: &State) -> Vec<String> {
    let kind = |f| {
        serde_json::to_value(f).unwrap()["kind"]
            .as_str()
            .unwrap()
            .to_string()
    };
    view(s).failures.iter().map(kind).collect()
}

/// A host whose GPU left the PCIe link is replaced: its other tile stays on the wall until
/// the replacement has a running GPU for it, and only then does the host drain. The failure list
/// says so, and the host's end is not listed as a reclaim.
#[test]
fn a_host_with_a_gone_gpu_drains_once_its_replacement_serves() {
    let mut s = two_hosts(serde_json::json!({}));
    s = apply(s, &first_gpu_out(2000, "a", true));
    assert_eq!(replaced_hosts(&s), ["a"]);
    assert_eq!(failure_kinds(&s), ["gpu_quarantined", "host_replacing"]);
    assert!(on_wall(&s, 4), "its other tile plays on");
    // The launcher keeps b and the replacement c, which boots, joins and starts its GPUs.
    s = apply(s, &expected(3000, &["b", "c"]));
    assert!(on_wall(&s, 4), "c is not there yet");
    s = apply(s, &hello(4000, "c", 2));
    assert!(on_wall(&s, 4), "c runs nothing yet");
    assert!(told_draining(&s).is_empty());
    s = apply(s, &running(4100, "c", "slot-5"));
    assert!(s.fleet.hosts["a"].draining);
    assert_eq!(told_draining(&s), ["a"]);
    assert!(!on_wall(&s, 4) && on_wall(&s, 5));
    assert_eq!(replacing_steps(&s), [("a".into(), "draining".into())]);
    s = apply(
        s,
        &Event::AgentGone {
            at: 5000,
            host: "a".into(),
        },
    );
    assert!(failure_kinds(&s).is_empty(), "{:?}", failure_kinds(&s));
}

/// Only a GPU known to be gone replaces its host, and only in a fleet that launches its hosts.
#[test]
fn an_ordinary_gpu_failure_replaces_no_host() {
    let mut s = two_hosts(serde_json::json!({}));
    s = apply(s, &first_gpu_out(2000, "a", false));
    s = apply(s, &Event::Tick { at: 3000 });
    assert!(replaced_hosts(&s).is_empty());
    assert_eq!(failure_kinds(&s), ["gpu_quarantined"]);

    let mut s = two_hosts(serde_json::json!({"replace_dead_gpu_hosts": false}));
    s = apply(s, &first_gpu_out(2000, "a", true));
    assert!(replaced_hosts(&s).is_empty());
}

/// The field is the only thing that says a GPU is gone: an agent built before it sends none,
/// and an agent that has nothing to say sends the message an older coordinator knows.
#[test]
fn a_quarantine_without_the_gone_field_is_an_ordinary_one() {
    let old =
        r#"{"type":"quarantine","slot":"slot-1","sbdf":"0000:01:00.0","error":"gone, all ones"}"#;
    let msg: AgentMsg = serde_json::from_str(old).unwrap();
    assert!(matches!(msg, AgentMsg::Quarantine { gone: false, .. }));
    assert_eq!(serde_json::to_string(&msg).unwrap(), old);
}

/// Hosts are replaced one after the other, at most two in a wake (a replacement whose own GPU
/// is gone included), and a wake that finds none of the hosts left starts the count again.
#[test]
fn hosts_with_gone_gpus_are_replaced_one_at_a_time_and_two_per_wake() {
    let mut s = two_hosts(serde_json::json!({}));
    s = apply(s, &first_gpu_out(2000, "a", true));
    s = apply(s, &first_gpu_out(2100, "b", true));
    assert_eq!(replaced_hosts(&s), ["a"], "b waits for a's replacement");
    s = apply(s, &expected(3000, &["b", "c"]));
    s = join(s, 4000, "c", [5, 6]);
    assert!(s.fleet.hosts["a"].draining);
    assert!(!s.fleet.hosts["b"].draining);
    assert_eq!(replaced_hosts(&s), ["a"], "b waits for a to go");
    s = apply(s, &agent_gone(4500, "a"));
    assert_eq!(replaced_hosts(&s), ["a", "b"]);
    // c's GPU is gone too: the wake's replacements are spent, so c stays with its other GPU.
    s = apply(s, &first_gpu_out(5000, "c", true));
    s = apply(s, &expected(5100, &["c", "d"]));
    // d takes a's slots.
    s = join(s, 6000, "d", [3, 4]);
    assert!(s.fleet.hosts["b"].draining);
    s = apply(s, &Event::Tick { at: 7000 });
    assert_eq!(replaced_hosts(&s), ["a", "b"]);
    assert!(!s.fleet.hosts["c"].draining && on_wall(&s, 6));
    // Asleep, nothing is replaced. A wake that comes before the hosts have gone is held to the
    // same two: the launcher may not have seen the fleet sleep at all.
    let sleep = |s: State, at: u64| {
        let s = events(serde_json::json!([
            {"type": "viewer_left", "at": at, "viewer": "v1"},
            {"type": "tick", "at": at + 70_000},
        ]))
        .iter()
        .fold(s, apply);
        assert_eq!(s.fleet.power.state, "asleep");
        s
    };
    let wake = |s: State, at: u64| {
        let s = events(serde_json::json!([
            {"type": "viewer_joined", "at": at, "viewer": "v1", "client": "192.0.2.70"},
            {"type": "tick", "at": at + 1000},
        ]))
        .iter()
        .fold(s, apply);
        assert_ne!(s.fleet.power.state, "asleep");
        s
    };
    s = sleep(s, 8000);
    s = wake(s, 90_000);
    assert_eq!(replaced_hosts(&s), ["a", "b"]);
    assert!(s.fleet.hosts["b"].draining && !s.fleet.hosts["c"].draining);
    // Once they have all gone the next wake counts from none.
    s = sleep(s, 100_000);
    for host in ["b", "c", "d"] {
        assert_eq!(replaced_hosts(&s), ["a", "b"], "{host} is still there");
        let host = host.to_string();
        s = apply(s, &Event::AgentGone { at: 180_000, host });
    }
    assert!(replaced_hosts(&s).is_empty());
    s = wake(s, 190_000);
    s = join(s, 200_000, "e", [1, 2]);
    s = apply(s, &expected(200_500, &["e"]));
    s = apply(s, &first_gpu_out(201_000, "e", true));
    assert_eq!(replaced_hosts(&s), ["e"]);
}

/// A coordinator restart keeps both steps: a host whose replacement is coming is still being
/// replaced, and one that drains drains again when its agent is back, without its tiles
/// returning to the wall.
#[test]
fn a_restart_keeps_the_hosts_being_replaced() {
    let restart = |s: State, at: u64| {
        let config = s.config.clone();
        let stored = serde_json::to_string(&s).unwrap();
        let back: State = serde_json::from_str(&stored).unwrap();
        back.resumed(config, at)
    };
    let mut s = two_hosts(serde_json::json!({}));
    s = apply(s, &first_gpu_out(2000, "a", true));
    s = apply(s, &expected(3000, &["b", "c"]));
    s = restart(s, 3500);
    assert_eq!(replaced_hosts(&s), ["a"]);
    s = join(s, 4000, "a", [1, 2]);
    s = join(s, 4100, "b", [3, 4]);
    assert!(!s.fleet.hosts["a"].draining, "c does not serve yet");
    s = join(s, 4200, "c", [5, 6]);
    assert!(s.fleet.hosts["a"].draining);
    s = restart(s, 5000);
    assert_eq!(told_draining(&s), ["a"], "its instance is still to go");
    s = apply(s, &hello(5100, "a", 2));
    assert!(s.fleet.hosts["a"].draining);
    assert!(!on_wall(&s, 2));
}

/// The old host says hello last, after a coordinator restart or its own agent's: its tiles are
/// not back on the wall yet, and a replacement that runs nothing does not have them.
#[test]
fn a_host_that_reconnects_after_its_replacement_keeps_its_tiles_until_that_serves() {
    let waits = || {
        let mut s = two_hosts(serde_json::json!({}));
        s = apply(s, &first_gpu_out(2000, "a", true));
        apply(s, &expected(3000, &["b", "c"]))
    };
    // The slots a host has in rotation, whatever numbers they were given.
    let slots = |s: &State, host: &str| -> Vec<u32> {
        let gone = &s.fleet.quarantined;
        let on = |v: &fleet_core::state::Slot| {
            let sbdf = v.gpu.as_ref().map(|g| &g.sbdf);
            v.host.as_deref() == Some(host)
                && !gone
                    .values()
                    .any(|q| q.host == host && Some(&q.sbdf) == sbdf)
        };
        let all = s.fleet.slots.iter().filter(|(_, v)| on(v));
        all.map(|(n, _)| *n).collect()
    };
    let check = |mut s: State, what: &str| {
        s = apply(s, &hello(5200, "a", 2));
        let [a] = slots(&s, "a")[..] else {
            panic!("{what}: a has one GPU left, not {:?}", slots(&s, "a"));
        };
        assert!(!s.fleet.hosts["a"].draining, "{what}: c runs nothing");
        s = apply(s, &running(5300, "a", &format!("slot-{a}")));
        assert!(on_wall(&s, a), "{what}");
        for n in slots(&s, "c") {
            s = apply(s, &running(5400, "c", &format!("slot-{n}")));
        }
        assert_eq!(told_draining(&s), ["a"], "{what}");
    };

    let s = waits();
    let config = s.config.clone();
    let mut s = join(s.resumed(config, 5000), 5050, "b", [1, 2]);
    s = apply(s, &hello(5100, "c", 2));
    check(s, "coordinator restart");

    let mut s = apply(waits(), &hello(4000, "c", 2));
    let host = "a".to_string();
    s = apply(s, &Event::AgentGone { at: 5000, host });
    check(s, "agent restart");
}

/// The coordinator is down as the wait for a replacement runs out: the hosts come back one by
/// one, and the old one is not given up for not being first.
#[test]
fn a_restart_starts_the_wait_for_a_replacement_again() {
    let mut s = two_hosts(serde_json::json!({}));
    s = apply(s, &first_gpu_out(2000, "a", true));
    s = apply(s, &expected(3000, &["b", "c"]));
    s = apply(s, &hello(4000, "c", 2));
    let end = 4000 + fleet_core::apply::REPLACEMENT_WAIT_MS;
    let config = s.config.clone();
    s = s.resumed(config, end + 1);
    s = apply(s, &hello(end + 2, "c", 2));
    assert!(told_draining(&s).is_empty(), "a is not back yet");
}

/// A tile lent to a viewer on the old host: the host drains (nothing new is lent there), and
/// the launcher is told so only once the loan ends. A spot notice does not wait.
#[test]
fn a_replaced_host_goes_once_nothing_on_it_is_lent() {
    let mut s = two_hosts(serde_json::json!({}));
    s = apply(s, &first_gpu_out(2000, "a", true));
    for e in events(
        serde_json::json!([{"type": "intent", "at": 2500, "viewer": "v1",
        "client": "192.0.2.70", "id": "c1", "name": "claim_gpu", "args": {}, "secret": "t"}]),
    ) {
        s = apply(s, &e);
    }
    let claim = s.fleet.slots[&4].claim.clone().expect("a's tile is lent");
    s = apply(s, &expected(3000, &["b", "c"]));
    s = join(s, 4000, "c", [5, 6]);
    assert!(s.fleet.hosts["a"].draining);
    assert!(told_draining(&s).is_empty(), "the loan is cut short");
    let spot = Event::Agent {
        at: 4500,
        host: "a".into(),
        msg: AgentMsg::Draining {
            reason: "spot interruption notice".into(),
        },
    };
    assert_eq!(told_draining(&apply(s.clone(), &spot)), ["a"]);
    s = apply(
        s,
        &Event::Tick {
            at: claim.expires_at + 1,
        },
    );
    assert!(s.fleet.slots[&4].claim.is_none());
    assert_eq!(told_draining(&s), ["a"]);
}

/// A host that already drains is the reclaim's to replace. An operator's release returns the
/// GPU to the wall and leaves the replacement going: withdrawn, the launcher would hold one
/// host too many and could terminate one with nothing wrong.
#[test]
fn a_reclaimed_host_is_not_replaced_twice_and_a_release_does_not_withdraw_a_replacement() {
    let mut s = two_hosts(serde_json::json!({}));
    s = apply(
        s,
        &Event::Agent {
            at: 1900,
            host: "a".into(),
            msg: AgentMsg::Draining {
                reason: "spot interruption notice".into(),
            },
        },
    );
    s = apply(s, &first_gpu_out(2000, "a", true));
    assert!(replaced_hosts(&s).is_empty());

    let mut s = two_hosts(serde_json::json!({}));
    s = apply(s, &first_gpu_out(2000, "a", true));
    for e in events(serde_json::json!([
        {"type": "release_quarantine", "at": 2100, "host": "a", "sbdf": "0000:01:00.0"},
    ])) {
        s = apply(s, &e);
    }
    assert!(s.fleet.quarantined.is_empty());
    assert_eq!(replaced_hosts(&s), ["a"]);
}

/// Each slot of `host` the assignment tells to warm.
fn warmed(s: &State, host: &str) -> Vec<String> {
    let slots = &host_assignments(s)[host];
    let warm = slots.iter().filter(|a| a.warm).map(|a| a.id.clone());
    warm.collect()
}

fn wall(s: &State) -> Vec<u32> {
    let placed = s.fleet.slots.iter().filter(|(_, x)| x.position.is_some());
    placed.map(|(n, _)| *n).collect()
}

fn slot_phase(at: u64, host: &str, slot: &str, phase: &str) -> Event {
    let Event::Agent {
        msg: AgentMsg::Slot(mut report),
        ..
    } = running(at, host, slot)
    else {
        unreachable!()
    };
    report.phase = phase.into();
    Event::Agent {
        at,
        host: host.into(),
        msg: AgentMsg::Slot(report),
    }
}

/// `host` with `gpus` GPUs joins, its slots from `first` on running.
fn join_many(mut s: State, at: u64, host: &str, gpus: usize, first: u32) -> State {
    s = apply(s, &hello(at, host, gpus));
    for n in first..first + gpus as u32 {
        assert_eq!(s.fleet.slots[&n].host.as_deref(), Some(host));
        s = apply(s, &running(at, host, &format!("slot-{n}")));
    }
    s
}

/// With the wall full, a replacement's GPUs would stand by with no VM. They are started off
/// the wall instead, and the old host's tiles leave only once one of them runs for each.
#[test]
fn with_the_wall_full_the_replacements_gpus_run_before_the_old_hosts_tiles_leave() {
    let mut s = two_hosts(serde_json::json!({"max_tiles": 4}));
    s = apply(
        s,
        &Event::AgentGone {
            at: 1400,
            host: "b".into(),
        },
    );
    // b2's slots are 1, 2 and 5; a has 3 and 4.
    s = apply(s, &hello(1500, "b2", 3));
    for n in ["slot-1", "slot-2", "slot-5"] {
        s = apply(s, &running(1500, "b2", n));
    }
    s = apply(s, &expected(1600, &["a", "b2"]));
    assert_eq!(wall(&s), [1, 2, 3, 4]);
    s = apply(s, &first_gpu_out(2000, "a", true));
    assert_eq!(wall(&s), [1, 2, 4, 5]);
    s = apply(s, &expected(3000, &["b2", "c"]));
    s = apply(s, &hello(4000, "c", 2));
    for n in ["slot-6", "slot-7"] {
        s = apply(s, &slot_phase(4100, "c", n, "standby"));
    }
    assert_eq!(wall(&s), [1, 2, 4, 5], "nothing of c runs");
    assert_eq!(warmed(&s, "c"), ["slot-6", "slot-7"]);
    s = apply(s, &slot_phase(4200, "c", "slot-6", "restoring"));
    assert_eq!(wall(&s), [1, 2, 4, 5]);
    s = apply(s, &running(4300, "c", "slot-6"));
    assert!(s.fleet.hosts["a"].draining);
    assert_eq!(wall(&s), [1, 2, 5, 6]);
    assert!(warmed(&s, "c").is_empty(), "the other stands by");
}

/// Another host's standby GPU has a lower slot, and so the first claim to the place that comes
/// free, but no VM: the replacement's running GPU fills it until that one runs. And whatever
/// its slots' numbers, the replacement takes no other host's place while it waits.
#[test]
fn a_replacements_running_gpu_fills_the_place_until_a_stopped_one_runs() {
    let mut s = two_hosts(serde_json::json!({"max_tiles": 3}));
    // Now a has 1 and 2 and b, with a standby GPU, 3, 4 and 5.
    for host in ["a", "b"] {
        let host = host.to_string();
        s = apply(s, &Event::AgentGone { at: 1400, host });
    }
    s = join_many(s, 1500, "a", 2, 1);
    s = join_many(s, 1600, "b", 3, 3);
    s = apply(s, &slot_phase(1700, "b", "slot-5", "standby"));
    s = apply(s, &first_gpu_out(2000, "a", true));
    assert_eq!(wall(&s), [2, 3, 4]);
    s = apply(s, &expected(3000, &["b", "c"]));
    s = join_many(s, 4000, "c", 2, 6);
    assert!(s.fleet.hosts["a"].draining);
    assert_eq!(wall(&s), [3, 4, 6]);
    assert_eq!(warmed(&s, "b"), ["slot-5"]);
    s = apply(s, &running(5000, "b", "slot-5"));
    assert_eq!(wall(&s), [3, 4, 5]);

    // c takes the numbers of a host that left, below those of the others.
    let mut s = two_hosts(serde_json::json!({"max_tiles": 3}));
    let host = "a".to_string();
    s = apply(s, &Event::AgentGone { at: 1300, host });
    s = join_many(s, 1350, "a", 3, 3);
    s = join_many(s, 1400, "e", 2, 6);
    let host = "b".to_string();
    s = apply(s, &Event::AgentGone { at: 1500, host });
    s = apply(s, &first_gpu_out(2000, "a", true));
    assert_eq!(wall(&s), [4, 5, 6]);
    s = apply(s, &expected(3000, &["e", "c"]));
    s = apply(s, &hello(4000, "c", 2));
    s = apply(s, &running(4100, "c", "slot-1"));
    assert!(!s.fleet.hosts["a"].draining, "a shows two tiles");
    assert_eq!(wall(&s), [4, 5, 6]);
    s = apply(s, &running(4200, "c", "slot-2"));
    assert!(s.fleet.hosts["a"].draining);
    assert_eq!(wall(&s), [1, 2, 6]);
}

/// Only the replacement is judged: a kept host with a GPU that never runs, or with every GPU
/// quarantined, holds up nothing.
#[test]
fn another_hosts_faults_do_not_hold_up_a_replacement() {
    let quarantine = |at: u64, sbdf: &str| Event::Agent {
        at,
        host: "b".into(),
        msg: AgentMsg::Quarantine {
            slot: "slot-1".into(),
            sbdf: sbdf.into(),
            error: "scrub failed".into(),
            report: None,
            gone: false,
        },
    };
    let failed = [slot_phase(1500, "b", "slot-1", "failed")];
    let all_out = ["0000:01:00.0", "0000:02:00.0"].map(|sbdf| quarantine(1500, sbdf));
    for faults in [&failed[..], &all_out[..]] {
        let mut s = faults.iter().fold(two_hosts(serde_json::json!({})), apply);
        s = apply(s, &first_gpu_out(2000, "a", true));
        s = apply(s, &expected(3000, &["b", "c"]));
        s = apply(s, &Event::Tick { at: 3500 });
        assert!(on_wall(&s, 4) && !s.fleet.hosts["a"].draining);
        s = join(s, 4000, "c", [5, 6]);
        assert!(s.fleet.hosts["a"].draining, "{faults:?}");
        assert!(!s.fleet.hosts["b"].draining);
    }
}

/// `host` says hello with `kind` (`windows`, `minecraft`, `potato_players`) set to `count`.
fn hello_with(at: u64, host: &str, kind: &str, count: u32) -> Event {
    let mut event = serde_json::to_value(hello(at, host, 2)).unwrap();
    event["msg"][kind] = count.into();
    serde_json::from_value(event).unwrap()
}

/// What the old host lends, the replacement can lend before the old one drains.
#[test]
fn a_replacement_has_its_sandboxes_and_servers_ready_before_the_old_host_drains() {
    for (kind, name) in [("windows", "win"), ("minecraft", "mc")] {
        let mut s = two_hosts(serde_json::json!({}));
        s = apply(s, &hello_with(1400, "a", kind, 2));
        s = apply(s, &running(1500, "a", &format!("{name}-1")));
        // One that does not work on the old host is not asked of the replacement.
        s = apply(s, &slot_phase(1500, "a", &format!("{name}-2"), "failed"));
        s = apply(s, &first_gpu_out(2000, "a", true));
        s = apply(s, &expected(3000, &["b", "c"]));
        s = apply(s, &hello_with(4000, "c", kind, 2));
        for n in [5, 6] {
            s = apply(s, &running(4100, "c", &format!("slot-{n}")));
        }
        s = apply(s, &slot_phase(4200, "c", &format!("{name}-3"), "restoring"));
        assert!(!s.fleet.hosts["a"].draining, "{kind}: c has none to lend");
        s = apply(s, &running(4300, "c", &format!("{name}-3")));
        assert!(s.fleet.hosts["a"].draining, "{kind}");
    }
}

/// The potato ring runs on one host. The host is replaced once the ring can start on another,
/// its round plays on until its agent goes and is then counted as cut, and the next one starts
/// on the other host.
#[test]
fn the_potato_ring_goes_on_where_its_host_is_replaced() {
    use fleet_core::potato::{SnapshotReport, SnapshotStep};
    let snapshot = |at: u64, step| Event::Agent {
        at,
        host: "c".into(),
        msg: AgentMsg::PotatoSnapshot(SnapshotReport { step, for_ms: 0 }),
    };
    let mut s = two_hosts(serde_json::json!({}));
    s = apply(s, &hello_with(1400, "a", "potato_players", 4));
    s = apply(s, &first_gpu_out(2000, "a", true));
    s = apply(s, &expected(3000, &["b", "c"]));
    s = apply(s, &Event::Tick { at: 3100 });
    let round = s.fleet.potato.round.clone().expect("a round plays");
    s = apply(s, &hello_with(4000, "c", "potato_players", 4));
    for n in [5, 6] {
        s = apply(s, &running(4100, "c", &format!("slot-{n}")));
    }
    s = apply(s, &snapshot(4200, SnapshotStep::Save));
    assert!(!s.fleet.hosts["a"].draining, "c's players cannot start");
    s = apply(s, &snapshot(4300, SnapshotStep::Ready));
    assert!(s.fleet.hosts["a"].draining);
    let ring = &s.fleet.potato;
    assert_eq!(ring.host.as_deref(), Some("a"));
    assert_eq!(ring.round.as_ref().map(|r| r.id), Some(round.id));
    let host = "a".to_string();
    s = apply(s, &Event::AgentGone { at: 5000, host });
    let ring = &s.fleet.potato;
    let cut = ring.last_drop.as_ref().expect("the round is counted");
    assert_eq!((cut.round, cut.reason.as_str()), (round.id, "host_gone"));
    assert_eq!(ring.host.as_deref(), Some("c"));
    s = apply(s, &Event::Tick { at: 6000 });
    let next = s.fleet.potato.round.as_ref().expect("the next round");
    assert_eq!(next.id, round.id + 1);
}

/// A replacement that never serves all that the old host does is waited for no longer than
/// `REPLACEMENT_WAIT_MS` from its hello. Then the host with fewer working GPUs goes, and the
/// failure list says which. The old one, when it stays, is not replaced again in the wake.
#[test]
fn the_wait_for_a_replacement_ends_with_the_host_that_has_more_working_gpus() {
    let end = 4000 + fleet_core::apply::REPLACEMENT_WAIT_MS;
    let steps = |s: &State| replacing_steps(s);
    let step = |host: &str, step: &str| (host.to_string(), step.to_string());

    // None of c's GPUs runs.
    let mut s = two_hosts(serde_json::json!({}));
    s = apply(s, &first_gpu_out(2000, "a", true));
    s = apply(s, &expected(3000, &["b", "c"]));
    s = apply(s, &hello(4000, "c", 2));
    // A listing that failed for a moment does not start the wait again.
    s = apply(
        s,
        &Event::HostsExpected {
            at: 5000,
            hosts: None,
        },
    );
    s = apply(s, &expected(6000, &["b", "c"]));
    s = apply(s, &Event::Tick { at: end - 1 });
    assert_eq!(steps(&s), [step("a", "waiting")]);
    s = apply(s, &Event::Tick { at: end });
    assert_eq!(steps(&s), [step("a", "kept"), step("c", "surplus")]);
    assert_eq!(told_draining(&s), ["c"]);
    assert!(on_wall(&s, 4) && !s.fleet.hosts["a"].draining);
    let host = "c".to_string();
    s = apply(s, &Event::AgentGone { at: end + 1, host });
    s = apply(s, &expected(end + 2, &["a", "b"]));
    s = apply(s, &Event::Tick { at: end + 3 });
    assert_eq!(steps(&s), [step("a", "kept")]);
    assert_eq!(replaced_hosts(&s), ["a"]);
    assert!(!failure_kinds(&s).contains(&"host_reclaimed".to_string()));

    // c's GPUs run and its sandbox never does.
    let mut s = two_hosts(serde_json::json!({}));
    s = apply(s, &hello_with(1400, "a", "windows", 1));
    s = apply(s, &running(1500, "a", "win-1"));
    s = apply(s, &first_gpu_out(2000, "a", true));
    s = apply(s, &expected(3000, &["b", "c"]));
    s = join(s, 4000, "c", [5, 6]);
    s = apply(s, &Event::Tick { at: end - 1 });
    assert_eq!(steps(&s), [step("a", "waiting")]);
    s = apply(s, &Event::Tick { at: end });
    assert_eq!(steps(&s), [step("a", "late")]);
    assert_eq!(told_draining(&s), ["a"]);
    assert!(on_wall(&s, 5) && on_wall(&s, 6));
}

/// The wait runs out while the old host's agent restarts: neither host goes until the agent is
/// back and has had time to report its GPUs. One that does not come back within the minute goes.
#[test]
fn the_wait_for_a_replacement_does_not_end_while_the_old_hosts_agent_restarts() {
    let end = 4000 + fleet_core::apply::REPLACEMENT_WAIT_MS;
    let tick = |at| Event::Tick { at };
    let mut s = two_hosts(serde_json::json!({}));
    s = apply(s, &first_gpu_out(2000, "a", true));
    s = apply(s, &expected(3000, &["b", "c"]));
    s = apply(s, &hello(4000, "c", 2));
    s = apply(s, &agent_gone(end - 1000, "a"));
    s = apply(s, &tick(end));
    assert!(told_draining(&s).is_empty(), "c has no working GPU");

    let mut back = apply(s.clone(), &hello(end + 5000, "a", 2));
    back = apply(back, &tick(end + 6000));
    assert!(told_draining(&back).is_empty(), "a has reported no GPU yet");
    let gpu = |x: &&fleet_core::state::Slot| {
        x.host.as_deref() == Some("a") && x.gpu.as_ref().is_some_and(|g| g.sbdf != "0000:01:00.0")
    };
    let a = back.fleet.slots.values().find(gpu).expect("a's other GPU");
    let a = a.id.clone();
    back = apply(back, &running(end + 7000, "a", &a));
    back = apply(back, &tick(end + 70_000));
    assert_eq!(told_draining(&back), ["c"], "a works and c does not");

    s = apply(s, &tick(end + 58_000));
    assert!(told_draining(&s).is_empty());
    s = apply(s, &tick(end + 120_000));
    assert_eq!(told_draining(&s), ["a"], "its agent did not come back");
}

/// The launcher starts nothing beside a host it does not keep (one started by hand), so that
/// host is not replaced, and no host the launcher keeps is judged in its place.
#[test]
fn a_host_the_launcher_does_not_keep_is_not_replaced() {
    let mut s = join(two_hosts(serde_json::json!({})), 1400, "m", [5, 6]);
    s = apply(s, &slot_phase(1500, "b", "slot-1", "failed"));
    for hosts in [None, Some(["a", "b"].map(String::from).to_vec())] {
        s = apply(s, &Event::HostsExpected { at: 1900, hosts });
        s = apply(s, &first_gpu_out(2000, "m", true));
        assert!(replaced_hosts(&s).is_empty());
    }
    let end = 2000 + fleet_core::apply::REPLACEMENT_WAIT_MS;
    s = apply(s, &Event::Tick { at: end });
    assert!(told_draining(&s).is_empty());
    // One it does keep still is.
    s = apply(s, &first_gpu_out(end + 1, "a", true));
    assert_eq!(replaced_hosts(&s), ["a"]);
}

/// The launcher has the hosts it wants without the old one, all there before its GPU was lost:
/// the old one drains once they serve, and none of them is ever the surplus.
#[test]
fn a_host_that_was_there_before_is_never_drained_as_the_surplus() {
    let mut s = two_hosts(serde_json::json!({}));
    s = apply(s, &hello(1400, "c", 2));
    s = apply(s, &first_gpu_out(2000, "a", true));
    s = apply(s, &expected(3000, &["b", "c"]));
    let end = 3000 + fleet_core::apply::REPLACEMENT_WAIT_MS;
    s = apply(s, &Event::Tick { at: end });
    assert!(told_draining(&s).is_empty(), "{:?}", replacing_steps(&s));
    s = apply(s, &running(end + 1, "c", "slot-5"));
    assert_eq!(told_draining(&s), ["a"]);
}

/// A wake that begins before the last one's hosts have disconnected: the host that waited for
/// its replacement then goes, and neither holds up another's nor counts as one of this wake's.
#[test]
fn a_wake_owes_nothing_to_a_host_that_went_with_the_last_one() {
    let mut s = two_hosts(serde_json::json!({}));
    s = apply(s, &first_gpu_out(2000, "a", true));
    for e in events(serde_json::json!([
        {"type": "viewer_left", "at": 3000, "viewer": "v1"},
        {"type": "tick", "at": 73_000},
        {"type": "viewer_joined", "at": 74_000, "viewer": "v1", "client": "192.0.2.70"},
    ])) {
        s = apply(s, &e);
    }
    assert_ne!(s.fleet.power.state, "asleep");
    assert_eq!(replaced_hosts(&s), ["a"], "it may outlive a short sleep");
    for host in ["a", "b"] {
        s = apply(s, &agent_gone(75_000, host));
    }
    s = join(s, 80_000, "d", [1, 2]);
    s = join(s, 80_000, "e", [3, 4]);
    s = apply(s, &expected(80_500, &["d", "e"]));
    s = apply(s, &first_gpu_out(81_000, "d", true));
    assert_eq!(replaced_hosts(&s), ["a"], "a's agent may only restart");
    s = apply(s, &Event::Tick { at: 140_000 });
    assert_eq!(replaced_hosts(&s), ["a", "d"], "d waits for a");
    s = apply(s, &expected(142_000, &["e", "f"]));
    s = join(s, 143_000, "f", [5, 6]);
    assert_eq!(
        told_draining(&s),
        ["d"],
        "d's own replacement is not followed"
    );
    s = apply(s, &agent_gone(144_000, "d"));
    s = apply(s, &first_gpu_out(145_000, "e", true));
    assert_eq!(
        replaced_hosts(&s),
        ["a", "d", "e"],
        "the wake has two of its own"
    );
}

/// A host that outlived a short sleep is still being replaced while its agent restarts: no
/// second host is admitted beside it.
#[test]
fn an_agent_restart_after_a_short_sleep_admits_no_second_host() {
    let mut s = two_hosts(serde_json::json!({}));
    s = apply(s, &first_gpu_out(2000, "a", true));
    for e in events(serde_json::json!([
        {"type": "viewer_left", "at": 3000, "viewer": "v1"},
        {"type": "tick", "at": 73_000},
        {"type": "viewer_joined", "at": 74_000, "viewer": "v1", "client": "192.0.2.70"},
    ])) {
        s = apply(s, &e);
    }
    s = apply(s, &expected(74_500, &["b", "c"]));
    s = apply(s, &agent_gone(75_000, "a"));
    s = apply(s, &first_gpu_out(76_000, "b", true));
    assert_eq!(replaced_hosts(&s), ["a"]);
    s = apply(s, &hello(80_000, "a", 2));
    s = apply(s, &Event::Tick { at: 140_000 });
    assert_eq!(replaced_hosts(&s), ["a"]);
}

/// With GPUs gone on two hosts the second's replacement is launched only once the first host
/// has gone, however long a claim holds it, so no more than one host runs beyond the awake ones.
#[test]
fn the_next_host_is_replaced_once_the_last_one_has_gone() {
    let mut s = two_hosts(serde_json::json!({}));
    s = apply(s, &first_gpu_out(2000, "a", true));
    for e in events(
        serde_json::json!([{"type": "intent", "at": 2500, "viewer": "v1",
        "client": "192.0.2.70", "id": "c1", "name": "claim_gpu", "args": {}, "secret": "t"}]),
    ) {
        s = apply(s, &e);
    }
    let claim = s.fleet.slots[&4].claim.clone().expect("a's tile is lent");
    s = apply(s, &first_gpu_out(2600, "b", true));
    s = apply(s, &expected(3000, &["b", "c"]));
    s = join(s, 4000, "c", [5, 6]);
    assert!(s.fleet.hosts["a"].draining && told_draining(&s).is_empty());
    assert_eq!(replaced_hosts(&s), ["a"], "a still runs for its claim");
    let at = claim.expires_at + 1;
    s = apply(s, &Event::Tick { at });
    assert_eq!(
        (told_draining(&s), replaced_hosts(&s)),
        (vec!["a".into()], vec!["a"])
    );
    s = apply(s, &agent_gone(at + 1000, "a"));
    assert_eq!(replaced_hosts(&s), ["a", "b"]);
}
