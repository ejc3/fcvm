//! The machine reports (fleet/PROTOCOL.md, "Machine reports"): what is bounded, what expires,
//! what an older agent or coordinator does, and that no host name or address reaches a page.

use fleet_core::machine::{placement, Board, MachineReport, EXPIRE_MS};
use fleet_core::protocol::{AgentMsg, ServerMsg};
use fleet_core::{apply, view, Config, Event, State};
use serde_json::{json, Value};

const T: u64 = 1_000_000;
const HOST: &str = "i-0123456789abcdef0";

fn agent(at: u64, host: &str, msg: Value) -> Event {
    serde_json::from_value(json!({"type": "agent", "at": at, "host": host, "msg": msg})).unwrap()
}

fn report() -> MachineReport {
    serde_json::from_value(json!({
        "instance_type": "g4dn.metal", "cpu_model": "Intel(R) Xeon(R) CPU @ 2.50GHz",
        "cpus": 96, "mem_total_mib": 393216, "arch": "x86_64", "gpus": 8,
        "gpu_name": "Tesla T4", "kernel": "6.12.1-example", "cpu_pct": 12.5,
        "mem_used_mib": 1000, "load1": 3.5, "net_rx_bps": 10.0, "net_tx_bps": 20.0,
    }))
    .unwrap()
}

fn wall_state() -> State {
    let mut s = State::new(Config::default(), T);
    s = apply(
        s,
        &agent(
            T + 1,
            HOST,
            json!({"type": "hello", "host": HOST, "arch": "x86_64", "capacity": 2,
                   "gpus": [{"name": "Tesla T4", "sbdf": "0000:01:00.0"},
                            {"name": "Tesla T4", "sbdf": "0000:02:00.0"}]}),
        ),
    );
    let slot = s.fleet.slots.values().next().unwrap().id.clone();
    let generation = s.fleet.slots.values().next().unwrap().generation;
    s = apply(
        s,
        &agent(
            T + 2,
            HOST,
            json!({"type": "slot", "id": slot, "phase": "running", "generation": generation}),
        ),
    );
    apply(
        s,
        &agent(
            T + 3,
            HOST,
            json!({"type": "health", "id": slot, "fps": 30.0, "gpu": {"util_pct": 61.0}}),
        ),
    )
}

fn board(at: u64) -> Board {
    let mut b = Board::default();
    b.claim(HOST, 1, T);
    assert!(b.publish(HOST, 1, &report(), at));
    b
}

#[test]
fn a_report_reaches_a_page_with_its_modes_and_the_gpus_use() {
    let s = wall_state();
    let hosts = board(T + 3).hosts(&placement(&s, T + 4), T + 4);
    let [h] = hosts.as_slice() else {
        panic!("{hosts:?}")
    };
    assert_eq!(h.instance_type.as_deref(), Some("g4dn.metal"));
    assert_eq!(h.cpus, Some(96));
    assert_eq!(h.modes.len(), 1);
    assert_eq!(
        (h.modes[0].mode.as_str(), h.modes[0].vms),
        ("wall", Some(1))
    );
    let r = h.reading.as_ref().unwrap();
    assert_eq!(
        (r.at, r.cpu_pct, r.gpu_pct),
        // 61% on one of the eight GPUs the page is shown, whatever the hello offered (two).
        (T + 3, Some(12.5), Some(8.0))
    );
    assert_eq!(h.key, fleet_core::minecraft::host_key(HOST));
}

#[test]
fn values_out_of_range_and_strings_that_name_machines_are_left_out() {
    let bad: MachineReport = serde_json::from_value(json!({
        "instance_type": "i-0123456789abcdef0", "cpu_model": "x".repeat(81),
        "cpus": 0, "mem_total_mib": 100, "gpus": 1000,
        "gpu_name": "gpu at 192.0.2.7", "kernel": "2001:db8::1",
        "arch": HOST, "cpu_pct": 101.0, "mem_used_mib": 101, "load1": -1.0,
        "net_rx_bps": 1e13,
    }))
    .unwrap();
    let got = fleet_core::machine::clean(&bad, HOST);
    assert_eq!(
        got,
        MachineReport {
            mem_total_mib: Some(100),
            ..MachineReport::default()
        }
    );
    // Numbers JSON cannot carry reach the board from no agent, and are refused anyway.
    let nan = MachineReport {
        cpu_pct: Some(f64::NAN),
        load1: Some(f64::INFINITY),
        ..MachineReport::default()
    };
    assert_eq!(
        fleet_core::machine::clean(&nan, HOST),
        MachineReport::default()
    );
}

#[test]
fn no_host_name_or_address_reaches_a_page() {
    let mut r = report();
    r.kernel = Some(format!("6.1-{HOST}"));
    r.cpu_model = Some("cpu at 10.1.2.3".into());
    r.gpu_name = Some("i-0abcdef012345678".into());
    let mut b = Board::default();
    b.claim(HOST, 1, T);
    b.publish(HOST, 1, &r, T);
    let text = serde_json::to_string(&ServerMsg::Machines {
        at: T,
        hosts: b.hosts(&placement(&wall_state(), T), T),
    })
    .unwrap();
    for secret in [HOST, "10.1.2.3", "i-0abcdef", "0123456789abcdef"] {
        assert!(!text.contains(secret), "{secret} in {text}");
    }
    assert!(text.contains("g4dn.metal"), "{text}");
}

#[test]
fn a_reading_expires_and_the_facts_stay() {
    let b = board(T);
    let placed = Default::default();
    assert!(b.hosts(&placed, T + EXPIRE_MS)[0].reading.is_some());
    let later = b.hosts(&placed, T + EXPIRE_MS + 1);
    assert_eq!(later[0].reading, None);
    assert_eq!(later[0].cpus, Some(96));
}

