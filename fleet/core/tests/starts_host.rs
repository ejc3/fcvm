//! A host that runs only the Starts demo (`AgentMsg::Hello::starts_only`) is no host of the
//! wall (fleet/PROTOCOL.md, "Starts mode").

use fleet_core::{apply, view, Config, Event, State};
use serde_json::{json, Value};

const T: u64 = 1_000_000;

fn config() -> Config {
    Config {
        power_managed: true,
        idle_scale_down_secs: 60,
        ..Config::default()
    }
}

fn agent(at: u64, host: &str, msg: Value) -> Event {
    serde_json::from_value(json!({"type": "agent", "at": at, "host": host, "msg": msg})).unwrap()
}

fn joined(at: u64, viewer: &str) -> Event {
    Event::ViewerJoined {
        at,
        viewer: viewer.into(),
        client: Some("198.51.100.7".into()),
        returning: false,
    }
}

/// The page's view without what a Starts host may change: Starts mode's own part, and the
/// operator's record of every agent that registered.
fn wall_view(s: &State) -> Value {
    let mut v = serde_json::to_value(view(s)).unwrap();
    v.as_object_mut().unwrap().remove("starts");
    let fleet = v["fleet"].as_object_mut().unwrap();
    for k in ["agents", "starts_boot", "starts_machine_rate"] {
        fleet.remove(k);
    }
    v
}

/// A Starts host's whole life beside a GPU host's wake changes neither the wake's record nor
/// any other mode's part of the view, and the wake's record closes without it.
#[test]
fn a_starts_only_host_is_in_no_wake_record_and_no_other_modes_counts() {
    let hello = |at, starts_only: bool| {
        let gpus = if starts_only {
            json!([])
        } else {
            json!([{"name": "T4", "sbdf": "0000:01:00.0"}])
        };
        let host = if starts_only { "s1" } else { "g1" };
        agent(
            at,
            host,
            json!({"type": "hello", "host": host, "arch": "aarch64", "gpus": gpus,
                   "capacity": if starts_only { 0 } else { 1 }, "starts_only": starts_only}),
        )
    };
    let wall = [
        Event::Tick { at: T + 1_000 },
        Event::Tick { at: T + 62_000 },
        joined(T + 70_000, "v1"),
        hello(T + 80_000, false),
        agent(
            T + 90_000,
            "g1",
            json!({"type": "slot", "id": "slot-1", "phase": "running", "generation": 1}),
        ),
        Event::Tick { at: T + 95_000 },
    ];
    let starts = [
        hello(T + 75_000, true),
        agent(
            T + 76_000,
            "s1",
            json!({"type": "starts", "stream_url": "ws://192.0.2.20/starts/v1"}),
        ),
        agent(
            T + 92_000,
            "s1",
            json!({"type": "draining", "reason": "spot"}),
        ),
        Event::AgentGone {
            at: T + 93_000,
            host: "s1".into(),
        },
    ];
    let mut both: Vec<Event> = wall.iter().chain(&starts).cloned().collect();
    both.sort_by_key(|e| e.at());

    let mut alone = State::new(config(), T);
    let mut beside = State::new(config(), T);
    for e in &both {
        beside = apply(beside, e);
        if !starts.contains(e) {
            alone = apply(alone, e);
        }
        assert_eq!(wall_view(&beside), wall_view(&alone), "after {e:?}");
        assert_eq!(beside.fleet.power, alone.fleet.power, "after {e:?}");
    }
    assert!(
        beside.fleet.power.hosts["g1"].rendering_at.is_some(),
        "the wake's record closed: {:?}",
        beside.fleet.power
    );
    assert!(beside.fleet.reclaimed.is_empty());
}

/// A name that was a GPU host's and says hello as a Starts-only host leaves the wall, and the
/// other way round it leaves Starts mode's hosts.
#[test]
fn a_host_that_says_hello_in_the_other_role_moves() {
    let as_gpu = json!({"type": "hello", "host": "h1", "arch": "x86_64", "capacity": 1,
                        "gpus": [{"name": "T4", "sbdf": "0000:01:00.0"}]});
    let as_starts = json!({"type": "hello", "host": "h1", "arch": "aarch64", "capacity": 0,
                           "gpus": [], "starts_only": true});
    let s = State::new(Config::default(), T);
    let s = apply(s, &agent(T + 1, "h1", as_gpu.clone()));
    assert!(s.fleet.hosts.contains_key("h1") && !s.fleet.slots.is_empty());
    let s = apply(s, &agent(T + 2, "h1", as_starts));
    assert!(s.fleet.hosts.is_empty() && s.fleet.slots.is_empty());
    assert!(s.fleet.starts_hosts.contains_key("h1"));
    let s = apply(s, &agent(T + 3, "h1", as_gpu));
    assert!(s.fleet.hosts.contains_key("h1") && s.fleet.starts_hosts.is_empty());
}

