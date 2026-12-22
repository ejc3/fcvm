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
    v["fleet"].as_object_mut().unwrap().remove("agents");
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
    let wall = vec![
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