#[test]
fn only_the_hosts_current_connection_reports_or_forgets_it() {
    let mut b = board(T);
    b.claim(HOST, 2, T + 1);
    assert!(!b.publish(HOST, 1, &report(), T + 1));
    b.forget(HOST, 1);
    assert!(b.publish(HOST, 2, &report(), T + 2));
    b.forget(HOST, 2);
    assert!(b.hosts(&Default::default(), T + 2).is_empty());
}

/// An agent built before the report says hello and sends none: its host is in no message.
#[test]
fn an_old_agents_host_is_left_out() {
    let mut b = Board::default();
    b.claim(HOST, 1, T);
    assert!(b.hosts(&placement(&wall_state(), T), T).is_empty());
}

/// A coordinator built before the report takes it as a health report for no slot: nothing of
/// its state or its view changes. The state of a newer one is untouched by it too.
#[test]
fn a_report_changes_no_state_and_moves_no_version() {
    let s = wall_state();
    let before = serde_json::to_value(view(&s)).unwrap();
    let msg = json!({"type": "health", "id": "machine", "fps": 0.0, "gpu": null,
                     "machine": {"cpus": 96, "cpu_pct": 1.0}});
    // The wire form parses as the health report an agent sends.
    let parsed: AgentMsg = serde_json::from_value(msg.clone()).unwrap();
    assert!(matches!(parsed, AgentMsg::Health(ref h) if h.machine.is_some()));
    let version = s.version;
    let after = apply(s, &agent(T + 9_000, HOST, msg));
    assert_eq!(after.version, version);
    assert_eq!(serde_json::to_value(view(&after)).unwrap(), before);
}

#[test]
fn modes_are_listed_per_host_for_starts_and_pages() {
    let mut s = State::new(Config::default(), T);
    s = apply(
        s,
        &agent(
            T,
            "s1",
            json!({"type": "hello", "host": "s1", "arch": "aarch64", "gpus": [],
                   "capacity": 0, "starts_only": true}),
        ),
    );
    let serving = |s: &State, at: u64, host: &str| {
        apply(
            s.clone(),
            &agent(
                at,
                host,
                json!({"type": "starts", "stream_url": format!("ws://{host}/starts/v1")}),
            ),
        )
    };
    let gpu = json!({"type": "hello", "host": "g1", "arch": "x86_64", "capacity": 1,
                     "gpus": [{"name": "T4", "sbdf": "0000:01:00.0"}]});
    s = apply(s, &agent(T, "g1", gpu));
    s = serving(&s, T, "g1");
    let starts = |s: &State| {
        placement(s, T)
            .into_iter()
            .filter(|(_, p)| p.modes.iter().any(|m| m.mode == "starts"))
            .map(|(host, _)| host)
            .collect::<Vec<_>>()
    };
    // The GPU host stands in until the Starts host serves. It is still listed after that, and
    // a page that cannot reach the Starts host is served by it.
    assert_eq!(starts(&s), ["g1"]);
    s = serving(&s, T, "s1");
    assert_eq!(starts(&s), ["g1", "s1"]);
    let listed = serde_json::to_value(view(&s)).unwrap()["starts"]["hosts"].clone();
    for h in listed.as_array().unwrap() {
        let name = h["host"].as_str().unwrap();
        assert_eq!(h["key"], fleet_core::minecraft::host_key(name), "{listed}");
    }
    let p = placement(&s, T);
    assert_eq!(p["s1"].modes[0].vms, None);
}

/// Two slots on one GPU are one GPU in the host's mean.
#[test]
fn a_gpu_with_two_slots_counts_once() {
    let mut s = wall_state();
    let keys: Vec<_> = s.fleet.slots.keys().cloned().collect();
    let ids: Vec<String> = keys.iter().map(|k| s.fleet.slots[k].id.clone()).collect();
    let shared = s.fleet.slots[&keys[0]].gpu.clone();
    s.fleet.slots.get_mut(&keys[1]).unwrap().gpu = shared;
    let generation = s.fleet.slots[&keys[1]].generation;
    s = apply(
        s,
        &agent(
            T + 4,
            HOST,
            json!({"type": "slot", "id": ids[1], "phase": "running", "generation": generation}),
        ),
    );
    s = apply(
        s,
        &agent(
            T + 5,
            HOST,
            json!({"type": "health", "id": ids[1], "fps": 30.0, "gpu": {"util_pct": 61.0}}),
        ),
    );
    let hosts = board(T + 6).hosts(&placement(&s, T + 6), T + 6);
    assert_eq!(hosts[0].reading.as_ref().unwrap().gpu_pct, Some(8.0));
}

/// A reconnect does not take the host's line off the page until the next report: the last one
/// is kept, whether the old connection is replaced or has closed first, and its reading ages
/// out as before.
#[test]
fn a_host_that_reconnects_keeps_its_last_report() {
    let none = Default::default();
    let mut replaced = board(T);
    replaced.claim(HOST, 2, T + 1);
    assert!(replaced.hosts(&none, T + 1)[0].reading.is_some());
    let later = replaced.hosts(&none, T + EXPIRE_MS + 1);
    assert_eq!((later[0].cpus, &later[0].reading), (Some(96), &None));

    let mut closed = board(T);
    closed.forget(HOST, 1);
    assert!(closed.hosts(&none, T + 1).is_empty());
    closed.claim(HOST, 2, T + 1);
    assert_eq!(closed.hosts(&none, T + 1)[0].cpus, Some(96));

    // Away for longer than a reading lasts, its last report is not told as the host's again.
    let mut away = board(T);
    away.forget(HOST, 1);
    away.claim(HOST, 2, T + EXPIRE_MS + 1);
    assert!(away.hosts(&none, T + EXPIRE_MS + 1).is_empty());
}