fn shows(at: u64, viewer: &str, visible: bool, starts: bool) -> Event {
    Event::Visibility {
        at,
        viewer: viewer.into(),
        visible,
        starts,
    }
}

fn wanted(s: &State) -> bool {
    s.fleet.starts_demand.wanted
}

/// An awake fleet with a viewer of the wall, at `T + 70 s`.
fn watched_wall() -> State {
    let s = State::new(config(), T);
    [
        joined(T + 70_000, "wall"),
        shows(T + 70_000, "wall", true, false),
    ]
    .iter()
    .fold(s, apply)
}

#[test]
fn a_visible_starts_viewer_wants_a_host_for_as_long_as_it_watches_and_the_linger() {
    let s = watched_wall();
    assert!(!wanted(&s), "a wall viewer wants none");
    // Not admitted yet (it never joined): nothing.
    let s = apply(s, &shows(T + 71_000, "v1", true, true));
    assert!(!wanted(&s));
    // Joined, but its page is hidden: nothing.
    let s = apply(s, &joined(T + 72_000, "v1"));
    let s = apply(s, &shows(T + 72_000, "v1", false, true));
    assert!(!wanted(&s));
    let s = apply(s, &shows(T + 73_000, "v1", true, true));
    assert!(wanted(&s));
    // Each way of leaving starts the linger; coming back within it ends it.
    let left = [
        shows(T + 80_000, "v1", false, true),
        shows(T + 80_000, "v1", true, false),
        Event::ViewerLeft {
            at: T + 80_000,
            viewer: "v1".into(),
        },
    ];
    for left in left {
        let s = apply(s.clone(), &left);
        let s = apply(s, &Event::Tick { at: T + 199_999 });
        assert!(wanted(&s), "{left:?}: 1 ms short of the linger");
        let back = [
            joined(T + 199_999, "v2"),
            shows(T + 199_999, "v2", true, true),
            Event::Tick { at: T + 400_000 },
        ];
        let back = back.iter().fold(s.clone(), apply);
        assert!(wanted(&back), "{left:?}: another viewer keeps it");
        let s = apply(s, &Event::Tick { at: T + 200_000 });
        assert!(!wanted(&s), "{left:?}: 120 s after the last one");
    }
}

#[test]
fn a_sleeping_fleet_wants_no_starts_host_whoever_watches() {
    let open = |s: State| {
        [
            joined(T + 71_000, "v1"),
            shows(T + 71_000, "v1", true, true),
        ]
        .iter()
        .fold(s, apply)
    };
    // The day's spend ceiling, with the viewer still there.
    let s = State::new(
        Config {
            daily_spend_usd: Some(1.0),
            ..config()
        },
        T,
    );
    let burn = |at, usd_per_hour| Event::Burn {
        at,
        usd_per_hour,
        instances: 1,
        by_backing: Default::default(),
    };
    let s = open(s);
    assert!(wanted(&s));
    let s = apply(s, &burn(T + 72_000, 3600.0));
    assert_eq!(s.fleet.power.state, "asleep");
    assert!(!wanted(&s), "at once, not after the linger");
    // An idle fleet sleeps before a linger that outlasts it.
    let s = open(State::new(config(), T));
    let s = apply(s, &shows(T + 72_000, "v1", false, true));
    let s = apply(s, &Event::Tick { at: T + 132_000 });
    assert_eq!(s.fleet.power.state, "asleep");
    assert!(!wanted(&s));
}

/// The demand is stored, and a restarted coordinator gives the pages that watched the whole
/// linger to come back in.
#[test]
fn a_restart_keeps_the_demand_for_the_pages_that_reconnect() {
    let s = [
        joined(T + 71_000, "v1"),
        shows(T + 71_000, "v1", true, true),
    ]
    .iter()
    .fold(watched_wall(), apply);
    let stored = serde_json::to_vec(&s).unwrap();
    let restart = T + 1_000_000;
    let s = serde_json::from_slice::<State>(&stored)
        .unwrap()
        .resumed(config(), restart);
    assert!(s.fleet.starts_viewers.is_empty());
    let s = apply(s, &joined(restart + 1, "wall"));
    let s = apply(
        s,
        &Event::Tick {
            at: restart + 119_999,
        },
    );
    assert!(wanted(&s));
    let back = [
        joined(restart + 119_999, "v1"),
        shows(restart + 119_999, "v1", true, true),
        Event::Tick {
            at: restart + 500_000,
        },
    ];
    assert!(wanted(&back.iter().fold(s.clone(), apply)));
    assert!(!wanted(&apply(
        s,
        &Event::Tick {
            at: restart + 120_000
        }
    )));
}

/// `fleet.starts_shortage` is there only while the launcher says EC2 is short of the host, since
/// when it first said so, and not after a restart: the next coordinator asks EC2 itself.
#[test]
fn the_view_says_that_ec2_is_short_of_the_starts_host_only_while_it_is() {
    let shortage = |at, codes: &[&str]| Event::StartsShortage {
        at,
        codes: codes.iter().map(|c| c.to_string()).collect(),
    };
    let shown =
        |s: &State| serde_json::to_value(view(s)).unwrap()["fleet"]["starts_shortage"].take();
    let s = watched_wall();
    assert_eq!(shown(&s), Value::Null);
    let s = apply(s, &shortage(T + 80_000, &["InsufficientInstanceCapacity"]));
    let since = |codes: Value| json!({"since": T + 80_000, "codes": codes});
    assert_eq!(shown(&s), since(json!(["InsufficientInstanceCapacity"])));
    let s = apply(s, &shortage(T + 140_000, &["SpotMaxPriceTooLow"]));
    assert_eq!(shown(&s), since(json!(["SpotMaxPriceTooLow"])));
    let stored = serde_json::to_vec(&s).unwrap();
    let resumed = serde_json::from_slice::<State>(&stored).unwrap();
    assert_eq!(shown(&resumed.resumed(config(), T + 150_000)), Value::Null);
    let s = apply(s, &shortage(T + 200_000, &[]));
    assert_eq!(shown(&s), Value::Null);
}

/// `fleet.starts_class` says whether this coordinator is configured with a Starts host class
/// (`--starts-template`). It is always present, so a smoke can tell false from a coordinator
/// that predates the field.
#[test]
fn the_view_says_whether_the_coordinator_has_a_starts_class() {
    for configured in [false, true] {
        let s = State::new(
            Config {
                starts_class: configured,
                ..config()
            },
            T,
        );
        let v = serde_json::to_value(view(&s)).unwrap();
        assert_eq!(v["fleet"]["starts_class"], json!(configured));
    }
}

/// What a page reads to say that Starts is still on the shared host: each host's rate, how far
/// the Starts host has got and since when, and the rate the last one was set to. A host that
/// states no rate has none, and a step already passed is not taken back.
#[test]
fn the_view_says_how_far_the_starts_host_has_got_and_at_what_rate() {
    use fleet_core::state::StartsStep;
    let boot = |at, step| Event::StartsBoot {
        at,
        step,
        instance: None,
    };
    let shown = |s: &State| serde_json::to_value(view(s)).unwrap();
    let serve = |at, host: &str, rate: Option<u32>| {
        let mut msg = json!({"type": "starts", "stream_url": format!("ws://{host}/starts/v1")});
        if let Some(r) = rate {
            msg["rate"] = json!(r);
        }
        agent(at, host, msg)
    };

    let gpu = json!({"type": "hello", "host": "g1", "arch": "x86_64", "capacity": 1,
                     "gpus": [{"name": "T4", "sbdf": "0000:01:00.0"}]});
    let s = apply(watched_wall(), &agent(T + 75_000, "g1", gpu));
    let s = apply(s, &serve(T + 80_000, "g1", Some(150)));
    assert_eq!(shown(&s)["starts"]["hosts"][0]["rate"], json!(150));
    let older = apply(s.clone(), &serve(T + 81_000, "g1", None));
    assert!(shown(&older)["starts"]["hosts"][0].get("rate").is_none());
    assert!(shown(&s)["fleet"].get("starts_boot").is_none());
    assert!(shown(&s)["fleet"].get("starts_machine_rate").is_none());

    let s = apply(s, &boot(T + 90_000, Some(StartsStep::InstancePending)));
    let s = apply(s, &boot(T + 100_000, Some(StartsStep::Booted)));
    assert_eq!(
        shown(&s)["fleet"]["starts_boot"],
        json!({"since": T + 90_000, "step": "booted"})
    );
    let hello = json!({"type": "hello", "host": "s1", "arch": "aarch64", "gpus": [],
                       "capacity": 0, "starts_only": true});
    let s = apply(s, &agent(T + 110_000, "s1", hello));
    // The launcher's next pass still says only that EC2 runs it.
    let s = apply(s, &boot(T + 111_000, Some(StartsStep::Booted)));
    assert_eq!(shown(&s)["fleet"]["starts_boot"]["step"], "agent_connected");
    let s = apply(s, &serve(T + 120_000, "s1", Some(1050)));
    assert_eq!(shown(&s)["fleet"]["starts_machine_rate"], json!(1050));
    // It serves: the boot is over, and the launcher saying it still runs starts no other.
    assert!(shown(&s)["fleet"].get("starts_boot").is_none());
    let s = apply(s, &boot(T + 121_000, Some(StartsStep::Booted)));
    assert!(shown(&s)["fleet"].get("starts_boot").is_none());

    let gone = apply(
        s,
        &Event::AgentGone {
            at: T + 130_000,
            host: "s1".into(),
        },
    );
    assert!(shown(&gone)["fleet"].get("starts_boot").is_none());
    // Kept, for what the next one will do.
    assert_eq!(shown(&gone)["fleet"]["starts_machine_rate"], json!(1050));
}

/// A replacement is timed from itself, not from the host before it; one host's steps never go
/// back.
#[test]
fn a_replaced_starts_host_starts_over() {
    use fleet_core::state::StartsStep;
    let boot = |at, id: &str, step| -> Event {
        serde_json::from_value(
            json!({"type": "starts_boot", "at": at, "step": step, "instance": id}),
        )
        .unwrap()
    };
    let shown = |s: &State| serde_json::to_value(view(s)).unwrap()["fleet"]["starts_boot"].clone();
    let s = apply(watched_wall(), &boot(T + 90_000, "i-a", StartsStep::Booted));
    let s = apply(s, &boot(T + 95_000, "i-a", StartsStep::InstancePending));
    assert_eq!(shown(&s), json!({"since": T + 90_000, "step": "booted"}));
    let s = apply(s, &boot(T + 200_000, "i-b", StartsStep::InstancePending));
    assert_eq!(
        shown(&s),
        json!({"since": T + 200_000, "step": "instance_pending"})
    );
}

fn starts_hello(at: u64, host: &str) -> Event {
    let msg = json!({"type": "hello", "host": host, "arch": "aarch64", "gpus": [],
                     "capacity": 0, "starts_only": true});
    agent(at, host, msg)
}

fn launcher(at: u64, id: &str, step: fleet_core::state::StartsStep) -> Event {
    serde_json::from_value(json!({"type": "starts_boot", "at": at, "step": step, "instance": id}))
        .unwrap()
}

fn boot_shown(s: &State) -> Value {
    serde_json::to_value(view(s)).unwrap()["fleet"]["starts_boot"].clone()
}

/// The launcher's list is read before what it says is applied: a host that has served and gone
/// is not booting again because EC2 still listed it.
#[test]
fn a_late_launcher_report_of_a_host_that_served_starts_nothing() {
    use fleet_core::state::StartsStep;
    let s = apply(watched_wall(), &starts_hello(T + 80_000, "i-a"));
    let msg = json!({"type": "starts", "stream_url": "ws://192.0.2.20/starts/v1"});
    let s = apply(s, &agent(T + 90_000, "i-a", msg));
    let gone = Event::AgentGone {
        at: T + 100_000,
        host: "i-a".into(),
    };
    let s = apply(s, &gone);
    let s = apply(s, &launcher(T + 101_000, "i-a", StartsStep::Booted));
    assert_eq!(boot_shown(&s), Value::Null);
    // Its replacement is timed as ever.
    let s = apply(
        s,
        &launcher(T + 102_000, "i-b", StartsStep::InstancePending),
    );
    assert_eq!(
        boot_shown(&s),
        json!({"since": T + 102_000, "step": "instance_pending"})
    );
}

/// The progress is one instance's: what the one before it says late, or its going, leaves it.
#[test]
fn an_old_starts_host_takes_nothing_from_its_replacement() {
    let s = apply(watched_wall(), &starts_hello(T + 80_000, "i-a"));
    let s = apply(s, &starts_hello(T + 90_000, "i-b"));
    let connected = json!({"since": T + 90_000, "step": "agent_connected"});
    assert_eq!(boot_shown(&s), connected);
    let msg = json!({"type": "starts", "stream_url": "ws://192.0.2.20/starts/v1"});
    let late = apply(s.clone(), &agent(T + 91_000, "i-a", msg));
    assert_eq!(boot_shown(&late), connected, "the old host's late report");
    let gone = Event::AgentGone {
        at: T + 92_000,
        host: "i-a".into(),
    };
    assert_eq!(
        boot_shown(&apply(s, &gone)),
        connected,
        "the old host's going"
    );
}
